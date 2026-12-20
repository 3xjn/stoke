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

// T3 creates its own worktree at this exact SHA. Keep the user's HEAD,
// index, FETCH_HEAD and remote-tracking branches independent of the worker.
pub(crate) fn target(c: &Config) -> Result<String> {
    if !c.auto_merge {
        return git::head(&c.repo, &c.branch);
    }
    let (_, url) = publish::destination(c)?;
    ensure!(
        git::git(&c.repo, &["ls-remote", "--get-url", &url])?.trim() == url,
        "Unexpected Git URL rewrite"
    );
    fetch_target(&c.repo, &url, &c.branch)
}

fn fetch_target(repo: &Path, url: &str, branch: &str) -> Result<String> {
    let reference = format!("refs/heads/{branch}");
    git::git(repo, &["check-ref-format", &reference])?;
    let private = format!("refs/stoke/base/{branch}");
    publish::call(
        repo,
        "git",
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
            url,
            &format!("+{reference}:{private}"),
        ],
        "",
        "Fetching the project branch",
    )?;
    Ok(git::git(
        repo,
        &["rev-parse", "--verify", &format!("{private}^{{commit}}")],
    )?
    .trim()
    .into())
}

pub fn scout(c: &Config, d: &Shared) -> Result<()> {
    if d.lock().unwrap().next > Utc::now() || Work::load(c)?.paused {
        return Ok(());
    }
    let base = target(c)?;
    discover_with(c, d, &base, |prior, goal, google| {
        let dir = git::checkout(&c.repo, &base)?;
        agents::discover(dir.path(), prior, google, goal, &c.available)
    })
}

// Send only blocked investigations to discovery. Approvals, failed publications,
// user rejections and work already waiting on a prerequisite stay independent.
fn recovery_candidate(c: &Config, db: &Db, i: &Item, base: &str) -> Option<V> {
    if i.report_checkpoint.is_some() {
        return None;
    }
    if i.stage != Stage::Blocked
        || i.pending.is_some()
        || i.publication.is_some()
        || i.reconciling.is_some()
        || i.resolution.is_some()
        || i.order["pullRequest"].is_object()
        || !i.order["report"]["unblocks"].is_null()
        || i.order["reports"]
            .as_array()?
            .last()
            .is_some_and(|r| r["skill"] == "scope")
        || i.publish_to != c.auto_pr
        || i.order["recoveryBase"] == base
        || i.order["recoveryCount"].as_u64().unwrap_or(0) >= 2
    {
        return None;
    }
    let scope = i.order["scopeBlocked"] == true && i.patch.is_empty();
    let review = !i.patch.is_empty()
        && (i
            .failure
            .starts_with("Independent review returned invalid evidence (")
            || matches!(
                i.failure.as_str(),
                "Independent review omitted clear supporting evidence"
                    | "Could not confirm that a prior fix is unnecessary. Review the findings."
            ));
    if i.order["adoptedCommits"].is_array() || (!scope && !review) {
        return None;
    }
    let mut can_prepare = scope && c.available.iter().any(|k| k == "feature");
    for child in &db.items {
        let link = &child.order["report"]["unblocks"];
        if link["id"] == i.id() {
            can_prepare = false;
            if link["revision"] == i.revision {
                return None;
            }
        }
    }
    let key = digest(&format!("{}:{}:{base}", i.id(), i.revision));
    Some(json!({"recovery_key":&key[..24],"title":i.title(),
        "evidence":i.evidence.chars().take(1500).collect::<String>(),
        "blocker":i.failure,"can_prepare":can_prepare}))
}

