use super::*;

#[derive(clap::Args)]
pub struct Input {
    /// Blocked feature card to verify against.
    #[arg(long)]
    id: String,
    /// Local non-merge commit. Repeat in contiguous oldest-first order.
    #[arg(long = "commit", required = true)]
    commits: Vec<String>,
    /// Omit an exact changed file, for example a local configuration edit.
    #[arg(long)]
    exclude: Vec<String>,
    /// Optional follow-up diff limited to the selected files.
    #[arg(long)]
    amend: Option<PathBuf>,
    /// Add a new integration test as repository/path=local-path.
    #[arg(long)]
    test: Vec<String>,
    /// Optional observations from an isolated run, subject to independent review.
    #[arg(long, default_value = "")]
    evidence: String,
}

#[derive(Serialize, Deserialize)]
struct Proposal {
    id: String,
    revision: u64,
    destination: String,
    base: String,
    commits: Vec<String>,
    patch: String,
    files: Vec<String>,
    evidence: String,
}

fn selected(repo: &Path, ids: &[String], base: &str) -> Result<(String, Vec<String>)> {
    let mut start = String::new();
    let mut commits = Vec::new();
    for id in ids {
        ensure!(
            (7..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Use hexadecimal commit IDs"
        );
        let line = git::git(
            repo,
            &[
                "rev-list",
                "--parents",
                "-n",
                "1",
                &format!("{id}^{{commit}}"),
                "--",
            ],
        )?;
        let parts: Vec<_> = line.split_whitespace().collect();
        let [sha, parent] = parts.as_slice() else {
            anyhow::bail!("Root and merge commits cannot be adopted")
        };
        if commits.is_empty() {
            start = parent.to_string()
        } else {
            ensure!(
                commits.last().map(String::as_str) == Some(*parent),
                "List every consecutive commit in oldest-first order"
            );
        }
        ensure!(
            git::git(repo, &["merge-base", sha, base])?.trim() != *sha,
            "Commit already on target"
        );
        commits.push(sha.to_string());
    }
    let last = commits.last().context("No commits")?;
    git::git(repo, &["merge-base", "--is-ancestor", last, "HEAD"])
        .context("Commit outside local HEAD history")?;
    Ok((start, commits))
}

fn proposal(repo: &Path, base: &str, input: &Input) -> Result<(Vec<String>, String, Vec<String>)> {
    let (start, commits) = selected(repo, &input.commits, base)?;
    let end = commits.last().unwrap();
    let mut args = vec![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--binary",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        &start,
        end,
        "--",
    ];
    let exclusions: Vec<_> = input
        .exclude
        .iter()
        .map(|p| format!(":(exclude,literal,top){p}"))
        .collect();
    args.extend(exclusions.iter().map(String::as_str));
    let raw = git::git(repo, &args)?;
    ensure!(
        !raw.is_empty() && raw.len() <= 480 * 1024 && !raw.lines().any(|l| l == "GIT binary patch"),
        "Expected a nonempty text patch up to 480 KiB"
    );
    let tmp = git::checkout(repo, base)?;
    let dir = tmp.path();
    git::run(dir, None, &["apply", "--cached", "-"], &raw)
        .context("Selected changes do not apply independently")?;
    let policy = Policy::new("feature")?;
    let tree = git::git(dir, &["write-tree"])?;
    let selected_files = git::files(dir, base, tree.trim(), &policy)?;
    if let Some(path) = &input.amend {
        let delta = fs::read_to_string(path)?;
        ensure!(
            delta.len() <= 480 * 1024 && !delta.lines().any(|l| l == "GIT binary patch"),
            "Expected a small text amendment"
        );
        git::run(dir, None, &["apply", "--cached", "-"], &delta)?;
        let amended = git::git(dir, &["write-tree"])?;
        ensure!(
            git::files(dir, base, amended.trim(), &policy)? == selected_files,
            "Amendments must stay within the selected files"
        );
    }
    for test in &input.test {
        let (name, path) = test
            .split_once('=')
            .context("Expected repository/name=local-path")?;
        ensure!(
            git::allowed(name, &policy)
                && (name.contains("/tests/")
                    || name.starts_with("tests/")
                    || name.starts_with("scripts/test_")),
            "Expected a test path"
        );
        ensure!(
            git::git(dir, &["--literal-pathspecs", "ls-files", "--", name])?.is_empty(),
            "Cannot replace an existing test"
        );
        let source = fs::read_to_string(path)?;
        ensure!(
            source.len() <= 480 * 1024 && !source.contains('\0'),
            "Expected a small text test"
        );
        let blob = git::run(
            dir,
            None,
            &["hash-object", "-w", "--stdin"],
            &source.replace("\r\n", "\n"),
        )?;
        git::git(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "100644",
                blob.trim(),
                name,
            ],
        )?;
    }
    let tree = git::git(dir, &["write-tree"])?;
    let files = git::files(dir, base, tree.trim(), &policy)?;
    let patch = git::git(
        dir,
        &[
            "diff",
            "--cached",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            base,
            "--",
        ],
    )?;
    ensure!(
        !files.is_empty() && patch.len() <= 480 * 1024,
        "Invalid adoption size"
    );
    Ok((commits, patch, files))
}

