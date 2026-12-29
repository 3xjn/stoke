//! Publish only new approvals. The publication clone never has access to local Git objects.
use super::*;
use git::git;
use std::io::{Read, Seek};
use tempfile::TempDir;
mod merge;
use merge::{Outcome, Pull};

#[derive(Clone, Serialize, Deserialize)]
pub struct Approval {
    patch: String,
    base: String,
    tree: String,
    attempts: u8,
    retry_at: DateTime<Utc>,
    #[serde(default)]
    pull: Option<Pull>,
    #[serde(default)]
    initial_wait: bool,
    #[serde(default)]
    game_gate: Option<PathBuf>,
}

impl Approval {
    pub fn rebase(&mut self, base: String, tree: String) {
        self.base = base;
        self.tree = tree;
    }
    pub fn has_pull(&self) -> bool {
        self.pull.is_some()
    }
}

pub fn approve(c: &Config, i: &mut Item, tree: String) {
    if i.publish_to.is_none()
        || i.publish_to != c.auto_pr
        || i.order["pullRequest"]["url"].is_string()
    {
        return;
    }
    i.publication = Some(Approval {
        patch: digest(&i.patch),
        base: i.base.clone(),
        tree,
        attempts: 0,
        retry_at: Utc::now(),
        pull: None,
        initial_wait: false,
        game_gate: c.game_benchmark.clone(),
    });
    i.order.as_object_mut().unwrap().remove("pullRequest");
}

pub fn due(c: &Config, i: &Item, now: DateTime<Utc>) -> bool {
    i.stage == Stage::Ready
        && i.scope_verified()
        && i.publish_to.is_some()
        && i.publish_to == c.auto_pr
        && i.publication
            .as_ref()
            .is_some_and(|p| p.base == i.base && p.attempts < 3 && p.retry_at <= now)
}

pub fn pending(c: &Config, i: &Item) -> bool {
    c.auto_merge
        && i.stage == Stage::Ready
        && i.publish_to.is_some()
        && i.publish_to == c.auto_pr
        && i.scope_verified()
        && i.publication
            .as_ref()
            .is_some_and(|a| a.pull.is_some() && a.base == i.base && a.attempts < 3)
}

pub fn settling(c: &Config, i: &Item) -> bool {
    pending(c, i) && i.publication.as_ref().is_some_and(|a| a.initial_wait)
}

// Keep one auto-merge PR in flight per project. An approved sibling stays
// local until the first PR settles and the dispatcher refreshes the base.
pub fn next<'a>(c: &Config, db: &'a Db, now: DateTime<Utc>) -> Option<&'a Item> {
    let polling = db.items.iter().any(|i| pending(c, i));
    db.items
        .iter()
        .enumerate()
        .filter(|(_, i)| {
            due(c, i, now)
                && (crate::health::allows(db, i) || pending(c, i))
                && crate::wave::eligible(db, i)
                && (!polling || pending(c, i))
                && db.active_for(i.id()).is_none()
                && board::waiting_for(db, i).is_empty()
        })
        .min_by_key(|(idx, i)| {
            let urgent = i.order["priority"] == true || crate::probe::is_probe_card(i);
            let is_scan = i.id().starts_with("scan-");
            (
                u8::from(!pending(c, i)),
                u8::from(!urgent),
                u8::from(is_scan),
                *idx,
            )
        })
        .map(|(_, i)| i)
}

pub fn busy(c: &Config, i: &Item) -> bool {
    i.order["pullRequest"]["status"] == "publishing"
        || (due(c, i, Utc::now()) && Work::load(c).is_ok_and(|w| !w.paused))
}

pub(crate) fn destination(c: &Config) -> Result<(&str, String)> {
    let repo = c.auto_pr.as_deref().context("Auto PR disabled")?;
    let pattern = regex::Regex::new(r"^[A-Za-z0-9][-A-Za-z0-9]*/[A-Za-z0-9_.-]+$")?;
    ensure!(
        pattern.is_match(repo) && !matches!(repo.split('/').next_back(), Some("." | "..")),
        "Set auto_pr to the GitHub owner/repository"
    );
    let url = format!("https://github.com/{repo}.git");
    let origin = git(&c.repo, &["remote", "get-url", "--push", "--all", "origin"])?;
    let target = origin.trim().trim_end_matches('/').trim_end_matches(".git");
    ensure!(
        [
            "https://github.com/",
            "git@github.com:",
            "ssh://git@github.com/"
        ]
        .iter()
        .any(|p| target.eq_ignore_ascii_case(&format!("{p}{repo}"))),
        "GitHub origin does not match auto_pr"
    );
    Ok((repo, url))
}

