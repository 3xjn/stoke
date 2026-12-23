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
    db.set_active(json!({"id":id,"title":title,"stage":stage,"model":model}));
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
    // The investigator and dispatcher fetch into the same private Git ref.
    let lock = fs::File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(c.state.join("fetch.lock"))?;
    lock.lock()?;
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

const STALE_SCAN_HOURS: i64 = 4;

fn last_touched(item: &Item) -> Option<DateTime<Utc>> {
    let report_time = item.order["reports"].as_array().and_then(|reports| {
        reports
            .iter()
            .filter_map(|r| r["created_at"].as_str()?.parse::<DateTime<Utc>>().ok())
            .max()
    });
    let created = item.order["at"]
        .as_str()
        .and_then(|s| s.parse::<DateTime<Utc>>().ok());
    match (report_time, created) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

fn has_live_dependent(db: &Db, id: &str) -> bool {
    db.items.iter().any(|other| {
        other.id() != id
            && !matches!(other.stage, Stage::Applied | Stage::Archived | Stage::Clear)
            && (other.order["dependsOn"]
                .as_array()
                .is_some_and(|deps| deps.iter().any(|d| d == id))
                || other.order["report"]["unblocks"]["id"] == id)
    })
}

use std::collections::BTreeSet;

/// Generic stop words stripped when comparing card titles for duplicate detection.
const DUP_STOP_WORDS: &[&str] = &[
    "a", "an", "the", "to", "in", "on", "for", "of", "and", "or", "with", "by", "from", "via",
    "into", "when", "that", "so", "without", "as", "at", "is", "are", "not", "ignores", "missing",
    "wrong", "fails", "add", "support", "handle", "implement", "fix", "wire", "accept", "allow",
    "enable", "track", "expose", "back", "decode", "opt", "optin", "additive", "existing", "new",
    "all", "per", "only", "mode", "modes", "helper", "helpers", "backing", "semantics", "handling",
    "tracking", "forwarding", "register", "registers", "stateful", "bounded", "src", "lib",
    "runtime", "tests", "test",
];

fn title_tokens(title: &str) -> BTreeSet<String> {
    let normalized = title.to_ascii_lowercase().replace("opt-in", "optin");
    normalized
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .filter(|tok| tok.len() >= 2 && !DUP_STOP_WORDS.contains(tok))
        .map(str::to_owned)
        .collect()
}

fn nontest_files(files: &[String]) -> BTreeSet<String> {
    files
        .iter()
        .map(|f| f.replace('\\', "/").to_ascii_lowercase())
        .filter(|f| !f.starts_with("tests/") && !f.starts_with("test/"))
        .collect()
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> (usize, f64) {
    if a.is_empty() || b.is_empty() {
        return (0, 0.0);
    }
    let shared = a.intersection(b).count();
    let union = a.len() + b.len() - shared;
    (shared, shared as f64 / union as f64)
}

fn is_duplicate_pair(
    a_toks: &BTreeSet<String>,
    a_files: &BTreeSet<String>,
    b_toks: &BTreeSet<String>,
    b_files: &BTreeSet<String>,
) -> bool {
    let (shared, score) = jaccard(a_toks, b_toks);
    if shared < 2 {
        return false;
    }
    if !a_files.is_empty() && !b_files.is_empty() {
        !a_files.is_disjoint(b_files) && (score >= 0.65 || (shared >= 3 && score >= 0.60))
    } else {
        score >= 0.80
    }
}

fn is_urgent(i: &Item) -> bool {
    i.order["priority"] == true || probe::is_probe_card(i)
}

fn is_unattended_scan(db: &Db, item: &Item) -> bool {
    let id = item.id();
    id.starts_with("scan-")
        && item.order["manualCard"] != true
        && !wave::tracks(db, id)
        && db.active_for(id).is_none()
        && item.pending.is_none()
        && item.reconciling.is_none()
        && item.publication.is_none()
        && item.report_checkpoint.is_none()
        && item.check_input_at.is_none()
        && item.resolution.is_none()
        && !item.order["adoptedCommits"].is_array()
        && !item.order["pullRequest"].is_object()
        && !has_live_dependent(db, id)
}

fn duplicate_winner_rank(item: &Item, idx: usize) -> (u8, u8, u8, std::cmp::Reverse<DateTime<Utc>>, std::cmp::Reverse<usize>) {
    let stage_rank = match item.stage {
        Stage::Apply => 4,
        Stage::Ready => 3,
        Stage::Checking => 2,
        Stage::Queued => 1,
        _ => 0,
    };
    let non_scan = u8::from(!item.id().starts_with("scan-"));
    let has_patch = u8::from(!item.patch.is_empty());
    let at = item.order["at"]
        .as_str()
        .and_then(|s| s.parse::<DateTime<Utc>>().ok())
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    (
        stage_rank,
        non_scan,
        has_patch,
        std::cmp::Reverse(at),
        std::cmp::Reverse(idx),
    )
}

/// Automatically archive unattended auto-discovered `scan-*` cards that are
/// parked in `Blocked` and superseded either by an active roadmap or by newer
/// commits on the target branch after a grace period, or open `scan-*` cards
/// that clearly duplicate an already-applied or higher-ranked live card.
pub(crate) fn sweep_stale(
    c: &Config,
    db: &mut Db,
    base: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    let has_wave = db.wave.is_some();
    let cutoff = now - chrono::Duration::hours(STALE_SCAN_HOURS);
    let mut to_archive: Vec<(usize, String)> = Vec::new();
    for (idx, item) in db.items.iter().enumerate() {
        if item.stage != Stage::Blocked || !is_unattended_scan(db, item) {
            continue;
        }
        if has_wave {
            to_archive.push((
                idx,
                "Archived automatically: superseded by active roadmap.".into(),
            ));
        } else if let Some(tip) = base
            && !tip.is_empty()
            && !item.base.is_empty()
            && item.base != tip
            && recovery_candidate(c, db, item, tip).is_none()
            && last_touched(item).is_some_and(|t| t <= cutoff)
        {
            to_archive.push((
                idx,
                "Archived automatically: stale blocked scan superseded by newer commits.".into(),
            ));
        }
    }
    let meta: Vec<_> = db
        .items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            (
                title_tokens(item.title()),
                nontest_files(&item.files),
                duplicate_winner_rank(item, idx),
            )
        })
        .collect();
    let mut archived_reason: Vec<Option<String>> = vec![None; db.items.len()];
    for (idx, reason) in to_archive {
        archived_reason[idx] = Some(reason);
    }
    for idx in 0..db.items.len() {
        if archived_reason[idx].is_some()
            || !matches!(db.items[idx].stage, Stage::Queued | Stage::Checking)
            || !is_unattended_scan(db, &db.items[idx])
        {
            continue;
        }
        let (ref toks, ref files, rank) = meta[idx];
        let mut reason = None;
        for (other_idx, other) in db.items.iter().enumerate() {
            if other_idx == idx || archived_reason[other_idx].is_some() {
                continue;
            }
            let (ref other_toks, ref other_files, other_rank) = meta[other_idx];
            if other.stage == Stage::Applied
                && is_duplicate_pair(toks, files, other_toks, other_files)
            {
                reason = Some(format!(
                    "Archived automatically: duplicate of already-applied card {}.",
                    other.id()
                ));
                break;
            }
            if matches!(
                other.stage,
                Stage::Queued | Stage::Checking | Stage::Ready | Stage::Apply
            ) && other_rank > rank
                && is_duplicate_pair(toks, files, other_toks, other_files)
            {
                reason = Some(format!(
                    "Archived automatically: duplicate of live card {}.",
                    other.id()
                ));
                break;
            }
        }
        if reason.is_some() {
            archived_reason[idx] = reason;
        }
    }
    let mut changed = false;
    for (idx, maybe_reason) in archived_reason.into_iter().enumerate() {
        let Some(reason) = maybe_reason else {
            continue;
        };
        let item = &mut db.items[idx];
        item.stage = Stage::Archived;
        item.order["staleArchived"] = true.into();
        item.order["reason"] = reason.clone().into();
        item.revision += 1;
        item.report("stale", "Stoke", &reason);
        eprintln!("{} {} {reason}", now, item.id());
        changed = true;
    }
    changed
}

