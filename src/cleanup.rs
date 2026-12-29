//! Deletes what the runs of a project leave behind. Open cards say what is still needed.
use super::*;
use cache::{DAY, idle, remove};

const INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How long the unsaved files of a deleted checkout can still be brought back.
const KEEP: chrono::Duration = chrono::Duration::days(30);

struct Garbage {
    what: &'static str,
    path: PathBuf,
    /// For a checkout, which is saved first and goes together with its branch.
    branch: Option<String>,
}

fn worktrees() -> PathBuf {
    gate::home().join(".t3/worktrees")
}

pub fn run(repo: &Path, db: &Shared, running: &dyn Fn() -> bool) {
    while running() {
        let mut count = 0;
        let mut act = |g: Garbage| {
            let deleted = match &g.branch {
                Some(branch) => retire(repo, &g.path, branch),
                None => remove(&g.path).map_err(Into::into),
            };
            match deleted {
                Ok(()) => count += 1,
                Err(e) => eprintln!("{} cleanup {}: {e:#}", Utc::now(), g.path.display()),
            }
        };
        let needs = |branch: &str| db.lock().unwrap().needs(branch);
        if let Err(e) = sweep(repo, &worktrees(), &needs, running, DAY, &mut act)
            .and_then(|()| expire(repo, KEEP))
        {
            eprintln!("{} cleanup: {e:#}", Utc::now());
        }
        if count > 0 {
            eprintln!("{} {} cleaned {count} leftovers", Utc::now(), repo.display());
        }
        cache::wait(INTERVAL, running);
    }
}

/// Prints what the service would delete now.
pub fn list<'a>(projects: impl Iterator<Item = &'a Config>, limit: u64) -> Result<()> {
    for c in projects {
        let db = c.read()?;
        let mut found = std::collections::BTreeMap::<_, (usize, u64)>::new();
        let mut act = |g: Garbage| {
            let sum = found.entry(g.what).or_default();
            sum.0 += 1;
            sum.1 += cache::size(&g.path);
        };
        sweep(&c.repo, &worktrees(), &|b| db.needs(b), &|| true, DAY, &mut act)?;
        println!("{}", c.name);
        for (what, (count, size)) in found {
            println!("  {}: {count} {what}", cache::gb(size));
        }
    }
    let (total, surplus) = cache::surplus(&cache::root(), limit, &mut Default::default())?;
    println!("Shared cache, {} of {}", cache::gb(total), cache::gb(limit));
    for (dir, size) in surplus {
        println!("  {}: {}", cache::gb(size), dir.display());
    }
    println!("Nothing was deleted. The service does that while it runs.");
    Ok(())
}

fn sweep(
    repo: &Path,
    root: &Path,
    needs: &dyn Fn(&str) -> bool,
    running: &dyn Fn() -> bool,
    age: Duration,
    act: &mut dyn FnMut(Garbage),
) -> Result<()> {
    let common = git::git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    // Builds were in here before all projects shared one cache.
    for path in cache::children(Path::new(common.trim())) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if ["stoke-target-", "stoke-worker-target-", "stoke-work"]
            .iter()
            .any(|old| name.starts_with(old))
            && running()
        {
            act(Garbage {
                what: "old build folders",
                path,
                branch: None,
            });
        }
    }
    let Ok(root) = root.canonicalize() else {
        return Ok(());
    };
    let list = git::git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    // Git lists the primary checkout first. Only linked T3 Stoke branches qualify.
    for record in list.split("\0\0").skip(1) {
        if !running() {
            break;
        }
        let field = |name| record.split('\0').find_map(|s| s.strip_prefix(name));
        let (Some(path), Some(id)) = (field("worktree "), field("branch refs/heads/stoke/run-"))
        else {
            continue;
        };
        let path = Path::new(path);
        let parent = path.parent().and_then(|p| p.canonicalize().ok());
        if id.len() != 32
            || !id.bytes().all(|b| b.is_ascii_hexdigit())
            || field("locked").is_some()
            || parent.as_deref().and_then(Path::parent) != Some(&root)
            || !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("stoke-run-{}-", &id[..13])))
        {
            continue;
        }
        // Without its folder, it was being deleted when Stoke ended.
        if let Ok(meta) = path.symlink_metadata() {
            let link = fs::read_to_string(path.join(".git")).unwrap_or_default();
            let Some(dir) = link.trim().strip_prefix("gitdir: ") else {
                continue;
            };
            let index = path.join(dir).join("index");
            if !meta.is_dir() || !idle(path, age) || (index.exists() && !idle(&index, age)) {
                continue;
            }
        }
        let branch = format!("stoke/run-{id}");
        if !needs(&branch) {
            act(Garbage {
                what: "checkouts that no open card needs",
                path: path.into(),
                branch: Some(branch),
            });
        } else if path.exists() {
            let ignored = git::git(
                path,
                &[
                    "ls-files",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "--directory",
                    "-z",
                ],
            )?;
            for file in ignored.split_terminator('\0') {
                act(Garbage {
                    what: "ignored files in checkouts of open cards",
                    path: path.join(file.trim_end_matches('/')),
                    branch: None,
                });
            }
        }
    }
    Ok(())
}

