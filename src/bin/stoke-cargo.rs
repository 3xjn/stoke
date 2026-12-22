//! Drop-in `cargo` for agents: waits for a shared build slot, then runs at low priority.
#[path = "../gate.rs"]
mod gate;

use std::process::{Command, exit};

/// Tie the build to this process, so an agent's command timeout cannot leave
/// an orphaned build running after its slot is released.
#[cfg(windows)]
fn contain() -> std::io::Result<()> {
    use windows_sys::Win32::System::{JobObjects::*, Threading::GetCurrentProcess};
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // The job handle is deliberately kept open until exit. Closing it kills the job.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null()
            || SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            ) == 0
            || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let light = args
        .iter()
        .filter_map(|a| a.to_str())
        .find(|a| !a.starts_with(['-', '+']))
        .is_none_or(|a| matches!(a, "fmt" | "metadata" | "tree" | "pkgid" | "locate-project"));
    let mut cmd = Command::new("cargo");
    cmd.args(&args);
    if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
        cmd.env("CARGO_BUILD_JOBS", gate::JOBS);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(gate::FLAGS);
        if let Err(e) = contain() {
            eprintln!("stoke-cargo: build may outlive this command: {e}");
        }
    }
    // A broken gate must not stop an agent from verifying its work.
    let _slot = (!light).then(|| {
        cmd.env(gate::HELD, "1");
        gate::acquire(|m| eprintln!("stoke-cargo: {m}"))
            .inspect_err(|e| eprintln!("stoke-cargo: building without a slot: {e}"))
    });
    match cmd.status() {
        Ok(status) => exit(status.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("stoke-cargo: could not start cargo: {e}");
            exit(1);
        }
    }
}
