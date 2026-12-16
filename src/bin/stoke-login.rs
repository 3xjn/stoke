#![cfg_attr(windows, windows_subsystem = "windows")]
// Windows Startup entry point. Keep console I/O available on the normal CLI.
#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use std::{
        env, fs,
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    let exe = env::current_exe()?.with_file_name("stoke.exe");
    let home =
        std::path::PathBuf::from(env::var_os("USERPROFILE").ok_or(std::io::ErrorKind::NotFound)?);
    let logs = home.join(".local/state/stoke");
    fs::create_dir_all(&logs)?;
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("worker.log"))?;
    Command::new(exe)
        .arg("serve")
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .creation_flags(0x08000000)
        .spawn()?;
    Ok(())
}
#[cfg(not(windows))]
fn main() {
    eprintln!("Run stoke serve on this platform.")
}
