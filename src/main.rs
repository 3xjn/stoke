mod adopt;
mod agents;
mod board;
mod checkpoint;
mod engine;
mod git;
mod project;
mod publish;
mod reconcile;
mod registry;
mod reports;
mod resolve;
mod settings;
mod setup;
mod t3;
mod validation;
mod web;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value as V, json};
use settings::{Policy, Work};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Parser)]
#[command(version, about = "Local worker and approval queue for the T3 Inbox")]
struct Args {
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
    /// Select a connected project by name or full path.
    #[arg(long, global = true)]
    project_name: Option<String>,
}
#[derive(Subcommand)]
enum Action {
    /// Build the pinned Inbox frontend and configure the local service.
    Setup {
        #[arg(long)]
        dest: PathBuf,
    },
    /// Show the checks detected for a trusted checkout without executing them.
    Detect {
        #[arg(default_value = ".")]
        repo: PathBuf,
    },
    /// Run the local Inbox API and connected background workers.
    Serve,
    /// Withdraw a mismatched proposal from a stopped worker without changing the checkout.
    RejectScope {
        #[arg(long)]
        id: String,
        #[arg(long)]
        reason: String,
    },
    /// Verify selected local commits against a blocked feature card before publishing.
    Adopt(adopt::Input),
    /// Print current activity as JSON.
    Status,
    /// Queue a local finding, even when the worker is offline.
    ReportIssue(reports::Input),
    /// Manage a project's Stoke board.
    Backlog {
        #[command(subcommand)]
        command: board::Command,
    },
    /// Seed a new installation from an exported Inbox snapshot. Never imports approval tokens.
    Import { file: PathBuf },
    /// Ask the daemon to finish its current job and exit.
    Drain,
    /// Pause automatic work after the current job, keeping Inbox available.
    Pause,
    /// Resume automatic work, including any overdue scan.
    Resume,
}

