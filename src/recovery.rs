use super::*;

// Automatic prerequisites point from the child to the exact revision it serves.
// Do not spend a new worker on an orphan, cycle, abandoned proposal or old approval.
const MAX_DEPTH: usize = 3;
pub(crate) const MISSING_STRUCTURED_FINDINGS: &str = "T3 run ended without structured findings";

fn unattended(c: &Config, db: &Db, item: &Item) -> bool {
    item.stage == Stage::Blocked
        && wave::eligible(db, item)
        && item.report_checkpoint.is_none()
        && db.active_for(item.id()).is_none()
        && item.pending.is_none()
        && item.check_input_at.is_none()
        && item.publication.is_none()
        && item.reconciling.is_none()
        && item.resolution.is_none()
        && item.publish_to == c.auto_pr
        && !item.order["adoptedCommits"].is_array()
        && !item.order["pullRequest"].is_object()
        && item.order["reports"]
            .as_array()
            .is_some_and(|reports| !reports.last().is_some_and(|r| r["skill"] == "scope"))
}

fn depth(c: &Config, db: &Db, item: &Item) -> Option<usize> {
    if !unattended(c, db, item) || !board::waiting_for(db, item).is_empty() {
        return None;
    }
    let mut current = item;
    for depth in 0..=MAX_DEPTH {
        let link = &current.order["report"]["unblocks"];
        if link.is_null() {
            return Some(depth);
        }
        let parent = db.items.iter().find(|p| link["id"] == p.id())?;
        if link["revision"] != parent.revision || !unattended(c, db, parent) {
            return None;
        }
        current = parent;
    }
    None
}

pub(crate) fn can_investigate(c: &Config, db: &Db, item: &Item) -> Option<bool> {
    let depth = depth(c, db, item)?;
    let mut prepared = 0;
    for child in &db.items {
        let link = &child.order["report"]["unblocks"];
        if link["id"] == item.id() {
            if link["revision"] == item.revision {
                return None;
            }
            if child.id().starts_with("scan-") {
                prepared += 1;
            }
        }
    }
    Some(depth < MAX_DEPTH && prepared < 2 && item.benchmark_repair.is_none())
}

pub(crate) fn prerequisite(db: &Db, item: &Item) -> bool {
    item.order["report"]["unblocks"].is_object()
        || db.items.iter().any(|other| {
            other.stage == Stage::Queued
                && other.order["dependsOn"]
                    .as_array()
                    .is_some_and(|deps| deps.iter().any(|id| id == item.id()))
        })
}

fn check_report(i: &Item) -> Option<&str> {
    let last = i.order["reports"].as_array()?.last()?;
    (last["skill"] == "check" && last["model"] == "Stoke" && last["summary"] == i.failure)
        .then_some(i.failure.as_str())
}

// A malformed plan has never been executed. Do not spend an implementation
// repair on it, and never retry an explicit scope decision as a format error.
fn needs_plan(item: &Item) -> bool {
    item.focus == "feature"
        && item.acceptance.is_empty()
        && item.patch.is_empty()
        && item.benchmark_repair.is_none()
        && item.order["scopeBlocked"] != true
        && item.order["replanned"] != true
        && check_report(item).is_some_and(agents::invalid_plan)
}

// A T3 run that exited without structured findings saved no patch to review.
// Requeue it once so it runs full execution, tests and independent review.
fn missing_findings(item: &Item) -> bool {
    item.patch.is_empty()
        && item.order["scopeBlocked"] != true
        && item.order["missingFindingsRetry"] != true
        && check_report(item) == Some(MISSING_STRUCTURED_FINDINGS)
}

// A resumed worker can report "already fixed" from the commit before a
// concurrent merge. Checking the old diff again would only repeat the conflict.
fn stale_observation(item: &Item) -> bool {
    item.focus == "performance"
        && item.order["blockedRepair"] == true
        && item.order["freshAssessment"] != true
        && item.order["report"]["unblocks"].is_null()
        && !item.patch.is_empty()
        && check_report(item)
            == Some("Could not confirm that a prior fix is unnecessary. Review the findings.")
}

// An agent must never get to pick an arbitrary file by naming it in a prompt.
// Use the panic from our test run, or an existing generator we landed for this task.
fn benchmark_target(db: &Db, item: &Item) -> Option<String> {
    if item.benchmark_repair.is_some() || item.order["report"]["benchmarkOnly"] == true {
        return None;
    }
    if item.focus == "performance"
        && !item.patch.is_empty()
        && item.order["diagnosedPatch"] == engine::diagnosis_key(item)
        && item.failure.starts_with("Likely outdated benchmark.")
    {
        let reports = item.order["reports"].as_array()?;
        let last = reports.last()?;
        if last["skill"] != "diagnosis" || last["summary"] != item.failure {
            return None;
        }
        let check = reports.iter().rev().find(|r| r["skill"] == "check")?;
        let stem = validation::failed_benchmark(check["summary"].as_str()?)?;
        return Some(format!("crates/kiln-luau/tests/{stem}.rs"));
    }
    let failure = check_report(item)?;
    if !item.patch.is_empty()
        || !(item.order["scopeBlocked"] == true
            || (item.focus == "performance"
                && failure.starts_with(
                    "Only new or modified source and test files in scope are allowed. Check ",
                )))
    {
        return None;
    }
    let mut candidates = db
        .items
        .iter()
        .filter(|child| {
            child.stage == Stage::Applied
                && !child.commit.is_empty()
                && child.order["report"]["unblocks"]["id"] == item.id()
                && child.benchmark_repair.is_none()
        })
        .flat_map(|i| &i.files)
        .filter(|path| {
            git::is_generator(path)
                && failure
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|s| Some(s) == Path::new(path).file_stem().and_then(|p| p.to_str()))
        });
    let path = candidates.next()?;
    candidates.next().is_none().then(|| path.clone())
}

