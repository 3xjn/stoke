//! The board is a view of the worker's queue, with one source of truth for claims.
use super::*;

#[derive(Subcommand)]
pub enum Command {
    /// Preview a milestone plan. Install only with the worker stopped.
    Roadmap {
        #[arg(long)]
        project: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        install: bool,
    },
    /// Queue a task for the project worker. It may start immediately.
    Add {
        #[arg(long)]
        project: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        description: String,
        /// Revisit this blocked card once the prerequisite has landed.
        #[arg(long)]
        unblocks: Option<String>,
        /// Wait for these cards to land in the project branch. Repeat for multiple cards.
        #[arg(long, conflicts_with = "unblocks")]
        depends_on: Vec<String>,
    },
    /// Show the project's board as JSON, including current work and review items.
    List {
        #[arg(long)]
        project: String,
    },
}

pub fn cli(hub: &registry::Hub, command: Command) -> Result<()> {
    let project = match &command {
        Command::Roadmap { project, .. }
        | Command::Add { project, .. }
        | Command::List { project } => project,
    };
    let c = hub.select(Some(project))?;
    c.validate()?;
    let result = match command {
        Command::Roadmap { file, install, .. } => roadmap::run(c, &file, install)?,
        Command::Add {
            title,
            description,
            unblocks,
            depends_on,
            ..
        } => reports::card(c, title, description, true, unblocks, depends_on)?,
        Command::List { .. } => {
            let mut db = c.read()?;
            reports::collect(c, &mut db)?;
            let positions = positions(&db);
            let cards:Vec<_>=db.items.iter().enumerate().map(|(index,i)|{
                let waiting = waiting_for(&db, i);
                let (lane,status)=state(i,db.active_for(i.id()), &waiting);
                json!({"id":i.id(),"title":i.title(),"stage":lane,"workStatus":status,"queuePosition":positions[index],"priority":i.order["priority"]==true,
                    "roadmap":i.order["roadmap"],"repair":recovery::repair_view(i),"dependsOn":i.order["dependsOn"], "waitingFor":waiting,
                    "acceptance":i.acceptance,"acceptanceEvidence":i.order["acceptanceEvidence"],"experimentArchived":i.order["experimentArchived"],"experimentReason":i.order["experimentReason"],
                    "source":if i.id().starts_with("scan-"){"investigator"}else{"submitted"},
                    "threadId":i.order["threadId"],"pullRequest":i.order["pullRequest"]})
            }).collect();
            json!({"wave":db.wave,"project":c.repository,"workers":c.workers,"paused":Work::load(c)?.paused,"cards":cards})
        }
    };
    println!("{result}");
    Ok(())
}

pub(crate) fn waiting_for<'a>(db: &'a Db, item: &'a Item) -> Vec<&'a str> {
    let landed = |i: &Item| i.stage == Stage::Applied && !i.commit.is_empty();
    let mut waiting = match &item.order["dependsOn"] {
        V::Null => vec![],
        V::Array(ids) => ids
            .iter()
            .map(|v| v.as_str().unwrap_or("invalid prerequisite"))
            .filter(|id| !db.items.iter().any(|i| i.id() == *id && landed(i)))
            .collect(),
        _ => vec!["invalid dependency list"],
    };
    // A recovery card points back to one blocked revision. A manual retry
    // or a later failure of the parent must never inherit an old wait.
    if item.stage == Stage::Blocked {
        for child in &db.items {
            let link = &child.order["report"]["unblocks"];
            if link["id"] == item.id()
                && link["revision"] == item.revision
                && child.id() != item.id()
                && !matches!(child.stage, Stage::Archived | Stage::Clear)
                && !landed(child)
                && !waiting.contains(&child.id())
            {
                waiting.push(child.id());
            }
        }
    }
    waiting
}

fn backlog(i: &Item) -> bool {
    i.stage == Stage::Queued
        && i.order["started"] != true
        && i.pending.is_none()
        && i.reconciling.is_none()
        && i.attempts == 0
        && i.patch.is_empty()
        && i.check_input_at.is_none()
}