const DISCOVERY_BACKLOG_CAP: usize = 20;

fn open_backlog(db: &Db) -> usize {
    db.items
        .iter()
        .filter(|i| matches!(i.stage, Stage::Queued | Stage::Checking | Stage::Ready))
        .count()
}

pub fn scout(c: &Config, d: &Shared) -> Result<()> {
    let wave_active = d
        .lock()
        .unwrap()
        .wave
        .as_ref()
        .is_some_and(|w| !w.is_done());
    if wave_active {
        {
            let mut db = d.lock().unwrap();
            if sweep_stale(c, &mut db, None, Utc::now()) {
                c.save(&db)?;
            }
        }
        return wave::poll(c, d);
    }
    if !c.discovery {
        return Ok(());
    }
    let deferred = {
        let db = d.lock().unwrap();
        let now = Utc::now();
        let backlog = open_backlog(&db);
        let has_queued = next_job(&db, false, now).is_some();
        // When workers are spare and nothing is queued, refill promptly instead of waiting c.minutes.
        let need_refill = !has_queued && db.active.len() < c.workers;
        if backlog >= DISCOVERY_BACKLOG_CAP {
            true
        } else if need_refill {
            db.cooling_down(now)
                || (db.next > now && (db.next - now) <= chrono::Duration::minutes(2))
        } else {
            db.next > now || db.cooling_down(now)
        }
    };
    // New findings on a broken branch would only describe the breakage.
    if deferred || health::red(&d.lock().unwrap()) || Work::load(c)?.paused {
        return Ok(());
    }
    let base = target(c)?;
    {
        let mut db = d.lock().unwrap();
        if sweep_stale(c, &mut db, Some(&base), Utc::now()) {
            c.save(&db)?;
        }
    }
    discover_with(c, d, &base, |prior, blocked, goal, google| {
        let dir = git::checkout(&c.repo, &base)?;
        let Some(driver) = &c.game_benchmark else {
            return agents::discover(dir.path(), prior, blocked, google, goal, &c.available);
        };
        let mut available = c.available.clone();
        let profile = match game::profile(driver, dir.path()) {
            Ok(profile) => profile,
            Err(e) => {
                eprintln!("Game profile unavailable: {e:#}");
                available.retain(|k| k != "performance");
                if available.is_empty() {
                    return Err(e);
                }
                return agents::discover(dir.path(), prior, blocked, google, goal, &available);
            }
        };
        let input = format!(
            "{goal}\nFor new speedups cite an exact measured function name from this profile in evidence and isolate compiler cost from engine calls. Skip speculative changes. Profile data: {profile}"
        );
        let mut tasks = agents::discover(dir.path(), prior, blocked, google, &input, &available)?;
        tasks.retain(|task| game::supported(task, &profile));
        Ok(tasks)
    })
}