pub(crate) fn criteria(path: &str) -> Vec<String> {
    vec![
        format!("In {path}, replace only a provably obsolete code shape check with an assertion that still exercises the original scenario and rejects incorrect behavior."),
        "Run every test in the target. Preserve all edge and runtime checks, the exact generated workload on the unchanged compiler and all 256 independent expected results.".into()
    ]
}

fn benchmark_card(item: &Item, path: String) -> Item {
    let id = format!(
        "scan-repair-{}",
        &digest(&format!("{}:{path}", item.id()))[..20]
    );
    let name = Path::new(&path).file_stem().unwrap().to_string_lossy();
    let title = format!(
        "Check the {} benchmark assumptions",
        name.trim_start_matches("stoke_bench_").replace('_', " ")
    );
    let evidence = format!(
        "Independently check whether {path} unnecessarily requires the old compiler implementation. Only repair a provably stale assertion. Preserve the workload, oracle, observable behavior, error cases and coverage. If the assertion protects a real requirement or the evidence is insufficient, leave it intact and explain the blocker. Do not implement the optimization.\nOriginal task for context: {}\nObserved failure: {}",
        item.title(),
        item.failure
    );
    let mut child = Item::new(&id, &title, evidence);
    child.focus = "feature".into();
    child.benchmark_repair = Some(path);
    child.publish_to = item.publish_to.clone();
    child.order["report"] = json!({"id":id,"focus":"feature","title":title,"files":[],
        "evidence":child.evidence,"created_at":child.order["at"],
        "unblocks":{"id":item.id(),"revision":item.revision}});
    child
}

fn review_rejected(item: &Item) -> bool {
    check_report(item).is_some_and(|m| m.starts_with("Independent review rejected the fix: "))
}

// A single lifetime repair flag stranded submitted cards even when a new patch
// fixed the original issue. Limit rapid repairs and space out repeated failures.
// A submitted card or an explicitly planned scan has a bounded repair budget.
// New evidence earns another pass. Repeated failures get a narrower experiment.
fn guided(item: &Item) -> bool {
    !item.id().starts_with("scan-") || item.order["roadmap"].is_object()
}

pub(crate) fn repair_view(i: &Item) -> V {
    let repair = &i.order["reviewRepair"];
    if i.order["wave"].is_object() && i.stage == Stage::Blocked && crate::wave::repeat(i) {
        return json!({"mode":"replan"});
    }
    if let Some(at) = i.order["quotaRetryAt"].as_str() {
        return json!({"mode":"quota-wait","retryAt":at});
    }
    if !i.order["roadmap"].is_object() {
        return V::Null;
    }
    let mode = if i.stage == Stage::Blocked && review_rejected(i) {
        strategy(i)
    } else if matches!(i.stage, Stage::Queued | Stage::Checking) {
        repair["mode"].as_str().unwrap_or("initial")
    } else {
        return V::Null;
    };
    json!({"mode":mode,"passes":repair["passes"].as_u64().unwrap_or_default(),"checks":repair["checks"]})
}

fn strategy(item: &Item) -> &'static str {
    let prev = &item.order["reviewRepair"];
    let count = prev["passes"].as_u64().unwrap_or_default();
    let same = prev["feedback"] == item.failure || prev["patch"] == digest(&item.patch);
    if count >= 6 || (same && prev["mode"] == "escalate") {
        "hold"
    } else if count >= 5 || (same && prev["mode"] == "isolate") {
        "escalate"
    } else if same {
        "isolate"
    } else {
        "repair"
    }
}

fn review_repair_due(item: &Item, now: DateTime<Utc>) -> bool {
    if item.order["scopeBlocked"] == true {
        return false;
    }
    if !guided(item) {
        return item.order["blockedRepair"] != true;
    }
    if item.order["roadmap"].is_object() {
        return strategy(item) != "hold";
    }
    let repair = &item.order["reviewRepair"];
    let rounds = repair["rounds"].as_u64().unwrap_or(0);
    if rounds == 0
        || (rounds < 3
            && repair["feedback"] != item.failure
            && repair["patch"] != digest(&item.patch))
    {
        return true;
    }
    let delay = chrono::Duration::minutes((10_i64 << (rounds - 1).min(6)).min(360));
    item.order["reports"]
        .as_array()
        .and_then(|reports| reports.last())
        .and_then(|report| report["created_at"].as_str())
        .and_then(|s| s.parse::<DateTime<Utc>>().ok())
        .is_some_and(|at| now - at >= delay)
}

