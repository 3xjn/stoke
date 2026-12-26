//! One folder for everything that can be built again, with one size limit for all projects.
//! Each entry has a lock file next to it: locked while the entry is in use, and as old as its
//! last use. The operating system unlocks it when the user of the entry ends in any way.
use crate::{gate, git};
use anyhow::{Context, Result};
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const INTERVAL: Duration = Duration::from_secs(5 * 60);

pub fn root() -> PathBuf {
    gate::home().join(".cache/stoke")
}

/// Where Stoke and its runs put temporary files. Programs that had to be ended leave them behind.
pub fn tmp() -> PathBuf {
    root().join("tmp")
}

/// A folder of the cache that nobody else uses until this is dropped.
pub struct Entry {
    pub dir: PathBuf,
    lock: fs::File,
}
impl Drop for Entry {
    fn drop(&mut self) {
        let _ = self.lock.set_modified(SystemTime::now());
    }
}

fn project(repo: &Path) -> Result<PathBuf> {
    let git = git::git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let git = Path::new(git.trim());
    if cfg!(test) {
        return Ok(git.join("stoke-cache"));
    }
    let name = git.parent().and_then(Path::file_name).unwrap_or_default();
    let id = Sha256::digest(git.canonicalize()?.as_os_str().as_encoded_bytes());
    Ok(root().join(format!(
        "{}-{:02x}{:02x}{:02x}",
        name.to_string_lossy(),
        id[0],
        id[1],
        id[2]
    )))
}

fn lock(dir: &Path) -> io::Result<fs::File> {
    fs::create_dir_all(dir.parent().unwrap_or(dir))?;
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.with_extension("lock"))
}

/// The first folder of its kind that is free. The low numbers stay warm that way.
pub fn claim(repo: &Path, kind: &str) -> Result<Entry> {
    let base = project(repo)?;
    let mut n = 0;
    loop {
        let dir = base.join(format!("{kind}-{n}"));
        let lock = lock(&dir)?;
        match lock.try_lock() {
            Ok(()) => {
                lock.set_modified(SystemTime::now())?;
                fs::create_dir_all(&dir)?;
                return Ok(Entry { dir, lock });
            }
            Err(fs::TryLockError::WouldBlock) => n += 1,
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

/// A folder for an agent. Its builds go through stoke-cargo, which marks it as used.
pub fn lend(repo: &Path, name: &str) -> Result<PathBuf> {
    let dir = project(repo)?.join(name);
    lock(&dir)?.set_modified(SystemTime::now())?;
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Deletes a file or folder, or leaves it alone while something in it is open: Windows refuses
/// to rename it then. Call it again if it was interrupted, `.gone` holds what is left to do.
pub fn remove(path: &Path) -> io::Result<()> {
    let mut gone = path.as_os_str().to_owned();
    gone.push(".gone");
    let gone = Path::new(&gone);
    let finish = || match gone.symlink_metadata() {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(gone),
        Ok(_) => fs::remove_file(gone),
        Err(_) => Ok(()),
    };
    finish()?;
    if path.symlink_metadata().is_ok() {
        fs::rename(path, gone)?;
    }
    finish()
}

pub fn children(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let files = fs::read_dir(dir).into_iter().flatten().flatten();
    files.map(|e| e.path())
}

/// The files next to the entries of all projects that end like this.
fn beside(root: &Path, end: &str) -> Vec<PathBuf> {
    children(root)
        .filter(|project| !project.ends_with("tmp"))
        .flat_map(|project| children(&project))
        .filter(|file| file.extension().is_some_and(|e| e == end))
        .collect()
}

pub fn idle(path: &Path, age: Duration) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|d| d >= age)
}

pub fn size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return path.symlink_metadata().map_or(0, |m| m.len());
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(kind) if kind.is_dir() => size(&e.path()),
            _ => e.metadata().map_or(0, |m| m.len()),
        })
        .sum()
}

/// Sizes by lock file. A folder only changes while it is used, and every use touches its lock.
type Sizes = HashMap<PathBuf, (SystemTime, u64)>;