fn eligible(db: &Db, i: &Item, c: &Config) -> bool {
    c.auto_merge
        && c.available.iter().any(|k| k == "feature")
        && i.publish_to == c.auto_pr
        && i.stage == Stage::Blocked
        && ((i.order["scopeBlocked"] == true && i.patch.is_empty())
            || i.order["adoptedCommits"].is_array())
        && i.pending.is_none()
        && i.publication.is_none()
        && !i.order["pullRequest"].is_object()
        && !db.items.iter().any(|child| {
            child.order["report"]["unblocks"] == json!({"id":i.id(),"revision":i.revision})
        })
}

fn path(c: &Config, i: &Item) -> PathBuf {
    c.state
        .join(format!("adopt-{}-{}.json", digest(i.id()), i.revision))
}

pub fn submit(c: &Config, input: Input) -> Result<()> {
    let db = c.read()?;
    let i = db
        .items
        .iter()
        .find(|i| i.id() == input.id)
        .context("Unknown card")?;
    ensure!(
        eligible(&db, i, c),
        "Expected a blocked feature request without pending work in a GitHub auto-merge project"
    );
    ensure!(input.evidence.len() <= 4000, "Evidence too long");
    let base = engine::target(c)?;
    let (commits, patch, files) = proposal(&c.repo, &base, &input)?;
    let p = Proposal {
        id: input.id,
        revision: i.revision,
        destination: c.auto_pr.clone().context("Missing destination")?,
        base,
        commits,
        patch,
        files,
        evidence: input.evidence,
    };
    let mut temp = tempfile::NamedTempFile::new_in(&c.state)?;
    serde_json::to_writer(&mut temp, &p)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path(c, i))?;
    println!(
        "{}",
        json!({"id":p.id,"commits":p.commits,"base":p.base,"files":p.files,"status":"submitted"})
    );
    Ok(())
}

