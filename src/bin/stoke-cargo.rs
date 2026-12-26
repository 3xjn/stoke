//! Drop-in `cargo` for agents: waits for a shared build slot, then runs at low priority.
#[path = "../gate.rs"]
mod gate;

use std::process::{Command, exit};

/// This process itself, so an agent's command timeout cannot leave an orphaned build
/// running after its slot is released.
#[cfg(windows)]
struct This;
#[cfg(windows)]
impl std::os::windows::io::AsRawHandle for This {
    fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
        unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() }
    }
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
        match gate::Job::new(&This) {
            // Dropping the job would end this process too, so it stays open until exit.
            Ok(job) => std::mem::forget(job),
            Err(e) => eprintln!("stoke-cargo: build may outlive this command: {e}"),
        }
    }
    let _cache = std::env::var_os("CARGO_TARGET_DIR").and_then(|dir| gate::using(dir.as_ref()));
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
