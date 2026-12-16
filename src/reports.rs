use super::*;
use regex::Regex;
#[derive(clap::Args)]
pub struct Input {
    #[arg(long)]
    pub(crate) project: String,
    #[arg(long)]
    title: String,
    #[arg(long)]
    evidence: String,
    #[arg(long = "file")]
    files: Vec<String>,
    #[arg(long)]
    key: Option<String>,
}
fn validate_files(files: &[String], policies: &[Policy]) -> Result<()> {
    let reference = Regex::new(r"^([^:\r\n]+)(?::[1-9][0-9]*){0,2}$")?;
    let kiln = Regex::new(r"^crates/[a-z-]+/(?:[a-zA-Z0-9_.-]+/)*[a-zA-Z0-9_.-]+$")?;
    for file in files {
        let parts = reference
            .captures(file)
            .context("invalid file or line reference")?;
        let path = &parts[1];
        ensure!(
            policies.iter().any(|policy| {
                if matches!(policy.focus.as_str(), "project" | "feature") {
                    return git::allowed(path, policy);
                }
                kiln.is_match(path)
                    && !path.split('/').any(|part| matches!(part, "." | ".."))
                    && policy
                        .packages
                        .iter()
                        .any(|name| path.starts_with(&format!("crates/{name}/")))
            }),
            "expected a project-relative file within this work type"
        );
    }
    Ok(())
}

pub fn submit(cfg: &Config, input: Input) -> Result<()> {
    println!("{}", enqueue(cfg, input, false, None)?);
    Ok(())
}

pub fn card(
    cfg: &Config,
    title: String,
    description: String,
    thread: bool,
    unblocks: Option<String>,
) -> Result<V> {
    let evidence = if description.trim().is_empty() {
        title.clone()
    } else {
        description
    };
    enqueue(
        cfg,
        Input {
            project: cfg.repository.clone(),
            title,
            evidence,
            files: Vec::new(),
            key: None,
        },
        !thread,
        unblocks,
    )
}

fn enqueue(cfg: &Config, input: Input, from_ui: bool, unblocks: Option<String>) -> Result<V> {
    let project = input.project.replace('\\', "/");
    ensure!(
        [
            cfg.name.as_str(),
            cfg.repository.as_str(),
            &cfg.repo.to_string_lossy().replace('\\', "/")
        ]
        .iter()
        .any(|s| s.eq_ignore_ascii_case(&project)),
        "project not connected"
    );
    let title = input.title.trim();
    let evidence = input.evidence.trim();
    ensure!(
        (1..=180).contains(&title.chars().count())
            && !title.contains(['\n', '\r'])
            && (1..=8000).contains(&evidence.chars().count())
            && input.files.len() <= 16,
        "provide a short title and evidence"
    );
    let secret = Regex::new(
        r#"(?i)(-----BEGIN [A-Z ]*PRIVATE KEY-----|\b(?:sk-(?:proj-)?|gh[pousr]_|github_pat_|xox[baprs]-|AKIA)[a-z0-9_-]{12,}|\bbearer\s+\S{8,}|\b(?:api[_-]?key|authorization|password|access[_-]?token|secret|token)\s*["']?\s*[:=]\s*["']?[^\s"']{4,}|https?://[^/\s:@]+:[^/\s@]+@)"#,
    )?;
    for field in [title, evidence]
        .into_iter()
        .chain(input.files.iter().map(String::as_str))
    {
        ensure!(
            !secret.is_match(field) && !field.contains('\0'),
            "remove sensitive content"
        );
    }
    let policies = cfg
        .available
        .iter()
        .map(|key| Policy::new(key))
        .collect::<Result<Vec<_>>>()?;
    let files: Vec<_> = input.files.iter().map(|f| f.replace('\\', "/")).collect();
    validate_files(&files, &policies)?;
    let identity = match input.key {
        Some(k) => {
            ensure!(!k.trim().is_empty() && k.len() <= 200, "invalid key");
            format!("key:{}", k.trim())
        }
        None => format!("title:{title}"),
    };
    let hash = digest(
        &format!(
            "{}\0{}",
            cfg.repo.to_string_lossy().replace('\\', "/"),
            identity.split_whitespace().collect::<Vec<_>>().join(" ")
        )
        .to_lowercase(),
    );
    let id = format!("report-{}", &hash[..12]);
    let path = cfg.state.join("reports").join(format!("{id}.json"));
    let mut report = json!({"id":id,"focus":"auto","title":title,"evidence":evidence,"files":files,"created_at":Utc::now()});
    if let Some(id) = unblocks {
        let db = cfg.read()?;
        let target = db
            .items
            .iter()
            .find(|i| {
                i.id() == id
                    && i.stage == Stage::Blocked
                    && i.order["scopeBlocked"] == true
                    && i.patch.is_empty()
                    && i.pending.is_none()
            })
            .context("Choose a card blocked on a missing prerequisite")?;
        report["unblocks"] = json!({"id":id,"revision":target.revision});
    }
    if !from_ui
        && let Ok(thread) = std::env::var("T3CODE_THREAD_ID")
        && Regex::new("^[a-zA-Z0-9_-]{1,128}$")?.is_match(&thread)
    {
        report["thread_id"] = thread.into();
    }
    let mut temp = tempfile::NamedTempFile::new_in(&cfg.state)?;
    serde_json::to_writer(&mut temp, &report)?;
    temp.as_file().sync_all()?;
    let duplicate = match temp.persist_noclobber(path) {
        Ok(_) => false,
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => true,
        Err(e) => return Err(e.into()),
    };
    Ok(json!({"project":cfg.repository,"id":id,"title":title,"duplicate":duplicate}))
}