fn recover(c: &Config, db: &mut Db, base: &str, offered: &[V], task: &V) {
    let key = &task["recovery_key"];
    if !offered.iter().any(|v| &v["recovery_key"] == key) {
        return;
    }
    let Some((idx, current)) = db.items.iter().enumerate().find_map(|(idx, i)| {
        let candidate = recovery_candidate(c, db, i, base)?;
        (&candidate["recovery_key"] == key).then_some((idx, candidate))
    }) else {
        return;
    };
    let evidence = task["evidence"].as_str().unwrap_or_default();
    if task["action"] == "retry" {
        let i = &mut db.items[idx];
        if i.patch.is_empty() {
            i.restart_scope();
            i.stage = Stage::Queued;
        } else {
            i.stage = Stage::Checking;
        }
        i.attempts = 0;
        i.revision += 1;
        i.order["at"] = json!(Utc::now());
        i.order["recoveryBase"] = base.into();
        i.order["recoveryCount"] = (i.order["recoveryCount"].as_u64().unwrap_or(0) + 1).into();
        i.report("recheck", "Stoke", evidence);
        i.failure =
            format!("Recheck against the current branch. Investigator evidence: {evidence}");
    } else if task["action"] == "prepare"
        && current["can_prepare"] == true
        && task["check"] == "feature"
    {
        let title = task["title"].as_str().unwrap_or_default();
        if db
            .items
            .iter()
            .any(|i| i.title().eq_ignore_ascii_case(title) || i.evidence == evidence)
        {
            return;
        }
        let parent = &mut db.items[idx];
        let id = format!("scan-{}", nonce());
        let mut child = Item::new(&id, title, evidence.into());
        child.focus = "feature".into();
        child.publish_to = c.auto_pr.clone();
        child.order["report"] = json!({"id":id,"focus":"feature","title":title,
            "evidence":evidence,"files":[],"created_at":child.order["at"],
            "unblocks":{"id":parent.id(),"revision":parent.revision}});
        parent.report(
            "prerequisite",
            "Stoke",
            &format!("Queued {title}. This task resumes after it lands."),
        );
        db.items.insert(0, child);
    }
}

