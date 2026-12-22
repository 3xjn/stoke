//! Machine-wide limit on heavy builds, shared by Stoke and the agents' stoke-cargo.
//! Slots are OS file locks, so a crashed or killed holder always frees its slot.
use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

// ponytail: fixed limits, make them config when a second machine needs other values.
const SLOTS: usize = 2;
const MIN_FREE_BYTES: u64 = 4 << 30;
// Low RAM only delays a build. The slot limit still applies once this runs out.
const RAM_WAIT: Duration = Duration::from_secs(600);
/// Set for everything running inside a slot, so nested builds cannot deadlock on it.
pub const HELD: &str = "STOKE_BUILD_SLOT";
pub const JOBS: &str = "4";
#[cfg(windows)]
pub const FLAGS: u32 = 0x08000000 | 0x00004000; // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS

/// Holds one build slot until dropped. Empty when an outer process already holds one.
pub struct Slot(#[allow(dead_code)] Option<fs::File>);

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(".local/state/stoke/build-slots")
}

fn try_slot(dir: &Path) -> io::Result<Option<fs::File>> {
    for n in 0..SLOTS {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{n}.lock")))?;
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
    Ok(None)
}

#[cfg(windows)]
fn free_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // The struct is initialized with its own size, as the call requires.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullAvailPhys)
}
#[cfg(not(windows))]
fn free_memory() -> Option<u64> {
    None
}

/// Wait for a build slot, then for enough free RAM. `notice` is called once per wait.
pub fn acquire(notice: impl Fn(&str)) -> io::Result<Slot> {
    if std::env::var_os(HELD).is_some() {
        return Ok(Slot(None));
    }
    let dir = home();
    fs::create_dir_all(&dir)?;
    let mut told = false;
    let file = loop {
        if let Some(file) = try_slot(&dir)? {
            break file;
        }
        if !told {
            notice("Waiting for a build slot. Other builds are running, this is normal.");
            told = true;
        }
        thread::sleep(Duration::from_millis(500));
    };
    let start = Instant::now();
    while free_memory().is_some_and(|free| free < MIN_FREE_BYTES) && start.elapsed() < RAM_WAIT {
        if start.elapsed() < Duration::from_millis(500) {
            notice("Waiting for free memory before building, this is normal.");
        }
        thread::sleep(Duration::from_secs(1));
    }
    Ok(Slot(Some(file)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slots_are_limited_and_freed_on_drop() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut held = Vec::new();
        for _ in 0..SLOTS {
            held.push(try_slot(dir.path())?.expect("free slot"));
        }
        assert!(try_slot(dir.path())?.is_none());
        held.pop();
        assert!(try_slot(dir.path())?.is_some());
        Ok(())
    }
}
