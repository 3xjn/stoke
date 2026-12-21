use super::*;
use std::collections::{HashMap, HashSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    project: String,
    outcome: String,
    chunks: Vec<Chunk>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Chunk {
    key: String,
    milestone: String,
    title: String,
    #[serde(default)]
    card: Option<String>,
    after: Vec<String>,
    verify: String,
}

// Resolve aliases in topological order. Stage the entire change in memory
// before the only write, including validation against existing board edges.
fn compile(c: &Config, db: &mut Db, plan: Plan) -> Result<V> {
    ensure!(
        plan.project == c.repository && !plan.outcome.trim().is_empty() && !plan.chunks.is_empty(),
        "Wrong project or empty roadmap"
    );
    let mut ids = HashMap::<String, String>::new();
    let mut rows = vec![];
    let mut seen = HashSet::new();
    for step in plan.chunks {
        ensure!(
            !step.key.is_empty()
                && step
                    .key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !ids.contains_key(&step.key),
            "Invalid or duplicate key {}",
            step.key
        );
        ensure!(
            !step.milestone.trim().is_empty()
                && !step.title.trim().is_empty()
                && (20..=500).contains(&step.verify.trim().chars().count()),
            "Missing deliverable or invalid check for {}",
            step.key
        );
        let id = step.card.clone().unwrap_or_else(|| {
            format!(
                "report-{}",
                &digest(&format!("roadmap:{}:{}", c.repository, step.key))[..16]
            )
        });
        ensure!(seen.insert(id.clone()), "Duplicate card {id}");
        let deps = step
            .after
            .iter()
            .map(|k| {
                ids.get(k)
                    .cloned()
                    .with_context(|| format!("Unknown or forward dependency {k}"))
            })
            .collect::<Result<Vec<_>>>()?;
        let meta = json!({"key":step.key,"milestone":step.milestone,"outcome":plan.outcome,"verify":step.verify});
        let mut created = false;
        let idx = if let Some(i) = db.items.iter().position(|i| i.id() == id) {
            i
        } else {
            ensure!(step.card.is_none(), "Missing board card {id}");
            ensure!(
                c.available.iter().any(|x| x == "feature"),
                "Feature policy required"
            );
            let mut i = Item::new(
                &id,
                &step.title,
                format!(
                    "{}\nDeliver only this milestone step. {}",
                    step.title, step.verify
                ),
            );
            i.focus = "feature".into();
            i.acceptance = vec![step.verify.clone()];
            i.publish_to = c.auto_pr.clone();
            i.order["roadmap"] = meta.clone();
            i.order["report"] = json!({"id":id,"title":step.title,"focus":"feature","evidence":i.evidence,"files":[]});
            db.items.push(i);
            created = true;
            db.items.len() - 1
        };
        let i = &db.items[idx];
        if step.card.is_none() {
            ensure!(
                i.order["roadmap"] == meta && i.title() == step.title,
                "Existing chunk changed: {}",
                step.key
            );
        }
        ensure!(
            i.order["roadmap"].is_null() || i.order["roadmap"] == meta,
            "Roadmap identity conflict for {id}"
        );
        let mut all: Vec<String> = if i.order["dependsOn"].is_null() {
            vec![]
        } else {
            serde_json::from_value(i.order["dependsOn"].clone())?
        };
        for dep in deps {
            if !all.contains(&dep)
                && (created
                    || !db.items.iter().any(|candidate| {
                        candidate.id() == dep
                            && candidate.stage == Stage::Applied
                            && !candidate.commit.is_empty()
                    }))
            {
                all.push(dep)
            }
        }
        let changed = all.len() != i.order["dependsOn"].as_array().map_or(0, Vec::len);
        let landed = i.stage == Stage::Applied && !i.commit.is_empty();
        if changed && !landed {
            ensure!(
                matches!(i.stage, Stage::Queued | Stage::Blocked)
                    && db.active_for(&id).is_none()
                    && i.pending.is_none()
                    && i.report_checkpoint.is_none()
                    && i.publication.is_none()
                    && i.reconciling.is_none()
                    && i.resolution.is_none()
                    && i.check_input_at.is_none()
                    && !i.order["pullRequest"].is_object()
                    && !i.order["adoptedCommits"].is_array()
                    && i.order["report"]["unblocks"].is_null()
                    && !db
                        .items
                        .iter()
                        .any(|child| child.order["report"]["unblocks"]["id"] == id),
                "Cannot change claimed or protected card {id}"
            );
            let i = &mut db.items[idx];
            i.order["roadmap"] = meta.clone();
            i.order["dependsOn"] = json!(all);
            if i.order["report"].is_object() {
                i.order["report"]["dependsOn"] = json!(all);
            }
            i.revision += 1;
        }
        if !landed && db.items[idx].order["roadmap"] != meta {
            ensure!(
                db.items[idx].order["roadmap"].is_null(),
                "Existing milestone changed for {id}"
            );
            db.items[idx].order["roadmap"] = meta;
        }
        let waiting = board::waiting_for(db, &db.items[idx]);
        let i = &db.items[idx];
        ids.insert(step.key.clone(), id.clone());
        rows.push(json!({"key":step.key,"id":id,"milestone":step.milestone,"title":i.title(),"verify":step.verify,"after":step.after,"new":created,"active":db.active_for(i.id()).is_some(),"repair":recovery::repair_view(i),"stage":i.stage,"waitingFor":waiting}));
    }
    // Include dependencies not listed in the plan (including indirect cycles).

    let mut done = HashSet::new();
    for id in seen {
        visit(db, &id, &mut done, &mut HashSet::new())?;
    }
    Ok(json!({"project":plan.project,"outcome":plan.outcome,"chunks":rows}))
}

pub fn goal(item: &Item) -> String {
    let project = item.project_goal.as_deref().unwrap_or_default();
    let meta = &item.order["roadmap"];
    if let Some(outcome) = meta["outcome"].as_str() {
        format!(
            "Roadmap outcome: {outcome}\nCurrent milestone: {}\nDeliver only this card. Check: {}\nKeep project constraints. Other goals are background context: {project}",
            meta["milestone"], meta["verify"]
        )
    } else {
        project.to_owned()
    }
}

fn visit(db: &Db, id: &str, done: &mut HashSet<String>, path: &mut HashSet<String>) -> Result<()> {
    if done.contains(id) {
        return Ok(());
    }
    ensure!(path.insert(id.into()), "Dependency cycle at {id}");
    let i = db
        .items
        .iter()
        .find(|i| i.id() == id)
        .context("Unknown board prerequisite")?;
    if let Some(deps) = i.order["dependsOn"].as_array() {
        for dep in deps {
            visit(db, dep.as_str().context("Invalid dependency")?, done, path)?;
        }
    }
    path.remove(id);
    done.insert(id.into());
    Ok(())
}

pub fn run(c: &Config, file: &Path, install: bool) -> Result<V> {
    let _lock = if install { Some(c.lock()?) } else { None };
    let mut db = c.read()?;
    let raw: V = serde_json::from_slice(&fs::read(file)?)?;
    let mut result = if raw.get("milestones").is_some() {
        wave::prepare(c, &mut db, serde_json::from_value(raw)?)?
    } else {
        ensure!(db.wave.is_none(), "A rolling roadmap owns this board");
        compile(c, &mut db, serde_json::from_value(raw)?)?
    };
    if install {
        ensure!(
            result["busy"].as_array().is_none_or(|b| b.is_empty()),
            "Finish active work before adopting this plan"
        );
        c.save(&db)?;
    }
    result["installed"] = install.into();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cfg(dir: &Path, project: &str) -> Result<Config> {
        Ok(serde_json::from_value(
            json!({"name":"test","repository":project,"repo":dir,"state":dir,"branch":"main","minutes":30,"port":4021,"available":["feature"],"helium_execution":true}),
        )?)
    }

    #[test]
    fn both_plans_preserve_work_and_gate_on_landed_commits() -> Result<()> {
        for (src, expected) in [
            (include_str!("../roadmaps/static/rust-roblox.json"), 13),
            (include_str!("../roadmaps/static/ps2lift.json"), 10),
        ] {
            let root = tempfile::tempdir()?;
            let plan: Plan = serde_json::from_str(src)?;
            let c = cfg(root.path(), &plan.project)?;
            let mut db = c.read()?;
            for step in &plan.chunks {
                if let Some(id) = &step.card {
                    let mut i = Item::new(id, &step.title, "existing request".into());
                    if step.key == "bindings" {
                        i.stage = Stage::Blocked;
                        i.patch = "preserved".into();
                        i.acceptance = vec!["original check".into()];
                    }
                    db.items.push(i);
                }
            }
            c.save(&db)?;
            let before = fs::read(c.db())?;
            let file = root.path().join("plan.json");
            fs::write(&file, src)?;
            let preview = run(&c, &file, false)?;
            assert_eq!(fs::read(c.db())?, before);
            assert_eq!(
                preview["chunks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|x| x["new"] == true)
                    .count(),
                expected
            );
            let lock = c.lock()?;
            assert!(run(&c, &file, true).is_err());
            drop(lock);
            run(&c, &file, true)?;
            let installed = fs::read(c.db())?;
            run(&c, &file, true)?;
            assert_eq!(installed, fs::read(c.db())?);
            let mut db = c.read()?;
            assert_eq!(db.items.len(), plan.chunks.len());
            assert!(engine::queue(&db, true, Utc::now()).is_empty());
            for i in &db.items {
                if i.patch == "preserved" {
                    assert_eq!(i.acceptance, ["original check"]);
                    assert!(!board::waiting_for(&db, i).is_empty());
                }
                assert!(goal(i).contains(&plan.outcome));
            }
            for (idx, step) in plan.chunks.iter().enumerate() {
                let pos = db
                    .items
                    .iter()
                    .position(|i| i.id() == preview["chunks"][idx]["id"])
                    .unwrap();
                assert!(
                    board::waiting_for(&db, &db.items[pos]).is_empty(),
                    "{}",
                    step.key
                );
                db.items[pos].stage = Stage::Applied;
                if let Some(child) = plan.chunks.iter().position(|s| s.after.contains(&step.key)) {
                    let target = db
                        .items
                        .iter()
                        .find(|i| i.id() == preview["chunks"][child]["id"])
                        .unwrap();
                    assert!(board::waiting_for(&db, target).contains(&db.items[pos].id()));
                }
                db.items[pos].commit = "landed".into();
            }
        }
        Ok(())
    }

    #[test]
    fn invalid_imports_never_partially_write() -> Result<()> {
        let root = tempfile::tempdir()?;
        let c = cfg(root.path(), "demo")?;
        let mut db = c.read()?;
        let mut a = Item::new("a", "A", String::new());
        a.order["dependsOn"] = json!(["b"]);
        db.items = vec![a, Item::new("b", "B", String::new())];
        c.save(&db)?;
        let before = fs::read(c.db())?;
        let file = root.path().join("bad.json");
        let chunk = |key: &str, card: &str, after: Vec<&str>| json!({"key":key,"card":card,"after":after,"milestone":"M","title":key,"verify":"Test that the output matches the fixture"});
        for (key, id, dep) in [
            ("a", "b", "a"),
            ("b", "missing", "a"),
            ("b", "b", "unknown"),
            ("b", "b", "a"),
        ] {
            fs::write(&file,json!({"project":"demo","outcome":"Test","chunks":[chunk("a","a",vec![]),chunk(key,id,vec![dep])]}).to_string())?;
            assert!(run(&c, &file, true).is_err());
            assert_eq!(before, fs::read(c.db())?);
        }
        Ok(())
    }
}