// Send only blocked investigations to discovery. Approvals, failed publications,
// user rejections and work already waiting on a prerequisite stay independent.
fn recovery_candidate(c: &Config, db: &Db, i: &Item, base: &str) -> Option<V> {
    let can_prepare = recovery::can_investigate(c, db, i)?;
    if i.order["recoveryBase"] == base || i.order["recoveryCount"].as_u64().unwrap_or(0) >= 2 {
        return None;
    }
    let scope = i.order["scopeBlocked"] == true && i.patch.is_empty();
    let review = !i.patch.is_empty()
        && (agents::incomplete_review(&i.failure)
            || i.failure
                == "Could not confirm that a prior fix is unnecessary. Review the findings.");
    if !scope && !review {
        return None;
    }
    let can_prepare = can_prepare && scope && c.available.iter().any(|k| k == "feature");
    let key = digest(&format!("{}:{}:{base}", i.id(), i.revision));
    Some(json!({"recovery_key":&key[..24],"title":i.title(),
        "evidence":i.evidence.chars().take(1500).collect::<String>(),
        "blocker":i.failure,"can_prepare":can_prepare,
        "prerequisite":recovery::prerequisite(db, i)}))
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
    scan: impl Fn(&str, &[V], &str, bool) -> Result<Vec<V>>,
) -> Result<()> {
    let activity = |model: &str| {
        json!({
            "id":"schedule","title":"Looking for new work","stage":"schedule","model":model,"startedAt":Utc::now()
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
        let now = Utc::now();
        let has_queued = next_job(&db, false, now).is_some();
        let refill_cooldown = !has_queued && db.active.len() < c.workers;
        let waiting = if open_backlog(&db) >= DISCOVERY_BACKLOG_CAP {
            true
        } else if refill_cooldown {
            // Allow immediate refill once a completed wave leaves db.next stale,
            // while still honoring a short cooldown set by a recent refill scan.
            db.next > now && (db.next - now) <= chrono::Duration::minutes(2)
        } else {
            db.next > now
        };
        if work.paused || db.scouting.is_some() || waiting || c.state.join("drain").exists() {
            return Ok(());
        }
        // Reserve the next time before calling a provider. A restart won't repeat this scan.
        let interval = if refill_cooldown {
            c.minutes.min(2)
        } else {
            c.minutes
        };
        db.next = now + chrono::Duration::minutes(interval);
        db.scans += 1;
        db.discovery_error.clear();
        c.save(&db)?;
        db.scouting = Some(activity(agents::GEMINI));
        let prior = db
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
        }
        (prior, work.goal, offered)
    };
    let current = || -> Result<bool> {
        let work = Work::load(c)?;
        Ok(!work.paused && work.goal == goal && !c.state.join("drain").try_exists()?)
    };
    let result = scan(&prior, &offered, &goal, true);
    let mut db = d.lock().unwrap();
    db.scouting = None;
    if !current()? {
        // A drain, pause or goal change discards the in-flight answer. Preserve
        // the wakeup for the missed prerequisites without replaying any edits.
        let interrupted = db.scans;
        let mut retry = false;
        for item in &mut db.items {
            if item.stage == Stage::Blocked && item.order["requestedScan"] == interrupted {
                // Another pause may interrupt the replacement scan too.
                item.order["requestedScan"] = (interrupted + 1).into();
                retry = true;
            }
        }
        if retry {
            db.next = Utc::now();
            c.save(&db)?;
        }
        return Ok(());
    }
    match result {
        Ok(tasks) => {
            // Cards and worker updates can arrive during the scan. Merge against live state.
            reports::collect(c, &mut db)?;
            let recovering = tasks
                .iter()
                .any(|t| matches!(t["action"].as_str(), Some("retry" | "prepare")));
            for task in tasks {
                let title = task["title"].as_str().context("missing scan title")?;
                let evidence = task["evidence"].as_str().context("missing scan evidence")?;
                let cand_toks = title_tokens(title);
                let empty_files = BTreeSet::new();
                if matches!(task["action"].as_str(), Some("retry" | "prepare")) {
                    recover(c, &mut db, base, &offered, &task);
                } else if !recovering
                    && !(goal.trim().is_empty() && task["check"] == "feature")
                    && !db.items.iter().any(|i| {
                        i.title().eq_ignore_ascii_case(title)
                            || i.evidence == evidence
                            || (matches!(
                                i.stage,
                                Stage::Applied
                                    | Stage::Queued
                                    | Stage::Checking
                                    | Stage::Ready
                                    | Stage::Apply
                            ) && is_duplicate_pair(
                                &cand_toks,
                                &empty_files,
                                &title_tokens(i.title()),
                                &nontest_files(&i.files),
                            ))
                    })
                {
                    let mut item = Item::new(&format!("scan-{}", nonce()), title, evidence.into());
                    item.focus = task["check"].as_str().context("missing method")?.into();
                    item.project_goal = Some(goal.clone());
                    item.publish_to = c.auto_pr.clone();
                    db.items.insert(0, item);
                }
            }
        }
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
    let mut goal = roadmap::goal(item);
    if item.focus == "auto" {
        progress(
            c,
            d,
            item.id(),
            item.title(),
            "selecting checks",
            agents::GEMINI,
        )?;
        let dir = git::checkout(repo, base)?;
        let can_split = item.order["splitFrom"].is_null() && !item.order["wave"].is_object();
        item.focus = agents::classify_with_split(
            dir.path(),
            &c.available,
            &goal,
            item.title(),
            &item.evidence,
            item.feedback(),
            can_split,
        )?;
    }
    let mut policy = c.policy_for(item)?;
    if policy.focus == "performance" {
        policy.game_benchmark = c.game_benchmark.clone();
        if let Some(driver) = &policy.game_benchmark
            && item.stage == Stage::Queued
            && item.pending.is_none()
        {
            let dir = git::checkout(repo, base)?;
            let profile = game::profile(driver, dir.path())?;
            let current = Work::load(c)?.goal;
            goal = format!("{current}\nMeasured profile at {base}: {profile}");
            item.project_goal = Some(goal.clone());
        }
    }
    ensure!(
        c.available.contains(&policy.focus)
            && (policy.benchmark_repair.is_none()
                || c.available.iter().any(|f| f == "performance")),
        "This task requires a project policy that is no longer available"
    );
    if policy.focus == "feature" && item.acceptance.is_empty() {
        ensure!(
            (item.stage == Stage::Queued
                || (item.stage == Stage::Checking && item.order["adoptedCommits"].is_array()))
                && item.pending.is_none(),
            "Missing original feature criteria"
        );
        let planner = if let Some(path) = &policy.benchmark_repair {
            item.acceptance = recovery::criteria(path);
            "Stoke"
        } else {
            progress(
                c,
                d,
                item.id(),
                item.title(),
                "selecting checks",
                agents::GEMINI,
            )?;
            let dir = git::checkout(repo, base)?;
            item.acceptance =
                agents::plan(dir.path(), item.title(), &item.evidence, item.feedback())?;
            if agents::invalid_plan(&item.failure) {
                // Bad planner output used no implementation attempts.
                item.attempts = 0;
                item.failure.clear();
            }
            agents::GEMINI
        };
        item.report("acceptance", planner, &item.acceptance.join("\n"));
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
                    t3::assignment_model(c, item).1,
                )?;
            }
            if item.pending.is_none() && item.failure == recovery::MISSING_STRUCTURED_FINDINGS {
                t3::resume_saved(c, item, base)?;
            }
            let started_from = item
                .pending
                .as_ref()
                .map_or_else(|| base.to_owned(), |t| t.base.clone());
            let completed = t3::execute(c, d, item, base, &policy, None);
            match &completed {
                Ok(Some(_)) => d.lock().unwrap().observe_handoff(false, Utc::now()),
                Err(e) if e.to_string() == recovery::MISSING_STRUCTURED_FINDINGS => {
                    d.lock().unwrap().observe_handoff(true, Utc::now());
                }
                _ => {}
            }
            let (output, dir) = match completed {
                Ok(Some(result)) => result,
                Ok(None) => return Ok(()),
                Err(e) => {
                    item.stage = Stage::Blocked;
                    return Err(e);
                }
            };
            agents::execution_scope(&output)?;
            let result = output;
            let (patch, files, excluded) =
                git::candidate_diff(&dir, &started_from, &policy, result["status"] == "fixed")?;
            wave::check_scope(item, &files)?;
            ensure!(
                patch.len() <= 480 * 1024,
                "Patch too large for complete review"
            );
            web::collect_attachments(c, item, &dir);
            checkpoint::Candidate::new(item, result, started_from, patch, files, excluded)
        };
        let checkpoint::Candidate {
            result,
            started_from,
            patch,
            files,
            excluded,
            ..
        } = checkpoint::validate(c, d, item, candidate, agents::correct_evidence)?;
        if !excluded.is_empty() {
            item.report(
                "check",
                "Stoke",
                &format!(
                    "Excluded agent edits to {}. Testing against the original benchmark.",
                    excluded.join(", ")
                ),
            );
        }
        item.report(
            "execute",
            t3::assignment_model(c, item).1,
            result["summary"].as_str().unwrap(),
        );
        item.order["scopeEvidence"] = result["scope_evidence"].clone();
        item.order["brief"] = result["brief"].clone();
        if policy.focus == "feature" {
            item.order["acceptanceEvidence"] = result["acceptance_evidence"].clone();
        }
        if result["status"] == "clear" {
            ensure!(
                patch.is_empty() && started_from == base,
                "Could not confirm that a prior fix is unnecessary. Review the findings."
            );
            if !item.patch.is_empty() {
                recovery::confirm_existing(c, d, item, base)?;
            }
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
    wave::check_scope(item, &files)?;
    item.files = files;
    if policy.focus != "validation" {
        item.order["measurement"] = json!(measurement);
        item.report("verification", "Stoke", &measurement);
    }
    progress(c, d, item.id(), item.title(), "review", agents::GEMINI)?;
    let dir = git::checkout(repo, base)?;
    if item.order["adoptedCommits"].is_array() {
        let evidence = agents::assess_adoption(dir.path(), item, &measurement)?;
        item.order["acceptanceEvidence"] = evidence;
    }
    let mut review_context = item.review_context();
    review_context["project_goal"] = goal.into();
    review_context["prior_failure"] = item.failure.clone().into();
    let (reviewer, reason) = agents::review(
        dir.path(),
        item.title(),
        &item.evidence,
        &review_context.to_string(),
        &item.patch,
        &policy,
        &measurement,
    )?;
    item.report("review", reviewer, &reason);
    item.stage = Stage::Ready;
    item.base = base.into();
    item.reviewed_scope = item.scope_key();
    publish::approve(c, item, tree);
    item.failure.clear();
    item.attempts = 0;
    Ok(())
}

fn evaluate(c: &Config, d: &Shared, item: &mut Item, base: &str) -> Result<bool> {
    if item.source.is_empty() {
        item.source = digest(item.id());
    }
    let applying = item.stage == Stage::Apply;
    let was_waiting = item.check_input_at.is_some();
    let result = if item.stage == Stage::Blocked {
        let stem = diagnosis_target(item)
            .context("Missing failed benchmark")?
            .to_owned();
        progress(
            c,
            d,
            item.id(),
            item.title(),
            "investigating benchmark",
            agents::SONNET,
        )?;
        let summary = validation::diagnose(&c.repo, item, &stem)
            .unwrap_or_else(|e| format!("Inconclusive benchmark investigation: {e:#}"));
        let summary: String = summary.chars().take(1000).collect();
        item.report("diagnosis", "Stoke", &summary);
        item.failure = summary;
        item.order["diagnosedPatch"] = json!(diagnosis_key(item));
        Ok(())
    } else {
        investigate(c, d, item, base)
    };
    let result_ok = result.is_ok();
    if result.is_err() || item.pending.is_none() {
        item.check_input_at = None;
    }
    if let Err(err) = result {
        item.failure = format!("{err:#}").chars().take(1000).collect();
        // If this base turns out to be broken, the card is retried once it is repaired.
        item.order["failedOn"] = base.into();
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
        } else if let Some(split) = err.downcast_ref::<agents::SplitCard>()
            && !applying
            && item.reconciling.is_none()
            && item.patch.is_empty()
        {
            let parts: Vec<V> = split
                .parts
                .iter()
                .map(|p| json!({"check": p.check, "title": p.title, "evidence": p.evidence}))
                .collect();
            item.block_scope(&msg);
            item.order["pendingSplit"] = true.into();
            item.order["splitParts"] = V::Array(parts);
            item.order["splitReason"] = json!(split.reason);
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
        } else if item.focus == "performance"
            && validation::failed_benchmark(&msg).is_some()
            && !item.patch.is_empty()
        {
            item.stage = Stage::Blocked;
        } else if item.order["roadmap"].is_object()
            && msg.starts_with("Independent review rejected the fix: ")
            && !item.patch.is_empty()
        {
            // One durable scheduler owns the budget, including the first rejection.
            item.stage = Stage::Blocked;
        } else if item.stage != Stage::Blocked {
            item.attempts = item.attempts.saturating_add(1);
            item.stage = if item.attempts >= 3 {
                Stage::Blocked
            } else if agents::incomplete_review(&msg)
                && !item.patch.is_empty()
                && item.reconciling.is_none()
            {
                Stage::Checking
            } else {
                Stage::Queued
            };
        }
    }
    if !was_waiting || item.check_input_at.is_none() {
        item.revision += 1;
        item.order["at"] = json!(Utc::now());
    }
    item.apply_tip = None;
    Ok(applying && item.stage == Stage::Applied && result_ok)
}

