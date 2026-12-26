mod adopt;
mod agents;
mod board;
mod cache;
mod checkpoint;
mod cleanup;
mod engine;
mod gate;
mod git;
mod game;
mod health;
mod lean;
mod probe;
mod project;
mod publish;
mod reconcile;
mod recovery;
mod registry;
mod reports;
mod roadmap;
mod resolve;
mod settings;
mod setup;
mod t3;
mod validation;
mod web;
mod wave;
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
    /// Independently compile and audit a local proofs directory.
    CheckLean {
        #[arg(default_value = ".")]
        repo: PathBuf,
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
    /// List the leftovers of all projects that the service deletes by itself. Deletes nothing.
    Cleanup,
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
    #[serde(default = "default_workers")]
    workers: usize,
    #[serde(default)]
    gemini_discovery: bool,
    /// Turn off to work only on filed cards. Existing scan cards are held, not removed.
    #[serde(default = "default_discovery", skip_serializing_if = "Clone::clone")]
    discovery: bool,
    #[serde(default)]
    helium_execution: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    game_benchmark: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_probe: Option<probe::ProbeCmd>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_pr: Option<String>,
    #[serde(default)]
    auto_merge: bool,
    #[serde(default)]
    t3_bridge: PathBuf,
    #[serde(default = "settings::defaults")]
    available: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    env: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    path_prepend: Vec<String>,
    state: PathBuf,
}
fn default_discovery() -> bool {
    true
}
fn default_workers() -> usize {
    1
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
    #[serde(default,skip_serializing_if="Option::is_none")]
    wave: Option<wave::State>,
    repository: PathBuf,
    branch: String,
    next: DateTime<Utc>,
    items: Vec<Item>,
    #[serde(skip)]
    next_overlap_check: DateTime<Utc>,
    // Claims are session-local. Older state has a single "active" field,
    // which is discarded on startup, just like stale claims after a restart.
    #[serde(default, rename = "activities")]
    active: Vec<V>,
    #[serde(skip)]
    scouting: Option<V>,
    #[serde(skip)]
    hold_scans: bool,
    #[serde(default)]
    discovery_error: String,
    #[serde(default)]
    last_missing_output: Option<DateTime<Utc>>,
    #[serde(default)]
    execution_cooldown: Option<DateTime<Utc>>,
    #[serde(default)]
    scans: u64,
    #[serde(default)]
    recheck_next: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    main: Option<health::Health>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probe: Option<probe::State>,
}
impl Db {
    fn cooling_down(&self, now: DateTime<Utc>) -> bool {
        self.execution_cooldown.is_some_and(|until| until > now)
    }

    fn observe_handoff(&mut self, missing: bool, now: DateTime<Utc>) {
        if !missing {
            self.last_missing_output = None;
            self.execution_cooldown = None;
        } else if self.last_missing_output.replace(now)
            .is_some_and(|last| now - last < chrono::Duration::minutes(30))
        {
            let until = now + chrono::Duration::minutes(10);
            self.execution_cooldown = Some(until);
            eprintln!("{now} {} repeated missing T3 results. Delaying new runs until {until}", self.repository.display());
        }
    }

    /// Whether the checkout on this branch still has a run, or the newest attempt of an open card.
    /// Every attempt starts in a checkout of its own, with the patch that the card keeps.
    fn needs(&self, branch: &str) -> bool {
        self.items.iter().any(|i| {
            let newest = i.order["branches"].as_array().and_then(|all| all.last());
            i.pending.as_ref().is_some_and(|t| t.branch == branch)
                || !matches!(i.stage, Stage::Archived | Stage::Applied | Stage::Clear)
                    && newest.is_some_and(|b| b == branch)
        })
    }