fn repair_stage(item: &Item) -> Option<Stage> {
    if item.patch.is_empty() {
        return None;
    }
    if let Some(message) = check_report(item)
        && ((agents::incomplete_review(message) && item.order["structuredReviewRetry"] != true)
            || (item.order["blockedRecheck"] != true
                && message
                    == "Could not confirm that a prior fix is unnecessary. Review the findings."))
    {
        return Some(Stage::Checking);
    }
    if review_rejected(item) {
        return review_repair_due(item, Utc::now()).then_some(Stage::Queued);
    }
    if item.order["blockedRepair"] == true {
        return None;
    }
    if check_report(item)
        .is_some_and(|m| m.starts_with("git apply failed:") && m.contains("patch does not apply"))
    {
        return Some(Stage::Queued);
    }
    if item.focus == "performance"
        && item.order["diagnosedPatch"] == engine::diagnosis_key(item)
        && (item.failure.starts_with("Runtime regression.")
            || item.failure.starts_with("Likely regression."))
    {
        return Some(Stage::Queued);
    }
    None
}

fn retry(item: &mut Item) -> bool {
    let message = if needs_plan(item) {
        item.stage = Stage::Queued;
        item.order["replanned"] = true.into();
        "The plan was malformed. Requesting a fresh set of checks before starting work."
    } else if missing_findings(item) {
        item.stage = Stage::Queued;
        item.order["missingFindingsRetry"] = true.into();
        "Checking the original T3 run for a late result before retrying once. Tests and review still apply."
    } else if stale_observation(item) {
        item.stage = Stage::Queued;
        item.order["freshAssessment"] = true.into();
        item.order["blockedRecheck"] = true.into();
        item.failure = "Check the original request against the latest branch. If it is already satisfied, leave the checkout unchanged and provide current source and test evidence for independent verification.".into();
        "Rechecking existing behavior against the latest branch."
    } else if let Some(stage) = repair_stage(item) {
        item.stage = stage;
        if item.stage == Stage::Checking {
            if agents::incomplete_review(&item.failure) {
                item.order["structuredReviewRetry"] = true.into();
            }
            item.order["blockedRecheck"] = true.into();
            "Rechecking the saved patch on the current branch. A new review is required."
        } else {
            if review_rejected(item) {
                let rounds = item.order["reviewRepair"]["rounds"].as_u64().unwrap_or(0);
                let mode = if item.order["roadmap"].is_object() {
                    strategy(item)
                } else {
                    "repair"
                };
                let passes = item.order["reviewRepair"]["passes"]
                    .as_u64()
                    .unwrap_or_default();
                item.order["reviewRepair"] = json!({
                    "mode":mode,"passes":passes.saturating_add(1),
                    "checks":if matches!(mode,"isolate"|"escalate") {
                        json!(["Reproduce the reviewer counterexample with a failing regression on the rejected patch.",
                        "Exercise the closest valid case and show it still succeeds.",
                        "Repair the cause and rerun all original acceptance checks."])
                    }else{V::Null},
                    "rounds": rounds.saturating_add(1),
                    "patch": digest(&item.patch),
                    "feedback": item.failure,
                });
            }
            item.order["blockedRepair"] = true.into();
            match item.order["reviewRepair"]["mode"].as_str() {
                Some("isolate") => {
                    "Repeated failure. Isolate the counterexample, test a valid control and verify the repair independently."
                }
                Some("escalate") => {
                    "Escalating to Sonnet for a different approach. All checks and independent review still apply."
                }
                _ => {
                    "Repair the rejected implementation using the recorded evidence. Preserve the original tests and address the underlying cause. A new review is required."
                }
            }
        }
    } else {
        return false;
    };
    item.revision += 1;
    item.reviewed_scope.clear();
    item.order["at"] = json!(Utc::now());
    item.report("recheck", "Stoke", message);
    true
}

// A failed rebase cannot establish that a feature already exists. Require a
// second, independent assessment against a clean, passing current branch.
pub(crate) fn confirm_existing(c: &Config, d: &Shared, item: &mut Item, base: &str) -> Result<()> {
    ensure!(
        item.focus == "performance"
            && item.order["blockedRepair"] == true
            && item.order["report"]["unblocks"].is_null()
            && item.order["adoptedCommits"].is_null()
            && item.publication.is_none()
            && item.reconciling.is_none()
            && item.resolution.is_none(),
        "Could not confirm that a prior fix is unnecessary. Review the findings."
    );
    engine::progress(c, d, item.id(), item.title(), "testing", "")?;
    let baseline = git::checkout_slot(&c.repo, base)?;
    git::test(baseline.path(), baseline.target_dir(), &c.policy_for(item)?)?;
    engine::progress(c, d, item.id(), item.title(), "review", agents::CLAUDE)?;
    let summary = item.order["reports"]
        .as_array()
        .and_then(|r| r.last())
        .and_then(|r| r["summary"].as_str())
        .context("Missing current observation")?;
    let evidence = agents::confirm_existing(baseline.path(), item, summary)?;
    ensure!(
        engine::target(c)? == base,
        "Branch moved during verification of existing behavior"
    );
    item.report("verification", agents::CLAUDE, &evidence);
    item.reviewed_scope.clear();
    item.failure.clear();
    item.order.as_object_mut().unwrap().remove("measurement");
    Ok(())
}

