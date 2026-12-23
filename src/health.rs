//! Tests the target branch itself whenever it moves. A red branch holds every card
//! except the one repairing it, instead of letting each worker rediscover the failure.
use super::*;

const RECHECK_MINUTES: i64 = 30;
const REPAIR_ROUNDS: u64 = 3;

#[derive(Default, Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The checks could not run. Never hold work on missing evidence.
    #[default]
    Unknown,
    Green,
    Red,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Health {
    pub commit: String,
    pub status: Status,
    pub failure: String,
    checked_at: DateTime<Utc>,
    /// Commits seen failing since the branch last passed.
    red: Vec<String>,
}

pub fn red(db: &Db) -> bool {
    db.main.as_ref().is_some_and(|h| h.status == Status::Red)
}

pub fn repairs(i: &Item) -> bool {
    i.order["mainRepair"] == true
}

/// Whether this card may start or merge: a red branch admits only its repair, and
/// a project with discovery off holds the cards Stoke invented itself.
pub fn allows(db: &Db, i: &Item) -> bool {
    (!red(db) || repairs(i)) && !(db.hold_scans && i.id().starts_with("scan-"))
}

pub fn poll(c: &Config, d: &Shared) -> Result<()> {
    if !c.auto_merge || Work::load(c)?.paused {
        return Ok(());
    }
    let tip = engine::target(c)?;
    let now = Utc::now();
    if d.lock().unwrap().main.as_ref().is_some_and(|h| {
        h.commit == tip
            && (h.status == Status::Green
                || now - h.checked_at < chrono::Duration::minutes(RECHECK_MINUTES))
    }) {
        return Ok(());
    }
    let (status, failure) = check(c, &tip);
    if status != Status::Green {
        eprintln!("{} main {tip} {status:?}: {failure:.300}", Utc::now());
    }
    let mut db = d.lock().unwrap();
    record(c, &mut db, &tip, status, failure);
    c.save(&db)
}

fn check(c: &Config, tip: &str) -> (Status, String) {
    let run = || -> Result<String> {
        let slot = git::checkout_slot(&c.repo, tip)?;
        let checks = project::checks(slot.path())?;
        git::project_checks(
            slot.path(),
            slot.target_dir(),
            &checks,
            &c.env,
            &c.path_prepend,
        )
    };
    let mut last = String::new();
    // Fail twice before holding the whole project, so one flaky test can't.
    for _ in 0..2 {
        match run() {
            Ok(_) => return (Status::Green, String::new()),
            Err(e) => {
                last = format!("{e:#}");
                if !e.is::<git::CheckFailed>() {
                    return (Status::Unknown, last);
                }
            }
        }
    }
    (Status::Red, last)
}

fn record(c: &Config, db: &mut Db, tip: &str, status: Status, failure: String) {
    let mut seen = db.main.take().map(|h| h.red).unwrap_or_default();
    match status {
        Status::Green => {
            release(db, &seen);
            seen.clear();
        }
        Status::Red => {
            if !seen.iter().any(|s| s == tip) {
                seen.push(tip.into());
            }
            repair(c, db, tip, &failure);
        }
        Status::Unknown => {}
    }
    db.main = Some(Health {
        commit: tip.into(),
        status,
        failure,
        checked_at: Utc::now(),
        red: seen,
    });
}

fn repair_focus(c: &Config) -> &str {
    for candidate in ["project", "feature", "validation"] {
        if c.available.iter().any(|f| f == candidate) {
            return candidate;
        }
    }
    "project"
}

fn repair(c: &Config, db: &mut Db, tip: &str, failure: &str) {
    let focus = repair_focus(c);
    let evidence = format!(
        "The branch {} at {tip} fails its own checks, so all other work is on hold. Make the full project checks pass. If a recent commit broke the product code, fix the code. If it intentionally changed behavior and an existing assertion still pins the old behavior, correct only that assertion, cite the commit that changed it and why the new value is right, and keep equivalent coverage. Never delete, skip or weaken a test. The failing check is the regression coverage, so no new test is required.\nFailure:\n{failure}",
        c.branch
    );
    let open = db.items.iter().position(|i| {
        repairs(i) && !matches!(i.stage, Stage::Archived | Stage::Applied | Stage::Clear)
    });
    if let Some(idx) = open {
        let active = db.active_for(db.items[idx].id()).is_some();
        let i = &mut db.items[idx];
        let rounds = i.order["repairRounds"].as_u64().unwrap_or(0);
        if !active && !c.available.iter().any(|f| f == &i.focus) {
            i.focus = focus.into();
            if focus == "feature" && i.acceptance.is_empty() {
                i.acceptance = vec![
                    "Make the full project checks pass without deleting, skipping, or weakening existing tests."
                        .into(),
                ];
            }
            i.revision += 1;
        }
        if i.stage == Stage::Blocked && !active && rounds < REPAIR_ROUNDS {
            retry(i);
            i.focus = focus.into();
            if focus == "feature" && i.acceptance.is_empty() {
                i.acceptance = vec![
                    "Make the full project checks pass without deleting, skipping, or weakening existing tests."
                        .into(),
                ];
            }
            i.evidence = evidence;
            i.order["repairRounds"] = (rounds + 1).into();
        }
        return;
    }
    let id = format!("main-red-{}", &nonce()[..12]);
    let title = format!("Fix the failing checks on {}", c.branch);
    let mut i = Item::new(&id, &title, evidence);
    i.focus = focus.into();
    if focus == "feature" {
        i.acceptance = vec![
            "Make the full project checks pass without deleting, skipping, or weakening existing tests."
                .into(),
        ];
    }
    i.publish_to = c.auto_pr.clone();
    i.order["mainRepair"] = true.into();
    i.order["priority"] = true.into();
    db.items.insert(0, i);
}

