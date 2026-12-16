use super::*;

pub(crate) fn progress(
    c: &Config,
    d: &Shared,
    id: &str,
    title: &str,
    stage: &str,
    model: &str,
) -> Result<()> {
    let mut db = d.lock().unwrap();
    db.active = Some(json!({"id":id,"title":title,"stage":stage,"model":model}));
    c.save(&db)?;
    eprintln!("{} {id} {stage}", Utc::now());
    Ok(())
}

fn discover(c: &Config, d: &Shared, base: &str) -> Result<()> {
    let (prior, goal) = {
        let mut db = d.lock().unwrap();
        let work = Work::load(c)?;
        if work.paused {
            return Ok(());
        }
        db.next = Utc::now() + chrono::Duration::minutes(c.minutes);
        db.scans += 1;
        db.discovery_error.clear();
        let prior = db
            .items
            .iter()
            .take(100)
            .map(|i| format!("{} {}", i.title(), i.order["brief"]["issue"]))
            .collect::<Vec<_>>()
            .join("\n");
        (prior, work.goal)
    };
    progress(
        c,
        d,
        "schedule",
        "Looking for new work",
        "schedule",
        if c.gemini_discovery {
            agents::GEMINI
        } else {
            agents::SONNET
        },
    )?;
    let scan = |google| {
        git::checkout(&c.repo, base)
            .and_then(|dir| agents::discover(dir.path(), &prior, google, &goal, &c.available))
    };
    let result = match scan(c.gemini_discovery) {
        Err(e) if c.gemini_discovery => {
            eprintln!("Gemini discovery unavailable: {e}. Trying Sonnet.");
            progress(
                c,
                d,
                "schedule",
                "Looking for new work",
                "schedule",
                agents::SONNET,
            )?;
            scan(false)
        }
        v => v,
    };
    let mut db = d.lock().unwrap();
    db.active = None;
    match result {
        Ok(Some(task)) => {
            let title = task["title"].as_str().context("missing scan title")?;
            let evidence = task["evidence"].as_str().context("missing scan evidence")?;
            if Work::load(c)?.goal == goal
                && !db
                    .items
                    .iter()
                    .any(|i| i.title().eq_ignore_ascii_case(title) || i.evidence == evidence)
            {
                let mut item = Item::new(&format!("scan-{}", nonce()), title, evidence.into());
                item.focus = task["check"].as_str().context("missing method")?.into();
                item.project_goal = Some(goal);
                item.publish_to = c.auto_pr.clone();
                db.items.insert(0, item);
            }
        }
        Ok(None) => {}
        Err(e) => {
            db.discovery_error = e.to_string();
            eprintln!("Discovery: {e:#}");
        }
    }
    c.save(&db)
}

