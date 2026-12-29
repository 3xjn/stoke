//! What Stoke and the agents' stoke-cargo share: a machine-wide limit on heavy builds, and
//! runs that end with everything they started.
//! Slots are OS file locks, so a crashed or killed holder always frees its slot.
use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime},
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

/// Ends a process and everything it started when dropped. Windows closes the handle of a
/// crashed Stoke too, so nothing outlives its run.
#[cfg(windows)]
pub struct Job(#[allow(dead_code)] std::os::windows::io::OwnedHandle);
#[cfg(windows)]
impl Job {
    pub fn new(process: &impl std::os::windows::io::AsRawHandle) -> io::Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::*;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(job);
            if SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            ) == 0
                || AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(job))
        }
    }
}
// ponytail: only the program itself ends elsewhere, use process groups when Stoke runs there.
#[cfg(not(windows))]
pub struct Job;
#[cfg(not(windows))]
impl Job {
    pub fn new<T>(_: &T) -> io::Result<Self> {
        Ok(Self)
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map_or_else(std::env::temp_dir, PathBuf::from)
}

/// Marks a folder of Stoke's cache as used until the file is dropped. Other folders have no lock.
#[allow(dead_code)] // for stoke-cargo
pub fn using(dir: &Path) -> Option<fs::File> {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(dir.with_extension("lock"))
        .ok()?;
    file.lock_shared().ok()?;
    file.set_modified(SystemTime::now()).ok()?;
    Some(file)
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
    let dir = home().join(".local/state/stoke/build-slots");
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

    #[cfg(windows)]
    #[test]
    fn a_run_ends_with_everything_it_started() -> io::Result<()> {
        use std::process::{Command, Stdio};
        // The outer program ends at once. The inner one would run for a minute, and it keeps
        // the pipe open that this test reads to the end.
        let mut outer = Command::new("cmd")
            .args(["/C", "start /B ping -n 60 127.0.0.1"])
            .stdout(Stdio::piped())
            .spawn()?;
        let job = Job::new(&outer)?;
        outer.wait()?;
        let start = Instant::now();
        drop(job);
        io::copy(outer.stdout.as_mut().unwrap(), &mut io::sink())?;
        assert!(start.elapsed() < Duration::from_secs(20));
        Ok(())
    }
}
