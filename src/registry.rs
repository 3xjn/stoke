use super::*;
use std::io::Read;
use tiny_http::{Method, Request, Server};

#[derive(Deserialize)]
struct Registration {
    token: String,
    root: PathBuf,
    repository: String,
    goal: String,
}

pub struct Hub {
    path: PathBuf,
    primary: Option<Config>,
    bridge: PathBuf,
    gemini: bool,
    projects: Vec<Config>,
    port: u16,
    /// In bytes, for the builds of all projects together.
    pub cache_limit: u64,
}

fn bind(port: u16) -> Result<Server> {
    Server::http(("127.0.0.1", port)).map_err(|e| anyhow::anyhow!("Stoke port {port}: {e}"))
}
fn same(a: &Path, b: &Path) -> bool {
    a == b
        || a.canonicalize()
            .is_ok_and(|p| b.canonicalize().is_ok_and(|q| p == q))
}

impl Hub {
    pub fn load(path: &Path) -> Result<Self> {
        let raw: V = serde_json::from_slice(
            &fs::read(path)
                .with_context(|| format!("Read {} or use stoke setup", path.display()))?,
        )?;
        let primary: Option<Config> = if raw.get("repo").is_some() {
            Some(serde_json::from_value(raw.clone())?)
        } else {
            None
        };
        let port = primary.as_ref().map_or(3939, |c| c.port);
        let projects = if path.with_extension("projects.json").try_exists()? {
            serde_json::from_slice(&fs::read(path.with_extension("projects.json"))?)?
        } else {
            Vec::new()
        };
        Ok(Self {
            path: path.to_owned(),
            primary,
            projects,
            port,
            bridge: PathBuf::from(raw["t3_bridge"].as_str().unwrap_or_default()),
            gemini: raw["gemini_discovery"].as_bool().unwrap_or(false),
            cache_limit: raw["cache_gb"].as_u64().unwrap_or(60) * 1_000_000_000,
        })
    }
    pub fn drain(&self) -> PathBuf {
        self.primary.as_ref().map_or_else(
            || self.path.with_extension("drain"),
            |c| c.state.join("drain"),
        )
    }
    pub fn all(&self) -> impl Iterator<Item = &Config> {
        self.primary.iter().chain(&self.projects)
    }
    pub fn select(&self, project: Option<&str>) -> Result<&Config> {
        if let Some(name) = project {
            let name = name.replace('\\', "/");
            let mut matches = self.all().filter(|c| {
                [
                    c.name.as_str(),
                    c.repository.as_str(),
                    &c.repo.to_string_lossy().replace('\\', "/"),
                ]
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&name))
            });
            let cfg = matches.next().context("Project not connected")?;
            ensure!(
                matches.next().is_none(),
                "Use the full project path to disambiguate"
            );
            return Ok(cfg);
        }
        ensure!(
            self.primary.is_some() || self.projects.len() == 1,
            "Choose a project with --project-name or use Inbox"
        );
        self.all()
            .next()
            .context("Connect a project in Inbox first")
    }
    fn list(&self, secret: &str) -> V {
        let projects:Vec<_>=self.all().map(|c|json!({"root":c.repo.to_string_lossy().replace('\\',"/"),"repository":c.repository,"port":c.port})).collect();
        json!({"projects":projects,"token":secret})
    }
    fn register(
        &mut self,
        input: Registration,
        secret: &str,
        stop: &Arc<AtomicBool>,
    ) -> Result<(Server, Worker)> {
        ensure!(
            input.token == secret,
            "Refresh Inbox before enabling this project"
        );
        ensure!(
            self.bridge.is_absolute() && self.bridge.is_file(),
            "Set up the local T3 bridge first"
        );
        let repo = input.root;
        ensure!(
            repo.is_absolute() && repo.is_dir() && repo.join(".git").exists(),
            "Select a local Git repository root"
        );
        ensure!(
            !self.all().any(|c| same(&repo, &c.repo)),
            "Project already connected"
        );
        let name = input.repository.trim();
        ensure!(
            !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control),
            "Invalid project name"
        );
        let branch = git::git(&repo, &["symbolic-ref", "--short", "HEAD"])
            .context("Check out a local branch")?
            .trim()
            .to_owned();
        let head = git::head(&repo, &branch).context("Commit the project before enabling Stoke")?;
        let base = git::checkout(&repo, &head)?;
        project::checks(base.path())?;
        let (port, server) = (3940..=4099)
            .filter(|p| *p != self.port && !self.all().any(|c| c.port == *p))
            .find_map(|p| bind(p).ok().map(|s| (p, s)))
            .context("No free Stoke port")?;
        let state = self.path.with_extension("projects").join(nonce());
        let cfg = Config {
            name: name.into(),
            repository: name.into(),
            repo,
            branch,
            port,
            minutes: 30,
            workers: default_workers(),
            state,
            available: settings::defaults(),
            auto_pr: None,
            auto_merge: false,
            game_benchmark: None,
            local_probe: None,
            helium_execution: false,
            gemini_discovery: self.gemini,
            discovery: true,
            t3_bridge: self.bridge.clone(),
            env: Default::default(),
            path_prepend: vec![],
        };
        fs::create_dir_all(&cfg.state)?;
        let work = Work::load(&cfg)?;
        let change = serde_json::from_value(
            json!({"project":name,"goal":input.goal,"paused":false,"token":work.public(&cfg,secret)["token"]}),
        )?;
        Work::update(&cfg, Some((change, secret)), None)?;
        let mut next = self.projects.clone();
        next.push(cfg.clone());
        let mut f = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        serde_json::to_writer_pretty(&mut f, &next)?;
        f.as_file().sync_all()?;
        let worker = Worker::start(cfg, stop.clone())?;
        if let Err(e) = f.persist(self.path.with_extension("projects.json")) {
            fs::write(worker.cfg.state.join("drain"), "")?;
            let _ = worker.thread.join();
            return Err(e.into());
        }
        self.projects = next;
        Ok((server, worker))
    }
    fn request(
        &mut self,
        mut req: Request,
        secret: &str,
        stop: &Arc<AtomicBool>,
        extra: &mut Vec<(Server, Worker)>,
    ) -> Result<()> {
        if !web::allowed(&req, self.port) {
            return web::respond(req, 403, V::Null);
        }
        match req.method() {
            Method::Get => web::respond(req, 200, self.list(secret)),
            Method::Post => {
                let mut raw = Vec::new();
                req.as_reader().take(16385).read_to_end(&mut raw)?;
                if raw.len() > 16384 {
                    return web::respond(req, 413, V::Null);
                }
                match serde_json::from_slice(&raw)
                    .map_err(anyhow::Error::from)
                    .and_then(|r| self.register(r, secret, stop))
                {
                    Ok(entry) => {
                        extra.push(entry);
                        web::respond(req, 200, self.list(secret))
                    }
                    Err(e) => web::respond(req, 409, json!({"error":e.to_string()})),
                }
            }
            _ => web::respond(req, 405, V::Null),
        }
    }
    pub fn serve(&mut self) -> Result<()> {
        cache::use_tmp()?;
        let server = bind(self.port)?;
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        ctrlc::set_handler(move || signal.store(true, Ordering::Release))?;
        let (limit, signal) = (self.cache_limit, stop.clone());
        std::thread::spawn(move || cache::run(limit, &|| !signal.load(Ordering::Acquire)));
        let drain = self.drain();
        if self.primary.is_none() && drain.try_exists()? {
            fs::remove_file(&drain)?;
        }
        let main = self
            .primary
            .clone()
            .map(|c| Worker::start(c, stop.clone()))
            .transpose()?;
        let mut extra = Vec::new();
        for c in &self.projects {
            match bind(c.port).and_then(|s| Ok((s, Worker::start(c.clone(), stop.clone())?))) {
                Ok(entry) => extra.push(entry),
                Err(e) => eprintln!("Could not start {}: {e:#}", c.repository),
            }
        }
        let secret = nonce() + &nonce();
        while !stop.load(Ordering::Acquire) && !drain.try_exists()? {
            if let Some(req) = server.recv_timeout(Duration::from_millis(75))? {
                let result = if req.url() == "/api/projects" {
                    self.request(req, &secret, &stop, &mut extra)
                } else if let Some(w) = &main {
                    web::handle(req, &w.cfg, &w.db, &secret)
                } else {
                    web::respond(req, 404, V::Null)
                };
                if let Err(e) = result {
                    eprintln!("Inbox: {e}")
                }
            }
            for (s, w) in &extra {
                if let Some(req) = s.try_recv()?
                    && let Err(e) = web::handle(req, &w.cfg, &w.db, &secret)
                {
                    eprintln!("Inbox: {e}")
                }
            }
        }
        stop.store(true, Ordering::Release);
        for (_, w) in &extra {
            let _ = fs::write(w.cfg.state.join("drain"), "");
        }
        for w in main.into_iter().chain(extra.into_iter().map(|(_, w)| w)) {
            w.thread
                .join()
                .map_err(|_| anyhow::anyhow!("worker panicked"))??;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn enabled_projects_are_persistent_and_independent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.json");
        fs::write(&file, json!({"t3_bridge":file}).to_string())?;
        let mut hub = Hub::load(&file)?;
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for (name, manifest) in [("one", "Cargo.toml"), ("two", "go.mod")] {
            let root = dir.path().join(name);
            fs::create_dir(&root)?;
            git::git(&root, &["init", "-b", "main"])?;
            fs::write(root.join(manifest), "")?;
            git::git(&root, &["add", manifest])?;
            git::git(
                &root,
                &[
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "user.name=Test",
                    "commit",
                    "-m",
                    "fixture",
                ],
            )?;
            let input = || Registration {
                token: "test".into(),
                root: root.clone(),
                repository: name.into(),
                goal: format!("Improve {name}"),
            };
            assert!(hub.register(input(), "wrong", &stop).is_err());
            workers.push(hub.register(input(), "test", &stop)?);
            assert!(hub.register(input(), "test", &stop).is_err());
        }
        stop.store(true, Ordering::Release);
        for (_, w) in workers {
            w.thread.join().unwrap()?;
        }
        let hub = Hub::load(&file)?;
        assert!(hub.select(None).is_err());
        let a = hub.select(Some("one"))?;
        let b = hub.select(Some("two"))?;
        assert_ne!(a.port, b.port);
        assert_ne!(a.state, b.state);
        assert_eq!(a.available, ["project"]);
        Work::update(a, None, Some(true))?;
        assert!(Work::load(a)?.paused);
        assert!(!Work::load(b)?.paused);
        assert_eq!(Work::load(b)?.goal, "Improve two");
        Ok(())
    }
}