#[derive(Clone, Serialize, Deserialize)]
struct Config {
    name: String,
    repository: String,
    repo: PathBuf,
    branch: String,
    port: u16,
    minutes: i64,
    #[serde(default)]
    gemini_discovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_pr: Option<String>,
    #[serde(default)]
    auto_merge: bool,
    #[serde(default)]
    t3_bridge: PathBuf,
    #[serde(default = "settings::defaults")]
    available: Vec<String>,
    state: PathBuf,
}
impl Config {
    fn db(&self) -> PathBuf {
        self.state.join("state.json")
    }
    fn read(&self) -> Result<Db> {
        let file = self.db();
        if !file.try_exists()? {
            return Ok(Db {
                repository: self.repo.clone(),
                branch: self.branch.clone(),
                next: Utc::now() + chrono::Duration::minutes(self.minutes),
                items: vec![],
                ..Default::default()
            });
        }
        let db: Db = serde_json::from_slice(&fs::read(file)?)?;
        ensure!(
            db.repository == self.repo && db.branch == self.branch,
            "state belongs to a different checkout or branch"
        );
        Ok(db)
    }
    fn save(&self, db: &Db) -> Result<()> {
        let mut f = tempfile::NamedTempFile::new_in(&self.state)?;
        serde_json::to_writer(&mut f, db)?;
        f.flush()?;
        f.as_file().sync_all()?;
        f.persist(self.db())?;
        Ok(())
    }
}
#[derive(Default, Serialize, Deserialize, Clone)]
struct Db {
    repository: PathBuf,
    branch: String,
    next: DateTime<Utc>,
    items: Vec<Item>,
    #[serde(skip)]
    next_overlap_check: DateTime<Utc>,
    #[serde(default)]
    active: Option<V>,
    #[serde(skip)]
    scouting: Option<V>,
    #[serde(default)]
    discovery_error: String,
    #[serde(default)]
    scans: u64,
    #[serde(default)]
    recheck_next: bool,
}
#[derive(Default, Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
enum Stage {
    #[default]
    Archived,
    Queued,
    Checking,
    Ready,
    Apply,
    Blocked,
    Applied,
    Clear,
}
#[derive(Default, Serialize, Deserialize, Clone)]
pub struct Resolution {
    pub local: String,
    pub combined: String,
    pub delta: String,
}
#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(default)]
struct Item {
    #[serde(skip_serializing_if = "Option::is_none")]
    report_checkpoint: Option<checkpoint::Candidate>,
    order: V,
    stage: Stage,
    evidence: String,
    base: String,
    source: String,
    patch: String,
    files: Vec<String>,
    attempts: u8,
    failure: String,
    adapted: bool,
    commit: String,
    revision: u64,
    focus: String,
    project_goal: Option<String>,
    reviewed_scope: String,
    acceptance: Vec<String>,
    // Only valid for this session's explicitly queued local approvals.
    #[serde(skip)]
    apply_tip: Option<String>,
    publish_to: Option<String>,
    publication: Option<publish::Approval>,
    pending: Option<t3::Turn>,
    reconciling: Option<String>,
    resolution: Option<Resolution>,
    check_input_at: Option<DateTime<Utc>>,
}
impl Item {
    fn scope_key(&self) -> String {
        let mut key = json!([
            "scope-v1",
            self.id(),
            self.title(),
            self.evidence,
            self.focus,
            self.base,
            digest(&self.patch)
        ]);
        if self.focus == "feature" {
            key.as_array_mut()
                .unwrap()
                .push(json!([self.acceptance, self.order["acceptanceEvidence"]]));
        }
        digest(&key.to_string())
    }
    fn review_context(&self) -> V {
        json!({"finding":self.evidence, "worker_evidence":self.order["brief"],"scope_evidence":self.order["scopeEvidence"],
            "acceptance":self.acceptance,"acceptance_evidence":self.order["acceptanceEvidence"]})
    }
    fn archive_experiment(&mut self) {
        self.stage = Stage::Archived;
        self.publication = None;
        self.reviewed_scope.clear();
        self.resolution = None;
        self.reconciling = None;
        self.check_input_at = None;
        self.order["experimentArchived"] = true.into();
        self.order["experimentReason"] = self.failure.clone().into();
        self.order["failed"] = false.into();
        // Keep the reports and candidate in local history, never present its
        // proposed fix or verification as an outcome.
        if let Some(fields) = self.order.as_object_mut() {
            fields.remove("brief");
            fields.remove("measurement");
        }
    }
    fn approved_base(&self) -> &str {
        if self.stage == Stage::Apply {
            return self.apply_tip.as_deref().unwrap_or(&self.base);
        }
        &self.base
    }
    fn scope_verified(&self) -> bool {
        !self.reviewed_scope.is_empty() && self.reviewed_scope == self.scope_key()
    }
    // A retry must begin from the task itself, never from a rejected substitute.
    fn restart_scope(&mut self) {
        self.report_checkpoint = None;
        self.order.as_object_mut().unwrap().remove("scopeBlocked");
        self.order.as_object_mut().unwrap().remove("needsBenchmark");
        self.failure.clear();
        self.project_goal = None;
        self.acceptance.clear();
        self.order["started"] = false.into();
    }
    fn block_scope(&mut self, reason: &str) {
        self.stage = Stage::Blocked;
        self.failure = reason.to_owned();
        self.publication = None;
        self.reviewed_scope.clear();
        self.resolution = None;
        self.reconciling = None;
        self.check_input_at = None;
        self.pending = None;
        self.patch.clear();
        self.base.clear();
        self.files.clear();
        self.focus = "auto".into();
        self.order["scopeBlocked"] = true.into();
        if let Some(fields) = self.order.as_object_mut() {
            fields.remove("brief");
            fields.remove("scopeEvidence");
            fields.remove("acceptanceEvidence");
            fields.remove("measurement");
            if fields
                .get("pullRequest")
                .is_some_and(|pr| !pr["url"].is_string())
            {
                fields.remove("pullRequest");
            }
        }
    }
    fn policy(&self) -> Result<Policy> {
        Policy::new(if self.focus.is_empty() {
            "validation"
        } else {
            &self.focus
        })
    }
    fn id(&self) -> &str {
        self.order["id"].as_str().unwrap_or_default()
    }
    fn title(&self) -> &str {
        self.order["title"].as_str().unwrap_or_default()
    }
    fn new(id: &str, title: &str, evidence: String) -> Self {
        Self {
            order: json!({"id":id,"title":title,"at":Utc::now(),"failed":false,"reason":"","reports":[],"commits":[]}),
            stage: Stage::Queued,
            evidence,
            ..Default::default()
        }
    }
    fn report(&mut self, skill: &str, model: &str, summary: &str) {
        let report = json!({"id":nonce(),"skill":skill,"model":model,"created_at":Utc::now(),"summary":summary,"details":""});
        self.order["reports"]
            .as_array_mut()
            .expect("validated reports")
            .push(report);
    }
}
type Shared = Arc<Mutex<Db>>;
fn nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
fn digest(data: &str) -> String {
    format!("{:x}", Sha256::digest(data.as_bytes()))
}
fn main() -> Result<()> {
    let mut argv = std::env::args_os().collect::<Vec<_>>();
    if Path::new(&argv[0])
        .file_stem()
        .is_some_and(|n| n == "report_issue")
    {
        argv.insert(1, "report-issue".into());
    }
    let args = Args::parse_from(argv);
    let path = args.config.unwrap_or_else(|| {
        PathBuf::from(
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .unwrap_or_default(),
        )
        .join(".config/stoke/config.json")
    });
    match args.command {
        Action::Setup { dest } => return setup::install(&path, &dest),
        Action::Detect { repo } => {
            println!("{}", json!({"checks":project::checks(&repo)?}));
            return Ok(());
        }
        _ => {}
    }
    let mut hub = registry::Hub::load(&std::path::absolute(path)?)?;
    if let Action::Backlog { command } = args.command {
        return board::cli(&hub, command);
    }
    if matches!(args.command, Action::Serve) {
        return hub.serve();
    }
    if matches!(args.command, Action::Drain) {
        fs::write(hub.drain(), "")?;
        println!("{}", json!({"draining":true}));
        return Ok(());
    }
    let cfg = hub.select(match &args.command {
        Action::ReportIssue(input) => Some(input.project.as_str()),
        _ => args.project_name.as_deref(),
    })?;
    cfg.validate()?;
    let work = Work::load(cfg)?;
    match args.command {
        Action::RejectScope { id, reason } => {
            let _lock = cfg.lock()?;
            let mut db = cfg.read()?;
            let i = db
                .items
                .iter_mut()
                .find(|i| i.id() == id)
                .context("Missing task")?;
            ensure!(
                matches!(i.stage, Stage::Ready | Stage::Checking | Stage::Blocked)
                    && !reason.trim().is_empty(),
                "Expected a pending proposal and reason"
            );
            i.block_scope(&reason);
            i.report("scope", "Stoke", &reason);
            i.revision += 1;
            cfg.save(&db)?;
            println!("{}", json!({"id":id,"stage":"blocked"}));
            Ok(())
        }
        Action::Adopt(input) => adopt::submit(cfg, input),
        Action::ReportIssue(input) => reports::submit(cfg, input),
        Action::Status => {
            let mut db = cfg.read()?;
            reports::collect(cfg, &mut db)?;
            let mut v = web::activity(cfg, &db);
            v["goal"] = json!(work.goal);
            v["project"] = json!(cfg.repository);
            println!("{v}");
            Ok(())
        }
        Action::Pause | Action::Resume => {
            let paused = matches!(args.command, Action::Pause);
            Work::update(cfg, None, Some(paused))?;
            println!("{}", json!({"paused":paused}));
            Ok(())
        }
        Action::Import { file } => {
            let _lock = cfg.lock()?;
            web::import(cfg, &file)
        }
        _ => unreachable!(),
    }
}