// Bound network calls and keep authentication diagnostics out of the Inbox.
pub(crate) fn call(
    dir: &Path,
    tool: &str,
    args: &[&str],
    input: &str,
    label: &str,
) -> Result<String> {
    let mut cmd = agents::command(dir, tool);
    let mut out = tempfile::tempfile()?;
    cmd.args(args)
        .stdout(out.try_clone()?)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_HOST", "github.com");
    agents::run(&mut cmd, label, input, Duration::from_secs(120)).map_err(|_| {
        anyhow::anyhow!(
            "{label} failed. Check credentials, connectivity and repository permissions."
        )
    })?;
    out.rewind()?;
    let mut text = String::new();
    out.take(65536).read_to_string(&mut text)?;
    Ok(text.trim().to_owned())
}

fn remote_base(url: &str, branch: &str) -> Result<(TempDir, String)> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    git(root, &["check-ref-format", &format!("refs/heads/{branch}")])?;
    ensure!(
        git(root, &["ls-remote", "--get-url", url])?.trim() == url,
        "Refusing a rewritten Git destination"
    );
    call(
        root,
        "git",
        &[
            "fetch",
            "--no-tags",
            "--depth=1",
            url,
            &format!("refs/heads/{branch}"),
        ],
        "",
        "Fetching GitHub base",
    )?;
    git(root, &["checkout", "-q", "-B", "stoke-base", "FETCH_HEAD"])?;
    let head = git::head(root, "stoke-base")?;
    Ok((dir, head))
}

fn candidate(c: &Config, root: &Path, base: &str, i: &Item, approval: &Approval) -> Result<String> {
    let policy = c.policy_for(i)?;
    ensure!(
        approval.patch == digest(&i.patch) && approval.base == i.base,
        "Local approval changed"
    );
    let tree = if base == approval.base {
        approval.tree.clone()
    } else {
        let (tree, paths, checks) = git::tested_tree(root, base, &i.patch, &policy)
            .context("The fix did not apply or pass checks on GitHub's branch. Local Apply remains separate.")?;
        ensure!(paths == i.files, "Patch scope changed on GitHub");
        agents::review(
            root,
            i.title(),
            &i.evidence,
            &i.review_context().to_string(),
            &i.patch,
            &policy,
            &checks,
        )
        .context("Independent review did not approve the fix on GitHub's branch")?;
        tree
    };
    git::run(root, None, &["apply", "--cached", "-"], &i.patch)
        .context("Cannot reconstruct the reviewed patch")?;
    ensure!(
        git(root, &["write-tree"])?.trim() == tree
            && git::files(root, base, &tree, &policy)? == i.files,
        "Outgoing tree differs from the tested fix"
    );
    Ok(tree)
}

// Only the owner checkout selects attribution. Never take it from a proposed patch.
fn bot_email(repo: &Path) -> Result<String> {
    let config = git(repo, &["config", "--local", "--list", "--name-only"])?;
    if !config
        .lines()
        .any(|key| key.eq_ignore_ascii_case("stoke.botEmail"))
    {
        return Ok("stoke@localhost".into());
    }
    let value = git(repo, &["config", "--local", "--get", "stoke.botEmail"])?;
    let email = value.trim();
    ensure!(
        regex::Regex::new(r"^[1-9][0-9]*\+[a-z0-9-]+\[bot\]@users\.noreply\.github\.com$")?
            .is_match(email),
        "Expected a GitHub App bot noreply address in stoke.botEmail"
    );
    Ok(email.to_owned())
}

