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
                if matches!(policy.focus.as_str(), "project" | "feature" | "lean") {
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
    println!("{}", enqueue(cfg, input, false, None, vec![])?);
    Ok(())
}

pub fn card(
    cfg: &Config,
    title: String,
    description: String,
    thread: bool,
    unblocks: Option<String>,
    depends_on: Vec<String>,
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
        depends_on,
    )
}

fn enqueue(
    cfg: &Config,
    input: Input,
    from_ui: bool,
    unblocks: Option<String>,
    mut depends_on: Vec<String>,
) -> Result<V> {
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
    if !depends_on.is_empty() {
        depends_on.sort();
        depends_on.dedup();
        let mut db = cfg.read()?;
        // Include reports submitted since the last worker tick. New cards can
        // only refer backwards, so no dependency cycle can be introduced.
        collect(cfg, &mut db)?;
        for dep in &depends_on {
            ensure!(
                dep != &id && db.items.iter().any(|i| i.id() == dep),
                "Unknown or self-referencing prerequisite {dep}"
            );
        }
        report["dependsOn"] = json!(depends_on);
    }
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
    let duplicate = match temp.persist_noclobber(&path) {
        Ok(_) => false,
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            if !depends_on.is_empty() {
                let existing: V = serde_json::from_slice(&fs::read(&path)?)?;
                ensure!(
                    existing["dependsOn"] == report["dependsOn"],
                    "An existing card has different prerequisites"
                );
            }
            true
        }
        Err(e) => return Err(e.into()),
    };
    Ok(json!({"project":cfg.repository,"id":id,"title":title,"duplicate":duplicate}))
}

fn schedule_splits(c: &Config, db: &mut Db) -> bool {
    let mut queued = Vec::new();
    for (idx, parent) in db.items.iter().enumerate() {
        if parent.stage != Stage::Blocked
            || parent.order["pendingSplit"] != true
            || parent.order["splitQueued"] == true
            || db.active_for(parent.id()).is_some()
            || !parent.patch.is_empty()
            || parent.pending.is_some()
            || parent.publication.is_some()
            || parent.reconciling.is_some()
        {
            continue;
        }
        let Some(parts) = parent.order["splitParts"].as_array() else {
            continue;
        };
        if !(2..=4).contains(&parts.len()) {
            continue;
        }
        let link = json!({"id": parent.id(), "revision": parent.revision});
        let mut children = Vec::with_capacity(parts.len());
        let mut valid = true;
        for (i, part) in parts.iter().enumerate() {
            let (Some(check), Some(title), Some(evidence)) = (
                part["check"].as_str(),
                part["title"].as_str(),
                part["evidence"].as_str(),
            ) else {
                valid = false;
                break;
            };
            if !c.available.iter().any(|k| k == check) {
                valid = false;
                break;
            }
            let id = format!("split-{}-{}", &digest(parent.id())[..12], i + 1);
            if db.items.iter().any(|existing| existing.id() == id) {
                valid = false;
                break;
            }
            let mut child = Item::new(&id, title, evidence.to_owned());
            child.focus = check.to_owned();
            child.publish_to = c.auto_pr.clone();
            child.order["splitFrom"] = link.clone();
            child.order["report"] = json!({
                "id": id,
                "focus": check,
                "title": title,
                "evidence": evidence,
                "files": [],
                "created_at": parent.order["at"],
            });
            children.push(child);
        }
        if valid {
            queued.push((idx, children));
        }
    }
    let changed = !queued.is_empty();
    for (idx, children) in queued {
        let summary_titles: Vec<String> = children
            .iter()
            .map(|ch| format!("{} ({})", ch.title(), ch.id()))
            .collect();
        let parent = &mut db.items[idx];
        parent.order["splitQueued"] = true.into();
        if let Some(fields) = parent.order.as_object_mut() {
            fields.remove("pendingSplit");
            fields.remove("scopeBlocked");
        }
        parent.stage = Stage::Archived;
        parent.failure.clear();
        parent.report(
            "split",
            "Stoke",
            &format!(
                "Automatically split into {} single-purpose cards: {}",
                children.len(),
                summary_titles.join("; ")
            ),
        );
        db.items.extend(children);
    }
    changed
}

