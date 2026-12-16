use super::*;
use std::io::{Read, Seek};

#[derive(Clone, Serialize, Deserialize)]
pub struct Turn {
    pub base: String,
    branch: String,
    thread: String,
    run: String,
}

fn call(c: &Config, request: V) -> Result<V> {
    ensure!(
        c.t3_bridge.is_absolute() && c.t3_bridge.is_file(),
        "Configure t3_bridge to point to the local T3 host client"
    );
    let out = tempfile::tempfile()?;
    let mut cmd = agents::command(c.t3_bridge.parent().unwrap(), "node");
    cmd.arg("--disable-warning=ExperimentalWarning")
        .arg(&c.t3_bridge)
        .stdout(out.try_clone()?);
    agents::run(
        &mut cmd,
        "T3 host client",
        &request.to_string(),
        Duration::from_secs(90),
    )
    .context("Check the T3 desktop connection and project registration")?;
    let mut out = out;
    out.rewind()?;
    Ok(serde_json::from_reader(out.take(65536))?)
}

fn text<'a>(v: &'a V, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("T3 omitted {key}"))
}

fn launch(c: &Config, base: &str, title: &str, message: String, schema: V) -> Result<Turn> {
    let id = nonce();
    let branch = format!("stoke/run-{id}");
    let reply = call(
        c,
        json!({"action":"launch","repo":c.repo,"base":base,"branch":branch,
        "title":format!("Stoke · {}",title.chars().take(70).collect::<String>()),
        "message":message,"outputSchema":schema,"provider":"claudeAgent","model":agents::SONNET,"requestId":id}),
    )?;
    Ok(Turn {
        base: base.into(),
        branch,
        thread: text(&reply, "threadId")?.into(),
        run: text(&reply, "runId")?.into(),
    })
}

impl Turn {
    fn completed(&self, response: V) -> Result<Option<(V, PathBuf)>> {
        ensure!(
            response["latestRunId"] == self.run,
            "Another turn took over this worktree. Review it in T3."
        );
        if response["timedOut"] == true || response["waitingForInput"] == true {
            return Ok(None);
        }
        let status = text(&response, "status")?;
        ensure!(
            status == "completed",
            "T3 run {status}. Open the thread to review it."
        );
        ensure!(
            response["branch"] == self.branch,
            "T3 worktree branch changed"
        );
        let dir = PathBuf::from(text(&response, "worktreePath")?);
        ensure!(dir.is_absolute(), "Missing T3 worktree");
        ensure!(
            response["output"].is_object(),
            "T3 run ended without structured findings"
        );
        Ok(Some((response["output"].clone(), dir)))
    }
}

// Keep the original turn across restarts. An interrupted or superseded run
// belongs to the user and must never trigger a second worker automatically.
pub fn execute(
    c: &Config,
    d: &Shared,
    item: &mut Item,
    base: &str,
    policy: &Policy,
    conflict: Option<(String, V)>,
) -> Result<Option<(V, PathBuf)>> {
    if item.pending.is_none() {
        let (message, schema) = conflict.unwrap_or_else(|| {
            agents::assignment(
                item.title(),
                &item.evidence,
                &item.patch,
                &item.failure,
                item.project_goal.as_deref().unwrap_or_default(),
                &item.acceptance,
                policy,
            )
        });
        let title = if item.reconciling.is_some() {
            format!("Resolve overlap in {}", item.title())
        } else {
            item.title().to_string()
        };
        let turn = launch(c, base, &title, message, schema)?;
        item.order["threadId"] = json!(turn.thread);
        item.pending = Some(turn);
    }
    let turn = item.pending.as_ref().unwrap();
    {
        let mut db = d.lock().unwrap();
        *db.items
            .iter_mut()
            .find(|i| i.id() == item.id())
            .context("Missing task")? = item.clone();
        if let Some(a) = db.active.as_mut() {
            a["threadId"] = json!(turn.thread);
        }
        c.save(&db)?;
    }
    loop {
        if c.state.join("drain").exists() {
            return Ok(None);
        }
        let response = call(
            c,
            json!({"action":"wait","threadId":turn.thread,"runId":turn.run,"probe":item.check_input_at.is_some()}),
        )?;
        let waiting = response["waitingForInput"] == true;
        let result = turn.completed(response);
        if !matches!(result, Ok(None)) {
            item.pending = None;
            return result;
        }
        if waiting {
            item.check_input_at = Some(Utc::now() + chrono::Duration::seconds(60));
            return Ok(None);
        }
        if item.check_input_at.take().is_some() {
            // The owner responded. Restore the original live run without launching another.
            let mut db = d.lock().unwrap();
            if let Some(i) = db.items.iter_mut().find(|i| i.id() == item.id()) {
                i.check_input_at = None;
            }
            db.active = Some(
                json!({"id":item.id(),"title":item.title(),"model":agents::SONNET,"stage":"execute","threadId":turn.thread}),
            );
            c.save(&db)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_consume_the_assigned_turn_and_branch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let turn = Turn {
            base: "base".into(),
            branch: "stoke/run-test".into(),
            thread: "mcp:launch:test".into(),
            run: "first".into(),
        };
        let mut r = json!({"latestRunId":"first","branch":turn.branch,"worktreePath":dir.path(),"status":"completed","output":{"status":"clear"}});
        let (_, path) = turn.completed(r.clone())?.unwrap();
        assert_eq!(path, dir.path());
        for key in ["waitingForInput", "timedOut"] {
            r[key] = true.into();
            assert!(turn.completed(r.clone())?.is_none());
            r[key] = false.into();
        }
        for (key, value) in [
            ("status", "interrupted"),
            ("status", "failed"),
            ("latestRunId", "second"),
            ("branch", "main"),
            ("worktreePath", ""),
        ] {
            let mut bad = r.clone();
            bad[key] = value.into();
            assert!(turn.completed(bad).is_err());
        }
        r["output"] = V::Null;
        assert!(turn.completed(r).is_err());
        Ok(())
    }
}
