#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn follow(pid: u32) -> std::io::Result<u32> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::*};
    // Keep a handle to this process, so PID reuse cannot switch the worker we wait on.
    let raw = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if raw.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // OpenProcess returned a new owned handle. Both calls below borrow it until completion.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut code = 0;
    unsafe {
        if WaitForSingleObject(process.as_raw_handle(), INFINITE) != WAIT_OBJECT_0
            || GetExitCodeProcess(process.as_raw_handle(), &mut code) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(code)
}

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use std::{
        env, fs,
        io::Write,
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let exe = env::current_exe()?.with_file_name("stoke.exe");
    let home =
        std::path::PathBuf::from(env::var_os("USERPROFILE").ok_or(std::io::ErrorKind::NotFound)?);
    let logs = home.join(".local/state/stoke");
    fs::create_dir_all(&logs)?;
    let lock = fs::File::create(logs.join("launcher.lock"))?;
    if let Err(e) = lock.try_lock() {
        return match e {
            fs::TryLockError::WouldBlock => Ok(()),
            fs::TryLockError::Error(e) => Err(e),
        };
    }
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("worker.log"))?;
    let mut existing = env::args()
        .nth(1)
        .map(|arg| {
            arg.strip_prefix("--follow=")
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or(std::io::ErrorKind::InvalidInput)
        })
        .transpose()?;
    let mut failures = 0;
    loop {
        let start = Instant::now();
        let code = if let Some(pid) = existing.take() {
            writeln!(
                log,
                "{} Supervising existing worker {pid}",
                chrono::Utc::now()
            )?;
            follow(pid)?
        } else {
            let mut worker = Command::new(&exe)
                .arg("serve")
                .current_dir(&home)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(log.try_clone()?)
                .creation_flags(0x08000000)
                .spawn()?;
            writeln!(log, "{} Started worker {}", chrono::Utc::now(), worker.id())?;
            worker.wait()?.code().unwrap_or(1) as u32
        };
        writeln!(log, "{} Worker exited with code {code}", chrono::Utc::now())?;
        if code == 0 {
            return Ok(());
        }
        if start.elapsed() >= Duration::from_secs(120) {
            failures = 0;
        }
        if failures >= 5 {
            writeln!(
                log,
                "{} Stopping after repeated startup failures",
                chrono::Utc::now()
            )?;
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(2 << failures));
        failures += 1;
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Run stoke serve on this platform.")
}