fn investigate(c: &Config, d: &Shared, item: &mut Item, base: &str) -> Result<()> {
    let repo = &c.repo;
    if item.project_goal.is_none() {
        item.project_goal = Some(Work::load(c)?.goal);
    }
    let goal = item.project_goal.clone().unwrap_or_default();
    if item.focus == "auto" {
        progress(
            c,
            d,
            item.id(),
            item.title(),
            "selecting checks",
            agents::SONNET,
        )?;
        let dir = git::checkout(repo, base)?;
        item.focus = agents::classify(
            dir.path(),
            &c.available,
            &goal,
            item.title(),
            &item.evidence,
        )?;
    }
    let policy = item.policy()?;
    ensure!(
        c.available.contains(&policy.focus),
        "This task requires a project policy that is no longer available"
    );
    if item.stage == Stage::Apply {
        ensure!(item.base == base, "Target changed. Rechecking the patch.");
        progress(c, d, item.id(), item.title(), "apply", "")?;
        item.commit = git::apply(
            repo,
            &c.branch,
            base,
            &item.patch,
            &item.source,
            item.title(),
            &policy,
            item.resolution.as_ref(),
        )?;
        item.stage = Stage::Applied;
        return Ok(());
    }
    if item.reconciling.is_some() {
        return reconcile::run(c, d, item, base, &policy);
    }
    if item.stage == Stage::Queued {
        let retry = !item.failure.is_empty() || !item.patch.is_empty();
        if item.check_input_at.is_none() {
            progress(
                c,
                d,
                item.id(),
                item.title(),
                if retry { "repair" } else { "execute" },
                agents::SONNET,
            )?;
        }
        let started_from = item
            .pending
            .as_ref()
            .map_or_else(|| base.to_owned(), |t| t.base.clone());
        let (output, dir) = match t3::execute(c, d, item, base, &policy, None) {
            Ok(Some(result)) => result,
            Ok(None) => return Ok(()),
            Err(e) => {
                item.stage = Stage::Blocked;
                return Err(e);
            }
        };
        let result = agents::execution(output)?;
        let (patch, files) = git::diff(&dir, &started_from, &policy)?;
        item.report(
            "execute",
            agents::SONNET,
            result["summary"].as_str().unwrap(),
        );
        item.order["brief"] = result["brief"].clone();
        if result["status"] == "clear" {
            ensure!(
                patch.is_empty() && item.patch.is_empty(),
                "Could not confirm that a prior fix is unnecessary. Review the findings."
            );
            item.stage = Stage::Clear;
            return Ok(());
        }
        ensure!(!patch.is_empty(), "Worker left no changes for review");
        ensure!(
            patch.len() <= 480 * 1024,
            "Patch too large for complete review"
        );
        item.adapted |= retry;
        item.patch = patch;
        item.files = files;
        item.base = started_from;
    }
    item.resolution = None;
    progress(c, d, item.id(), item.title(), "testing", "")?;
    item.order.as_object_mut().unwrap().remove("measurement");
    let (tree, files, measurement) = git::tested_tree(repo, base, &item.patch, &policy)?;
    item.files = files;
    if policy.focus != "validation" {
        item.order["measurement"] = json!(measurement);
        item.report("verification", "Stoke", &measurement);
    }
    progress(c, d, item.id(), item.title(), "review", agents::CLAUDE)?;
    let dir = git::checkout(repo, base)?;
    let review_context = json!({"project_goal":goal,"finding":item.evidence,"prior_failure":item.failure,"worker_evidence":item.order["brief"]});
    let reason = agents::review(
        dir.path(),
        item.title(),
        &review_context.to_string(),
        &item.patch,
        &policy,
        &measurement,
    )?;
    item.report("review", agents::CLAUDE, &reason);
    item.stage = Stage::Ready;
    item.base = base.into();
    publish::approve(c, item, tree);
    item.failure.clear();
    item.attempts = 0;
    Ok(())
}

fn advance(c: &Config, d: &Shared, mut item: Item, base: &str) -> Result<()> {
    if item.source.is_empty() {
        item.source = digest(item.id());
    }
    let applying = item.stage == Stage::Apply;
    let was_waiting = item.check_input_at.is_some();
    let result = investigate(c, d, &mut item, base);
    if result.is_err() || item.pending.is_none() {
        item.check_input_at = None;
    }
    if let Err(err) = result {
        item.failure = format!("{err:#}").chars().take(1000).collect();
        eprintln!("{} {} {}", Utc::now(), item.id(), item.failure);
        let msg = item.failure.clone();
        item.report("check", "Stoke", &msg);
        // Never retry a landing automatically. Recheck and request a new click.
        if applying {
            if let Some(commit) = git::landed(&c.repo, base, &item.source)? {
                item.stage = Stage::Applied;
                item.commit = commit;
            } else if msg.contains("local changes") || msg.contains("changed") {
                item.stage = Stage::Checking;
            } else {
                item.stage = Stage::Blocked;
            }
        } else if item.stage != Stage::Blocked {
            item.attempts += 1;
            item.stage = if item.attempts >= 3 {
                Stage::Blocked
            } else {
                Stage::Queued
            };
        }
    }
    if !was_waiting || item.check_input_at.is_none() {
        item.revision += 1;
        item.order["at"] = json!(Utc::now());
    }
    let mut db = d.lock().unwrap();
    let index = db
        .items
        .iter()
        .position(|i| i.id() == item.id())
        .context("job disappeared")?;
    db.items[index] = item;
    db.active = None;
    c.save(&db)
}