#[allow(clippy::too_many_arguments)]
fn push(
    repo: &Path,
    root: &Path,
    url: &str,
    branch: &str,
    base: &str,
    tree: &str,
    subject: &str,
    source: &str,
) -> Result<String> {
    let reference = format!("refs/heads/{branch}");
    let existing = call(
        root,
        "git",
        &["ls-remote", url, &reference],
        "",
        "Checking the PR branch",
    )?;
    if !existing.is_empty() {
        // Resume after a crash between push and PR creation. Never update an existing ref.
        call(
            root,
            "git",
            &["fetch", "--no-tags", url, &reference],
            "",
            "Reading the PR branch",
        )?;
        let info = git(
            root,
            &["show", "-s", "--format=%H%n%T%n%P%n%B", "FETCH_HEAD"],
        )?;
        let mut lines = info.lines();
        let id = lines.next().context("Missing PR commit")?;
        ensure!(
            lines.next() == Some(tree)
                && lines.next() == Some(base)
                && lines.any(|l| l == format!("Stoke-Source: {source}")),
            "The PR branch already exists with different work. Left it untouched."
        );
        return Ok(id.to_owned());
    }
    let message = format!("{subject}\n\nStoke-Source: {source}\n");
    let id = git::run(
        root,
        None,
        &[
            "-c",
            "user.name=stoke",
            "-c",
            &format!("user.email={}", bot_email(repo)?),
            "commit-tree",
            tree,
            "-p",
            base,
        ],
        &message,
    )?;
    let id = id.trim();
    // An empty lease requires the ref to be absent even if it appeared since ls-remote.
    call(
        root,
        "git",
        &[
            "-c",
            "push.followTags=false",
            "push",
            &format!("--force-with-lease={reference}:"),
            url,
            &format!("{id}:{reference}"),
        ],
        "",
        "Creating a new Stoke branch",
    )?;
    Ok(id.into())
}