pub fn positions(db: &Db) -> Vec<Option<usize>> {
    let mut result = vec![None; db.items.len()];
    for (rank, idx) in engine::queue(db, false, Utc::now()).into_iter().enumerate() {
        result[idx] = Some(rank + 1);
    }
    result
}

fn state(i: &Item, active: Option<&V>, waiting: &[&str]) -> (&'static str, Option<&'static str>) {
    if let Some(a) = active.filter(|a| a["id"] == i.id()) {
        let status = match a["stage"].as_str() {
            Some("selecting checks") => "selecting",
            Some("repair") => "repair",
            Some("reconnecting") => "reconnecting",
            Some("testing") => "testing",
            Some("review") => "review",
            Some("publishing") => "publishing",
            Some("resolving") => "resolving",
            Some("apply") => "applying",
            _ => "execute",
        };
        return ("working", Some(status));
    }
    if i.check_input_at.is_some() {
        return ("review", Some("input"));
    }
    match i.stage {
        Stage::Ready => ("review", None),
        Stage::Blocked if !waiting.is_empty() => ("backlog", None),
        Stage::Blocked => ("review", Some("blocked")),
        Stage::Checking => ("backlog", Some("recheck")),
        Stage::Apply => ("backlog", Some("apply")),
        Stage::Queued if backlog(i) => ("backlog", None),
        Stage::Queued if i.pending.is_some() || i.attempts == 0 && i.failure.is_empty() => {
            ("backlog", Some("resume"))
        }
        Stage::Queued => ("backlog", Some("retry")),
        Stage::Clear | Stage::Applied | Stage::Archived => ("done", None),
    }
}

