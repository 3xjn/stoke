//! The board is a view of the worker's queue, with one source of truth for claims.
use super::*;

#[derive(Subcommand)]
pub enum Command {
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
    },
    /// Show the project's board as JSON, including current work and review items.
    List {
        #[arg(long)]
        project: String,
    },
}

pub fn cli(hub: &registry::Hub, command: Command) -> Result<()> {
    let project = match &command {
        Command::Add { project, .. } | Command::List { project } => project,
    };
    let c = hub.select(Some(project))?;
    c.validate()?;
    let result = match command {
        Command::Add {
            title,
            description,
            unblocks,
            ..
        } => reports::card(c, title, description, true, unblocks)?,
        Command::List { .. } => {
            let mut db = c.read()?;
            reports::collect(c, &mut db)?;
            let positions = positions(&db);
            let cards:Vec<_>=db.items.iter().enumerate().map(|(index,i)|{
                let (lane,status)=state(i,db.active.as_ref());
                json!({"id":i.id(),"title":i.title(),"stage":lane,"workStatus":status,"queuePosition":positions[index],"priority":i.order["priority"]==true,
                    "acceptance":i.acceptance,"acceptanceEvidence":i.order["acceptanceEvidence"],"experimentArchived":i.order["experimentArchived"],"experimentReason":i.order["experimentReason"],
                    "source":if i.id().starts_with("scan-"){"investigator"}else{"submitted"},
                    "threadId":i.order["threadId"],"pullRequest":i.order["pullRequest"]})
            }).collect();
            json!({"project":c.repository,"paused":Work::load(c)?.paused,"cards":cards})
        }
    };
    println!("{result}");
    Ok(())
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

fn state(i: &Item, active: Option<&V>) -> (&'static str, Option<&'static str>) {
    if let Some(a) = active.filter(|a| a["id"] == i.id()) {
        let status = match a["stage"].as_str() {
            Some("selecting checks") => "selecting",
            Some("repair") => "repair",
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

pub fn annotate(i: &Item, active: Option<&V>, o: &mut V) {
    let (lane, status) = state(i, active);
    o["boardStage"] = lane.into();
    o["active"] = (lane == "working").into();
    if let Some(status) = status {
        o["workStatus"] = status.into();
    }
    let waiting = lane == "backlog" && backlog(i);
    if waiting || i.order["manualDone"] == true {
        o["manualCard"] = true.into();
        o["backlog"] = waiting.into();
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
    ensure!(
        !db.active.as_ref().is_some_and(|a| a["id"] == id),
        "Task already running"
    );
    let mut next = db.clone();
    match req.action.as_str() {
        "start" if backlog(item) => {
            for other in &mut next.items {
                if other.order["priority"] == true {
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
        assert_eq!(state(&db.items[0], None).0, "backlog");
        act("start", id)?;
        assert_eq!(c.read()?.items[0].order["priority"], true);
        act("complete", id)?;
        assert_eq!(state(&c.read()?.items[0], None).0, "done");
        act("reopen", id)?;
        assert_eq!(state(&c.read()?.items[0], None).0, "backlog");
        shared.lock().unwrap().items[0].order["started"] = true.into();
        assert!(act("complete", id).is_err());
        let db = shared.lock().unwrap();
        let active = json!({"id":id,"stage":"testing"});
        assert_eq!(
            state(&db.items[0], Some(&active)),
            ("working", Some("testing"))
        );
        assert_eq!(state(&db.items[0], None), ("backlog", Some("resume")));
        let mut check = db.items[0].clone();
        check.stage = Stage::Checking;
        check.order["id"] = "different".into();
        assert_eq!(state(&check, Some(&active)), ("backlog", Some("recheck")));
        check.patch = "first".into();
        check.reviewed_scope = check.scope_key();
        assert!(check.scope_verified());
        check.evidence.push_str("new instructions");
        assert!(!check.scope_verified());
        check.reviewed_scope = check.scope_key();
        check.patch.push_str("changed");
        assert!(!check.scope_verified());
        check.block_scope("Wrong task");
        assert_eq!(state(&check, None), ("review", Some("blocked")));
        assert!(check.patch.is_empty() && !check.scope_verified());
        assert_eq!(check.failure, "Wrong task");
        check.stage = Stage::Apply;
        assert_eq!(state(&check, None), ("backlog", Some("apply")));
        Ok(())
    }
}
