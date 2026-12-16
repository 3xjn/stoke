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
            title, description, ..
        } => reports::card(c, title, description, true)?,
        Command::List { .. } => {
            let mut db = c.read()?;
            reports::collect(c, &mut db)?;
            let cards:Vec<_>=db.items.iter().map(|i|{
                json!({"id":i.id(),"title":i.title(),"stage":stage(i),"priority":i.order["priority"]==true,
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

fn stage(i: &Item) -> &'static str {
    if backlog(i) {
        return "backlog";
    }
    if i.check_input_at.is_some() {
        return "review";
    }
    match i.stage {
        Stage::Ready | Stage::Blocked => "review",
        Stage::Queued | Stage::Apply | Stage::Checking => "working",
        Stage::Clear | Stage::Applied | Stage::Archived => "done",
    }
}

pub fn annotate(i: &Item, o: &mut V) {
    o["boardStage"] = stage(i).into();
    let waiting = backlog(i);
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
        assert_eq!(stage(&db.items[0]), "backlog");
        act("start", id)?;
        assert_eq!(c.read()?.items[0].order["priority"], true);
        act("complete", id)?;
        assert_eq!(stage(&c.read()?.items[0]), "done");
        act("reopen", id)?;
        assert_eq!(stage(&c.read()?.items[0]), "backlog");
        shared.lock().unwrap().items[0].order["started"] = true.into();
        assert!(act("complete", id).is_err());
        assert_eq!(stage(&shared.lock().unwrap().items[0]), "working");
        Ok(())
    }
}