fn retry(i: &mut Item) {
    if i.patch.is_empty() || i.pending.is_some() {
        i.restart_scope();
        i.stage = Stage::Queued;
    } else {
        i.stage = Stage::Checking;
    }
    i.attempts = 0;
    i.revision += 1;
    i.order["at"] = json!(Utc::now());
}

/// The branch passes again. Drop an unneeded repair and give back the work it stalled.
fn release(db: &mut Db, red: &[String]) {
    let active: Vec<String> = db
        .active
        .iter()
        .filter_map(|a| a["id"].as_str().map(str::to_owned))
        .collect();
    for i in &mut db.items {
        if active.iter().any(|id| id == i.id()) {
            continue;
        }
        if repairs(i) {
            if matches!(i.stage, Stage::Queued | Stage::Blocked) && i.pending.is_none() {
                i.stage = Stage::Archived;
                i.order["reason"] = "The branch passes its checks again.".into();
                i.revision += 1;
            }
            continue;
        }
        let stalled = i.order["failedOn"]
            .as_str()
            .is_some_and(|base| red.iter().any(|r| r == base));
        if !stalled {
            continue;
        }
        i.order.as_object_mut().unwrap().remove("failedOn");
        // A rejected patch failed on its own merits, not because of the branch.
        if matches!(i.stage, Stage::Blocked | Stage::Queued)
            && !i.order["wave"].is_object()
            && !i.failure.starts_with("Independent review rejected")
        {
            retry(i);
            i.report("recheck", "Stoke", "Retried after the branch was repaired.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path) -> Config {
        serde_json::from_value(json!({
            "name":"test","repository":"demo","repo":dir,"branch":"main",
            "state":dir,"minutes":30,"port":4021,"auto_pr":"example/demo"
        }))
        .unwrap()
    }

    #[test]
    fn red_branch_holds_other_work_until_it_passes() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path());
        let mut db = Db::default();
        for (id, base, failure) in [
            ("stalled", "bad", "tests failed"),
            ("rejected", "bad", "Independent review rejected the fix: x"),
            ("older", "other", "tests failed"),
        ] {
            let mut i = Item::new(id, id, id.into());
            i.stage = Stage::Blocked;
            i.attempts = 3;
            i.failure = failure.into();
            i.order["failedOn"] = base.into();
            db.items.push(i);
        }
        db.items.push(Item::new("new", "new", "new".into()));

        record(&c, &mut db, "bad", Status::Red, "left != right".into());
        assert!(red(&db));
        let next = engine::next_job(&db, false, Utc::now()).unwrap();
        assert!(repairs(&db.items[next]));
        assert!(db.items[next].evidence.contains("left != right"));
        // A recheck of the same failure never files a second card.
        record(&c, &mut db, "bad", Status::Red, "left != right".into());
        assert_eq!(db.items.iter().filter(|i| repairs(i)).count(), 1);
        // With the repair busy, nothing else starts.
        let id = db.items[next].id().to_owned();
        db.set_active(json!({"id":id,"stage":"execute"}));
        assert!(engine::next_job(&db, false, Utc::now()).is_none());
        db.finish(&id);

        record(&c, &mut db, "good", Status::Green, String::new());
        let stage = |id: &str| db.items.iter().find(|i| i.id() == id).unwrap().stage.clone();
        assert_eq!(stage("stalled"), Stage::Queued);
        assert_eq!(stage("rejected"), Stage::Blocked);
        assert_eq!(stage("older"), Stage::Blocked);
        assert_eq!(stage(&id), Stage::Archived);
        assert!(engine::next_job(&db, false, Utc::now()).is_some());
    }

    #[test]
    fn discovery_off_holds_only_self_invented_cards() {
        let mut db = Db::default();
        db.items.push(Item::new("scan-1", "scan", "scan".into()));
        assert!(engine::next_job(&db, false, Utc::now()).is_some());
        db.hold_scans = true;
        assert!(engine::next_job(&db, false, Utc::now()).is_none());
        db.items.push(Item::new("report-1", "filed", "filed".into()));
        assert_eq!(engine::next_job(&db, false, Utc::now()), Some(1));
    }

    #[test]
    fn unverifiable_branch_never_holds_work() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path());
        let mut db = Db::default();
        db.items.push(Item::new("new", "new", "new".into()));
        record(&c, &mut db, "tip", Status::Unknown, "timed out".into());
        assert!(engine::next_job(&db, false, Utc::now()).is_some());
        assert_eq!(db.items.len(), 1);
    }

    #[test]
    fn blocked_repair_gets_limited_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path());
        let mut db = Db::default();
        for round in 0..=REPAIR_ROUNDS + 1 {
            record(&c, &mut db, "bad", Status::Red, "boom".into());
            let queued = db.items[0].stage == Stage::Queued;
            assert_eq!(queued, round <= REPAIR_ROUNDS);
            db.items[0].block_scope("gave up");
        }
    }

    #[test]
    fn repair_falls_back_to_available_policy_and_heals_stale_focus() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config(dir.path());
        c.available = vec!["validation".into(), "feature".into()];
        let mut db = Db::default();
        record(&c, &mut db, "bad", Status::Red, "boom".into());
        assert_eq!(db.items[0].focus, "feature");
        assert!(!db.items[0].acceptance.is_empty());

        // Existing queued repair saved with an unavailable focus self-heals.
        db.items[0].focus = "project".into();
        db.items[0].acceptance.clear();
        record(&c, &mut db, "bad", Status::Red, "boom".into());
        assert_eq!(db.items[0].focus, "feature");
        assert!(!db.items[0].acceptance.is_empty());
    }
}