fn api(dir: &Path, endpoint: &str, body: Option<V>) -> Result<V> {
    let mut args = vec!["api", "--hostname", "github.com", endpoint];
    if body.is_some() {
        args.extend(["--method", "POST", "--input", "-"])
    }
    args.extend(["--jq", r#"if type=="array" then map({number,base:.base.ref,head:.head.sha,repo:.head.repo.full_name}) else {number,base:.base.ref,head:.head.sha,repo:.head.repo.full_name} end"#]);
    let text = call(
        dir,
        "gh",
        &args,
        &body.map(|v| v.to_string()).unwrap_or_default(),
        "GitHub pull request API",
    )?;
    Ok(serde_json::from_str(&text)?)
}

fn link(repo: &str, base: &str, pr: &V, expected: Option<&str>) -> Result<String> {
    ensure!(
        pr["repo"]
            .as_str()
            .is_some_and(|r| r.eq_ignore_ascii_case(repo))
            && pr["base"] == base
            && expected.is_none_or(|id| pr["head"] == id),
        "Unexpected GitHub PR target or commit"
    );
    let number = pr["number"]
        .as_u64()
        .context("GitHub did not return a PR number")?;
    Ok(format!("https://github.com/{repo}/pull/{number}"))
}

fn enabled(c: &Config, repo: &str) -> Result<()> {
    ensure!(
        !Work::load(c)?.paused && !c.state.join("drain").exists() && destination(c)?.0 == repo,
        "Publishing paused or destination changed"
    );
    Ok(())
}

fn base_matches(root: &Path, url: &str, branch: &str, expected: &str) -> Result<bool> {
    let reference = format!("refs/heads/{branch}");
    let tip = call(
        root,
        "git",
        &["ls-remote", "--refs", url, &reference],
        "",
        "Confirming GitHub base",
    )?;
    let (sha, name) = tip.split_once('\t').context("GitHub branch unavailable")?;
    ensure!(name == reference, "Unexpected GitHub branch");
    Ok(sha == expected)
}

fn branch_name(i: &Item, approval: &Approval, auto_merge: bool) -> String {
    let key = if auto_merge {
        digest(&json!([i.source, approval.base, approval.patch]).to_string())
    } else {
        digest(&i.source)
    };
    format!("stoke/fix-{}", &key[..20])
}

fn receipt(c: &Config, repo: &str, pr: &V, expected: Option<&str>) -> Result<Outcome> {
    let url = link(repo, &c.branch, pr, expected)?;
    if !c.auto_merge {
        return Ok(Outcome::Open(url));
    }
    Ok(Outcome::Wait(
        Pull {
            number: pr["number"].as_u64().context("Missing PR number")?,
            head: pr["head"].as_str().context("Missing PR commit")?.into(),
        },
        "Waiting for GitHub to register checks.",
    ))
}

fn publish(c: &Config, i: &Item) -> Result<Outcome> {
    let (repo, url) = destination(c)?;
    let approval = i.publication.as_ref().context("Missing approval")?;
    ensure!(
        approval.base == i.base && approval.patch == digest(&i.patch),
        "Approval changed"
    );
    if i.focus == "performance" && approval.game_gate != c.game_benchmark {
        return Ok(Outcome::Stale);
    }
    let branch = branch_name(i, approval, c.auto_merge);
    let owner = repo.split_once('/').unwrap().0;
    let endpoint = format!("repos/{repo}/pulls");
    let dir = tempfile::tempdir()?;
    if let Some(pull) = &approval.pull {
        if !c.auto_merge {
            return Ok(Outcome::Open(pull.url(repo)));
        }
        return merge::poll(c, dir.path(), repo, &url, &branch, pull, approval);
    }
    let existing = api(
        dir.path(),
        &format!("{endpoint}?state=all&head={owner}:{branch}"),
        None,
    )?;
    if let Some(pr) = existing
        .as_array()
        .context("Invalid GitHub response")?
        .first()
    {
        return receipt(c, repo, pr, None);
    }
    let (remote, base) = remote_base(&url, &c.branch)?;
    if (c.auto_merge || (i.focus == "performance" && c.game_benchmark.is_some())) && base != approval.base {
        return Ok(Outcome::Stale);
    }
    let root = remote.path();
    let tree = candidate(c, root, &base, i, approval)?;
    let check = || -> Result<()> {
        enabled(c, repo)?;
        ensure!(
            c.auto_merge || git::head(&c.repo, &c.branch)? == i.base,
            "Local checkout changed"
        );
        Ok(())
    };
    check()?;
    if !base_matches(root, &url, &c.branch, &base)? {
        if c.auto_merge {
            return Ok(Outcome::Stale);
        }
        anyhow::bail!("GitHub branch moved during verification");
    }
    let subject = format!("Fix in {}", i.files.first().context("No changed files")?);
    let id = push(
        &c.repo, root, &url, &branch, &base, &tree, &subject, &i.source,
    )?;
    check()?;
    let title = if i.order.get("report").is_some() {
        subject
    } else {
        i.title().chars().take(120).collect()
    };
    let note = if c.auto_merge {
        "Stoke will merge this exact patch after GitHub checks and branch requirements pass."
    } else {
        "Review the diff and CI before merging."
    };
    let body = format!(
        "Stoke verified this patch against `{base}` and obtained independent review.\n\nChanged files\n\n{}\n\n{note}",
        i.files
            .iter()
            .map(|f| format!("- `{f}`"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let pr = api(
        root,
        &endpoint,
        Some(json!({"head":branch,"base":c.branch,"title":title,"body":body})),
    )?;
    receipt(c, repo, &pr, Some(&id))
}

pub fn process(c: &Config, d: &Shared, i: Item) -> Result<()> {
    {
        let mut db = d.lock().unwrap();
        let item = db
            .items
            .iter_mut()
            .find(|x| x.id() == i.id())
            .context("Missing task")?;
        if item.revision != i.revision || !due(c, item, Utc::now()) {
            return Ok(());
        }
        item.revision += 1;
        if !pending(c, item) {
            item.order["pullRequest"] = json!({"status":"publishing"});
        }
        db.set_active(json!({"id":i.id(),"title":i.title(),"stage":"publishing","model":""}));
        if let Err(error) = c.save(&db) {
            db.finish(i.id());
            return Err(error);
        }
    }
    let result = publish(c, &i);
    let mut db = d.lock().unwrap();
    db.finish(i.id());
    let item = db
        .items
        .iter_mut()
        .find(|x| x.id() == i.id())
        .context("Missing task")?;
    match result {
        Ok(Outcome::Open(url)) => {
            item.publication = None;
            item.order["pullRequest"] = json!({"status":"open","url":url});
        }
        Ok(Outcome::Wait(pull, message)) => {
            let a = item.publication.as_mut().context("Missing approval")?;
            let url = pull.url(c.auto_pr.as_deref().context("Missing destination")?);
            a.retry_at =
                Utc::now() + chrono::Duration::seconds(if a.pull.is_none() { 45 } else { 90 });
            a.initial_wait = a.pull.is_none();
            a.pull = Some(pull);
            a.attempts = 0;
            item.order["pullRequest"] = json!({"status":"open","url":url,"message":message});
        }
        Ok(Outcome::Stale) => {
            item.stage = Stage::Checking;
            item.publication = None;
            item.resolution = None;
            item.order.as_object_mut().unwrap().remove("pullRequest");
            item.report(
                "verification",
                "Stoke",
                "GitHub base changed. Rechecking the patch on the new branch tip.",
            );
        }
        Ok(Outcome::Blocked(url, message)) => {
            item.stage = Stage::Blocked;
            item.failure = message.into();
            item.publication = None;
            item.order["pullRequest"] = json!({"status":"open","url":url,"message":message});
            item.report("publish", "Stoke", message);
        }
        Ok(Outcome::Merged(url, sha)) => {
            item.stage = Stage::Applied;
            item.commit = sha;
            item.publication = None;
            item.order["pullRequest"] =
                json!({"status":"open","url":url,"message":"Merged on GitHub."});
            item.report("publish", "Stoke", "Merged on GitHub.");
        }
        Err(e) if e.is::<agents::ScopeBlock>() => {
            let reason = format!("{e:#}");
            item.block_scope(&reason);
            item.report("scope", "Stoke", &reason);
        }
        Err(e) => {
            let a = item.publication.as_mut().context("Missing approval")?;
            a.initial_wait = false;
            a.attempts += 1;
            a.retry_at = Utc::now() + chrono::Duration::minutes(5 * i64::from(a.attempts));
            let retry = if a.attempts < 3 {
                " Stoke will retry."
            } else {
                " Automatic retries exhausted."
            };
            let message = format!("{e}.{retry}");
            if let Some(pull) = &a.pull {
                let url = pull.url(c.auto_pr.as_deref().context("Missing destination")?);
                item.order["pullRequest"] = json!({"status":"open","url":url,"message":message});
                if a.attempts >= 3 {
                    item.stage = Stage::Blocked;
                    item.failure = message;
                    item.publication = None;
                }
            } else {
                item.order["pullRequest"] = json!({"status":"blocked","message":message});
            }
        }
    }
    c.save(&db)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(root: &Path) -> Result<Config> {
        let repo = root.join("project");
        fs::create_dir(&repo)?;
        git(&repo, &["init", "-q", "-b", "main"])?;
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/example/demo.git",
            ],
        )?;
        Ok(Config {
            name: "demo".into(),
            repository: "example/demo".into(),
            repo,
            branch: "main".into(),
            port: 4001,
            minutes: 30,
            workers: 1,
            auto_pr: Some("example/demo".into()),
            auto_merge: false,
            game_benchmark: None,
            local_probe: None,
            helium_execution: false,
            gemini_discovery: false,
            discovery: true,
            t3_bridge: PathBuf::new(),
            env: Default::default(),
            path_prepend: vec![],
            available: settings::defaults(),
            state: root.to_owned(),
        })
    }

    #[test]
    fn new_game_gate_invalidates_old_performance_approval() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut c = fixture(tmp.path())?;
        let mut item = Item::new("old", "perf", String::new());
        item.focus = "performance".into();
        item.publish_to = c.auto_pr.clone();
        approve(&c, &mut item, "tree".into());
        c.game_benchmark = Some(tmp.path().join("driver.py"));
        assert!(matches!(publish(&c, &item)?, Outcome::Stale));
        Ok(())
    }

    #[test]
    fn opt_in_is_per_new_task_and_destination() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut c = fixture(tmp.path())?;
        assert_eq!(destination(&c)?.0, "example/demo");
        let mut i = Item::new("example", "title", String::new());
        i.stage = Stage::Ready;
        i.reviewed_scope = i.scope_key();
        approve(&c, &mut i, "tree".into());
        assert!(!due(&c, &i, Utc::now()));
        i.publish_to = c.auto_pr.clone();
        approve(&c, &mut i, "tree".into());
        assert!(due(&c, &i, Utc::now()));
        let saved: Item = serde_json::from_slice(&serde_json::to_vec(&i)?)?;
        assert!(due(&c, &saved, Utc::now()));
        c.auto_pr = Some("example/other".into());
        assert!(destination(&c).is_err());
        assert!(!due(&c, &saved, Utc::now()));
        c.auto_pr = None;
        assert!(!due(&c, &saved, Utc::now()));
        Ok(())
    }

    #[test]
    fn two_approvals_wait_for_one_merge_at_a_time() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut c = fixture(tmp.path())?;
        c.auto_merge = true;
        c.workers = 2;
        let mut db = Db::default();
        for id in ["sdk", "rust"] {
            let mut item = Item::new(id, id, String::new());
            item.stage = Stage::Ready;
            item.publish_to = c.auto_pr.clone();
            item.reviewed_scope = item.scope_key();
            approve(&c, &mut item, "tree".into());
            db.items.push(item);
        }
        let now = Utc::now();
        let first = db.items[1].publication.as_mut().unwrap();
        first.pull = Some(Pull {
            number: 1,
            head: "head".into(),
        });
        first.retry_at = now + chrono::Duration::seconds(45);
        assert!(next(&c, &db, now).is_none());
        assert_eq!(
            next(&c, &db, now + chrono::Duration::minutes(1))
                .unwrap()
                .id(),
            "rust"
        );
        db.items[1].stage = Stage::Applied;
        assert_eq!(next(&c, &db, now).unwrap().id(), "sdk");
        Ok(())
    }

    #[test]
    fn github_receipt_requires_matching_target_and_commit() -> Result<()> {
        let pr = json!({"repo":"example/demo","base":"main","head":"abc","number":42});
        assert_eq!(
            link("example/demo", "main", &pr, Some("abc"))?,
            "https://github.com/example/demo/pull/42"
        );
        assert!(link("example/demo", "main", &pr, Some("other")).is_err());
        assert!(link("example/fork", "main", &pr, None).is_err());
        assert!(link("example/demo", "stable", &pr, None).is_err());
        Ok(())
    }

    #[test]
    fn stale_pull_base_never_deadlocks_sibling_publish() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut c = fixture(tmp.path())?;
        c.auto_merge = true;
        let mut stale = Item::new("stale", "stale", "ev".into());
        stale.stage = Stage::Ready;
        stale.base = "new_base".into();
        stale.publish_to = c.auto_pr.clone();
        stale.reviewed_scope = stale.scope_key();
        approve(&c, &mut stale, "tree1".into());
        let p = stale.publication.as_mut().unwrap();
        p.base = "old_base".into();
        p.pull = Some(Pull { number: 1, head: "abc".into() });
        assert!(!pending(&c, &stale));
        assert!(!due(&c, &stale, Utc::now()));

        let mut good = Item::new("good", "good", "ev".into());
        good.stage = Stage::Ready;
        good.base = "new_base".into();
        good.publish_to = c.auto_pr.clone();
        good.reviewed_scope = good.scope_key();
        approve(&c, &mut good, "tree2".into());
        let db = Db { items: vec![stale, good], ..Default::default() };
        assert_eq!(next(&c, &db, Utc::now()).map(Item::id), Some("good"));
        Ok(())
    }

    #[test]
    fn creates_only_the_reviewed_branch_and_recovers_after_push() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let c = fixture(tmp.path())?;
        let repo = &c.repo;
        fs::write(repo.join("a.rs"), "bad\n")?;
        fs::write(
            repo.join(".stoke.json"),
            r#"{"checks":[["git","diff","--check"]]}"#,
        )?;
        git(repo, &["add", "."])?;
        git(
            repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "base",
            ],
        )?;
        let base = git::head(repo, "main")?;
        let bare = tmp.path().join("remote.git");
        let url = bare.to_str().unwrap();
        git(repo, &["clone", "--bare", "--no-local", ".", url])?;
        fs::write(repo.join("a.rs"), "good\n")?;
        let policy = Policy::new("project")?;
        let (patch, files) = git::diff(repo, &base, &policy)?;
        let mut i = Item::new("abc", "subject", String::new());
        i.patch = patch;
        i.files = files;
        i.base = base.clone();
        i.focus = "project".into();
        i.publish_to = c.auto_pr.clone();
        let (tested, _, _) = git::tested_tree(repo, &base, &i.patch, &policy)?;
        approve(&c, &mut i, tested.clone());
        let approval = i.publication.clone().unwrap();
        fs::write(repo.join("private.txt"), "local only")?;
        git(repo, &["add", "private.txt"])?;
        git(
            repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "private",
            ],
        )?;
        fs::write(repo.join("a.rs"), "private work in progress")?;
        let (remote, tip) = remote_base(url, "main")?;
        assert_eq!(tip, base);
        let root = remote.path();
        // A fresh clone of the shallow publication base must also support verification.
        assert_eq!(git::tested_tree(root, &base, &i.patch, &policy)?.0, tested);
        let tree = candidate(&c, root, &base, &i, &approval)?;
        i.patch.push('x');
        assert!(candidate(&c, root, &base, &i, &approval).is_err());
        let branch = "stoke/fix-abc";
        assert_eq!(bot_email(repo)?, "stoke@localhost");
        git(
            repo,
            &["config", "--local", "stoke.botEmail", "bad@example.invalid"],
        )?;
        assert!(bot_email(repo).is_err());
        let email = "123+demo-app[bot]@users.noreply.github.com";
        git(repo, &["config", "--local", "stoke.botEmail", email])?;
        let id = push(repo, root, url, branch, &base, &tree, "fix", "abc")?;
        assert_eq!(
            git(&bare, &["show", "-s", "--format=%ae|%ce", &id])?.trim(),
            format!("{email}|{email}")
        );
        assert_eq!(
            git(&bare, &["show", "-s", "--format=%an|%cn", &id])?.trim(),
            "stoke|stoke"
        );
        assert_eq!(git(&bare, &["rev-parse", "main"])?.trim(), base);
        assert_eq!(git(&bare, &["rev-parse", "stoke/fix-abc^"])?.trim(), base);
        assert_eq!(git(&bare, &["show", "stoke/fix-abc:a.rs"])?.trim(), "good");
        assert!(git(&bare, &["show", "stoke/fix-abc:private.txt"]).is_err());
        assert_eq!(
            push(repo, root, url, branch, &base, &tree, "fix", "abc")?,
            id
        );
        assert!(push(repo, root, url, branch, &base, &tree, "fix", "other").is_err());
        assert_eq!(git(&bare, &["rev-parse", branch])?.trim(), id);
        assert_eq!(
            fs::read_to_string(repo.join("a.rs"))?,
            "private work in progress"
        );
        Ok(())
    }

    #[test]
    fn next_prioritizes_probe_and_priority_ready_cards_before_scans() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut c = fixture(tmp.path())?;
        c.auto_pr = Some("org/demo".into());
        let now = Utc::now();
        let make_ready = |id: &str| {
            let mut i = Item::new(id, id, String::new());
            i.stage = Stage::Ready;
            i.base = "base1".into();
            i.focus = "project".into();
            i.publish_to = c.auto_pr.clone();
            i.reviewed_scope = i.scope_key();
            i.publication = Some(Approval {
                patch: digest(&i.patch),
                base: "base1".into(),
                tree: "tree1".into(),
                attempts: 0,
                retry_at: now - chrono::Duration::seconds(1),
                pull: None,
                initial_wait: false,
                game_gate: None,
            });
            i
        };
        let scan = make_ready("scan-1");
        let report = make_ready("report-1");
        let mut probe = make_ready("probe-1");
        probe.order["localProbe"] = true.into();
        let mut db = Db::default();
        db.items = vec![scan, report, probe];
        assert_eq!(next(&c, &db, now).map(Item::id), Some("probe-1"));
        db.items.remove(2);
        assert_eq!(next(&c, &db, now).map(Item::id), Some("report-1"));
        Ok(())
    }
}