pub fn advance(c: &Config, d: &Shared, mut item: Item, base: &str) -> Result<()> {
    let result = evaluate(c, d, &mut item, base);
    // Another job or the investigator may have updated the board meanwhile.
    // Release only our own claim, even when evaluation failed early.
    let mut db = d.lock().unwrap();
    db.finish(item.id());
    let landed = match result {
        Ok(landed) => landed,
        Err(e) => {
            c.save(&db)?;
            return Err(e);
        }
    };
    let index = db
        .items
        .iter()
        .position(|i| i.id() == item.id())
        .context("job disappeared")?;
    if landed {
        advance_approvals(&mut db, base, &item);
    }
    db.items[index] = item;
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

// Only the project dispatcher calls tick. Reserve a card before handing it
// off, so later ticks see the claim even before its thread reports progress.
pub fn tick(c: &Config, d: &Shared) -> Result<Option<(Item, String)>> {
    if d.lock().unwrap().active.len() >= c.workers {
        return Ok(None);
    }
    if c.auto_merge {
        let mut db = d.lock().unwrap();
        let now = Utc::now();
        let collected = reports::collect(c, &mut db)?;
        let swept = sweep_stale(c, &mut db, None, now);
        if collected || swept {
            c.save(&db)?;
        }
        // Give a newly opened PR its first merge check before launching
        // another long task against a tip that is about to change.
        let settling = c.workers == 1
            && db
                .items
                .iter()
                .any(|i| publish::settling(c, i) && board::waiting_for(&db, i).is_empty());
        if Work::load(c)?.paused
            || ((settling || next_job(&db, false, now).is_none())
                && publish::next(c, &db, now).is_none())
        {
            return Ok(None);
        }
    }
    let base = target(c)?;
    let job = {
        let mut db = d.lock().unwrap();
        let mut changed = reports::collect(c, &mut db)?;
        changed |= sweep_stale(c, &mut db, Some(&base), Utc::now());
        for i in &mut db.items {
            if matches!(i.stage, Stage::Ready | Stage::Apply)
                && !publish::pending(c, i)
                && (i.approved_base() != base || !i.scope_verified())
            {
                if let Some(commit) = git::landed(&c.repo, &base, &i.source)? {
                    i.commit = commit;
                    i.stage = Stage::Applied;
                } else if c.auto_merge
                    && i.stage == Stage::Ready
                    && i.scope_verified()
                    && i.publication.as_ref().is_some_and(|p| !p.has_pull())
                    && let Ok(policy) = c.policy_for(i)
                    && let Some(new_tree) = git::disjoint_rebase(
                        &c.repo,
                        i.approved_base(),
                        &base,
                        &i.patch,
                        &i.files,
                        &policy,
                    )
                    .ok()
                    .flatten()
                {
                    i.base = base.clone();
                    i.reviewed_scope = i.scope_key();
                    if let Some(approval) = i.publication.as_mut() {
                        approval.rebase(base.clone(), new_tree);
                    }
                    i.report(
                        "recheck",
                        "Stoke",
                        "Kept approval after disjoint changes on main; full checks run on main after merge.",
                    );
                } else {
                    i.resolution = None;
                    i.publication = None;
                    i.stage = Stage::Checking;
                }
                i.revision += 1;
                changed = true;
            }
        }
        if c.state.join("drain").exists() {
            return Ok(None);
        }
        let paused = Work::load(c)?.paused;
        if !paused && let Some(i) = publish::next(c, &db, Utc::now()).cloned() {
            if changed {
                c.save(&db)?;
            }
            drop(db);
            publish::process(c, d, i)?;
            return Ok(None);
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
            }
            wave::reserve(&mut db, index);
            let item = &mut db.items[index];
            if item.stage == Stage::Queued {
                item.order["started"] = true.into();
                item.order.as_object_mut().unwrap().remove("priority");
            }
            let item = item.clone();
            db.set_active(
                json!({"id":item.id(),"title":item.title(),"stage":"starting","model":""}),
            );
            changed = true;
            item
        });
        if changed && let Err(error) = c.save(&db) {
            if let Some(item) = &job {
                db.finish(item.id());
            }
            return Err(error);
        }
        job
    };
    Ok(job.map(|item| (item, base)))
}