fn discover_with(
    c: &Config,
    d: &Shared,
    base: &str,
    scan: impl Fn(&str, &str, bool) -> Result<Option<V>>,
) -> Result<()> {
    let activity = |model: &str| {
        json!({
            "id":"schedule","title":"Looking for new work","stage":"schedule","model":model
        })
    };
    // A blocker may name a tool present only in the owner's unpublished branch.
    // Avoid commissioning a second copy. Never send local-only paths to discovery.
    let unpublished = if c.auto_merge {
        git::git(
            &c.repo,
            &[
                "diff",
                "--name-only",
                "-z",
                "--diff-filter=A",
                "--no-renames",
                base,
                "HEAD",
                "--",
            ],
        )?
    } else {
        String::new()
    };
    let (prior, goal, offered) = {
        let mut db = d.lock().unwrap();
        let work = Work::load(c)?;
        if work.paused
            || db.scouting.is_some()
            || db.next > Utc::now()
            || c.state.join("drain").exists()
        {
            return Ok(());
        }
        // Reserve the next time before calling a provider. A restart won't repeat this scan.
        db.next = Utc::now() + chrono::Duration::minutes(c.minutes);
        db.scans += 1;
        db.discovery_error.clear();
        c.save(&db)?;
        db.scouting = Some(activity(if c.gemini_discovery {
            agents::GEMINI
        } else {
            agents::SONNET
        }));
        let mut prior = db
            .items
            .iter()
            .take(100)
            .map(|i| format!("{} {}", i.title(), i.order["brief"]["issue"]))
            .collect::<Vec<_>>()
            .join("\n");
        let mut offered: Vec<_> = db
            .items
            .iter()
            .filter(|i| {
                i.stage == Stage::Blocked
                    && !unpublished
                        .split_terminator('\0')
                        .any(|path| i.failure.contains(path) || i.evidence.contains(path))
            })
            .filter_map(|i| recovery_candidate(c, &db, i, base))
            .collect();
        if !offered.is_empty() {
            let offset = ((db.scans - 1) as usize * 6) % offered.len();
            offered.rotate_left(offset);
            offered.truncate(6);
            for v in &offered {
                prior.push('\n');
                prior.push_str(&v.to_string());
            }
        }
        (prior, work.goal, offered)
    };
    let current = || -> Result<bool> {
        let work = Work::load(c)?;
        Ok(!work.paused && work.goal == goal && !c.state.join("drain").try_exists()?)
    };
    let result = match scan(&prior, &goal, c.gemini_discovery) {
        Err(e) if c.gemini_discovery && current().unwrap_or(false) => {
            eprintln!("Gemini discovery unavailable: {e}. Trying Sonnet.");
            d.lock().unwrap().scouting = Some(activity(agents::SONNET));
            scan(&prior, &goal, false)
        }
        v => v,
    };
    let mut db = d.lock().unwrap();
    db.scouting = None;
    if !current()? {
        return Ok(());
    }
    match result {
        Ok(Some(task)) => {
            let title = task["title"].as_str().context("missing scan title")?;
            let evidence = task["evidence"].as_str().context("missing scan evidence")?;
            // Cards and worker updates can arrive during the scan. Merge against live state.
            reports::collect(c, &mut db)?;
            if matches!(task["action"].as_str(), Some("retry" | "prepare")) {
                recover(c, &mut db, base, &offered, &task);
            } else if !db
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
    if policy.focus == "feature" && item.acceptance.is_empty() {
        ensure!(
            (item.stage == Stage::Queued
                || (item.stage == Stage::Checking && item.order["adoptedCommits"].is_array()))
                && item.pending.is_none(),
            "Missing original feature criteria"
        );
        progress(
            c,
            d,
            item.id(),
            item.title(),
            "selecting checks",
            agents::SONNET,
        )?;
        let dir = git::checkout(repo, base)?;
        item.acceptance = agents::plan(dir.path(), item.title(), &item.evidence)?;
        item.report("acceptance", agents::SONNET, &item.acceptance.join("\n"));
    }
    if item.stage == Stage::Apply {
        ensure!(
            !c.auto_merge,
            "Local Apply is disabled for GitHub merge projects"
        );
        ensure!(item.scope_verified(), "Task or patch changed after review");
        ensure!(
            item.approved_base() == base,
            "Target changed. Rechecking the patch."
        );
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
        let candidate = if let Some(saved) = item.report_checkpoint.clone() {
            saved
        } else {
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
            agents::execution_scope(&output)?;
            let (patch, files) = git::diff(&dir, &started_from, &policy)?;
            ensure!(
                patch.len() <= 480 * 1024,
                "Patch too large for complete review"
            );
            checkpoint::Candidate::new(item, output, started_from, patch, files, vec![])
        };
        let checkpoint::Candidate {
            result,
            started_from,
            patch,
            files,
            ..
        } = checkpoint::validate(c, d, item, candidate, agents::correct_evidence)?;
        item.report(
            "execute",
            agents::SONNET,
            result["summary"].as_str().unwrap(),
        );
        item.order["scopeEvidence"] = result["scope_evidence"].clone();
        item.order["brief"] = result["brief"].clone();
        if policy.focus == "feature" {
            item.order["acceptanceEvidence"] = result["acceptance_evidence"].clone();
        }
        if result["status"] == "clear" {
            ensure!(
                patch.is_empty() && item.patch.is_empty(),
                "Could not confirm that a prior fix is unnecessary. Review the findings."
            );
            item.stage = Stage::Clear;
            return Ok(());
        }
        ensure!(!patch.is_empty(), "Worker left no changes for review");
        if item.order["report"]["benchmarkOnly"] == true {
            ensure!(
                files.len() == 1 && git::is_generator(&files[0]),
                "This prerequisite may only add one independent benchmark generator."
            );
        }
        item.adapted |= retry;
        item.patch = patch;
        item.files = files;
        item.base = started_from;
        item.reviewed_scope.clear();
        item.stage = Stage::Checking;
        checkpoint::save(c, d, item)?;
    }
    item.resolution = None;
    progress(c, d, item.id(), item.title(), "testing", "")?;
    item.order.as_object_mut().unwrap().remove("measurement");
    if c.auto_merge && item.base != base {
        // Reconstruct a clean three-way result in isolation. Conflicts fall
        // through to the bounded T3 repair path, never a partial application.
        let tmp = git::checkout(repo, base)?;
        if git::run(
            tmp.path(),
            None,
            &["apply", "--3way", "--index", "-"],
            &item.patch,
        )
        .is_ok()
        {
            let (patch, paths) = git::diff(tmp.path(), base, &policy)?;
            ensure!(
                !patch.is_empty() && paths == item.files,
                "Rebased patch changed scope or is already present"
            );
            item.patch = patch;
            item.adapted = true;
        }
    }
    let (tree, files, measurement) = git::tested_tree(repo, base, &item.patch, &policy)?;
    item.files = files;
    if policy.focus != "validation" {
        item.order["measurement"] = json!(measurement);
        item.report("verification", "Stoke", &measurement);
    }
    progress(c, d, item.id(), item.title(), "review", agents::CLAUDE)?;
    let dir = git::checkout(repo, base)?;
    if item.order["adoptedCommits"].is_array() {
        let evidence = agents::assess_adoption(dir.path(), item, &measurement)?;
        item.order["acceptanceEvidence"] = evidence;
    }
    let mut review_context = item.review_context();
    review_context["project_goal"] = goal.into();
    review_context["prior_failure"] = item.failure.clone().into();
    let reason = agents::review(
        dir.path(),
        item.title(),
        &item.evidence,
        &review_context.to_string(),
        &item.patch,
        &policy,
        &measurement,
    )?;
    item.report("review", agents::CLAUDE, &reason);
    item.stage = Stage::Ready;
    item.base = base.into();
    item.reviewed_scope = item.scope_key();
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
    let result_ok = result.is_ok();
    if result.is_err() || item.pending.is_none() {
        item.check_input_at = None;
    }
    if let Err(err) = result {
        item.failure = format!("{err:#}").chars().take(1000).collect();
        eprintln!("{} {} {}", Utc::now(), item.id(), item.failure);
        let msg = item.failure.clone();
        item.report("check", "Stoke", &msg);
        // Never retry a landing automatically. Recheck and request a new click.
        if let Some(saved) = &item.report_checkpoint {
            item.stage = if saved.attempts >= 2 || item.stage == Stage::Blocked {
                Stage::Blocked
            } else {
                Stage::Queued
            };
        } else if item.order["adoptedCommits"].is_array() && !applying {
            // A failed adoption retains the exact selection for recheck or amendment.
            item.stage = Stage::Blocked;
        } else if err.is::<agents::CoverageGap>() && !applying && item.reconciling.is_none() {
            let eligible = matches!(item.focus.as_str(), "performance" | "auto");
            item.block_scope(&msg);
            item.order["needsBenchmark"] = eligible.into();
        } else if err.is::<agents::ScopeBlock>() {
            item.block_scope(&msg);
        } else if applying {
            if let Some(commit) = git::landed(&c.repo, base, &item.source)? {
                item.stage = Stage::Applied;
                item.commit = commit;
            } else if msg.contains("local changes") || msg.contains("changed") {
                item.stage = Stage::Checking;
            } else {
                item.stage = Stage::Blocked;
            }
        } else if err.is::<validation::NoGain>()
            && item.focus == "performance"
            && item.reconciling.is_none()
        {
            item.archive_experiment();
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
    if applying && item.stage == Stage::Applied && result_ok {
        advance_approvals(&mut db, base, &item);
    }
    item.apply_tip = None;
    db.items[index] = item;
    db.active = None;
    c.save(&db)
}

// Only follow the exact commit we just tested and landed. Unrelated HEAD
// changes and overlapping paths still require a fresh review and click.
fn advance_approvals(db: &mut Db, base: &str, landed: &Item) {
    for next in &mut db.items {
        if next.stage == Stage::Apply
            && next.id() != landed.id()
            && next.approved_base() == base
            && next.scope_verified()
            && next.resolution.is_none()
            && !next.files.is_empty()
            && !landed.files.is_empty()
            && !next
                .files
                .iter()
                .any(|a| landed.files.iter().any(|b| a.eq_ignore_ascii_case(b)))
        {
            next.apply_tip = Some(landed.commit.clone());
        }
    }
}

pub fn tick(c: &Config, d: &Shared) -> Result<()> {
    if c.auto_merge {
        let mut db = d.lock().unwrap();
        if reports::collect(c, &mut db)? {
            c.save(&db)?;
        }
        let now = Utc::now();
        // Give a newly opened PR its first merge check before launching
        // another long task against a tip that is about to change.
        let settling = db.items.iter().any(|i| publish::settling(c, i));
        if Work::load(c)?.paused
            || ((settling || next_job(&db, false, now).is_none())
                && !db.items.iter().any(|i| publish::due(c, i, now)))
        {
            return Ok(());
        }
    }
    let base = target(c)?;
    let job = {
        let mut db = d.lock().unwrap();
        let mut changed = reports::collect(c, &mut db)?;
        for i in &mut db.items {
            if matches!(i.stage, Stage::Ready | Stage::Apply)
                && !publish::pending(c, i)
                && (i.approved_base() != base || !i.scope_verified())
            {
                if let Some(commit) = git::landed(&c.repo, &base, &i.source)? {
                    i.commit = commit;
                    i.stage = Stage::Applied;
                } else {
                    i.resolution = None;
                    i.publication = None;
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
        if !c.auto_merge && !paused && Utc::now() >= db.next_overlap_check {
            db.next_overlap_check = Utc::now() + chrono::Duration::seconds(45);
            changed |= reconcile::schedule(c, &mut db, &base);
        }
        let pending = next_job(&db, paused, Utc::now());
        let job = pending.map(|index| {
            let stage = db.items[index].stage.clone();
            if stage != Stage::Apply {
                db.recheck_next = stage != Stage::Checking;
                changed = true;
            }
            let item = &mut db.items[index];
            if item.stage == Stage::Queued {
                item.order["started"] = true.into();
                item.order.as_object_mut().unwrap().remove("priority");
                changed = true;
            }
            item.clone()
        });
        if changed {
            c.save(&db)?;
        }
        job
    };
    if let Some(item) = job {
        advance(c, d, item, &base)?;
    }
    Ok(())
}

// User overrides come first. Alternate rechecks with ordinary work, even
// across restarts, so neither a stream of new cards nor stale fixes can starve the other.
pub fn queue(db: &Db, paused: bool, now: DateTime<Utc>) -> Vec<usize> {
    let mut orders = Vec::new();
    let mut checks = Vec::new();
    let mut work = Vec::new();
    for (idx, i) in db.items.iter().enumerate().rev() {
        if db.active.as_ref().is_some_and(|a| a["id"] == i.id()) {
            continue;
        }
        let at = i
            .check_input_at
            .or_else(|| i.order["at"].as_str()?.parse::<DateTime<Utc>>().ok());
        match i.stage {
            Stage::Apply => orders.push((0, at, idx)),
            _ if paused => continue,
            Stage::Checking => checks.push((at, idx)),
            Stage::Queued if i.check_input_at.is_some_and(|t| t > now) => continue,
            Stage::Queued if i.order["priority"] == true => orders.push((1, at, idx)),
            Stage::Queued => {
                let rank = if i.check_input_at.is_some() {
                    2
                } else if i.order["started"] == true
                    || i.pending.is_some()
                    || i.reconciling.is_some()
                {
                    0
                } else if i.id().starts_with("scan-") {
                    3
                } else {
                    1
                };
                work.push((rank, at, idx))
            }
            _ => {}
        }
    }
    orders.sort_by_key(|(r, t, _)| (*r, *t));
    work.sort_by_key(|(r, t, _)| (*r, *t));
    checks.sort_by_key(|(t, _)| *t);
    let mut result: Vec<_> = orders.into_iter().map(|(_, _, idx)| idx).collect();
    let mut work = work.into_iter().map(|(_, _, idx)| idx);
    let mut checks = checks.into_iter().map(|(_, idx)| idx);
    while work.len() + checks.len() > 0 {
        if db.recheck_next {
            result.extend(checks.next());
            result.extend(work.next());
        } else {
            result.extend(work.next());
            result.extend(checks.next());
        }
    }
    result
}

fn next_job(db: &Db, paused: bool, now: DateTime<Utc>) -> Option<usize> {
    queue(db, paused, now).first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_recovery_is_revision_bound_and_cannot_replace_the_task() -> Result<()> {
        let c: Config = serde_json::from_value(json!({
            "name":"test","repository":"demo","repo":".","branch":"main",
            "state":".","minutes":30,"port":4021,"available":["project","feature"]
        }))?;
        let mut parent = Item::new("original", "Original request", "original evidence".into());
        parent.block_scope("Missing fixture");
        let mut db = Db {
            items: vec![parent],
            ..Default::default()
        };
        let offer = recovery_candidate(&c, &db, &db.items[0], "A").unwrap();
        let retry = json!({"action":"retry","recovery_key":offer["recovery_key"],
            "title":"Replacement","evidence":"A new fixture covers the missing behavior."});
        recover(&c, &mut db, "A", &[], &retry);
        assert_eq!(db.items[0].stage, Stage::Blocked);
        let offered = [offer];
        let mut stale = db.clone();
        stale.items[0].revision += 1;
        recover(&c, &mut stale, "A", &offered, &retry);
        assert_eq!(stale.items[0].stage, Stage::Blocked);
        let mut setup = db.clone();
        let mut prepare = retry.clone();
        prepare["action"] = "prepare".into();
        prepare["check"] = "feature".into();
        recover(&c, &mut setup, "A", &offered, &prepare);
        recover(&c, &mut setup, "A", &offered, &retry);
        assert_eq!(setup.items.len(), 2);
        assert_eq!(setup.items[0].order["report"]["unblocks"]["id"], "original");
        assert_eq!(setup.items[1].stage, Stage::Blocked);
        setup.items[0].block_scope("another blocker");
        assert!(recovery_candidate(&c, &setup, &setup.items[0], "B").is_none());
        recover(&c, &mut db, "A", &offered, &retry);
        assert_eq!(db.items[0].stage, Stage::Queued);
        assert_eq!(db.items[0].title(), "Original request");
        assert_eq!(db.items[0].evidence, "original evidence");
        db.items[0].block_scope("Still missing");
        assert!(recovery_candidate(&c, &db, &db.items[0], "A").is_none());
        assert!(recovery_candidate(&c, &db, &db.items[0], "B").is_some());
        db.items[0].order["recoveryCount"] = 2.into();
        assert!(recovery_candidate(&c, &db, &db.items[0], "B").is_none());
        Ok(())
    }

    #[test]
    fn experiment_archive_preserves_evidence_and_revokes_approval() {
        let mut i = Item::new("id", "benchmark", "observed".into());
        i.focus = "performance".into();
        i.patch = "experiment".into();
        i.reviewed_scope = i.scope_key();
        i.failure = validation::LEGACY_NO_GAIN.into();
        i.order["brief"] = json!({"fix":"proposed"});
        i.archive_experiment();
        assert_eq!(i.stage, Stage::Archived);
        assert_eq!(i.order["experimentReason"], validation::LEGACY_NO_GAIN);
        assert_eq!(i.order["experimentArchived"], true);
        assert!(i.order["brief"].is_null() && !i.scope_verified());
        assert_eq!(i.patch, "experiment");
    }

    #[test]
    fn feature_review_is_bound_to_criteria_and_evidence() {
        let mut i = Item::new("feature", "add tool", "observed".into());
        i.focus = "feature".into();
        i.acceptance = vec!["Compare output".into()];
        i.order["acceptanceEvidence"] = json!(["Output matches"]);
        i.reviewed_scope = i.scope_key();
        assert!(i.scope_verified());
        i.order["acceptanceEvidence"] = json!(["Different"]);
        assert!(!i.scope_verified());
        i.reviewed_scope = i.scope_key();
        i.acceptance.clear();
        assert!(!i.scope_verified());
    }

    #[test]
    fn approved_batch_only_follows_our_own_disjoint_commits() -> Result<()> {
        let mut db = Db::default();
        for id in ["a", "b", "c", "A", "stale", "not-queued", "resolved"] {
            let mut i = Item::new(id, id, String::new());
            i.base = "original".into();
            i.stage = Stage::Apply;
            i.files = vec![id.into()];
            i.reviewed_scope = i.scope_key();
            db.items.push(i);
        }
        db.items[4].patch = "changed".into();
        db.items[5].stage = Stage::Ready;
        db.items[6].resolution = Some(Resolution::default());
        let mut first = db.items[0].clone();
        first.commit = "first".into();
        advance_approvals(&mut db, "original", &first);
        assert_eq!(db.items[1].approved_base(), "first");
        assert!(
            db.items[3..]
                .iter()
                .all(|i| i.approved_base() == "original")
        );
        let mut second = db.items[1].clone();
        second.commit = "second".into();
        advance_approvals(&mut db, "first", &second);
        assert_eq!(db.items[2].approved_base(), "second");
        assert!(db.items[2].scope_verified());
        let restored: Db = serde_json::from_slice(&serde_json::to_vec(&db)?)?;
        assert_eq!(restored.items[2].approved_base(), "original");
        Ok(())
    }

    #[test]
    fn remote_target_preserves_local_state_and_is_available_to_verification() -> Result<()> {
        use git::git;
        let remote = tempfile::tempdir()?;
        let local = tempfile::tempdir()?;
        for root in [remote.path(), local.path()] {
            git(root, &["init", "-q", "-b", "main"])?;
            git(root, &["config", "user.email", "test@example.invalid"])?;
            git(root, &["config", "user.name", "Test"])?;
            fs::write(
                root.join("file"),
                if root == local.path() {
                    "local"
                } else {
                    "upstream"
                },
            )?;
            git(root, &["add", "file"])?;
            git(root, &["commit", "-qm", "base"])?;
        }
        let dir = local.path();
        let before = git::head(dir, "main")?;
        fs::write(dir.join("file"), "staged")?;
        git(dir, &["add", "file"])?;
        fs::write(dir.join("file"), "unsaved")?;
        fs::write(dir.join(".git/FETCH_HEAD"), "keep")?;
        for n in 0..2 {
            let base = fetch_target(dir, remote.path().to_str().unwrap(), "main")?;
            assert_eq!(base, git::head(remote.path(), "main")?);
            let copy = git::checkout(dir, &base)?;
            assert_eq!(fs::read_to_string(copy.path().join("file"))?, "upstream");
            assert_eq!(git::head(dir, "main")?, before);
            assert_eq!(git(dir, &["show", ":file"])?, "staged");
            assert_eq!(fs::read_to_string(dir.join("file"))?, "unsaved");
            assert_eq!(fs::read_to_string(dir.join(".git/FETCH_HEAD"))?, "keep");
            git(
                remote.path(),
                &["commit", "--allow-empty", "-qm", &format!("next {n}")],
            )?;
        }
        assert!(fetch_target(dir, remote.path().to_str().unwrap(), "missing").is_err());
        Ok(())
    }

    #[test]
    fn parked_approvals_yield_to_work_but_not_an_independent_scan() {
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
        assert_eq!(db.items[next_job(&db, false, now).unwrap()].id(), "waiting");
        db.next = now;
        assert_eq!(next_job(&db, false, now), Some(0));
        db.items.insert(0, Item::new("new", "new", String::new()));
        assert_eq!(db.items[next_job(&db, false, now).unwrap()].id(), "new");
        db.items[0].stage = Stage::Checking;
        db.recheck_next = true;
        assert_eq!(db.items[next_job(&db, false, now).unwrap()].id(), "new");
        db.items[0].stage = Stage::Apply;
        assert_eq!(db.items[next_job(&db, true, now).unwrap()].id(), "new");
    }

    #[test]
    fn rechecks_share_slots_and_honor_explicit_priority() {
        let mut db = Db::default();
        for id in ["report-a", "check-a", "report-b", "check-b"] {
            let mut i = Item::new(id, id, String::new());
            i.order["at"] = json!(DateTime::from_timestamp(db.items.len() as i64, 0).unwrap());
            if id.starts_with("check") {
                i.stage = Stage::Checking
            }
            db.items.push(i);
        }
        assert_eq!(queue(&db, false, Utc::now()), [0, 1, 2, 3]);
        db.recheck_next = true;
        let mut db: Db = serde_json::from_slice(&serde_json::to_vec(&db).unwrap()).unwrap();
        assert_eq!(queue(&db, false, Utc::now()), [1, 0, 3, 2]);
        db.items[2].order["priority"] = true.into();
        assert_eq!(queue(&db, false, Utc::now()), [2, 1, 0, 3]);
        db.active = Some(json!({"id":"report-b"}));
        assert_eq!(queue(&db, false, Utc::now()), [1, 0, 3]);
        assert!(queue(&db, true, Utc::now()).is_empty());
    }

    #[test]
    fn submitted_work_is_fifo_and_can_be_prioritized() {
        let now = Utc::now();
        let mut db = Db::default();
        for id in ["scan-1", "report-1", "report-2", "scan-2"] {
            let mut item = Item::new(id, id, String::new());
            item.order["at"] = json!(now + chrono::Duration::minutes(db.items.len() as i64));
            db.items.push(item);
        }
        assert_eq!(next_job(&db, false, now), Some(1));
        db.items[3].order["priority"] = true.into();
        assert_eq!(next_job(&db, false, now), Some(3));
        assert!(next_job(&db, true, now).is_none());
        db.items[3].order["priority"] = false.into();
        db.items[1].stage = Stage::Ready;
        db.items[2].stage = Stage::Clear;
        assert_eq!(next_job(&db, false, now), Some(0));
    }

    #[test]
    fn investigator_merges_with_busy_worker_and_respects_schedule() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let c = Config {
            name: "test".into(),
            repo: tmp.path().into(),
            repository: "demo".into(),
            branch: "main".into(),
            state: tmp.path().into(),
            minutes: 30,
            port: 4030,
            gemini_discovery: false,
            auto_pr: None,
            auto_merge: false,
            t3_bridge: PathBuf::new(),
            available: settings::defaults(),
        };
        c.validate()?;
        let mut db = c.read()?;
        db.active = Some(json!({"id":"current"}));
        db.items
            .push(Item::new("manual", "submitted task", String::new()));
        db.next = Utc::now();
        let d = Arc::new(Mutex::new(db));
        let task = || {
            Ok(Some(
                json!({"title":"candidate","check":"project","evidence":"example"}),
            ))
        };
        discover_with(&c, &d, "base", |prior, _, _| {
            assert!(prior.contains("submitted task"));
            discover_with(&c, &d, "base", |_, _, _| panic!("overlapping discovery"))?;
            let mut db = d.lock().unwrap();
            assert_eq!(db.active.as_ref().unwrap()["id"], "current");
            assert!(db.scouting.is_some());
            db.items[0].stage = Stage::Ready;
            task()
        })?;
        assert!(d.lock().unwrap().scouting.is_none());
        let saved = c.read()?;
        assert_eq!(saved.active.unwrap()["id"], "current");
        assert_eq!(saved.items[1].stage, Stage::Ready);
        assert_eq!(saved.items[0].title(), "candidate");
        assert_eq!(saved.scans, 1);
        discover_with(&c, &d, "base", |_, _, _| panic!("early scan"))?;
        d.lock().unwrap().next = Utc::now();
        discover_with(&c, &d, "base", |_, _, _| task())?;
        assert_eq!(c.read()?.items.len(), 2);
        d.lock().unwrap().next = Utc::now();
        discover_with(&c, &d, "base", |_, _, _| {
            Work::update(&c, None, Some(true))?;
            Ok(Some(
                json!({"title":"stale","check":"project","evidence":"discard"}),
            ))
        })?;
        assert_eq!(c.read()?.items.len(), 2);
        d.lock().unwrap().next = Utc::now();
        discover_with(&c, &d, "base", |_, _, _| panic!("paused scan"))?;
        Ok(())
    }
}