pub fn collect(c: &Config, db: &mut Db) -> Result<bool> {
    let mut changed = false;
    for idx in 0..db.items.len() {
        let i = &db.items[idx];
        if i.stage != Stage::Blocked {
            continue;
        }
        let file = path(c, i);
        if !file.try_exists()? || !eligible(db, i, c) {
            continue;
        }
        let p: Proposal = serde_json::from_slice(&fs::read(file)?)?;
        if p.id != i.id() || p.revision != i.revision || Some(&p.destination) != c.auto_pr.as_ref()
        {
            continue;
        }
        let i = &mut db.items[idx];
        if !i.order["adoptedCommits"].is_array() {
            i.restart_scope();
        } else {
            i.failure.clear();
            i.order.as_object_mut().unwrap().remove("scopeBlocked");
            i.order
                .as_object_mut()
                .unwrap()
                .remove("acceptanceEvidence");
            i.order.as_object_mut().unwrap().remove("measurement");
            i.reviewed_scope.clear();
        }
        i.focus = "feature".into();
        i.report_checkpoint = None;
        i.patch = p.patch;
        i.files = p.files;
        i.base = p.base;
        i.stage = Stage::Checking;
        i.attempts = 0;
        i.revision += 1;
        i.order["at"] = json!(Utc::now());
        i.order["adoptedCommits"] = json!(p.commits);
        i.order["adoptionEvidence"] = p.evidence.into();
        i.report(
            "adoption",
            "Stoke",
            "Selected local changes queued for isolated verification and review.",
        );
        db.recheck_next = true;
        changed = true;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolates_only_consecutive_selected_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path();
        let git = |args: &[&str]| git::git(repo, args);
        git(&["init", "-b", "main"])?;
        git(&["config", "user.email", "test@example.invalid"])?;
        git(&["config", "user.name", "Test"])?;
        let commit = |name: &str| -> Result<String> {
            fs::write(repo.join(name), format!("// {name}\n"))?;
            git(&["add", "--", name])?;
            git(&["commit", "-m", "local"])?;
            Ok(git(&["rev-parse", "HEAD"])?.trim().into())
        };
        let base = commit("base.rs")?;
        let private = commit("private.rs")?;
        let first = commit("one.rs")?;
        let second = commit("two.rs")?;
        fs::write(repo.join("one.rs"), "uncommitted")?;
        git(&["add", "one.rs"])?;
        fs::write(repo.join("two.rs"), "unstaged")?;
        let index = git(&["write-tree"])?;
        let mut input = Input {
            id: "card".into(),
            commits: vec![first.clone(), second.clone()],
            exclude: vec![],
            amend: None,
            test: vec![],
            evidence: String::new(),
        };
        let (_, patch, files) = proposal(repo, &base, &input)?;
        assert_eq!(files, ["one.rs", "two.rs"]);
        assert!(!patch.contains("uncommitted") && !patch.contains("unstaged"));
        assert_eq!(git(&["write-tree"])?, index);
        assert_eq!(fs::read_to_string(repo.join("two.rs"))?, "unstaged");
        let amendment = temp.path().join("amend.patch");
        fs::write(
            &amendment,
            "--- a/one.rs\n+++ b/one.rs\n@@ -1 +1 @@\n-// one.rs\n+// corrected\n",
        )?;
        input.amend = Some(amendment.clone());
        assert!(proposal(repo, &base, &input)?.1.contains("+// corrected"));
        fs::write(
            &amendment,
            "--- a/base.rs\n+++ b/base.rs\n@@ -1 +1 @@\n-// base.rs\n+// unrelated\n",
        )?;
        assert!(proposal(repo, &base, &input).is_err());
        input.amend = None;
        input.exclude.push("one.rs".into());
        assert_eq!(proposal(repo, &base, &input)?.2, ["two.rs"]);
        assert!(selected(repo, &[private, second.clone()], &base).is_err());
        assert!(selected(repo, &[second, first.clone()], &base).is_err());
        assert!(selected(repo, &[first.clone()], &first).is_err());
        assert!(selected(repo, &["HEAD".into()], &base).is_err());
        Ok(())
    }

    #[test]
    fn request_is_bound_to_card_revision_and_destination() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut c: Config =
            serde_json::from_value(json!({"name":"a","repository":"a/b","repo":tmp.path(),
            "state":tmp.path(),"minutes":30,"port":4021,"branch":"main","available":["feature"],
            "auto_merge":true,"auto_pr":"a/b"}))?;
        let mut i = Item::new("card", "new tool", "tool".into());
        i.block_scope("missing");
        i.publish_to = c.auto_pr.clone();
        let p = Proposal {
            id: "card".into(),
            revision: i.revision,
            destination: "a/b".into(),
            base: "base".into(),
            commits: vec!["sha".into()],
            patch: "candidate".into(),
            files: vec![],
            evidence: "observed".into(),
        };
        fs::write(path(&c, &i), serde_json::to_vec(&p)?)?;
        let mut db = Db {
            items: vec![i],
            ..Default::default()
        };
        db.items[0].revision += 1;
        assert!(!collect(&c, &mut db)?);
        db.items[0].revision -= 1;
        c.auto_pr = Some("c/d".into());
        assert!(!collect(&c, &mut db)?);
        c.auto_pr = Some("a/b".into());
        assert!(collect(&c, &mut db)?);
        assert!(!collect(&c, &mut db)?);
        assert_eq!(db.items[0].stage, Stage::Checking);
        assert!(db.items[0].publication.is_none());
        assert!(!db.items[0].scope_verified());
        Ok(())
    }
}