/// Deletes a checkout and its branch. What was in it stays as a hidden commit for a while.
fn retire(repo: &Path, path: &Path, branch: &str) -> Result<()> {
    save(repo, path, branch)?;
    remove(path).context("still in use")?;
    let path = path.to_str().context("worktree path")?;
    git::git(repo, &["worktree", "remove", "--force", path])?;
    git::git(repo, &["branch", "-D", branch])?;
    Ok(())
}

fn save(repo: &Path, path: &Path, branch: &str) -> Result<()> {
    let saved = branch.replace("stoke/run-", "refs/stoke/saved/");
    if !path.exists() {
        // Saved before the folder was deleted. The empty old value never overwrites that.
        let _ = git::git(repo, &["update-ref", &saved, branch, ""]);
        return Ok(());
    }
    let head = git::head(path, branch)?;
    let tmp = tempfile::tempdir()?;
    let index = tmp.path().join("index");
    git::run(path, Some(&index), &["read-tree", &head], "")?;
    git::run(path, Some(&index), &["add", "-A"], "")?;
    let tree = git::run(path, Some(&index), &["write-tree"], "")?;
    let args = [
        "-c",
        "user.name=Stoke",
        "-c",
        "user.email=stoke@localhost",
        "commit-tree",
        tree.trim(),
        "-p",
        &head,
        "-m",
        branch,
    ];
    let commit = git::git(repo, &args)?;
    git::git(repo, &["update-ref", &saved, commit.trim()])?;
    Ok(())
}

fn expire(repo: &Path, keep: chrono::Duration) -> Result<()> {
    let format = "--format=%(committerdate:unix) %(refname)";
    let list = git::git(repo, &["for-each-ref", format, "refs/stoke/saved"])?;
    let end = (Utc::now() - keep).timestamp();
    for (date, name) in list.lines().filter_map(|line| line.split_once(' ')) {
        if date.parse().is_ok_and(|date: i64| date <= end) {
            git::git(repo, &["update-ref", "-d", name])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletes_what_no_open_card_needs() -> Result<()> {
        let repo = tempfile::tempdir()?;
        let root = tempfile::tempdir()?;
        let repo = repo.path();
        git::git(repo, &["init", "-b", "main"])?;
        fs::write(repo.join(".gitignore"), "/target/\n")?;
        git::git(repo, &["add", ".gitignore"])?;
        let user = ["-c", "user.name=test", "-c", "user.email=test@example.org"];
        git::git(repo, &[&user[..], &["commit", "-m", "base"]].concat())?;
        let id = nonce();
        let branch = format!("stoke/run-{id}");
        let name = format!("stoke-run-{}-abcdef", &id[..13]);
        let dir = root.path().join("demo").join(name);
        let path = dir.to_str().unwrap();
        git::git(repo, &["worktree", "add", "-b", &branch, path])?;
        fs::create_dir(dir.join("target"))?;
        fs::write(dir.join("target/output"), "build")?;
        fs::write(dir.join("unsaved"), "keep")?;
        fs::create_dir(repo.join(".git/stoke-target-0"))?;
        let sweep = |needed: bool, age| {
            let mut found = Vec::new();
            let mut act = |g: Garbage| {
                let done = match &g.branch {
                    Some(branch) => retire(repo, &g.path, branch).is_ok(),
                    None => remove(&g.path).is_ok(),
                };
                found.push((g.path.file_name().unwrap().to_str().unwrap().to_owned(), done));
            };
            sweep(repo, root.path(), &|_| needed, &|| true, age, &mut act).map(|()| found)
        };
        let now = Duration::ZERO;
        let one = |name: &str, done| vec![(name.to_owned(), done)];
        // Used today. Only the old build folder goes.
        assert_eq!(sweep(false, DAY)?, one("stoke-target-0", true));
        git::git(repo, &["worktree", "lock", path])?;
        assert_eq!(sweep(false, now)?, []);
        git::git(repo, &["worktree", "unlock", path])?;
        // An open card keeps its checkout, but not the build in it.
        assert_eq!(sweep(true, now)?, one("target", true));
        assert_eq!(sweep(true, now)?, []);
        assert!(dir.join("unsaved").is_file());
        let folder = dir.file_name().unwrap().to_str().unwrap();
        if cfg!(windows) {
            let open = fs::File::open(dir.join("unsaved"))?;
            assert_eq!(sweep(false, now)?, one(folder, false));
            assert!(dir.join("unsaved").is_file());
            drop(open);
        }
        // Stoke ended while it deleted the folder.
        save(repo, &dir, &branch)?;
        let gone = dir.with_extension("gone");
        fs::rename(&dir, &gone)?;
        fs::remove_file(gone.join("unsaved"))?;
        assert_eq!(sweep(false, now)?, one(folder, true));
        assert_eq!(sweep(false, now)?, []);
        assert_eq!(fs::read_dir(dir.parent().unwrap())?.count(), 0);
        assert!(git::git(repo, &["branch", "--list", &branch])?.is_empty());
        let saved = format!("refs/stoke/saved/{id}");
        let file = format!("{saved}:unsaved");
        assert_eq!(git::git(repo, &["show", &file])?, "keep");
        expire(repo, KEEP)?;
        assert_eq!(git::git(repo, &["show", &file])?, "keep");
        expire(repo, chrono::Duration::zero())?;
        assert!(git::git(repo, &["show-ref"])?.lines().all(|l| !l.ends_with(&saved)));
        Ok(())
    }
}