// Each dependency is bound to one blocked revision. A failed or subsequently
// edited card cannot be woken by an old prerequisite a second time.
fn resume_unblocked(db: &mut Db) -> bool {
    let completed: Vec<_> = db
        .items
        .iter()
        .filter(|i| i.stage == Stage::Applied && !i.commit.is_empty())
        .filter_map(|i| {
            Some((
                i.order["report"]["unblocks"]["id"].as_str()?.to_owned(),
                i.order["report"]["unblocks"]["revision"].as_u64()?,
                i.id().to_owned(),
            ))
        })
        .collect();
    let mut changed = false;
    for (id, revision, source) in completed {
        if let Some(i) = db.items.iter_mut().find(|i| {
            i.id() == id
                && i.revision == revision
                && i.stage == Stage::Blocked
                && i.order["scopeBlocked"] == true
                && i.patch.is_empty()
                && i.pending.is_none()
        }) {
            i.restart_scope();
            i.attempts = 0;
            i.stage = Stage::Queued;
            i.revision += 1;
            i.order["at"] = json!(Utc::now());
            i.report("prerequisite","Stoke",&format!("Prerequisite {source} landed. Rechecking this card against the updated project."));
            changed = true;
        }
    }
    changed
}

pub fn collect(cfg: &Config, db: &mut Db) -> Result<bool> {
    let mut additions = Vec::new();
    for entry in fs::read_dir(cfg.state.join("reports"))? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if db.items.iter().any(|i| i.id() == id) {
            continue;
        }
        let r: V = serde_json::from_slice(&fs::read(&path)?)?;
        ensure!(r["id"] == id, "inconsistent report");
        let mut item = Item::new(
            id,
            r["title"].as_str().context("missing title")?,
            format!(
                "{}\nFiles: {}",
                r["evidence"].as_str().context("missing evidence")?,
                r["files"]
            ),
        );
        item.focus = r["focus"].as_str().unwrap_or("auto").to_owned();
        item.publish_to = cfg.auto_pr.clone();
        item.order["at"] = r["created_at"].clone();
        item.order["report"] = r;
        additions.push(item);
    }
    if additions.is_empty() {
        return Ok(resume_unblocked(db));
    }
    additions.sort_by(|a, b| b.order["at"].as_str().cmp(&a.order["at"].as_str()));
    db.items.splice(0..0, additions);
    resume_unblocked(db);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prerequisite_must_land_and_can_only_resume_the_original_block_once() {
        let mut dependent = Item::new("dependent", "blocked", String::new());
        dependent.block_scope("missing input");
        let mut setup = Item::new("setup", "fixture", String::new());
        setup.order["report"] = json!({"unblocks":{"id":"dependent","revision":0}});
        let mut db = Db {
            items: vec![dependent, setup],
            ..Default::default()
        };
        assert!(!resume_unblocked(&mut db));
        db.items[1].stage = Stage::Applied;
        db.items[1].commit = "landed".into();
        assert!(resume_unblocked(&mut db));
        assert_eq!(db.items[0].stage, Stage::Queued);
        assert!(db.items[0].failure.is_empty());
        db.items[0].block_scope("different issue");
        assert!(!resume_unblocked(&mut db));
    }

    #[test]
    fn report_references_follow_the_selected_project() -> Result<()> {
        let project = [Policy::new("project")?];
        let kiln = [Policy::new("validation")?];
        validate_files(
            &["web/cart.tsx:23:4".into(), "test_cart.py".into()],
            &project,
        )?;
        for path in [
            "../other.py",
            "/tmp/cart.py",
            "C:/cart.py",
            "cart.py:0",
            "cart.py:3:1:4",
            ".env",
        ] {
            assert!(validate_files(&[path.into()], &project).is_err(), "{path}");
        }
        validate_files(&["crates/kiln-ir/src/lib.rs:42".into()], &kiln)?;
        assert!(validate_files(&["web/cart.tsx:23".into()], &kiln).is_err());
        Ok(())
    }
}