// Run after collecting user reports so an explicitly linked prerequisite wins.
fn schedule_benchmarks(c: &Config, db: &mut Db) -> bool {
    if !["performance", "feature"]
        .iter()
        .all(|k| c.available.iter().any(|a| a == k))
    {
        return false;
    }
    let mut additions = vec![];
    for (idx, parent) in db.items.iter().enumerate() {
        if parent.stage != Stage::Blocked
            || db.active_for(parent.id()).is_some()
            || !board::waiting_for(db, parent).is_empty()
            || !parent.patch.is_empty()
            || parent.pending.is_some()
            || parent.publication.is_some()
            || parent.reconciling.is_some()
            || !parent.order["report"]["unblocks"].is_null()
        {
            continue;
        }
        // Older workers rejected combined patches before reporting a typed gap.
        let legacy = parent.focus == "performance"
            && parent
                .failure
                .strip_prefix(
                    "Only new or modified source and test files in scope are allowed. Check ",
                )
                .and_then(|s| s.strip_suffix('.'))
                .is_some_and(git::is_generator);
        if !legacy
            && !(parent.order["needsBenchmark"] == true && parent.order["scopeBlocked"] == true)
        {
            continue;
        }
        // One automatic attempt per original card, even if a later agent
        // describes the same gap differently after the benchmark lands.
        let id = format!("scan-bench-{}", &digest(parent.id())[..16]);
        let link = json!({"id":parent.id(),"revision":parent.revision});
        if db
            .items
            .iter()
            .any(|i| i.id() == id || i.order["report"]["unblocks"] == link)
        {
            continue;
        }
        let title: String = format!("Benchmark: {}", parent.title())
            .chars()
            .take(180)
            .collect();
        let evidence = format!(
            "Add one independent stoke_bench generator for the scenario below. Inspect existing workloads first and avoid duplicating them. Assert that the generated IR or emitted code actually exercises the missing path, and verify outputs independently. Do not implement the optimization, change existing tests or invent unavailable application data. Block if the scenario cannot be reproduced locally.\nCoverage gap: {}\nOriginal task (context only): {}\n{}",
            parent.failure,
            parent.title(),
            parent.evidence
        );
        let mut child = Item::new(&id, &title, evidence);
        child.focus = "feature".into();
        child.publish_to = c.auto_pr.clone();
        child.order["report"] = json!({"id":id,"focus":"feature","title":title,
            "evidence":child.evidence,"files":[],"created_at":child.order["at"],
            "unblocks":link,"benchmarkOnly":true});
        additions.push((idx, child));
    }
    let changed = !additions.is_empty();
    for (idx, child) in additions {
        let parent = &mut db.items[idx];
        let reason = parent.failure.clone();
        parent.block_scope(&format!("Waiting for an independent benchmark. {reason}"));
        parent.report(
            "prerequisite",
            "Stoke",
            &format!(
                "Queued {}. This task resumes after it lands.",
                child.title()
            ),
        );
        db.items.push(child);
    }
    changed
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
                i.title().to_owned(),
                i.files.iter().take(5).cloned().collect::<Vec<_>>(),
                i.benchmark_repair.is_some(),
            ))
        })
        .collect();
    let mut changed = false;
    for (id, revision, source, files, repair) in completed {
        if let Some(index) = db.items.iter().position(|i| {
            i.id() == id
                && i.revision == revision
                && i.stage == Stage::Blocked
                && (repair || (i.order["scopeBlocked"] == true && i.patch.is_empty()))
                && db.active_for(i.id()).is_none()
                && board::waiting_for(db, i).is_empty()
                && i.pending.is_none()
                && i.publication.is_none()
                && i.reconciling.is_none()
                && i.resolution.is_none()
                && !i.order["pullRequest"].is_object()
                && !i.order["adoptedCommits"].is_array()
        }) {
            let i = &mut db.items[index];
            if i.patch.is_empty() {
                i.restart_scope();
                i.stage = Stage::Queued;
            } else {
                i.reviewed_scope.clear();
                i.stage = Stage::Checking;
            }
            i.attempts = 0;
            i.revision += 1;
            i.order["at"] = json!(Utc::now());
            let mut summary =
                format!("Prerequisite “{source}” landed. Rechecking the original task.");
            if !files.is_empty() {
                summary.push_str(&format!(" Review the changes in {}.", files.join(", ")));
            }
            i.report("prerequisite", "Stoke", &summary);
            i.order["recoveryContext"] = summary.into();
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
        if !r["dependsOn"].is_null() {
            item.order["dependsOn"] = r["dependsOn"].clone();
        }
        item.order["report"] = r;
        additions.push(item);
    }
    let mut changed = !additions.is_empty();
    additions.sort_by(|a, b| b.order["at"].as_str().cmp(&a.order["at"].as_str()));
    db.items.splice(0..0, additions);
    changed |= adopt::collect(cfg, db)?;
    changed |= resume_unblocked(db);
    changed |= recovery::schedule(cfg, db);
    changed |= schedule_splits(cfg, db);
    changed |= schedule_benchmarks(cfg, db);
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_dependency_is_bounded_and_survives_restart() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut cfg: Config = serde_json::from_value(json!({
            "name":"test","repository":"demo","repo":tmp.path(),"branch":"main",
            "state":tmp.path(),"minutes":30,"port":4021,"available":["performance"],
            "auto_pr":"example/app"
        }))?;
        fs::create_dir(tmp.path().join("reports"))?;
        let mut db = cfg.read()?;
        let mut parent = Item::new("scan-1", "Speed up branches", "hot loop".into());
        parent.block_scope("Missing compound condition");
        parent.revision = 3;
        parent.order["needsBenchmark"] = true.into();
        db.items.push(parent);
        assert!(!collect(&cfg, &mut db)?);
        cfg.available.push("feature".into());
        assert!(collect(&cfg, &mut db)?);
        cfg.save(&db)?;
        let mut db = cfg.read()?;
        assert!(!collect(&cfg, &mut db)?);
        assert_eq!(db.items.len(), 2);
        assert_eq!(db.items[1].publish_to, cfg.auto_pr);
        assert_eq!(db.items[1].focus, "feature");
        assert!(db.items[1].evidence.contains("hot loop"));
        db.items[1].block_scope("missing input");
        db.items[1].order["needsBenchmark"] = true.into();
        assert!(!collect(&cfg, &mut db)?);
        db.items[1].stage = Stage::Applied;
        db.items[1].commit = "merged".into();
        assert!(collect(&cfg, &mut db)?);
        assert_eq!(db.items[0].stage, Stage::Queued);
        assert!(db.items[0].order["needsBenchmark"].is_null());
        db.items[0].block_scope("same issue");
        db.items[0].order["needsBenchmark"] = true.into();
        assert!(!collect(&cfg, &mut db)?);
        Ok(())
    }

    #[test]
    fn only_migrate_known_generator_rejections_without_a_link() -> Result<()> {
        let cfg: Config = serde_json::from_value(json!({
            "name":"test","repository":"demo","repo":".","branch":"main",
            "state":".","minutes":30,"port":4021,"available":["performance","feature"]
        }))?;
        let mut db = Db::default();
        for (id, file) in [
            ("one", "stoke_bench_loop"),
            ("two", "pgo"),
            ("three", "stoke_bench_other"),
        ] {
            let mut item = Item::new(id, "Optimize loop", String::new());
            item.focus = "performance".into();
            item.stage = Stage::Blocked;
            item.failure = format!(
                "Only new or modified source and test files in scope are allowed. Check crates/kiln-luau/tests/{file}.rs."
            );
            db.items.push(item);
        }
        let mut manual = Item::new("manual", "Existing prerequisite", String::new());
        manual.order["report"] = json!({"unblocks":{"id":"three","revision":0}});
        db.items.push(manual);
        assert!(schedule_benchmarks(&cfg, &mut db));
        assert_eq!(db.items.len(), 5);
        assert_eq!(db.items[4].order["report"]["unblocks"]["id"], "one");
        assert!(!schedule_benchmarks(&cfg, &mut db));
        Ok(())
    }

    #[test]
    fn schedule_splits_queues_children_and_archives_parent_once() -> Result<()> {
        let cfg: Config = serde_json::from_value(json!({
            "name":"test","repository":"demo","repo":".","branch":"main",
            "state":".","minutes":30,"port":4021,"available":["project","feature"],
            "auto_pr":"3xjn/ps2lift"
        }))?;
        let mut parent = Item::new("report-multi", "Two changes", "Combined task".into());
        parent.block_scope("Combines a new flag and a graph change.");
        parent.order["pendingSplit"] = true.into();
        parent.order["splitParts"] = json!([
            {
                "check": "feature",
                "title": "Add --seed-ptrs option",
                "evidence": "Add opt-in --seed-ptrs flag to src/bin/ee.rs and ee_graph.rs."
            },
            {
                "check": "project",
                "title": "Handle non-ra jr switch tables",
                "evidence": "Support GCC/SN-Systems jump tables in src/ee_graph.rs."
            }
        ]);
        let mut db = Db {
            items: vec![parent],
            ..Default::default()
        };
        assert!(schedule_splits(&cfg, &mut db));
        assert_eq!(db.items.len(), 3);
        assert_eq!(db.items[0].stage, Stage::Archived);
        assert_eq!(db.items[0].order["splitQueued"], true);
        assert!(db.items[0].order["scopeBlocked"].is_null());
        assert_eq!(db.items[1].focus, "feature");
        assert_eq!(db.items[2].focus, "project");
        assert_eq!(db.items[1].order["splitFrom"]["id"], "report-multi");
        assert_eq!(db.items[2].order["splitFrom"]["id"], "report-multi");
        assert_eq!(db.items[1].publish_to.as_deref(), Some("3xjn/ps2lift"));
        assert!(!schedule_splits(&cfg, &mut db));
        Ok(())
    }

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