impl Config {
    fn validate(&self) -> Result<()> {
        let cfg = self;
        ensure!(
            cfg.repo.is_absolute()
                && cfg.state.is_absolute()
                && cfg.port > 0
                && (5..=10080).contains(&cfg.minutes),
            "invalid configuration"
        );
        if cfg.auto_merge {
            publish::destination(cfg)?;
        }
        fs::create_dir_all(cfg.state.join("reports"))?;
        for name in &cfg.available {
            Policy::new(name)?;
        }
        Work::load(self)?;
        Ok(())
    }
    fn lock(&self) -> Result<fs::File> {
        let cfg = self;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(cfg.state.join("worker.lock"))?;
        lock.try_lock().context("worker already running")?;
        Ok(lock)
    }
}
struct Worker {
    _lock: fs::File,
    cfg: Arc<Config>,
    db: Shared,
    thread: std::thread::JoinHandle<Result<()>>,
}
impl Worker {
    fn start(cfg: Config, stop: Arc<AtomicBool>) -> Result<Self> {
        cfg.validate()?;
        let lock = cfg.lock()?;
        let mut db = cfg.read()?;
        db.active = None;
        for item in &mut db.items {
            if item.order["pullRequest"]["status"] == "publishing" {
                item.order.as_object_mut().unwrap().remove("pullRequest");
            }
            if item.stage == Stage::Blocked
                && item.focus == "performance"
                && item.attempts >= 3
                && item.failure == validation::LEGACY_NO_GAIN
                && item.pending.is_none()
                && !item.order["pullRequest"]["url"].is_string()
            {
                item.archive_experiment();
                item.revision += 1;
            }
            if cfg.auto_merge && item.reconciling.is_some() {
                item.reconciling = None;
                item.resolution = None;
                item.stage = Stage::Blocked;
                item.failure = "Local reconciliation stopped after switching to GitHub. Review the earlier run before retrying.".into();
            }
            // A restart never replays a click. Check the target trailer first.
            if item.stage == Stage::Apply {
                item.stage = Stage::Ready;
            }
            // A pending approval must come from the currently selected reviewer.
            if item.stage == Stage::Ready
                && ((cfg.auto_merge
                    && item.publication.is_none()
                    && item.publish_to == cfg.auto_pr
                    && !item.order["pullRequest"]["url"].is_string())
                    || !item.scope_verified()
                    || item.order["reports"]
                        .as_array()
                        .and_then(|reports| reports.iter().rev().find(|r| r["skill"] == "review"))
                        .is_none_or(|r| r["model"] != agents::CLAUDE))
            {
                item.stage = Stage::Checking;
                item.revision += 1;
            }
        }
        let drain = cfg.state.join("drain");
        if drain.try_exists()? {
            fs::remove_file(&drain)?;
        }
        cfg.save(&db)?;
        let db = Arc::new(Mutex::new(db));
        let cfg = Arc::new(cfg);
        let (c, d, s) = (cfg.clone(), db.clone(), stop.clone());
        let worker = std::thread::spawn(move || {
            // The worker lock covers both loops until any in-flight jobs finish.
            let running = || !s.load(Ordering::Acquire) && !drain.exists();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while running() {
                        if let Err(e) = engine::scout(&c, &d) {
                            eprintln!("{} investigator: {e:#}", Utc::now());
                            std::thread::sleep(Duration::from_secs(10));
                        }
                        std::thread::sleep(Duration::from_secs(2));
                    }
                });
                while running() {
                    if let Err(e) = engine::tick(&c, &d) {
                        eprintln!("{} worker: {e:#}", Utc::now());
                        let mut state = d.lock().unwrap();
                        state.active = None;
                        if let Err(error) = c.save(&state) {
                            eprintln!("{} saving state: {error:#}", Utc::now());
                        }
                        drop(state);
                        std::thread::sleep(Duration::from_secs(10));
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
                Ok(())
            })
        });
        Ok(Self {
            _lock: lock,
            cfg,
            db,
            thread: worker,
        })
    }
}