pub fn annotate(i: &Item, active: Option<&V>, waiting: &[&str], o: &mut V) {
    let (lane, status) = state(i, active, waiting);
    o["wave"] = i.order["wave"].clone();
    o["roadmap"] = i.order["roadmap"].clone();
    o["repair"] = recovery::repair_view(i);
    o["boardStage"] = lane.into();
    o["active"] = (lane == "working").into();
    if let Some(status) = status {
        o["workStatus"] = status.into();
    }
    let queued = lane == "backlog" && backlog(i);
    let manual = queued || i.order["manualDone"] == true;
    if manual {
        o["manualCard"] = true.into();
        o["backlog"] = queued.into();
    }
    if manual || (lane == "backlog" && !waiting.is_empty()) {
        o["description"] = json!(
            i.order["report"]["evidence"]
                .as_str()
                .unwrap_or(&i.evidence)
        );
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    token: String,
    action: String,
    id: Option<String>,
    title: Option<String>,
    description: Option<String>,
}

pub fn change(c: &Config, d: &Shared, secret: &str, raw: &[u8]) -> Result<V> {
    let req: Change = serde_json::from_slice(raw).context("Invalid card request")?;
    ensure!(
        Work::load(c)?.public(c, secret)["token"] == req.token,
        "Project settings changed. Refresh the board."
    );
    let mut db = d.lock().unwrap();
    if req.action == "add" {
        let receipt = reports::card(
            c,
            req.title.context("Enter a title")?,
            req.description.unwrap_or_default(),
            false,
            None,
            vec![],
        )?;
        if reports::collect(c, &mut db)? {
            c.save(&db)?
        }
        return Ok(receipt);
    }
    let id = req.id.context("Choose a card")?;
    let idx = db
        .items
        .iter()
        .position(|i| i.id() == id)
        .context("Unknown card")?;
    let item = &db.items[idx];
    ensure!(db.active_for(&id).is_none(), "Task already running");
    let mut next = db.clone();
    match req.action.as_str() {
        "start" if backlog(item) => {
            ensure!(
                waiting_for(&db, item).is_empty(),
                "Waiting for prerequisites to land"
            );
            for other in &mut next.items {
                if other.order["priority"] == true && db.active_for(other.id()).is_none() {
                    other.order["priority"] = false.into();
                }
            }
            next.items[idx].order["priority"] = true.into();
        }
        "complete" if backlog(item) => {
            let card = &mut next.items[idx];
            card.stage = Stage::Archived;
            card.order["manualDone"] = true.into();
            card.order["priority"] = false.into();
        }
        "reopen" if item.stage == Stage::Archived && item.order["manualDone"] == true => {
            let card = &mut next.items[idx];
            card.stage = Stage::Queued;
            card.order["manualDone"] = false.into();
            card.order["at"] = json!(Utc::now());
        }
        _ => anyhow::bail!("This card has changed. Refresh the board."),
    }
    c.save(&next)?;
    *db = next;
    Ok(json!({"id":id}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_waits_only_for_live_children_of_the_blocked_revision() {
        let mut parent = Item::new("parent", "Parent", String::new());
        parent.block_scope("Missing fixture");
        parent.revision = 2;
        let mut child = Item::new("child", "Child", String::new());
        child.order["report"] = json!({"unblocks":{"id":"parent","revision":2}});
        let mut db = Db {
            items: vec![parent, child],
            ..Db::default()
        };
        for stage in [
            Stage::Queued,
            Stage::Checking,
            Stage::Ready,
            Stage::Apply,
            Stage::Blocked,
            Stage::Applied,
        ] {
            db.items[1].stage = stage;
            assert_eq!(waiting_for(&db, &db.items[0]), ["child"]);
        }
        db.items[1].commit = "merged".into();
        assert!(waiting_for(&db, &db.items[0]).is_empty());
        for stage in [Stage::Archived, Stage::Clear] {
            db.items[1].stage = stage;
            assert!(waiting_for(&db, &db.items[0]).is_empty());
        }
        db.items[1].stage = Stage::Queued;
        db.items[0].revision += 1;
        assert!(waiting_for(&db, &db.items[0]).is_empty());
        db.items[0].revision = 2;
        db.items[0].stage = Stage::Queued;
        assert_eq!(positions(&db).iter().flatten().count(), 2);
        db.items[0].stage = Stage::Blocked;
        db.items[0].order["dependsOn"] = json!(["other", "child"]);
        assert_eq!(waiting_for(&db, &db.items[0]), ["other", "child"]);
    }

    #[test]
    fn prerequisites_survive_restart_and_require_landed_commits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c: Config = serde_json::from_value(
            json!({"repo":dir.path(),"state":dir.path(),"port":3939,"name":"demo","repository":"demo","branch":"main","minutes":30}),
        )?;
        c.validate()?;
        let add = |name: &str, deps: Vec<String>| {
            reports::card(&c, name.into(), String::new(), true, None, deps)
        };
        let a = add("A", vec![])?["id"].as_str().unwrap().to_owned();
        let b = add("B", vec![])?["id"].as_str().unwrap().to_owned();
        assert!(add("C", vec!["unknown".into()]).is_err());
        let child = add("C", vec![a.clone(), b.clone()])?["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(add("C", vec![a.clone()]).is_err());
        assert!(add("C", vec![child.clone()]).is_err());
        let mut db = c.read()?;
        reports::collect(&c, &mut db)?;
        c.save(&db)?;
        let mut db = c.read()?;
        let idx = |id: &str| db.items.iter().position(|i| i.id() == id).unwrap();
        let (a, b, child) = (idx(&a), idx(&b), idx(&child));
        db.items[child].order["priority"] = true.into();
        assert_eq!(waiting_for(&db, &db.items[child]).len(), 2);
        db.items[a].stage = Stage::Applied;
        db.items[a].commit = "merged".into();
        for stage in [
            Stage::Ready,
            Stage::Blocked,
            Stage::Clear,
            Stage::Archived,
            Stage::Applied,
        ] {
            db.items[b].stage = stage;
            assert_eq!(positions(&db)[child], None);
        }
        db.items[b].commit = "merged too".into();
        assert_eq!(positions(&db)[child], Some(1));
        Ok(())
    }

    #[test]
    fn board_changes_respect_both_worker_claims() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c: Config = serde_json::from_value(
            json!({"repo":dir.path(),"state":dir.path(),"port":3939,"name":"demo","repository":"demo","branch":"main","minutes":30,"workers":2}),
        )?;
        let mut db = c.read()?;
        for id in ["first", "second", "next"] {
            db.items.push(Item::new(id, id, String::new()));
        }
        db.set_active(json!({"id":"first","stage":"testing"}));
        db.set_active(json!({"id":"second","stage":"review"}));
        let shared = Arc::new(Mutex::new(db));
        let token = Work::load(&c)?.public(&c, "secret")["token"].clone();
        let act = |id: &str, action: &str| {
            let raw = serde_json::to_vec(&json!({"id":id,"action":action,"token":token}))?;
            change(&c, &shared, "secret", &raw)
        };
        for id in ["first", "second"] {
            assert!(act(id, "start").is_err());
            assert!(act(id, "complete").is_err());
        }
        act("next", "start")?;
        let db = c.read()?;
        assert_eq!(positions(&db), vec![None, None, Some(1)]);
        assert_eq!(db.items[2].order["priority"], true);
        Ok(())
    }

    #[test]
    fn cards_share_the_queue_and_cannot_change_after_claim() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c: Config = serde_json::from_value(
            json!({"repo":dir.path(),"state":dir.path(),"port":3939,"name":"demo","repository":"demo","branch":"main","minutes":30}),
        )?;
        c.validate()?;
        let shared = Arc::new(Mutex::new(c.read()?));
        let token = Work::load(&c)?.public(&c, "secret")["token"].clone();
        let act = |action: &str, id: &str| {
            change(
                &c,
                &shared,
                "secret",
                json!({"action":action,"token":token,"id":id})
                    .to_string()
                    .as_bytes(),
            )
        };
        let add=json!({"action":"add","title":"Check input latency","description":"Measure a representative scene","token":token}).to_string();
        assert!(change(&c, &shared, "wrong", add.as_bytes()).is_err());
        let receipt = change(&c, &shared, "secret", add.as_bytes())?;
        let id = receipt["id"].as_str().unwrap();
        assert_eq!(
            change(&c, &shared, "secret", add.as_bytes())?["duplicate"],
            true
        );
        let db = c.read()?;
        assert_eq!(db.items.len(), 1);
        assert_eq!(state(&db.items[0], None, &[]).0, "backlog");
        act("start", id)?;
        assert_eq!(c.read()?.items[0].order["priority"], true);
        act("complete", id)?;
        assert_eq!(state(&c.read()?.items[0], None, &[]).0, "done");
        act("reopen", id)?;
        assert_eq!(state(&c.read()?.items[0], None, &[]).0, "backlog");
        shared.lock().unwrap().items[0].order["started"] = true.into();
        assert!(act("complete", id).is_err());
        let db = shared.lock().unwrap();
        let active = json!({"id":id,"stage":"testing"});
        assert_eq!(
            state(&db.items[0], Some(&active), &[]),
            ("working", Some("testing"))
        );
        assert_eq!(state(&db.items[0], None, &[]), ("backlog", Some("resume")));
        let mut check = db.items[0].clone();
        check.stage = Stage::Checking;
        check.order["id"] = "different".into();
        assert_eq!(
            state(&check, Some(&active), &[]),
            ("backlog", Some("recheck"))
        );
        check.patch = "first".into();
        check.reviewed_scope = check.scope_key();
        assert!(check.scope_verified());
        check.evidence.push_str("new instructions");
        assert!(!check.scope_verified());
        check.reviewed_scope = check.scope_key();
        check.patch.push_str("changed");
        assert!(!check.scope_verified());
        check.block_scope("Wrong task");
        assert_eq!(state(&check, None, &[]), ("review", Some("blocked")));
        assert!(check.patch.is_empty() && !check.scope_verified());
        assert_eq!(check.failure, "Wrong task");
        check.stage = Stage::Apply;
        assert_eq!(state(&check, None, &[]), ("backlog", Some("apply")));
        Ok(())
    }
}