pub fn tick(c: &Config, d: &Shared) -> Result<()> {
    let base = git::head(&c.repo, &c.branch)?;
    let job = {
        let mut db = d.lock().unwrap();
        let mut changed = reports::collect(c, &mut db)?;
        for i in &mut db.items {
            if matches!(i.stage, Stage::Ready | Stage::Apply) && i.base != base {
                if let Some(commit) = git::landed(&c.repo, &base, &i.source)? {
                    i.commit = commit;
                    i.stage = Stage::Applied;
                } else {
                    i.resolution = None;
                    i.stage = Stage::Checking;
                }
                i.revision += 1;
                changed = true;
            }
        }
        let paused = Work::load(c)?.paused;
        if !paused
            && let Some(i) = db
                .items
                .iter()
                .find(|i| publish::due(c, i, Utc::now()))
                .cloned()
        {
            if changed {
                c.save(&db)?;
            }
            drop(db);
            return publish::process(c, d, i);
        }
        if !paused && Utc::now() >= db.next_overlap_check {
            db.next_overlap_check = Utc::now() + chrono::Duration::seconds(45);
            changed |= reconcile::schedule(c, &mut db, &base);
        }
        if changed {
            c.save(&db)?;
        }
        let now = Utc::now();
        let pending = next_job(&db, paused, now).cloned();
        if pending.is_none() && (paused || now < db.next) {
            return Ok(());
        }
        pending
    };
    match job {
        Some(item) => advance(c, d, item, &base),
        None => discover(c, d, &base),
    }
}

// A parked turn keeps its thread and run ID. Check it briefly between jobs,
// without putting it ahead of queued work or an overdue discovery scan.
fn next_job(db: &Db, paused: bool, now: DateTime<Utc>) -> Option<&Item> {
    [Stage::Apply, Stage::Queued, Stage::Checking]
        .into_iter()
        .filter(|stage| !paused || *stage == Stage::Apply)
        .find_map(|stage| {
            db.items
                .iter()
                .rev()
                .find(|i| i.stage == stage && i.check_input_at.is_none())
        })
        .or_else(|| {
            if paused || now >= db.next {
                return None;
            }
            db.items
                .iter()
                .filter(|i| {
                    i.stage == Stage::Queued && i.check_input_at.is_some_and(|at| at <= now)
                })
                .min_by_key(|i| i.check_input_at)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parked_approvals_yield_to_work_and_discovery() {
        let now = Utc::now();
        let mut parked = Item::new("waiting", "waiting", String::new());
        parked.check_input_at = Some(now);
        let mut db = Db {
            next: now + chrono::Duration::minutes(5),
            items: vec![parked],
            ..Default::default()
        };
        assert!(next_job(&db, false, now - chrono::Duration::seconds(1)).is_none());
        assert!(next_job(&db, true, now).is_none());
        assert_eq!(next_job(&db, false, now).unwrap().id(), "waiting");
        db.next = now;
        assert!(next_job(&db, false, now).is_none());
        db.items.insert(0, Item::new("new", "new", String::new()));
        assert_eq!(next_job(&db, false, now).unwrap().id(), "new");
        db.items[0].stage = Stage::Checking;
        assert_eq!(next_job(&db, false, now).unwrap().id(), "new");
        db.items[0].stage = Stage::Apply;
        assert_eq!(next_job(&db, true, now).unwrap().id(), "new");
    }
}