/// What has to go for the rest to fit, the folders that have been unused the longest first.
/// Returns the size of the whole cache too.
pub fn surplus(root: &Path, limit: u64, sizes: &mut Sizes) -> Result<(u64, Vec<(PathBuf, u64)>)> {
    let mut entries = Vec::new();
    for lock in beside(root, "lock") {
        let used = lock.metadata()?.modified()?;
        let dir = lock.with_extension("");
        let size = match sizes.get(&lock) {
            Some((at, size)) if *at == used => *size,
            _ => size(&dir),
        };
        sizes.insert(lock, (used, size));
        entries.push((used, dir, size));
    }
    entries.sort();
    let total = entries.iter().map(|e| e.2).sum();
    let mut rest: u64 = total;
    let mut surplus = Vec::new();
    for (_, dir, size) in entries {
        if rest > limit && size > 0 && free(&dir).is_some() {
            rest -= size;
            surplus.push((dir, size));
        }
    }
    Ok((total, surplus))
}

fn free(dir: &Path) -> Option<fs::File> {
    let lock = lock(dir).ok()?;
    lock.try_lock().ok().map(|()| lock)
}

fn trim(root: &Path, limit: u64, sizes: &mut Sizes) -> Result<()> {
    // What was being deleted when Stoke ended.
    for gone in beside(root, "gone") {
        let _ = fs::remove_dir_all(gone);
    }
    for (dir, size) in surplus(root, limit, sizes)?.1 {
        let Some(lock) = free(&dir) else { continue };
        let result = remove(&dir);
        // Counts the size again next time.
        lock.set_modified(SystemTime::now())?;
        match result {
            Ok(()) => eprintln!("{} cache: deleted {}, {}", Utc::now(), dir.display(), gb(size)),
            Err(e) => eprintln!("{} cache: {} stays: {e}", Utc::now(), dir.display()),
        }
    }
    Ok(())
}

pub fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

/// Keeps the cache below its limit, and temporary files for a day.
pub fn run(limit: u64, running: &dyn Fn() -> bool) {
    let mut sizes = Sizes::new();
    while running() {
        if let Err(e) = trim(&root(), limit, &mut sizes) {
            eprintln!("{} cache: {e:#}", Utc::now());
        }
        for file in children(&tmp()).filter(|file| idle(file, DAY)) {
            let _ = remove(&file);
        }
        wait(INTERVAL, running);
    }
}

pub fn wait(time: Duration, running: &dyn Fn() -> bool) {
    let start = std::time::Instant::now();
    while running() && start.elapsed() < time {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Moves the temporary files of this process and everything it starts into the cache.
/// Call it before starting threads.
pub fn use_tmp() -> Result<()> {
    let dir = tmp();
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    for name in ["TMP", "TEMP", "TMPDIR"] {
        unsafe { std::env::set_var(name, &dir) }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_unused_goes_first_and_used_ones_stay() -> Result<()> {
        let repo = tempfile::tempdir()?;
        git::git(repo.path(), &["init"])?;
        let root = project(repo.path())?.parent().unwrap().to_owned();
        let mut entries = Vec::new();
        for _ in 0..3 {
            let entry = claim(repo.path(), "check")?;
            fs::write(entry.dir.join("output"), [0; 100])?;
            entries.push(entry);
        }
        let dirs: Vec<_> = entries.iter().map(|e| e.dir.clone()).collect();
        assert!(dirs[2].ends_with("check-2"));
        let left = || dirs.iter().map(|d| d.exists()).collect::<Vec<_>>();
        // Nothing can go while all of them are used.
        trim(&root, 0, &mut Sizes::new())?;
        assert_eq!(left(), [true, true, true]);
        // They are freed in this order: 1, 0, 2.
        for n in [1, 0, 0] {
            drop(entries.remove(n));
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut sizes = Sizes::new();
        assert_eq!(surplus(&root, 300, &mut sizes)?, (300, vec![]));
        trim(&root, 299, &mut sizes)?;
        assert_eq!(left(), [true, false, true]);
        // An agent's build holds the next one, and the open file in the last one keeps it.
        let build = gate::using(&dirs[0]).context("no lock")?;
        let open = cfg!(windows).then(|| fs::File::open(dirs[2].join("output")));
        trim(&root, 0, &mut sizes)?;
        assert_eq!(left(), [true, false, cfg!(windows)]);
        drop((build, open));
        // A deletion that was interrupted is finished.
        fs::rename(&dirs[0], dirs[0].with_extension("gone"))?;
        trim(&root, 0, &mut sizes)?;
        assert_eq!(left(), [false, false, false]);
        assert!(!dirs[0].with_extension("gone").exists());
        assert_eq!(claim(repo.path(), "check")?.dir, dirs[0]);
        Ok(())
    }
}