    fn active_for(&self, id: &str) -> Option<&V> {
        self.active.iter().find(|a| a["id"] == id)
    }
    fn set_active(&mut self, mut activity: V) {
        let existing_start = self
            .active
            .iter()
            .find(|a| a["id"] == activity["id"] && a["stage"] == activity["stage"])
            .and_then(|a| a["startedAt"].as_str())
            .map(str::to_owned);
        if activity.get("startedAt").and_then(V::as_str).is_none() {
            if let Some(started) = existing_start {
                activity["startedAt"] = started.into();
            } else {
                activity["startedAt"] = json!(Utc::now());
            }
        }
        if let Some(a) = self.active.iter_mut().find(|a| a["id"] == activity["id"]) {
            *a = activity;
        } else {
            self.active.push(activity);
        }
    }
    fn finish(&mut self, id: &str) {
        self.active.retain(|a| a["id"] != id);
    }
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
    // Granted only by the scheduler. Never deserialize a permission from a report.
    #[serde(skip_serializing_if = "Option::is_none")]
    benchmark_repair: Option<String>,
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
        if let Some(path) = &self.benchmark_repair {
            key.as_array_mut().unwrap().push(json!(path));
        }
        digest(&key.to_string())
    }
    fn review_context(&self) -> V {
        json!({"rolling_wave":self.order["wave"], "repair_checks":self.order["reviewRepair"]["checks"],"finding":self.evidence, "worker_evidence":self.order["brief"],"scope_evidence":self.order["scopeEvidence"],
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
    fn feedback(&self) -> &str {
        if self.failure.is_empty() {
            self.order["recoveryContext"].as_str().unwrap_or_default()
        } else {
            &self.failure
        }
    }
    // A retry must begin from the task itself, never from a rejected substitute.
    fn restart_scope(&mut self) {
        self.report_checkpoint = None;
        self.order
            .as_object_mut()
            .unwrap()
            .remove("recoveryContext");
        self.order.as_object_mut().unwrap().remove("scopeBlocked");
        self.order.as_object_mut().unwrap().remove("needsBenchmark");
        self.failure.clear();
        self.project_goal = None;
        if !self.order["wave"].is_object() {
            self.acceptance.clear();
        }
        self.order["started"] = false.into();
        if self.benchmark_repair.is_some() || self.order["report"]["benchmarkOnly"] == true {
            self.focus = "feature".into();
        }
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
        if !self.order["wave"].is_object() {
            self.patch.clear();
            self.base.clear();
            self.files.clear();
            self.focus = "auto".into();
        }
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
        let mut policy = Policy::new(if self.focus.is_empty() {
            "validation"
        } else {
            &self.focus
        })?;
        if let Some(path) = &self.benchmark_repair {
            ensure!(
                self.focus == "feature"
                    && self.id().starts_with("scan-repair-")
                    && self.order["report"]["unblocks"].is_object()
                    && git::is_generator(path),
                "Invalid benchmark repair"
            );
            policy.benchmark_repair = Some(path.clone());
        }
        if let Some(paths) = self.order["wave"]["scope"].as_array() {
            policy.wave_scope = paths
                .iter()
                .filter_map(V::as_str)
                .map(str::to_owned)
                .collect();
        }
        Ok(policy)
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
        gate::home().join(".config/stoke/config.json")
    });
    match args.command {
        Action::Setup { dest } => return setup::install(&path, &dest),
        Action::CheckLean { repo } => {
            println!("{}", json!({"verification":lean::check(&repo)?}));
            return Ok(());
        }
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
    if matches!(args.command, Action::Cleanup) {
        return cleanup::list(hub.all(), hub.cache_limit);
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
    fn policy_for(&self, item: &Item) -> Result<Policy> {
        Ok(item.policy()?.with_env(&self.env, &self.path_prepend))
    }
    fn validate(&self) -> Result<()> {
        let cfg = self;
        ensure!(cfg.workers > 0, "workers must be a positive count");
        ensure!(
            cfg.repo.is_absolute()
                && cfg.state.is_absolute()
                && cfg.port > 0
                && (5..=10080).contains(&cfg.minutes),
            "invalid configuration"
        );
        for (k, v) in &cfg.env {
            ensure!(
                !k.trim().is_empty() && !k.contains(['=', '\0']) && !v.contains('\0'),
                "invalid project env entry: {k}"
            );
        }
        for entry in &cfg.path_prepend {
            ensure!(
                !entry.trim().is_empty() && !entry.contains('\0'),
                "invalid path_prepend entry"
            );
        }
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
        db.active.clear();
        db.hold_scans = !cfg.discovery;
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
            // Only retain approvals from an independent reviewer.
            if item.stage == Stage::Ready
                && ((cfg.auto_merge
                    && item.publication.is_none()
                    && item.publish_to == cfg.auto_pr
                    && !item.order["pullRequest"]["url"].is_string())
                    || !item.scope_verified()
                    || item.order["reports"]
                        .as_array()
                        .and_then(|reports| reports.iter().rev().find(|r| r["skill"] == "review"))
                        .is_none_or(|r| {
                            r["model"] != agents::CLAUDE && r["model"] != agents::SONNET
                        }))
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
            // One dispatcher owns publication and local Apply for this project.
            // The file lock covers the scout and every job until they drain.
            let running = || !s.load(Ordering::Acquire) && !drain.exists();
            std::thread::scope(|scope| {
                scope.spawn(|| cleanup::run(&c.repo, &d, &running));
                scope.spawn(|| {
                    while running() {
                        if let Err(e) = engine::scout(&c, &d) {
                            eprintln!("{} investigator: {e:#}", Utc::now());
                            std::thread::sleep(Duration::from_secs(10));
                        }
                        std::thread::sleep(Duration::from_secs(2));
                    }
                });
                scope.spawn(|| {
                    while running() {
                        if let Err(e) = health::poll(&c, &d) {
                            eprintln!("{} branch check: {e:#}", Utc::now());
                        }
                        if let Err(e) = probe::poll(&c, &d) {
                            eprintln!("{} local probe: {e:#}", Utc::now());
                        }
                        for _ in 0..30 {
                            if running() {
                                std::thread::sleep(Duration::from_secs(1));
                            }
                        }
                    }
                });
                while running() {
                    match engine::tick(&c, &d) {
                        Ok(Some((item, base))) => {
                            let exclusive = item.stage == Stage::Apply || c.workers == 1;
                            let (cfg, db) = (&c, &d);
                            let run = move || {
                                if let Err(e) = engine::advance(cfg, db, item, &base) {
                                    eprintln!("{} worker: {e:#}", Utc::now());
                                }
                            };
                            if exclusive {
                                run();
                            } else {
                                scope.spawn(run);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            eprintln!("{} scheduler: {e:#}", Utc::now());
                            std::thread::sleep(Duration::from_secs(10));
                        }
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