// User overrides come first. Alternate rechecks with ordinary work, even
// across restarts, so neither a stream of new cards nor stale fixes can starve the other.
pub fn queue(db: &Db, paused: bool, now: DateTime<Utc>) -> Vec<usize> {
    let mut orders = Vec::new();
    let mut checks = Vec::new();
    let mut work = Vec::new();
    for (idx, i) in db.items.iter().enumerate().rev() {
        if !wave::eligible(db, i)
            || db.active_for(i.id()).is_some()
            || !board::waiting_for(db, i).is_empty()
        {
            continue;
        }
        let at = i
            .check_input_at
            .or_else(|| i.order["at"].as_str()?.parse::<DateTime<Utc>>().ok());
        match i.stage {
            Stage::Apply => orders.push((0, at, idx)),
            _ if paused => continue,
            Stage::Checking if is_urgent(i) => orders.push((1, at, idx)),
            Stage::Checking => checks.push((u8::from(i.id().starts_with("scan-")), at, idx)),
            Stage::Queued if i.pending.is_none() && db.cooling_down(now) => continue,
            Stage::Queued if i.check_input_at.is_some_and(|t| t > now) => continue,
            Stage::Queued if is_urgent(i) => orders.push((1, at, idx)),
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
    checks.sort_by_key(|(r, t, _)| (*r, *t));
    let mut result: Vec<_> = orders.into_iter().map(|(_, _, idx)| idx).collect();
    let mut work = work.into_iter().map(|(_, _, idx)| idx);
    let mut checks = checks.into_iter().map(|(_, _, idx)| idx);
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

pub(crate) fn diagnosis_key(item: &Item) -> String {
    digest(&format!("{}:{}", item.base, item.patch))
}

fn diagnosis_target(item: &Item) -> Option<&str> {
    if item.stage != Stage::Blocked
        || item.focus != "performance"
        || item.patch.is_empty()
        || item.base.is_empty()
        || item.pending.is_some()
        || item.reconciling.is_some()
        || item.publication.is_some()
        || item.order["pullRequest"].is_object()
        || item.order["diagnosedPatch"] == diagnosis_key(item)
    {
        return None;
    }
    validation::failed_benchmark(&item.failure)
}

pub(crate) fn next_job(db: &Db, paused: bool, now: DateTime<Utc>) -> Option<usize> {
    let mut ready = queue(db, paused, now).into_iter();
    ready.find(|&idx| health::allows(db, &db.items[idx])).or_else(|| {
        if paused || !db.active.is_empty() || health::red(db) {
            return None;
        }
        db.items.iter().position(|i| {
            wave::eligible(db, i)
                && diagnosis_target(i).is_some()
                && board::waiting_for(db, i).is_empty()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_slots_reserve_independent_cards_and_recheck_a_moved_base() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let mut c: Config = serde_json::from_value(json!({
            "name":"test","repository":"demo","repo":dir,"state":dir,
            "branch":"main","minutes":30,"port":4021
        }))?;
        assert_eq!(c.workers, 1);
        c.workers = 0;
        assert!(c.validate().is_err());
        c.workers = 1;
        c.validate()?;
        git::git(dir, &["init", "-q", "-b", "main"])?;
        let commit = || {
            git::git(
                dir,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-qm",
                    "next",
                ],
            )
        };
        commit()?;
        let mut db = c.read()?;
        for id in ["rust", "bindings", "sdk", "other"] {
            let mut i = Item::new(id, id, String::new());
            i.order["at"] = json!(DateTime::from_timestamp(db.items.len() as i64, 0).unwrap());
            db.items.push(i);
        }
        db.items[1].order["dependsOn"] = json!(["rust", "sdk"]);
        db.items[1].order["priority"] = true.into();
        let d = Arc::new(Mutex::new(db));
        let (mut rust, base) = tick(&c, &d)?.unwrap();
        assert_eq!(rust.id(), "rust");
        assert!(tick(&c, &d)?.is_none());
        c.workers = 2;
        let (mut sdk, _) = tick(&c, &d)?.unwrap();
        assert_eq!(sdk.id(), "sdk");
        assert!(tick(&c, &d)?.is_none());
        progress(&c, &d, "sdk", "sdk", "testing", "")?;
        progress(&c, &d, "rust", "rust", "review", "")?;
        let saved = c.read()?;
        assert_eq!(saved.active.len(), 2);
        assert_eq!(saved.active_for("sdk").unwrap()["stage"], "testing");
        assert_eq!(saved.active_for("rust").unwrap()["stage"], "review");
        // A failed job releases only its own slot.
        rust.stage = Stage::Blocked;
        assert!(advance(&c, &d, rust, &base).is_err());
        assert!(c.read()?.active_for("sdk").is_some());
        // The first change lands while the other has been working on the old tip.
        commit()?;
        let tip = git::head(dir, "main")?;
        {
            let mut db = d.lock().unwrap();
            db.items[0].stage = Stage::Applied;
            db.items[0].commit = tip.clone();
            sdk.stage = Stage::Ready;
            sdk.base = base;
            sdk.source = digest(sdk.id());
            sdk.reviewed_scope = sdk.scope_key();
            db.items[2] = sdk;
            db.finish("sdk");
        }
        let (recheck, new_base) = tick(&c, &d)?.unwrap();
        assert_eq!(recheck.id(), "sdk");
        assert_eq!(recheck.stage, Stage::Checking);
        assert_eq!(new_base, tip);
        assert_eq!(tick(&c, &d)?.unwrap().0.id(), "other");
        {
            let mut db = d.lock().unwrap();
            db.items[2].stage = Stage::Applied;
            db.items[2].commit = new_base;
            db.finish("sdk");
        }
        assert_eq!(tick(&c, &d)?.unwrap().0.id(), "bindings");
        Ok(())
    }

    #[test]
    fn diagnose_only_failed_benchmarks_once_per_patch() {
        let mut item = Item::new("x", "speed", "evidence".into());
        item.stage = Stage::Blocked;
        item.focus = "performance".into();
        item.base = "base".into();
        item.patch = "fix".into();
        item.failure = r"thread 'stoke_bench_inputs' panicked at crates\kiln-luau\tests\stoke_bench_loop.rs:285:5:".into();
        assert_eq!(diagnosis_target(&item), Some("stoke_bench_loop"));
        item.order["diagnosedPatch"] = json!(diagnosis_key(&item));
        let mut db = Db {
            items: vec![item],
            ..Default::default()
        };
        assert_eq!(next_job(&db, false, Utc::now()), None);
        db.items[0].patch = "new".into();
        assert_eq!(next_job(&db, true, Utc::now()), None);
        assert_eq!(next_job(&db, false, Utc::now()), Some(0));
        db.items[0].failure = "stoke_bench_inputs panicked at ../stoke_bench_bad.rs:3".into();
        assert_eq!(next_job(&db, false, Utc::now()), None);
    }

    #[test]
    fn interrupted_prerequisite_scan_is_reconsidered_after_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c: Config = serde_json::from_value(json!({
            "name":"test","repository":"demo","repo":dir.path(),"branch":"main",
            "state":dir.path(),"minutes":30,"port":4021,"available":["project","feature"]
        }))?;
        c.validate()?;
        let mut db = c.read()?;
        for id in ["A", "B"] {
            let mut blocked = Item::new(id, id, "Need fixture".into());
            blocked.block_scope("Missing local runner");
            db.items.push(blocked);
        }
        let mut job = Item::new("later", "later", String::new());
        job.order["dependsOn"] = json!(["A", "B"]);
        db.items.push(job);
        assert!(reports::collect(&c, &mut db)?);
        for _ in 0..2 {
            let shared = Arc::new(Mutex::new(db));
            discover_with(&c, &shared, "base", |_, offers, _, _| {
                assert_eq!(offers.len(), 2);
                fs::write(c.state.join("drain"), "")?;
                Ok(vec![
                    json!({"title":"discard me","check":"project","evidence":"discard"}),
                ])
            })?;
            fs::remove_file(c.state.join("drain"))?;
            db = c.read()?;
            assert_eq!(db.items.len(), 3);
            assert!(db.next <= Utc::now());
        }
        let restarted = Arc::new(Mutex::new(db));
        discover_with(&c, &restarted, "base", |_, offers, _, _| {
            assert_eq!(offers.len(), 2);
            Ok(offers
                .iter()
                .map(|v| {
                    json!({"action":"prepare","check":"feature",
                "title":format!("Build runner for {}",v["title"]),
                "evidence":format!("Use a new test for {}",v["title"]),
                "recovery_key":v["recovery_key"]})
                })
                .collect())
        })?;
        let saved = c.read()?;
        assert_eq!(saved.items.len(), 5);
        assert!(saved.next > Utc::now());
        for i in &saved.items[2..4] {
            assert_eq!(board::waiting_for(&saved, i).len(), 1);
        }
        Ok(())
    }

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
        let nested = recovery_candidate(&c, &setup, &setup.items[0], "B").unwrap();
        assert_eq!(nested["can_prepare"], true);
        assert_eq!(nested["prerequisite"], true);
        assert!(recovery_candidate(&c, &setup, &setup.items[1], "B").is_none());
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
    fn missing_outputs_throttle_new_runs_but_not_checks_or_pending_work() -> Result<()> {
        let now = Utc::now();
        let mut db = Db::default();
        let mut check = Item::new("check", "check", String::new());
        check.stage = Stage::Checking;
        let mut pending = Item::new("pending", "pending", String::new());
        pending.pending = Some(serde_json::from_value(json!({
            "base":"a","thread":"t","branch":"b","run":"r"
        }))?);
        db.items = vec![Item::new("new", "new", String::new()), check, pending];
        db.observe_handoff(true, now);
        assert_eq!(queue(&db, false, now).len(), 3);
        db.observe_handoff(true, now);
        let mut db: Db = serde_json::from_value(serde_json::to_value(db)?)?;
        assert_eq!(queue(&db, false, now), [2, 1]);
        assert_eq!(
            queue(&db, false, now + chrono::Duration::minutes(10)).len(),
            3
        );
        db.observe_handoff(false, now);
        assert_eq!(queue(&db, false, now).len(), 3);
        Ok(())
    }

    #[test]
    fn open_backlog_counts_only_live_pipeline_stages() {
        let mut db = Db::default();
        for _ in 0..10 {
            let mut q = Item::new("q", "q", "e".into());
            q.stage = Stage::Queued;
            db.items.push(q);
            let mut c = Item::new("c", "c", "e".into());
            c.stage = Stage::Checking;
            db.items.push(c);
        }
        for stage in [Stage::Applied, Stage::Blocked, Stage::Archived, Stage::Clear] {
            let mut done = Item::new("d", "d", "e".into());
            done.stage = stage;
            db.items.push(done);
        }
        assert_eq!(open_backlog(&db), DISCOVERY_BACKLOG_CAP);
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
        db.set_active(json!({"id":"report-b"}));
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
            workers: 1,
            port: 4030,
            game_benchmark: None,
            local_probe: None,
            helium_execution: false,
            gemini_discovery: false,
            discovery: true,
            auto_pr: None,
            auto_merge: false,
            t3_bridge: PathBuf::new(),
            env: Default::default(),
            path_prepend: vec![],
            available: settings::defaults(),
        };
        c.validate()?;
        let mut db = c.read()?;
        db.set_active(json!({"id":"current"}));
        db.items
            .push(Item::new("manual", "submitted task", String::new()));
        db.next = Utc::now();
        let d = Arc::new(Mutex::new(db));
        let task = || {
            Ok(vec![
                json!({"title":"candidate","check":"project","evidence":"example"}),
            ])
        };
        discover_with(&c, &d, "base", |prior, _, _, _| {
            assert!(prior.contains("submitted task"));
            discover_with(&c, &d, "base", |_, _, _, _| panic!("overlapping discovery"))?;
            let mut db = d.lock().unwrap();
            assert_eq!(db.active[0]["id"], "current");
            assert!(db.scouting.is_some());
            db.items[0].stage = Stage::Ready;
            task()
        })?;
        assert!(d.lock().unwrap().scouting.is_none());
        let saved = c.read()?;
        assert_eq!(saved.active[0]["id"], "current");
        assert_eq!(saved.items[1].stage, Stage::Ready);
        assert_eq!(saved.items[0].title(), "candidate");
        assert_eq!(saved.scans, 1);
        discover_with(&c, &d, "base", |_, _, _, _| panic!("early scan"))?;
        d.lock().unwrap().next = Utc::now();
        discover_with(&c, &d, "base", |_, _, _, _| task())?;
        assert_eq!(c.read()?.items.len(), 2);
        d.lock().unwrap().next = Utc::now();
        discover_with(&c, &d, "base", |_, _, _, _| {
            Work::update(&c, None, Some(true))?;
            Ok(vec![
                json!({"title":"stale","check":"project","evidence":"discard"}),
            ])
        })?;
        assert_eq!(c.read()?.items.len(), 2);
        d.lock().unwrap().next = Utc::now();
        discover_with(&c, &d, "base", |_, _, _, _| panic!("paused scan"))?;
        Ok(())
    }

    #[test]
    fn sweep_stale_archives_orphaned_and_moved_branch_blocked_scans_only() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let c = Config {
            name: "demo".into(),
            repo: tmp.path().into(),
            repository: "org/demo".into(),
            branch: "main".into(),
            state: tmp.path().into(),
            minutes: 30,
            workers: 1,
            port: 4031,
            game_benchmark: None,
            local_probe: None,
            helium_execution: true,
            gemini_discovery: false,
            discovery: true,
            auto_pr: None,
            auto_merge: false,
            t3_bridge: PathBuf::new(),
            env: Default::default(),
            path_prepend: vec![],
            available: vec!["project".into(), "feature".into()],
        };
        let now = Utc::now();
        let old_ts = now - chrono::Duration::hours(5);
        let fresh_ts = now - chrono::Duration::hours(1);

        // Non-roadmap repo: stale blocked scan on moved base is archived;
        // fresh (<4h), same-base, manual report, and depended-on scans stay put.
        let mut db = Db::default();
        let mut stale = Item::new("scan-old", "Old blocked scan", "ev".into());
        stale.stage = Stage::Blocked;
        stale.base = "aaa111".into();
        stale.failure = "Independent review rejected the fix: wrong flags".into();
        stale.order["at"] = json!(old_ts);

        let mut fresh = Item::new("scan-fresh", "Fresh blocked scan", "ev".into());
        fresh.stage = Stage::Blocked;
        fresh.base = "aaa111".into();
        fresh.failure = "Independent review rejected the fix: wrong flags".into();
        fresh.order["at"] = json!(fresh_ts);

        let mut same_base = Item::new("scan-same", "Same-base blocked scan", "ev".into());
        same_base.stage = Stage::Blocked;
        same_base.base = "bbb222".into();
        same_base.failure = "Independent review rejected the fix: wrong flags".into();
        same_base.order["at"] = json!(old_ts);

        let mut manual = Item::new("report-user", "User card", "ev".into());
        manual.stage = Stage::Blocked;
        manual.base = "aaa111".into();
        manual.failure = "Independent review rejected the fix: wrong flags".into();
        manual.order["at"] = json!(old_ts);

        let mut needed = Item::new("scan-needed", "Blocked scan with live dependent", "ev".into());
        needed.stage = Stage::Blocked;
        needed.base = "aaa111".into();
        needed.failure = "Independent review rejected the fix: wrong flags".into();
        needed.order["at"] = json!(old_ts);

        let mut waiter = Item::new("report-waiter", "Waiting on scan-needed", "ev".into());
        waiter.order["dependsOn"] = json!(["scan-needed"]);

        db.items = vec![stale, fresh, same_base, manual, needed, waiter];
        assert!(sweep_stale(&c, &mut db, Some("bbb222"), now));
        assert_eq!(db.items[0].stage, Stage::Archived);
        assert_eq!(db.items[0].order["staleArchived"], true);
        assert_eq!(db.items[1].stage, Stage::Blocked);
        assert_eq!(db.items[2].stage, Stage::Blocked);
        assert_eq!(db.items[3].stage, Stage::Blocked);
        assert_eq!(db.items[4].stage, Stage::Blocked);

        // Active roadmap: immediately archives orphaned blocked scan-* cards
        // while preserving carried milestone cards and manual report-* cards.
        let mut carried = Item::new("scan-carried", "Carried milestone scan", "ev".into());
        carried.stage = Stage::Blocked;
        carried.failure = "rejected".into();
        db.items.push(carried);
        let plan: wave::Plan = serde_json::from_value(json!({
            "project": "org/demo",
            "outcome": "Ship feature",
            "milestones": [{
                "outcome": "M1",
                "proof": "cargo test --locked --offline passes cleanly",
                "existing": ["scan-carried"]
            }]
        }))?;
        wave::prepare(&c, &mut db, plan)?;
        assert!(sweep_stale(&c, &mut db, None, now));
        // scan-fresh and scan-same are orphaned pre-roadmap scans -> archived.
        assert_eq!(db.items[1].stage, Stage::Archived);
        assert_eq!(db.items[2].stage, Stage::Archived);
        // manual report-* card, scan-needed (has live dependent), and scan-carried stay Blocked.
        assert_eq!(db.items[3].stage, Stage::Blocked);
        assert_eq!(db.items[4].stage, Stage::Blocked);
        assert_eq!(db.items[6].stage, Stage::Blocked);
        Ok(())
    }

    #[test]
    fn probe_and_priority_checks_preempt_scan_backlog() {
        let now = Utc::now();
        let mut db = Db::default();
        let mut old_scan = Item::new("scan-old", "Old scan", String::new());
        old_scan.stage = Stage::Checking;
        old_scan.order["at"] = json!(now - chrono::Duration::hours(4));

        let mut report_chk = Item::new("report-chk", "Report recheck", String::new());
        report_chk.stage = Stage::Checking;
        report_chk.order["at"] = json!(now - chrono::Duration::hours(1));

        let mut probe_chk = Item::new("probe-chk", "Probe recheck", String::new());
        probe_chk.stage = Stage::Checking;
        probe_chk.order["localProbe"] = true.into();
        probe_chk.order["at"] = json!(now);

        let mut scan_q = Item::new("scan-new", "New scan", String::new());
        scan_q.order["at"] = json!(now - chrono::Duration::hours(3));

        let mut prio_chk = Item::new("scan-prio", "Priority check", String::new());
        prio_chk.stage = Stage::Checking;
        prio_chk.order["priority"] = true.into();
        prio_chk.order["at"] = json!(now + chrono::Duration::minutes(1));

        db.items = vec![old_scan, report_chk, probe_chk, scan_q, prio_chk];
        // Urgent probe and priority checks preempt everything; with recheck_next=false,
        // queued work alternates ahead of ordinary checks, and report checks beat scan checks.
        assert_eq!(queue(&db, false, now), [2, 4, 3, 1, 0]);
        db.recheck_next = true;
        assert_eq!(queue(&db, false, now), [2, 4, 1, 3, 0]);
    }

    #[test]
    fn sweep_stale_archives_duplicate_scans_conservatively() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let c = Config {
            name: "demo".into(),
            repo: tmp.path().into(),
            repository: "org/demo".into(),
            branch: "main".into(),
            state: tmp.path().into(),
            minutes: 30,
            workers: 1,
            port: 4032,
            game_benchmark: None,
            local_probe: None,
            helium_execution: true,
            gemini_discovery: false,
            discovery: true,
            auto_pr: None,
            auto_merge: false,
            t3_bridge: PathBuf::new(),
            env: Default::default(),
            path_prepend: vec![],
            available: vec!["project".into(), "feature".into()],
        };
        let now = Utc::now();

        let mut applied = Item::new("scan-applied", "Fix widget cache eviction policy", "e1".into());
        applied.stage = Stage::Applied;
        applied.files = vec!["src/cache.rs".into()];

        let mut dup_applied_same_file =
            Item::new("scan-dup-applied", "Fix widget cache eviction rules", "e2".into());
        dup_applied_same_file.stage = Stage::Checking;
        dup_applied_same_file.files = vec!["src/cache.rs".into(), "tests/cache.rs".into()];
        dup_applied_same_file.patch = "diff".into();

        // Same words on a disjoint non-test file must NOT be archived.
        let mut distinct_file =
            Item::new("scan-other-file", "Fix widget cache eviction policy", "e3".into());
        distinct_file.stage = Stage::Checking;
        distinct_file.files = vec!["src/emitter.rs".into()];
        distinct_file.patch = "diff".into();

        let mut open_older =
            Item::new("scan-older", "Support alpha mask blending in renderer", "e4".into());
        open_older.stage = Stage::Checking;
        open_older.files = vec!["src/render.rs".into()];
        open_older.patch = "diff".into();
        open_older.order["at"] = json!(now - chrono::Duration::hours(2));

        let mut open_newer =
            Item::new("scan-newer", "Add opt-in alpha mask blending to renderer", "e5".into());
        open_newer.stage = Stage::Checking;
        open_newer.files = vec!["src/render.rs".into()];
        open_newer.patch = "diff".into();
        open_newer.order["at"] = json!(now - chrono::Duration::hours(1));

        let mut open_probe =
            Item::new("probe-mask", "Support alpha mask blending in renderer", "e6".into());
        open_probe.stage = Stage::Queued;
        open_probe.order["localProbe"] = true.into();
        open_probe.order["at"] = json!(now);

        let mut queued_paraphrase =
            Item::new("scan-q-dup", "Support alpha mask blending in renderer", "e7".into());
        queued_paraphrase.stage = Stage::Queued;
        queued_paraphrase.order["at"] = json!(now);

        let mut db = Db::default();
        db.items = vec![
            applied,
            dup_applied_same_file,
            distinct_file,
            open_older,
            open_newer,
            open_probe,
            queued_paraphrase,
        ];
        assert!(sweep_stale(&c, &mut db, Some("bbb222"), now));
        assert_eq!(db.items[0].stage, Stage::Applied);
        assert_eq!(db.items[1].stage, Stage::Archived);
        assert_eq!(db.items[2].stage, Stage::Checking);
        assert_eq!(db.items[3].stage, Stage::Checking);
        assert_eq!(db.items[4].stage, Stage::Archived);
        assert_eq!(db.items[5].stage, Stage::Queued);
        assert_eq!(db.items[6].stage, Stage::Archived);
        Ok(())
    }
}
