use super::*;
use std::time::Instant;

const IDLE: Duration = Duration::from_secs(10 * 60);
const INTERVAL: Duration = Duration::from_secs(5 * 60);
const CACHE: [&str; 4] = ["incremental", "deps", "build", ".fingerprint"];

pub fn run(repo: &Path, db: &Shared, running: &dyn Fn() -> bool) {
    let Some(home) = std::env::home_dir() else {
        return;
    };
    let root = home.join(".t3/worktrees");
    while running() {
        let pending = |branch: &str| {
            db.lock()
                .unwrap()
                .items
                .iter()
                .any(|i| i.pending.as_ref().is_some_and(|t| t.branch == branch))
        };
        match sweep(repo, &root, &pending, running, IDLE) {
            Ok(0) => (),
            Ok(n) => eprintln!(
                "{} {} cleaned {n} idle Cargo profiles",
                Utc::now(),
                repo.display()
            ),
            Err(e) => eprintln!("{} build cleanup: {e:#}", Utc::now()),
        }
        let start = Instant::now();
        while running() && start.elapsed() < INTERVAL {
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}

fn sweep(
    repo: &Path,
    root: &Path,
    pending: &dyn Fn(&str) -> bool,
    running: &dyn Fn() -> bool,
    age: Duration,
) -> Result<usize> {
    if !root.is_dir() {
        return Ok(0);
    }
    let root = root.canonicalize()?;
    let list = git::git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    let mut count = 0;
    // Git lists the primary checkout first. Only linked T3 Stoke branches qualify.
    for record in list.split("\0\0").skip(1) {
        if !running() {
            break;
        }
        let Some(path) = record
            .split('\0')
            .next()
            .and_then(|s| s.strip_prefix("worktree "))
        else {
            continue;
        };
        let Some(id) = record
            .split('\0')
            .find_map(|s| s.strip_prefix("branch refs/heads/stoke/run-"))
        else {
            continue;
        };
        if id.len() != 32
            || !id.bytes().all(|b| b.is_ascii_hexdigit())
            || record
                .split('\0')
                .any(|s| s.starts_with("locked") || s.starts_with("prunable"))
        {
            continue;
        }
        let branch = format!("stoke/run-{id}");
        let path = Path::new(path);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(&format!("stoke-run-{}-", &id[..13])) || pending(&branch) {
            continue;
        }
        let Ok(dir) = path.canonicalize() else {
            continue;
        };
        if dir.parent().and_then(Path::parent) != Some(&root)
            || dir.file_name() != path.file_name()
            || !dir.join(".git").is_file()
        {
            continue;
        }
        for profile in ["debug", "release"] {
            if !running() {
                break;
            }
            match clean(&dir, profile, &branch, age) {
                Ok(true) => count += 1,
                Ok(false) => (),
                Err(e) => eprintln!("{} cleanup {}: {e:#}", Utc::now(), dir.display()),
            }
        }
    }
    Ok(count)
}

fn idle(path: &Path, age: Duration) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|d| d >= age)
}

fn clean(dir: &Path, profile: &str, branch: &str, age: Duration) -> Result<bool> {
    let target = dir.join("target");
    let base = target.join(profile);
    if !base.join("deps").is_dir()
        || !idle(&base, age)
        || base.canonicalize()? != base
        || !fs::read_to_string(target.join("CACHEDIR.TAG"))
            .unwrap_or_default()
            .starts_with("Signature: 8a477f597d28d172789f06886806bc55")
    {
        return Ok(false);
    }
    // Keep Cargo's lock file in place, including during removal.
    let lock = base.join(".cargo-lock");
    if !lock.is_file() || lock.canonicalize()? != lock {
        return Ok(false);
    }
    let file = fs::OpenOptions::new().read(true).write(true).open(lock)?;
    if file.try_lock().is_err() {
        return Ok(false);
    }
    let paths = CACHE.map(|name| base.join(name));
    for path in &paths {
        if path.try_exists()?
            && (!path.is_dir() || path.canonicalize()? != *path || !idle(path, age))
        {
            return Ok(false);
        }
    }
    let relative = format!("target/{profile}/");
    if git::git(dir, &["check-ignore", "--", &relative]).is_err()
        || !git::git(dir, &["ls-files", "--", &relative])?.is_empty()
        || git::git(dir, &["symbolic-ref", "--quiet", "HEAD"])?.trim()
            != format!("refs/heads/{branch}")
    {
        return Ok(false);
    }
    for path in paths {
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweeps_only_idle_ignored_stoke_builds() -> Result<()> {
        let repo = tempfile::tempdir()?;
        let root = tempfile::tempdir()?;
        let git_at = |path: &Path, args: &[&str]| git::git(path, args);
        git_at(repo.path(), &["init", "-b", "main"])?;
        fs::write(repo.path().join(".gitignore"), "/target/\n")?;
        git_at(repo.path(), &["add", ".gitignore"])?;
        git_at(
            repo.path(),
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "-m",
                "base",
            ],
        )?;
        let id = nonce();
        let branch = format!("stoke/run-{id}");
        let dir = root
            .path()
            .join("demo")
            .join(format!("stoke-run-{}-abcdef", &id[..13]));
        git_at(
            repo.path(),
            &["worktree", "add", "-b", &branch, dir.to_str().unwrap()],
        )?;
        let base = dir.join("target/debug");
        for name in CACHE {
            fs::create_dir_all(base.join(name))?;
        }
        let tag = dir.join("target/CACHEDIR.TAG");
        let lock = base.join(".cargo-lock");
        fs::write(&lock, "")?;
        fs::write(base.join("deps/output"), "build")?;
        fs::write(base.join("app.exe"), "keep")?;
        fs::write(dir.join("uncommitted"), "keep")?;
        let scan = |age| sweep(repo.path(), root.path(), &|_| false, &|| true, age);
        let now = Duration::ZERO;
        assert_eq!(scan(now)?, 0);
        fs::write(tag, "Signature: 8a477f597d28d172789f06886806bc55\n")?;
        assert_eq!(scan(IDLE)?, 0);
        assert_eq!(
            sweep(repo.path(), root.path(), &|b| b == branch, &|| true, now)?,
            0
        );
        assert_eq!(
            sweep(repo.path(), repo.path(), &|_| false, &|| true, now)?,
            0
        );
        git_at(repo.path(), &["worktree", "lock", dir.to_str().unwrap()])?;
        assert_eq!(scan(now)?, 0);
        git_at(repo.path(), &["worktree", "unlock", dir.to_str().unwrap()])?;
        let held = fs::File::open(lock)?;
        held.try_lock()?;
        assert_eq!(scan(now)?, 0);
        drop(held);
        git_at(&dir, &["add", "-f", "target/debug/deps/output"])?;
        assert_eq!(scan(now)?, 0);
        git_at(&dir, &["reset", "--", "target/debug/deps/output"])?;
        assert!(base.join("deps/output").is_file());
        assert_eq!(scan(now)?, 1);
        assert_eq!(scan(now)?, 0);
        assert!(CACHE.iter().all(|name| !base.join(name).exists()));
        assert!(base.join("app.exe").is_file());
        assert!(dir.join("uncommitted").is_file());
        Ok(())
    }
}
