use super::*;
use std::process::Command;

const BASE: &str = "64fe9a63cd58b36bf61ef950796c1a2f7fcfcbff";
const PATCH: &str = include_str!("../frontend/inbox.patch");

fn pnpm(dir: &Path, args: &[&str]) -> Result<()> {
    let status = Command::new(if cfg!(windows) { "pnpm.cmd" } else { "pnpm" })
        .args(args)
        .current_dir(dir)
        .status()
        .context("Install pnpm 12.26.0 and Node 24")?;
    ensure!(status.success(), "pnpm {} failed", args.join(" "));
    Ok(())
}

pub fn install(config: &Path, dest: &Path) -> Result<()> {
    let dest = std::path::absolute(dest)?;
    let config = std::path::absolute(config)?;
    ensure!(
        !config.exists(),
        "Config already exists. Use a separate --config path for a new installation"
    );
    ensure!(!dest.exists(), "Choose a new folder for T3");
    let parent = dest.parent().context("Missing destination parent")?;
    fs::create_dir_all(parent)?;
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid directory name")?;
    git::git(
        parent,
        &[
            "clone",
            "--depth",
            "1",
            "--branch",
            "v0.1.16",
            "--",
            "https://github.com/pingdotgg/t3code.git",
            name,
        ],
    )?;
    ensure!(
        git::git(&dest, &["rev-parse", "HEAD"])?.trim() == BASE,
        "Unexpected T3 tag. Stopping before installation"
    );
    let patch = PATCH.replace("\r\n", "\n");
    git::run(&dest, None, &["apply", "--check", "-"], &patch)?;
    git::run(&dest, None, &["apply", "-"], &patch)?;
    pnpm(&dest, &["install", "--no-frozen-lockfile"])?;
    let web = dest.join("apps/web");
    pnpm(&web, &["exec", "vp", "build"])?;
    let bridge = dest.join("apps/server/stoke.mjs");
    let dist = web.join("dist");
    ensure!(
        bridge.is_file() && dist.join("index.html").is_file(),
        "Incomplete frontend build"
    );
    let dir = config.parent().context("Invalid config path")?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(
        &mut file,
        &json!({"t3_bridge":bridge,"gemini_discovery":false}),
    )?;
    file.persist_noclobber(&config)?;
    println!(
        "{}",
        json!({"config":config,"frontend":dist,"next":"Run stoke serve and select this directory in View > Use Custom Frontend"})
    );
    Ok(())
}