pub(crate) fn schedule(c: &Config, db: &mut Db) -> bool {
    let benchmarks = ["feature", "performance"]
        .iter()
        .all(|f| c.available.iter().any(|a| a == f));
    let mut changed = false;
    for idx in 0..db.items.len() {
        let item = &db.items[idx];
        if !unattended(c, db, item) {
            continue;
        }
        // A superseded, empty automatic setup task must not be retried against
        // a different parent revision. Keep its history and never mark it applied.
        let link = &item.order["report"]["unblocks"];
        if item.id().starts_with("scan-bench-")
            && item.order["report"]["benchmarkOnly"] == true
            && item.patch.is_empty()
            && db
                .items
                .iter()
                .any(|p| link["id"] == p.id() && link["revision"] != p.revision)
        {
            let stale = &mut db.items[idx];
            stale.stage = Stage::Archived;
            stale.revision += 1;
            stale.report(
                "prerequisite",
                "Stoke",
                "Archived without applying changes. The original task has moved on.",
            );
            changed = true;
            continue;
        }
        let Some(depth) = depth(c, db, item) else {
            continue;
        };
        if benchmarks
            && depth < MAX_DEPTH
            && let Some(path) = benchmark_target(db, item)
        {
            let child = benchmark_card(item, path);
            if !db.items.iter().any(|i| {
                i.id() == child.id()
                    || i.order["report"]["unblocks"] == child.order["report"]["unblocks"]
            }) {
                db.items[idx].report(
                    "prerequisite",
                    "Stoke",
                    &format!(
                        "Queued {}. The original work resumes after the independent repair lands.",
                        child.title()
                    ),
                );
                db.items.push(child);
                changed = true;
            }
            continue;
        }
        if c.available.contains(&item.focus)
            && item.order["scopeBlocked"] != true
            && check_report(item) == Some("Provider quota exhausted at launch")
        {
            if let Some(at) = item.order["quotaRetryAt"]
                .as_str()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok())
                && Utc::now() >= at
            {
                let i = &mut db.items[idx];
                i.order.as_object_mut().unwrap().remove("quotaRetryAt");
                i.failure = i
                    .order
                    .as_object_mut()
                    .unwrap()
                    .remove("preQuotaFeedback")
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                i.stage = Stage::Queued;
                i.revision += 1;
                i.report(
                    "recheck",
                    "Stoke",
                    "Retrying the same stage after provider rate limiting.",
                );
                changed = true;
            }
            continue;
        }
        if c.available.contains(&item.focus) && retry(&mut db.items[idx]) {
            changed = true;
            continue;
        }
        let item = &db.items[idx];
        if item.order["scopeBlocked"] == true
            && item.order["requestedScan"].as_u64().is_none()
            && item.benchmark_repair.is_none()
            && item.order["needsBenchmark"] != true
            && db.scouting.is_none()
            && prerequisite(db, item)
        {
            // Coalesce newly blocked prerequisites into the next scan. A failed
            // investigation or a restart cannot repeatedly bring it forward.
            db.items[idx].order["requestedScan"] = (db.scans + 1).into();
            db.next = db.next.min(Utc::now());
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(root: &Path) -> Result<Config> {
        fs::create_dir_all(root.join("reports"))?;
        Ok(serde_json::from_value(json!({
            "name":"test", "repository":"demo", "repo":root, "branch":"main",
            "state":root, "minutes":30, "port":4021,
            "available":["performance","feature","differential"]
        }))?)
    }

    fn diagnosed() -> Item {
        let mut item = Item::new("speed", "Faster loops", "Reduce repeated work".into());
        item.focus = "performance".into();
        item.base = "old".into();
        item.patch = "saved".into();
        item.stage = Stage::Blocked;
        item.report(
            "check",
            "Stoke",
            "stoke_bench_inputs panicked at crates/kiln-luau/tests/stoke_bench_loop.rs:12:1",
        );
        item.failure = "Likely outdated benchmark. The assertion requires the old shape.".into();
        item.report("diagnosis", "Stoke", &item.failure.clone());
        item.order["diagnosedPatch"] = engine::diagnosis_key(&item).into();
        item
    }

    #[test]
    fn saved_patch_waits_for_a_separate_merged_repair_even_after_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = config(dir.path())?;
        let mut db = c.read()?;
        db.items.push(diagnosed());
        assert!(reports::collect(&c, &mut db)?);
        c.save(&db)?;
        let mut db = c.read()?;
        assert!(!reports::collect(&c, &mut db)?);
        assert_eq!(db.items.len(), 2);
        let repair = &db.items[1];
        assert_eq!(
            repair.policy()?.benchmark_repair.as_deref(),
            Some("crates/kiln-luau/tests/stoke_bench_loop.rs")
        );
        assert_eq!(board::waiting_for(&db, &db.items[0]), [repair.id()]);
        assert_eq!(engine::queue(&db, false, Utc::now()), [1]);
        for stage in [Stage::Ready, Stage::Clear, Stage::Archived, Stage::Applied] {
            db.items[1].stage = stage;
            assert!(!reports::collect(&c, &mut db)?);
            assert_eq!(db.items[0].stage, Stage::Blocked);
        }
        db.items[1].commit = "merged".into();
        assert!(reports::collect(&c, &mut db)?);
        assert_eq!(db.items[0].stage, Stage::Checking);
        assert_eq!(db.items[0].patch, "saved");
        assert!(!db.items[0].scope_verified());
        assert!(!reports::collect(&c, &mut db)?);
        Ok(())
    }

    #[test]
    fn never_edit_an_arbitrary_named_generator_or_revive_an_old_benchmark() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = config(dir.path())?;
        let mut db = c.read()?;
        let mut parent = Item::new("speed", "Faster", String::new());
        parent.revision = 4;
        parent.block_scope("Blocked by stoke_bench_loop.rs");
        parent.report("check", "Stoke", &parent.failure.clone());
        db.items.push(parent);
        let mut child = Item::new("scan-bench-old", "Earlier benchmark", String::new());
        child.order["report"] =
            json!({"benchmarkOnly":true,"unblocks":{"id":"speed","revision":1}});
        child.block_scope("obsolete");
        db.items.push(child);
        assert!(schedule(&c, &mut db));
        assert_eq!(db.items[1].stage, Stage::Archived);
        assert_eq!(db.items.len(), 2);
        let mut landed = Item::new("bench", "Land fixture", String::new());
        landed.stage = Stage::Applied;
        landed.commit = "landed".into();
        landed.order["report"] = json!({"unblocks":{"id":"speed","revision":2}});
        landed.files = vec!["crates/kiln-luau/tests/stoke_bench_other.rs".into()];
        db.items.push(landed);
        assert!(!schedule(&c, &mut db));
        db.items[2].files[0] = "crates/kiln-luau/tests/stoke_bench_loop.rs".into();
        assert!(schedule(&c, &mut db));
        assert!(!schedule(&c, &mut db));
        assert_eq!(
            db.items[3].benchmark_repair.as_ref(),
            Some(&db.items[2].files[0])
        );
        db.items[3].stage = Stage::Applied;
        db.items[3].commit = "merged".into();
        assert!(reports::collect(&c, &mut db)?);
        assert_eq!(db.items[0].stage, Stage::Queued);
        Ok(())
    }

    #[test]
    fn recovery_preserves_rejections_and_cannot_bypass_adoption_or_approval() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = config(dir.path())?;
        let mut db = c.read()?;
        let mut i = diagnosed();
        i.failure = "Independent review rejected the fix: removed assertions".into();
        i.report("check", "Stoke", &i.failure.clone());
        db.items.push(i);
        db.set_active(json!({"id":"speed"}));
        assert!(!schedule(&c, &mut db));
        db.finish("speed");
        for (key, flag) in [
            ("adoptedCommits", json!(["local"])),
            ("pullRequest", json!({"status":"blocked"})),
        ] {
            let mut guarded = db.clone();
            guarded.items[0].order[key] = flag;
            assert!(!schedule(&c, &mut guarded));
        }
        let mut protected = db.clone();
        protected.items[0].report("scope", "Stoke", "User rejected");
        assert!(!schedule(&c, &mut protected));
        assert!(schedule(&c, &mut db));
        assert_eq!(db.items[0].stage, Stage::Queued);
        assert!(db.items[0].failure.contains("removed assertions"));
        assert_eq!(db.items[0].patch, "saved");
        db.items[0].stage = Stage::Blocked;
        db.items[0].report(
            "check",
            "Stoke",
            "Independent review rejected the fix: removed assertions",
        );
        assert!(!schedule(&c, &mut db));
        db.items[0] = diagnosed();
        db.items[0].patch.push('!');
        assert!(!schedule(&c, &mut db));
        db.items[0] = diagnosed();
        c.available.retain(|v| v != "feature");
        assert!(!schedule(&c, &mut db));
        Ok(())
    }

    #[test]
    fn roadmap_repairs_escalate_then_stop_across_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = config(dir.path())?;
        c.helium_execution = true;
        let mut db = c.read()?;
        let mut item = Item::new("scan-sdk", "SDK", "deliver".into());
        item.order["roadmap"] = json!({"key":"sdk"});
        item.order["reviewRepair"] = json!({"rounds":3});
        item.focus = "feature".into();
        item.acceptance = vec!["Original criterion to verify".into()];
        item.reviewed_scope = "obsolete".into();
        db.items.push(item);
        for (patch, reason, mode) in [
            ("one", "loops", "repair"),
            ("two", "calls", "repair"),
            ("three", "calls", "isolate"),
            ("four", "calls", "escalate"),
            ("five", "calls", "hold"),
        ] {
            let i = &mut db.items[0];
            i.stage = Stage::Blocked;
            i.patch = patch.into();
            i.failure = format!("Independent review rejected the fix: {reason}");
            i.report("check", "Stoke", &i.failure.clone());
            c.save(&db)?;
            db = c.read()?;
            assert_eq!(schedule(&c, &mut db), mode != "hold");
            let i = &db.items[0];
            assert_eq!(i.patch, patch);
            assert!(!i.scope_verified());
            assert_eq!(i.acceptance, ["Original criterion to verify"]);
            assert_eq!(repair_view(i)["mode"], mode);
            if mode == "isolate" || mode == "escalate" {
                assert_eq!(
                    i.review_context()["repair_checks"]
                        .as_array()
                        .unwrap()
                        .len(),
                    3
                );
            }
            if mode == "hold" {
                assert_eq!(i.stage, Stage::Blocked);
                break;
            }
            assert_eq!(i.order["reviewRepair"]["mode"], mode);
            assert_eq!(
                t3::assignment_model(&c, i).1,
                if mode == "escalate" {
                    agents::SONNET
                } else {
                    "gemini-helium"
                }
            );
        }
        Ok(())
    }

    #[test]
    fn quota_retries_keep_feedback_and_obey_dependencies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = config(dir.path())?;
        let mut db = c.read()?;
        let mut i = Item::new("demo", "Demo", String::new());
        i.focus = "feature".into();
        i.stage = Stage::Blocked;
        i.failure = agents::RateLimited.to_string();
        i.report("check", "Stoke", &i.failure.clone());
        i.order["preQuotaFeedback"] = "repair alias bug".into();
        i.order["quotaRetryAt"] = json!(Utc::now() + chrono::Duration::minutes(2));
        db.items.push(i);
        assert!(!schedule(&c, &mut db));
        db.items[0].order["quotaRetryAt"] = json!(Utc::now() - chrono::Duration::minutes(1));
        db.items[0].order["dependsOn"] = json!(["missing"]);
        assert!(!schedule(&c, &mut db));
        db.items[0].order["dependsOn"] = json!([]);
        assert!(schedule(&c, &mut db));
        assert_eq!(db.items[0].failure, "repair alias bug");
        assert_eq!(db.items[0].stage, Stage::Queued);
        Ok(())
    }

    #[test]
    fn submitted_review_repairs_survive_legacy_flags_and_back_off_across_restarts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = config(dir.path())?;
        let mut db = c.read()?;
        let reject = |item: &mut Item, reason: &str| {
            item.stage = Stage::Blocked;
            item.failure = format!("Independent review rejected the fix: {reason}");
            item.report("check", "Stoke", &item.failure.clone());
        };
        let mut item = Item::new("report-sdk", "SDK", "Add bindings".into());
        item.focus = "feature".into();
        item.attempts = 5;
        item.order["blockedRepair"] = true.into();
        item.patch = "first patch".into();
        item.acceptance.push("Check stale references".into());
        reject(&mut item, "misses stale handles in slices");
        db.items.push(item);
        assert!(schedule(&c, &mut db));
        assert_eq!(db.items[0].stage, Stage::Queued);
        db.items[0].patch = "second patch".into();
        reject(&mut db.items[0], "rejects valid reassignment");
        assert!(schedule(&c, &mut db));
        assert_eq!(db.items[0].order["reviewRepair"]["rounds"], 2);
        reject(&mut db.items[0], "rejects valid reassignment");
        c.save(&db)?;
        let mut db = c.read()?;
        assert!(!schedule(&c, &mut db));
        let last = db.items[0].order["reports"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap();
        last["created_at"] = json!(Utc::now() - chrono::Duration::minutes(21));
        assert!(schedule(&c, &mut db));
        assert_eq!(db.items[0].stage, Stage::Queued);
        assert_eq!(db.items[0].patch, "second patch");
        assert_eq!(db.items[0].acceptance, ["Check stale references"]);
        assert!(db.items[0].failure.contains("valid reassignment"));
        assert!(!db.items[0].scope_verified());
        db.items[0].patch = "third patch".into();
        reject(&mut db.items[0], "another issue");
        assert!(!schedule(&c, &mut db));
        Ok(())
    }

    #[test]
    fn plan_format_recovery_is_bounded_to_unstarted_feature_work() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = config(dir.path())?;
        let mut db = c.read()?;
        let mut i = Item::new("sdk", "SDK", "Add host".into());
        i.focus = "feature".into();
        i.stage = Stage::Blocked;
        i.failure = "Invalid or repeated criterion".into();
        i.report("check", "Stoke", &i.failure.clone());
        assert!(agents::invalid_plan("expected value at line 1 column 1"));
        assert!(!agents::invalid_plan("Missing local runner"));
        let mut started = i.clone();
        started
            .acceptance
            .push("Existing acceptance requirement".into());
        assert!(!retry(&mut started));
        db.items.push(i);
        assert!(schedule(&c, &mut db));
        c.save(&db)?;
        let mut db = c.read()?;
        let i = &mut db.items[0];
        assert_eq!(i.stage, Stage::Queued);
        assert!(i.acceptance.is_empty() && i.patch.is_empty());
        i.stage = Stage::Blocked;
        i.report("check", "Stoke", &i.failure.clone());
        assert!(!schedule(&c, &mut db));
        Ok(())
    }

    #[test]
    fn stale_clear_observation_can_only_request_one_new_worker() {
        let mut i = diagnosed();
        i.order["blockedRecheck"] = true.into();
        i.order["blockedRepair"] = true.into();
        i.failure =
            "Could not confirm that a prior fix is unnecessary. Review the findings.".into();
        let reason = i.failure.clone();
        i.report("check", "Stoke", &reason);
        assert!(retry(&mut i));
        assert_eq!(i.stage, Stage::Queued);
        assert!(i.failure.contains("latest branch"));
        assert_eq!(i.patch, "saved");
        assert!(!i.scope_verified());
        i.stage = Stage::Blocked;
        i.failure = reason;
        i.report("check", "Stoke", &i.failure.clone());
        assert!(!retry(&mut i));
    }

    #[test]
    fn stale_patch_gets_a_fresh_attempt_and_no_approval() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = config(dir.path())?;
        let mut db = c.read()?;
        let mut item = diagnosed();
        item.order["blockedRecheck"] = true.into();
        item.failure = "git apply failed: error: patch does not apply".into();
        item.report("check", "Stoke", &item.failure.clone());
        db.items.push(item);
        assert!(schedule(&c, &mut db));
        assert_eq!(db.items[0].stage, Stage::Queued);
        assert_eq!(db.items[0].patch, "saved");
        assert!(!db.items[0].scope_verified());
        assert!(db.items[0].commit.is_empty());
        Ok(())
    }

    #[test]
    fn incomplete_review_rechecks_saved_work_and_never_auto_approves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = config(dir.path())?;
        let mut db = c.read()?;
        let mut item = diagnosed();
        item.focus = "feature".into();
        item.failure = "Missing independent review verdict".into();
        item.order["blockedRecheck"] = true.into();
        item.report("check", "Stoke", &item.failure.clone());
        db.items.push(item);
        assert!(schedule(&c, &mut db));
        assert_eq!(db.items[0].stage, Stage::Checking);
        assert_eq!(db.items[0].patch, "saved");
        assert!(!db.items[0].scope_verified());
        db.items[0].stage = Stage::Blocked;
        db.items[0].report("check", "Stoke", "Missing independent review verdict");
        assert!(!schedule(&c, &mut db));
        Ok(())
    }

    #[test]
    fn nested_work_is_bounded_and_only_releases_one_level_at_a_time() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = config(dir.path())?;
        let mut db = c.read()?;
        for n in 0..=MAX_DEPTH {
            let mut i = Item::new(&n.to_string(), "Tool", String::new());
            i.block_scope("Missing a runner");
            if n > 0 {
                i.order["report"] = json!({"unblocks":{"id":(n-1).to_string(),"revision":0}});
            }
            db.items.push(i);
            assert_eq!(can_investigate(&c, &db, &db.items[n]), Some(n < MAX_DEPTH));
        }
        assert!(schedule(&c, &mut db));
        assert!(db.next <= Utc::now());
        db.next = Utc::now() + chrono::Duration::minutes(30);
        assert!(!schedule(&c, &mut db));
        assert!(db.next > Utc::now());
        let mut cycle = db.clone();
        cycle.items[0].order["report"] = json!({"unblocks":{"id":"3","revision":0}});
        assert!(can_investigate(&c, &cycle, &cycle.items[MAX_DEPTH]).is_none());
        for n in (1..=MAX_DEPTH).rev() {
            db.items[n].stage = Stage::Applied;
            db.items[n].commit = "verified".into();
            assert!(reports::collect(&c, &mut db)?);
            assert_eq!(db.items[n - 1].stage, Stage::Queued);
            assert!(db.items[..n - 1].iter().all(|i| i.stage == Stage::Blocked));
        }
        Ok(())
    }

    fn blocked_missing_findings(id: &str, focus: &str, auto_pr: Option<&str>) -> Item {
        let mut item = Item::new(id, "Blocked PS2 card", "Implement decoder".into());
        item.focus = focus.into();
        item.stage = Stage::Blocked;
        item.publish_to = auto_pr.map(str::to_owned);
        item.failure = MISSING_STRUCTURED_FINDINGS.into();
        item.order["started"] = true.into();
        item.order["threadId"] = json!("thread-old");
        item.report("check", "Stoke", MISSING_STRUCTURED_FINDINGS);
        item
    }

    #[test]
    fn missing_structured_findings_requeues_once_and_survives_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir_all(dir.path().join("reports"))?;
        let c: Config = serde_json::from_value(json!({
            "name":"ps2lift", "repository":"ps2lift", "repo":dir.path(), "branch":"main",
            "state":dir.path(), "minutes":30, "port":4021, "auto_pr":"example/ps2lift",
            "available":["project","feature"]
        }))?;
        let mut db = c.read()?;

        let mut feature =
            blocked_missing_findings("report-feature", "feature", c.auto_pr.as_deref());
        feature.revision = 4;
        feature.reviewed_scope = "stale-review".into();
        feature
            .acceptance
            .push("Decode ADD.S with explicit fields".into());
        feature.report("check", "Stoke", MISSING_STRUCTURED_FINDINGS);

        let mut project =
            blocked_missing_findings("report-project", "project", c.auto_pr.as_deref());
        project.revision = 3;
        project.attempts = 1;

        db.items.push(feature);
        db.items.push(project);

        assert!(schedule(&c, &mut db));
        assert_eq!(db.items[0].stage, Stage::Queued);
        assert_eq!(db.items[0].revision, 5);
        assert_eq!(db.items[0].order["missingFindingsRetry"], true);
        assert_eq!(
            db.items[0].acceptance,
            ["Decode ADD.S with explicit fields"]
        );
        assert!(db.items[0].patch.is_empty());
        assert!(!db.items[0].scope_verified());
        assert_eq!(
            db.items[0].order["reports"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["skill"],
            "recheck"
        );

        assert_eq!(db.items[1].stage, Stage::Queued);
        assert_eq!(db.items[1].revision, 4);
        assert_eq!(db.items[1].order["missingFindingsRetry"], true);
        assert!(db.items[1].patch.is_empty());
        assert!(!db.items[1].scope_verified());

        assert!(!schedule(&c, &mut db));

        c.save(&db)?;
        let mut db = c.read()?;
        for item in &mut db.items {
            item.stage = Stage::Blocked;
            item.failure = MISSING_STRUCTURED_FINDINGS.into();
            item.report("check", "Stoke", MISSING_STRUCTURED_FINDINGS);
        }
        assert!(!schedule(&c, &mut db));
        assert!(db.items.iter().all(|i| i.stage == Stage::Blocked));
        Ok(())
    }

    #[test]
    fn missing_structured_findings_respects_patches_active_work_and_guards() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir_all(dir.path().join("reports"))?;
        let mut c: Config = serde_json::from_value(json!({
            "name":"ps2lift", "repository":"ps2lift", "repo":dir.path(), "branch":"main",
            "state":dir.path(), "minutes":30, "port":4021, "auto_pr":"example/ps2lift",
            "available":["project","feature"]
        }))?;
        let base_item = blocked_missing_findings("scan-ps2", "feature", c.auto_pr.as_deref());
        let turn: t3::Turn = serde_json::from_value(json!({
            "base":"abc", "branch":"stoke/run-1", "thread":"t-1", "run":"r-1"
        }))?;

        let check_blocked = |c: &Config, db: &mut Db| {
            assert!(!schedule(c, db));
            assert_eq!(db.items[0].stage, Stage::Blocked);
            assert!(db.items[0].order["missingFindingsRetry"].is_null());
        };

        // Saved patch must not be requeued by missing-findings recovery.
        let mut db = c.read()?;
        let mut patched = base_item.clone();
        patched.patch = "diff --git a/src/lib.rs b/src/lib.rs".into();
        db.items.push(patched);
        check_blocked(&c, &mut db);

        // Active work, pending turn, and waiting-for-input must not duplicate work.
        let mut db = c.read()?;
        db.items.push(base_item.clone());
        db.set_active(json!({"id":"scan-ps2"}));
        check_blocked(&c, &mut db);
        db.finish("scan-ps2");
        db.items[0].pending = Some(turn);
        check_blocked(&c, &mut db);
        db.items[0].pending = None;
        db.items[0].check_input_at = Some(Utc::now());
        check_blocked(&c, &mut db);

        // Scope blocks, adopted commits, PR state, explicit scope reports, and other targets.
        let mut db = c.read()?;
        db.items.push(base_item.clone());
        for (key, flag) in [
            ("scopeBlocked", json!(true)),
            ("adoptedCommits", json!(["local"])),
            ("pullRequest", json!({"status":"blocked"})),
        ] {
            let mut guarded = db.clone();
            guarded.items[0].order[key] = flag;
            check_blocked(&c, &mut guarded);
        }
        let mut scoped = db.clone();
        scoped.items[0].report("scope", "Stoke", "User rejected");
        check_blocked(&c, &mut scoped);

        let mut other_pr = db.clone();
        other_pr.items[0].publish_to = Some("other/repo".into());
        check_blocked(&c, &mut other_pr);

        // Unmet prerequisite keeps the card blocked.
        let mut waiting = db.clone();
        waiting.items[0].order["dependsOn"] = json!(["dep-1"]);
        waiting
            .items
            .push(Item::new("dep-1", "Prerequisite", String::new()));
        check_blocked(&c, &mut waiting);

        // Different error or mismatched check report is not recovered.
        let mut other_err = db.clone();
        other_err.items[0].failure = "T3 run failed. Open the thread to review it.".into();
        let failure = other_err.items[0].failure.clone();
        other_err.items[0].report("check", "Stoke", &failure);
        check_blocked(&c, &mut other_err);

        let mut mismatch = db.clone();
        mismatch.items[0].report("check", "Stoke", "Different summary");
        check_blocked(&c, &mut mismatch);

        // Disabled policy focus is not recovered.
        c.available.retain(|v| v != "feature");
        check_blocked(&c, &mut db);
        Ok(())
    }
}
