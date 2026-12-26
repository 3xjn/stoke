use crate::{Policy, Resolution, resolve};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

pub(crate) fn command(program: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(name);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd
}

pub(crate) fn run(dir: &Path, index: Option<&Path>, args: &[&str], input: &str) -> Result<String> {
    let mut cmd = command("git", dir);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    if !input.is_empty() {
        let mut f = tempfile::tempfile()?;
        f.write_all(input.as_bytes())?;
        f.rewind()?;
        cmd.stdin(f);
    }
    let out = cmd.args(args).output().context("starting Git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {:.800}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?)
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    run(dir, None, args, "")
}

fn revision(dir: &Path) -> Result<String> {
    Ok(git(dir, &["rev-parse", "--verify", "HEAD"])?
        .trim()
        .to_owned())
}

pub fn head(repo: &Path, branch: &str) -> Result<String> {
    let current = git(repo, &["symbolic-ref", "--quiet", "HEAD"])?;
    ensure!(
        current.trim() == format!("refs/heads/{branch}"),
        "Switch to {branch} before applying this fix."
    );
    revision(repo)
}

fn slot_pools() -> &'static Mutex<HashMap<PathBuf, Vec<bool>>> {
    static POOLS: OnceLock<Mutex<HashMap<PathBuf, Vec<bool>>>> = OnceLock::new();
    POOLS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Exclusive reusable checkout paired 1-to-1 with its own `CARGO_TARGET_DIR`.
/// Keeps `env!("CARGO_MANIFEST_DIR")` stable across runs while preventing
/// concurrent workers on the same repo from racing on `.exe` files on Windows.
pub(crate) struct WorkSlot {
    dir: PathBuf,
    target: PathBuf,
    key: Option<(PathBuf, usize)>,
    _temp: Option<TempDir>,
}

impl WorkSlot {
    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn target_dir(&self) -> &Path {
        &self.target
    }
}

impl Drop for WorkSlot {
    fn drop(&mut self) {
        if let Some((key, slot)) = self.key.take() {
            let mut pools = slot_pools().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(in_use) = pools.get_mut(&key)
                && slot < in_use.len()
            {
                in_use[slot] = false;
            }
        }
    }
}

fn clone_into(dir: &Path, source: &Path, head: &str) -> Result<()> {
    git(
        dir,
        &[
            "clone",
            "--no-local",
            "--no-checkout",
            "--quiet",
            "--",
            source.to_str().context("Non-UTF-8 repository path")?,
            ".",
        ],
    )?;
    if git(dir, &["cat-file", "-e", head]).is_err() {
        git(dir, &["fetch", "--quiet", "--no-tags", "origin", head])?;
    }
    git(dir, &["checkout", "--detach", "--quiet", head])?;
    git(dir, &["remote", "remove", "origin"])?;
    ensure!(revision(dir)? == head, "Unexpected checkout revision");
    Ok(())
}

fn reset_slot(dir: &Path, source: &Path, head: &str) -> Result<()> {
    ensure!(dir.join(".git").is_dir(), "Missing slot .git directory");
    if git(dir, &["cat-file", "-e", head]).is_err() {
        git(
            dir,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--",
                source.to_str().context("Non-UTF-8 repository path")?,
                head,
            ],
        )?;
    }
    let _ = git(dir, &["reset", "--hard", "--quiet"]);
    git(dir, &["checkout", "--detach", "--force", "--quiet", head])?;
    git(dir, &["clean", "-ffdx", "--quiet"])?;
    ensure!(revision(dir)? == head, "Unexpected checkout revision");
    ensure!(
        git(dir, &["status", "--porcelain"])?.trim().is_empty(),
        "Dirty slot after clean"
    );
    Ok(())
}

pub(crate) fn worker_target_dir(repo: &Path, slot: usize) -> Option<PathBuf> {
    if !repo.join("Cargo.toml").is_file() {
        return None;
    }
    let common = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()?;
    let common_path = PathBuf::from(common.trim());
    if !common_path.is_dir() {
        return None;
    }
    let target = common_path.join(format!("stoke-worker-target-{slot}"));
    std::fs::create_dir_all(&target).ok()?;
    Some(target)
}

pub(crate) fn checkout_slot(repo: &Path, head: &str) -> Result<WorkSlot> {
    ensure!(
        matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()),
        "Expected a full commit ID"
    );
    let source = std::path::absolute(repo)?;
    if let Ok(common) = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) {
        let common_path = PathBuf::from(common.trim());
        if common_path.is_dir()
            && let Ok(key) = std::fs::canonicalize(&common_path)
        {
            let slot_idx = {
                let mut pools = slot_pools().lock().unwrap_or_else(|e| e.into_inner());
                let in_use = pools.entry(key.clone()).or_default();
                if let Some(pos) = in_use.iter().position(|used| !*used) {
                    in_use[pos] = true;
                    pos
                } else {
                    in_use.push(true);
                    in_use.len() - 1
                }
            };
            let dir = common_path.join("stoke-work").join(format!("slot-{slot_idx}"));
            let target = common_path.join(format!("stoke-target-{slot_idx}"));
            let slot = WorkSlot {
                dir,
                target,
                key: Some((key, slot_idx)),
                _temp: None,
            };
            if reset_slot(&slot.dir, &source, head).is_err() {
                let _ = std::fs::remove_dir_all(&slot.dir);
                std::fs::create_dir_all(&slot.dir)?;
                clone_into(&slot.dir, &source, head)?;
            }
            return Ok(slot);
        }
    }
    let tmp = checkout(repo, head)?;
    let dir = tmp.path().to_path_buf();
    let target = dir.join("target");
    Ok(WorkSlot {
        dir,
        target,
        key: None,
        _temp: Some(tmp),
    })
}

/// Disallow linked object stores and remove the source remote before handing
/// a checkout to a worker. Uncommitted changes never enter the clone.
pub fn checkout(repo: &Path, head: &str) -> Result<TempDir> {
    ensure!(
        matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()),
        "Expected a full commit ID"
    );
    let dir = tempfile::Builder::new().prefix("stoke-").tempdir()?;
    let source = std::path::absolute(repo)?;
    clone_into(dir.path(), &source, head)?;
    Ok(dir)
}

fn check_policy(policy: &Policy) -> Result<()> {
    let valid = match policy.focus.as_str() {
        "project" | "feature" | "lean" => policy.packages.is_empty(),
        "validation" => policy.packages == ["kiln-ir"],
        "performance" | "differential" => {
            !policy.packages.is_empty()
                && policy
                    .packages
                    .iter()
                    .all(|name| matches!(name.as_str(), "kiln-ir" | "kiln-opt" | "kiln-luau"))
        }
        _ => false,
    };
    ensure!(valid, "Invalid focus or test packages for this project");
    Ok(())
}

// The same boundary applies to proposed patches, report references and
// unstaged files copied for reconciliation. Exclude paths with Git pathspec
// syntax, hidden directories, project tooling and generated dependencies.
fn project_source(path: &str) -> bool {
    const EXCLUDED: &[&str] = &[
        "node_modules",
        "vendor",
        "third_party",
        "third-party",
        "dist",
        "out",
        "build",
        "target",
        "coverage",
        "generated",
        "venv",
        "__pycache__",
        "obj",
        "config",
        "scripts",
        "tools",
        "secrets",
        "credentials",
    ];
    const EXTENSIONS: &[&str] = &[
        "rs", "go", "py", "pyi", "lua", "luau", "js", "mjs", "cjs", "jsx", "ts", "mts", "cts",
        "tsx", "vue", "svelte", "astro", "css", "scss", "less", "html", "c", "h", "cc", "cpp",
        "cxx", "hpp", "cs", "fs", "java", "kt", "scala", "rb", "php", "swift", "dart", "ex", "exs",
        "zig", "hs", "gd",
    ];
    let path = path.to_ascii_lowercase();
    if !path.split('/').all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && !part.ends_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            && !EXCLUDED.contains(&part)
    }) {
        return false;
    }
    let file = path.rsplit('/').next().unwrap_or_default();
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    if matches!(
        file,
        "build.rs"
            | "setup.py"
            | "conftest.py"
            | "sitecustomize.py"
            | "usercustomize.py"
            | "package.swift"
            | "build.zig"
            | "gulpfile.js"
            | "gruntfile.js"
    ) || stem.split('.').any(|s| {
        matches!(
            s,
            "config" | "conf" | "generated" | "gen" | "min" | "secrets" | "credentials" | "env"
        )
    }) {
        return false;
    }
    EXTENSIONS.contains(&ext)
}

// Additional test and benchmark inputs may be new, never replacements.
fn feature_addition(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let file = path.rsplit('/').next().unwrap_or_default();
    path.split('/').any(|p| {
        matches!(
            p,
            "scripts"
                | "tests"
                | "test"
                | "__tests__"
                | "fixtures"
                | "examples"
                | "benches"
                | "benchmarks"
                | "bench"
                | "benchmark"
        )
    }) || file.starts_with("test_")
        || file.starts_with("bench")
        || file.contains(".test.")
        || file.contains(".spec.")
        || file.contains("_test.")
        || file.contains("_bench.")
}

fn feature_source(path: &str) -> bool {
    if let Some(file) = path.strip_prefix("scripts/") {
        return file.strip_suffix(".py").is_some_and(|name| {
            !name.is_empty()
                && !name.starts_with("__")
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                && project_source(file)
        });
    }
    if path.to_ascii_lowercase().split('/').any(|s| {
        matches!(
            s,
            "ci" | "buildtools" | "build_scripts" | "workflows" | "hooks" | "automation"
        )
    }) {
        return false;
    }
    if let Some((stem, "json" | "txt" | "csv")) = path.rsplit_once('.')
        && path
            .split('/')
            .any(|p| matches!(p, "fixtures" | "benches" | "benchmarks"))
        && !matches!(
            path.rsplit('/').next(),
            Some("package.json" | "package-lock.json" | "tsconfig.json" | "jsconfig.json")
        )
    {
        return project_source(&format!("{stem}.rs"));
    }
    project_source(path)
}

fn wave_artifact(path: &str, policy: &Policy) -> bool {
    const EXCLUDED: &[&str] = &[
        "node_modules",
        "vendor",
        "third_party",
        "third-party",
        "dist",
        "out",
        "build",
        "target",
        "coverage",
        "generated",
        "venv",
        "__pycache__",
        "obj",
        "config",
        "tools",
        "secrets",
        "credentials",
        "ci",
        "buildtools",
        "build_scripts",
        "workflows",
        "hooks",
        "automation",
    ];
    const ARTIFACT_EXTS: &[&str] = &[
        "md", "txt", "json", "csv", "png", "jpg", "jpeg", "webp", "gif", "svg", "elf", "sb3",
        "rbxl", "rbxlx", "wasm", "bin", "dat",
    ];
    if policy.focus != "feature"
        || !policy
            .wave_scope
            .iter()
            .any(|p| p.eq_ignore_ascii_case(path))
    {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if !lower.split('/').all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && !part.ends_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            && !EXCLUDED.contains(&part)
    }) {
        return false;
    }
    let file = lower.rsplit('/').next().unwrap_or_default();
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    if matches!(
        file,
        "cargo.toml"
            | "cargo.lock"
            | "package.json"
            | "package-lock.json"
            | "tsconfig.json"
            | "jsconfig.json"
            | "pyproject.toml"
            | "go.mod"
            | "go.sum"
            | "build.rs"
            | "setup.py"
    ) || stem
        .split('.')
        .any(|s| matches!(s, "secrets" | "credentials" | "env"))
    {
        return false;
    }
    ARTIFACT_EXTS.contains(&ext)
}

fn is_wave_evidence_only(paths: &[String], policy: &Policy) -> bool {
    const EVIDENCE_EXTS: &[&str] = &["md", "txt", "png", "jpg", "jpeg", "webp", "gif", "svg"];
    policy.focus == "feature"
        && !policy.wave_scope.is_empty()
        && !paths.is_empty()
        && paths.iter().all(|path| {
            wave_artifact(path, policy)
                && path
                    .rsplit('.')
                    .next()
                    .is_some_and(|ext| EVIDENCE_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
        })
}

pub(crate) fn allowed(path: &str, policy: &Policy) -> bool {
    if let Some(target) = &policy.benchmark_repair {
        return policy.focus == "feature" && path == target && is_generator(path);
    }
    if policy.focus == "lean" {
        return crate::lean::allowed(path)
            || path == "proofs/README.md"
            || regex::Regex::new(r"^crates/kiln-(ir|opt)/tests/proof_[a-z0-9_]+\.rs$")
                .unwrap()
                .is_match(path);
    }
    let lower = path.to_ascii_lowercase();
    if lower
        .rsplit('/')
        .next()
        .is_some_and(|f| f.starts_with("stoke_bench_") && f.ends_with(".rs"))
    {
        return policy.focus == "feature" && is_generator(path) && project_source(path);
    }
    if policy.focus == "feature" {
        return feature_source(path) || wave_artifact(path, policy);
    }
    if policy.focus == "project" {
        return project_source(path);
    }
    if path.eq_ignore_ascii_case("crates/kiln-luau/tests/pgo.rs") {
        return false;
    }
    let Some((package, file)) = path.strip_prefix("crates/").and_then(|p| p.split_once('/')) else {
        return false;
    };
    if !policy.packages.iter().any(|p| p == package) {
        return false;
    }
    let Some(stem) = file
        .strip_prefix("src/")
        .or_else(|| file.strip_prefix("tests/"))
        .and_then(|p| p.strip_suffix(".rs"))
    else {
        return false;
    };
    stem.split('/').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

// Inspect the immutable tree delta, never a list of files supplied by a worker.
pub(crate) fn files(dir: &Path, base: &str, tree: &str, policy: &Policy) -> Result<Vec<String>> {
    check_policy(policy)?;
    let raw = git(
        dir,
        &[
            "diff",
            "--raw",
            "--no-ext-diff",
            "--no-renames",
            "-z",
            base,
            tree,
            "--",
        ],
    )?;
    let mut fields = raw.split_terminator('\0');
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    while let Some(meta) = fields.next() {
        let path = fields.next().context("Missing Git path")?;
        let meta: Vec<_> = meta.split_whitespace().collect();
        if policy.focus == "performance"
            && matches!(meta.as_slice(), [":000000", "100644", _, _, "A"])
            && is_generator(path)
        {
            return Err(crate::agents::CoverageGap(format!(
                "The proposed benchmark {path} must be verified separately from the optimization."
            ))
            .into());
        }
        ensure!(
            matches!(
                meta.as_slice(),
                [":000000", "100644", _, _, "A"] | [":100644", "100644", _, _, "M"]
            ) && allowed(path, policy)
                && seen.insert(path.to_ascii_lowercase()),
            "Only new or modified source and test files in scope are allowed. Check {path}."
        );
        if policy.benchmark_repair.is_some() {
            ensure!(
                meta[4] == "M",
                "A benchmark repair must modify its existing generator"
            );
        } else if (policy.focus == "lean" && path.ends_with(".rs"))
            || (policy.focus == "feature"
                && feature_addition(path)
                && (is_generator(path)
                    || (!policy
                        .wave_scope
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(path))
                        && !is_contradicted_placeholder_test(dir, base, path))))
        {
            ensure!(
                meta[4] == "A",
                "Existing tests, benchmarks, fixtures and scripts are read-only. Add an independent file instead of changing {path}."
            );
        }
        paths.push(path.to_owned());
    }
    Ok(paths)
}

pub(crate) fn is_generator(path: &str) -> bool {
    path.strip_prefix("crates/kiln-luau/tests/stoke_bench_")
        .and_then(|s| s.strip_suffix(".rs"))
        .is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Allow feature cards to replace contradicted "unsupported/unimplemented"
/// placeholder assertions in ordinary existing Rust integration tests while
/// keeping pgo.rs, benchmark generators, fixtures, scripts, and real
/// regression tests strictly read-only.
fn is_contradicted_placeholder_test(dir: &Path, base: &str, path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    let is_rs_test = low.ends_with(".rs")
        && low.split('/').any(|p| p == "tests")
        && !low.ends_with("/pgo.rs")
        && low != "tests/pgo.rs"
        && !low.split('/').any(|p| matches!(p, "fixtures" | "scripts" | "benches" | "benchmarks"));
    if !is_rs_test {
        return false;
    }
    let Ok(orig) = git(dir, &["show", &format!("{base}:{path}")]) else {
        return false;
    };
    let o = orig.to_ascii_lowercase();
    o.contains("unsupported") || o.contains("unimplemented") || o.contains("not implemented")
}

/// Snapshot untracked tests too, without staging anything in the user's T3 thread.
pub fn diff(dir: &Path, head: &str, policy: &Policy) -> Result<(String, Vec<String>)> {
    let (patch, paths, _) = candidate_diff(dir, head, policy, false)?;
    Ok((patch, paths))
}

pub fn candidate_diff(
    dir: &Path,
    head: &str,
    policy: &Policy,
    fixed: bool,
) -> Result<(String, Vec<String>, Vec<String>)> {
    ensure!(revision(dir)? == head, "Worker changed the base commit");
    let tmp = tempfile::tempdir()?;
    let index = tmp.path().join("index");
    run(dir, Some(&index), &["read-tree", head], "")?;
    run(dir, Some(&index), &["add", "--all", "--", "."], "")?;
    // Optional agent-dropped media attachments are harvested out-of-band and never committed.
    for media_dir in [".stoke-attachments", ".stoke-preview"] {
        if git(dir, &["ls-tree", "-d", head, "--", media_dir])?
            .trim()
            .is_empty()
        {
            run(
                dir,
                Some(&index),
                &[
                    "rm",
                    "-r",
                    "--cached",
                    "--ignore-unmatch",
                    "--",
                    media_dir,
                ],
                "",
            )?;
        } else {
            run(
                dir,
                Some(&index),
                &["restore", "--staged", "--source", head, "--", media_dir],
                "",
            )?;
        }
    }
    // Restore only tracked, modified generators in the private index. Additions
    // still require separate coverage and deletions still fail scope checks.
    let mut excluded = Vec::new();
    if fixed && policy.focus == "performance" {
        let modified = run(
            dir,
            Some(&index),
            &[
                "diff",
                "--cached",
                "--no-renames",
                "--diff-filter=M",
                "--name-only",
                "-z",
                head,
                "--",
                "crates/kiln-luau/tests",
            ],
            "",
        )?;
        for path in modified.split_terminator('\0').filter(|p| is_generator(p)) {
            run(
                dir,
                Some(&index),
                &["restore", "--staged", "--source", head, "--", path],
                "",
            )?;
            excluded.push(path.to_owned());
        }
    }
    let tree = run(dir, Some(&index), &["write-tree"], "")?;
    let paths = files(dir, head, tree.trim(), policy)?;
    let patch = git(
        dir,
        &[
            "diff",
            "--binary",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            head,
            tree.trim(),
            "--",
        ],
    )?;
    Ok((patch, paths, excluded))
}

pub(crate) fn apply_project_env(
    cmd: &mut Command,
    env: &std::collections::BTreeMap<String, String>,
    path_prepend: &[String],
) {
    for (k, v) in env {
        if !k.trim().is_empty() && !k.eq_ignore_ascii_case("PATH") {
            cmd.env(k, v);
        }
    }
    if !path_prepend.is_empty() {
        let mut entries: Vec<PathBuf> = path_prepend.iter().map(PathBuf::from).collect();
        if let Some(existing) = std::env::var_os("PATH") {
            entries.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(entries) {
            cmd.env("PATH", joined);
        }
    }
}

fn cargo_env(cmd: &mut Command, target_dir: &Path) {
    cmd.env("CARGO_TARGET_DIR", target_dir)
        .env("CARGO_INCREMENTAL", "0");
    if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
        cmd.env("CARGO_BUILD_JOBS", crate::gate::JOBS);
    }
}

pub(crate) fn test(dir: &Path, target_dir: &Path, policy: &Policy) -> Result<()> {
    let mut cmd = command("cargo", dir);
    cmd.args(["test", "--locked"]).args(
        policy
            .packages
            .iter()
            .flat_map(|name| ["-p", name.as_str()]),
    );
    cargo_env(&mut cmd, target_dir);
    apply_project_env(&mut cmd, &policy.env, &policy.path_prepend);
    run_check(cmd, &format!("{} tests", policy.packages.join(", ")))
}

/// The check ran and failed, as opposed to a timeout or a missing tool.
#[derive(Debug)]
pub(crate) struct CheckFailed(String);
impl std::fmt::Display for CheckFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CheckFailed {}

fn run_check(cmd: Command, label: &str) -> Result<()> {
    checked_output(cmd, label, None)
}

fn checked_output(mut cmd: Command, label: &str, expected: Option<&str>) -> Result<()> {
    let mut log = tempfile::tempfile()?;
    // Queue before starting the clock, so waiting never counts as a slow test.
    let _slot = crate::gate::acquire(|_| {}).context("waiting for a build slot")?;
    cmd.env(crate::gate::HELD, "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::gate::FLAGS);
    }
    let mut child = cmd
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .spawn()
        .with_context(|| format!("starting {label}"))?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                if let Some(pattern) = expected {
                    log.rewind()?;
                    let mut buf = String::new();
                    log.take(4 * 1024 * 1024).read_to_string(&mut buf)?;
                    ensure!(
                        regex::Regex::new(pattern)?.is_match(&buf),
                        "{label} did not execute the required new tests"
                    );
                }
                return Ok(());
            }
            let size = log.metadata()?.len();
            log.seek(SeekFrom::Start(size.saturating_sub(8000)))?;
            let mut buf = Vec::new();
            log.read_to_end(&mut buf)?;
            let raw = String::from_utf8_lossy(&buf);
            // Compact huge linker command-line dumps so the real error line survives truncation.
            let compact: String = raw
                .lines()
                .filter(|line| !(line.trim_start().starts_with("= note: \"") && line.len() > 400))
                .collect::<Vec<_>>()
                .join("\n");
            let tail = if compact.len() > 2000 {
                let start = compact.floor_char_boundary(compact.len() - 2000);
                &compact[start..]
            } else {
                compact.as_str()
            };
            return Err(CheckFailed(format!("{label} failed: {}", tail.trim())).into());
        }
        if start.elapsed() >= Duration::from_secs(600) {
            // Cargo is a rustup shim. Killing only the shim leaves the real build running.
            #[cfg(windows)]
            let _ = command("taskkill.exe", Path::new("."))
                .args(["/PID", &child.id().to_string(), "/T", "/F"])
                .output();
            let _ = child.kill();
            let _ = child.wait();
            bail!("{label} timed out after 10 minutes");
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub(crate) fn project_checks(
    dir: &Path,
    target_dir: &Path,
    checks: &[Vec<String>],
    env: &std::collections::BTreeMap<String, String>,
    path_prepend: &[String],
) -> Result<String> {
    ensure!(!checks.is_empty(), "No project checks configured");
    let mut passed = Vec::new();
    for argv in checks {
        let (program, args) = argv.split_first().context("Empty project check")?;
        let label = argv.join(" ");
        #[cfg(windows)]
        let program = {
            let name = program.to_ascii_lowercase();
            ensure!(
                !name.ends_with(".cmd") && !name.ends_with(".bat"),
                "Use a program name instead of a batch script"
            );
            // Node package managers commonly install only a .cmd shim.
            // Keep its arguments literal even when supplied by a custom check.
            if matches!(name.as_str(), "npm" | "pnpm" | "yarn") {
                ensure!(
                    args.iter().all(|arg| arg
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_./:@=,+".contains(&b))),
                    "Unsupported character in package manager arguments"
                );
                format!("{name}.cmd")
            } else {
                name
            }
        };
        let mut cmd = command(program.as_str(), dir);
        cmd.args(args).env("CI", "true");
        cargo_env(&mut cmd, target_dir);
        apply_project_env(&mut cmd, env, path_prepend);
        run_check(cmd, &label)?;
        passed.push(label);
    }
    Ok(format!("Passed: {}", passed.join(", ")))
}

pub(crate) fn tested_tree(
    repo: &Path,
    head: &str,
    patch: &str,
    policy: &Policy,
) -> Result<(String, Vec<String>, String)> {
    ensure!(!patch.trim().is_empty(), "No fix to verify");
    // Keep timed performance comparisons away from other Stoke test builds.
    // Ordinary verification runs concurrently in separate clones.
    static CHECKS: std::sync::RwLock<()> = std::sync::RwLock::new(());
    let (_benchmark, _ordinary) = if policy.focus == "performance" {
        (Some(CHECKS.write().unwrap()), None)
    } else {
        (None, Some(CHECKS.read().unwrap()))
    };
    let candidate = checkout_slot(repo, head)?;
    let dir = candidate.path();
    let target = candidate.target_dir();
    // Never let the proposed fix select its own checks. Re-discover them
    // from the committed base each time, including on Apply and recovery.
    let checks = matches!(policy.focus.as_str(), "project" | "feature")
        .then(|| crate::project::checks(dir))
        .transpose()?;
    let packages = (policy.focus == "feature" && dir.join("Cargo.toml").is_file())
        .then(|| crate::project::packages(dir))
        .transpose()?;
    run(dir, None, &["apply", "--index", "-"], patch)?;
    let tree = git(dir, &["write-tree"])?.trim().to_owned();
    let paths = files(dir, head, &tree, policy)?;
    ensure!(!paths.is_empty(), "No fix to verify");
    if policy.focus == "differential" {
        ensure!(
            paths
                .iter()
                .any(|p| p.starts_with("crates/kiln-luau/tests/")),
            "Add a differential integration test that fails on the original compiler"
        );
        let before = checkout_slot(repo, head)?;
        run(
            before.path(),
            None,
            &[
                "apply",
                "--index",
                "--include=crates/kiln-luau/tests/*",
                "-",
            ],
            patch,
        )?;
        match test(before.path(), before.target_dir(), policy) {
            Ok(()) => bail!(
                "The new regression test also passes on the original compiler. Demonstrate the mismatch first."
            ),
            Err(e) if e.to_string().contains("test result: FAILED") => {}
            Err(e) => {
                return Err(e.context(
                    "The regression must compile on the original branch and fail at runtime",
                ));
            }
        }
    }
    let evidence = if policy.focus == "lean" {
        let mut proof = crate::lean::check(dir)?;
        for path in paths.iter().filter(|name| name.ends_with(".rs")) {
            let package = path.split('/').nth(1).context("Missing package")?;
            let target_test = Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .context("Missing test")?;
            let mut cmd = command("cargo", dir);
            cmd.args(["test", "--locked", "-p", package, "--test", target_test]);
            cargo_env(&mut cmd, target);
            apply_project_env(&mut cmd, &policy.env, &policy.path_prepend);
            checked_output(
                cmd,
                path,
                Some(r"(?m)^test result: ok\. [1-9][0-9]* passed;"),
            )?;
            proof.push_str(&format!(" Passed {path}."));
        }
        proof
    } else if policy.focus == "feature" {
        if is_wave_evidence_only(&paths, policy) {
            format!("Verified wave evidence files: {}", paths.join(", "))
        } else {
            let generators = paths.iter().any(|p| is_generator(p));
            if generators {
                ensure!(
                    paths.iter().all(|p| p
                        .strip_prefix("crates/kiln-luau/tests/")
                        .is_some_and(|s| !s.contains('/') && s.ends_with(".rs"))),
                    "Benchmark generators must be submitted separately from product changes"
                );
            }
            let plan =
                crate::project::feature_checks(dir, &paths, checks.unwrap(), packages.as_deref())?;
            let mut evidence = Vec::new();
            if let Some(path) = &policy.benchmark_repair {
                let baseline = checkout(repo, head)?;
                evidence.push(crate::validation::check_benchmark_repair(
                    baseline.path(),
                    dir,
                    path,
                )?);
            }
            if !plan.suites.is_empty() {
                evidence.push(project_checks(
                    dir,
                    target,
                    &plan.suites,
                    &policy.env,
                    &policy.path_prepend,
                )?);
            }
            for (argv, pattern) in plan.tests {
                let mut cmd = command(&argv[0], dir);
                cmd.args(&argv[1..]).env("CI", "true");
                cargo_env(&mut cmd, target);
                apply_project_env(&mut cmd, &policy.env, &policy.path_prepend);
                let label = argv.join(" ");
                checked_output(cmd, &label, Some(pattern))?;
                evidence.push(format!("Passed: {label}"));
            }
            if generators && policy.benchmark_repair.is_none() {
                crate::validation::check_added_benchmarks(dir, &paths)?;
                evidence.push("Validated independent benchmark inputs".into());
            }
            evidence.join(". ")
        }
    } else if let Some(checks) = checks {
        project_checks(dir, target, &checks, &policy.env, &policy.path_prepend)?
    } else {
        test(dir, target, policy)?;
        if policy.focus == "validation" {
            "kiln-ir tests passed".to_owned()
        } else {
            let mut checks = format!("{} tests passed.", policy.packages.join(", "));
            let workloads = crate::validation::check_workloads(dir)?;
            checks.push_str(&format!(
                " {workloads} workloads gave their expected results."
            ));
            if policy.focus == "performance" {
                // Speed only counts where the game runs. Lune is another runtime with other costs.
                let driver = policy
                    .game_benchmark
                    .as_ref()
                    .context("Set game_benchmark, speed is only measured in the game")?;
                let baseline = checkout(repo, head)?;
                checks.push_str(" ");
                checks.push_str(&crate::game::compare(driver, baseline.path(), dir)?);
            }
            checks
        }
    };
    ensure!(
        revision(dir)? == head && git(dir, &["write-tree"])?.trim() == tree,
        "Tests changed the candidate"
    );
    git(dir, &["diff", "--quiet", "--"]).context("Tests changed tracked files")?;
    Ok((tree, paths, evidence))
}

pub fn verify(
    repo: &Path,
    head: &str,
    patch: &str,
    policy: &Policy,
) -> Result<(Vec<String>, String)> {
    let (_, paths, evidence) = tested_tree(repo, head, patch, policy)?;
    Ok((paths, evidence))
}

#[allow(clippy::too_many_arguments)]
pub fn apply(
    repo: &Path,
    branch: &str,
    base: &str,
    patch: &str,
    source: &str,
    title: &str,
    policy: &Policy,
    resolution: Option<&Resolution>,
) -> Result<String> {
    ensure!(
        !source.trim().is_empty() && !source.contains(['\r', '\n', '\0']),
        "Expected a single source ID"
    );
    let subject = title.lines().next().unwrap_or_default().trim();
    ensure!(!subject.is_empty(), "Expected a commit subject");
    ensure!(
        head(repo, branch)? == base,
        "Target changed. Refresh the Inbox."
    );
    if let Some(res) = resolution {
        ensure!(
            resolve::snapshot(repo, policy)? == res.local,
            "The local changes no longer match the reviewed resolution."
        );
    }
    let (tested, paths, _) = tested_tree(repo, base, patch, policy)?;
    if let Some(res) = resolution {
        resolve::verify(repo, base, policy, res)?;
    }

    // Recreate the verified tree using a private index. Do not read local
    // modifications into the commit or move any of the user's staged edits.
    let tmp = tempfile::tempdir()?;
    let index = tmp.path().join("index");
    run(repo, Some(&index), &["read-tree", base], "")?;
    run(repo, Some(&index), &["apply", "--cached", "-"], patch)?;
    let tree = run(repo, Some(&index), &["write-tree"], "")?;
    ensure!(
        tree.trim() == tested,
        "Target tree differs from the tested change"
    );
    let message = format!("{subject}\n\nStoke-Source: {source}\n");
    let commit = run(repo, None, &["commit-tree", &tested, "-p", base], &message)?;
    let commit = commit.trim();
    ensure!(
        head(repo, branch)? == base,
        "Target changed during testing. Refresh the Inbox."
    );
    if resolution.is_none() && clean(repo, &paths)? {
        git(
            repo,
            &[
                "merge",
                "--ff-only",
                "--no-autostash",
                "--no-overwrite-ignore",
                commit,
            ],
        )?;
    } else {
        ensure!(
            can_land(repo, &paths, patch, policy, resolution)?,
            "Patch conflicts with local changes. Recheck the affected files before applying."
        );
        let working_patch = resolution.map_or(patch, |res| res.delta.as_str());
        land_with_edits(repo, branch, base, commit, patch, working_patch)?;
    }
    ensure!(
        head(repo, branch)? == commit,
        "Check the target branch before retrying."
    );
    Ok(commit.to_owned())
}

pub(crate) fn is_shared_infra(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    low.ends_with("cargo.toml")
        || low.ends_with("cargo.lock")
        || low.ends_with("build.rs")
        || low == ".stoke.json"
        || low.starts_with("hle/")
}

/// Fast-forward an approved patch onto a moved base when every commit between
/// `old_base` and `new_base` only touched files disjoint from `expected_files`
/// (and neither side touched shared build/manifest infrastructure).
pub(crate) fn disjoint_rebase(
    repo: &Path,
    old_base: &str,
    new_base: &str,
    patch: &str,
    expected_files: &[String],
    policy: &Policy,
) -> Result<Option<String>> {
    if expected_files.is_empty() || expected_files.iter().any(|p| is_shared_infra(p)) {
        return Ok(None);
    }
    let changed = git(repo, &["diff", "--name-only", old_base, new_base])?;
    let moved: Vec<&str> = changed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if moved.is_empty()
        || moved.iter().any(|p| {
            is_shared_infra(p)
                || expected_files
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(p))
        })
    {
        return Ok(None);
    }
    let work = checkout(repo, new_base)?;
    if run(work.path(), None, &["apply", "--index", "-"], patch).is_err() {
        return Ok(None);
    }
    let tree = git(work.path(), &["write-tree"])?.trim().to_owned();
    if files(work.path(), new_base, &tree, policy)? != expected_files {
        return Ok(None);
    }
    Ok(Some(tree))
}

pub fn landed(repo: &Path, base: &str, source: &str) -> Result<Option<String>> {
    ensure!(
        !source.is_empty()
            && source
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid source"
    );
    let value = git(
        repo,
        &[
            "log",
            "-1",
            "--format=%H",
            "--fixed-strings",
            &format!("--grep=Stoke-Source: {source}"),
            base,
            "--",
        ],
    )?;
    Ok((!value.trim().is_empty()).then(|| value.trim().to_string()))
}

// Only ordinary unstaged modifications may coexist with a patch. Never
// overwrite an untracked/ignored file or move staged work into a Stoke commit.
pub fn compatible(repo: &Path, paths: &[String], patch: &str) -> Result<bool> {
    let changes = status(repo, paths)?;
    if changes.is_empty() {
        return Ok(true);
    }
    if !only_unstaged_edits(&changes) {
        return Ok(false);
    }
    Ok(run(repo, None, &["apply", "--check", "-"], patch).is_ok())
}

fn only_unstaged_edits(changes: &str) -> bool {
    !changes.is_empty()
        && changes
            .split_terminator('\0')
            .all(|line| line.starts_with(" M "))
}

pub fn resolvable(repo: &Path, paths: &[String]) -> Result<bool> {
    Ok(only_unstaged_edits(&status(repo, paths)?))
}

pub fn can_land(
    repo: &Path,
    paths: &[String],
    patch: &str,
    policy: &Policy,
    resolution: Option<&Resolution>,
) -> Result<bool> {
    let Some(res) = resolution else {
        return compatible(repo, paths, patch);
    };
    if !resolvable(repo, paths)? || resolve::snapshot(repo, policy)? != res.local {
        return Ok(false);
    }
    // The working delta may reconcile edits only in the files of the reviewed fix.
    let stats = run(repo, None, &["apply", "--numstat", "-z", "-"], &res.delta)?;
    if stats.is_empty()
        || !stats.split_terminator('\0').all(|line| {
            line.splitn(3, '\t')
                .nth(2)
                .is_some_and(|path| paths.iter().any(|p| p == path))
        })
    {
        return Ok(false);
    }
    Ok(run(repo, None, &["apply", "--check", "-"], &res.delta).is_ok())
}

fn land_with_edits(
    repo: &Path,
    branch: &str,
    base: &str,
    commit: &str,
    patch: &str,
    working_patch: &str,
) -> Result<()> {
    ensure!(
        head(repo, branch)? == base,
        "Target changed before applying."
    );
    // Only the original patch enters the index and commit. The delta against
    // the reviewed local snapshot belongs exclusively in the working tree.
    run(repo, None, &["apply", "--cached", "-"], patch)?;
    if let Err(err) = run(repo, None, &["apply", "-"], working_patch) {
        run(repo, None, &["apply", "--cached", "--reverse", "-"], patch)
            .context("Working files changed and the index needs review")?;
        return Err(err.context("Working files changed before applying"));
    }
    git(
        repo,
        &[
            "update-ref",
            "-m",
            "Stoke: apply verified patch",
            &format!("refs/heads/{branch}"),
            commit,
            base,
        ],
    )
    .context("Branch moved. The patch is staged for review.")?;
    Ok(())
}

fn clean(repo: &Path, paths: &[String]) -> Result<bool> {
    Ok(status(repo, paths)?.is_empty())
}

fn status(repo: &Path, paths: &[String]) -> Result<String> {
    let mut args = vec![
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=all",
        "--ignored",
        "--",
    ];
    args.extend(paths.iter().map(String::as_str));
    git(repo, &args)
}

pub fn archive(repo: &Path, id: &str) -> Result<serde_json::Value> {
    ensure!(
        (7..=40).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid id"
    );
    let sha = git(
        repo,
        &["rev-parse", "--verify", &format!("{id}^{{commit}}")],
    )?;
    let show = |args: &str| {
        git(
            repo,
            &[
                "show",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--format=",
                args,
                sha.trim(),
                "--",
            ],
        )
    };
    let subject = git(repo, &["show", "-s", "--format=%s", sha.trim(), "--"])?;
    let diff = show("--patch")?;
    ensure!(diff.len() <= 1024 * 1024, "oversized patch");
    Ok(
        serde_json::json!({"sha":sha.trim(),"subject":subject.trim(),"diff":diff,"stat":show("--stat")?}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const LIB: &str = "crates/kiln-ir/src/lib.rs";
    const TEST: &str = "crates/kiln-ir/tests/regression.rs";

    fn validation() -> Policy {
        Policy {
            focus: "validation".into(),
            benchmark_repair: None,
            game_benchmark: None,
            wave_scope: vec![],
            env: Default::default(),
            path_prepend: vec![],
            packages: vec!["kiln-ir".into()],
        }
    }

    fn repository() -> Result<TempDir> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main"])?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        Ok(dir)
    }

    fn fixture() -> Result<TempDir> {
        let dir = repository()?;
        let root = dir.path();
        fs::create_dir_all(root.join(LIB).parent().unwrap())?;
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=[\"crates/kiln-ir\"]\nresolver=\"2\"\n",
        )?;
        fs::write(
            root.join("crates/kiln-ir/Cargo.toml"),
            "[package]\nname=\"kiln-ir\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
        )?;
        fs::write(root.join(LIB), "pub fn answer()->u8 { 0 }\n")?;
        fs::write(root.join("other"), "base\n")?;
        ensure!(
            command("cargo", root)
                .args(["generate-lockfile", "--offline"])
                .output()?
                .status
                .success(),
            "failed to generate lockfile"
        );
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "base"])?;
        Ok(dir)
    }

    #[test]
    fn project_boundary_excludes_tooling_and_private_files() -> Result<()> {
        let policy = Policy::new("project")?;
        check_policy(&policy)?;
        for path in [
            "src/lib.rs",
            "main.go",
            "app/views/index.tsx",
            "tests/a.test.js",
            "pkg/tests/test_math.py",
            "Game/UI.client.luau",
            "src/Main.cs",
        ] {
            assert!(allowed(path, &policy), "{path}");
        }
        for path in [
            "Cargo.toml",
            "package.json",
            ".stoke.json",
            ".git/hooks/test.py",
            "node_modules/core/index.js",
            "vendor/parser.go",
            "build.rs",
            "private/.env.js",
            "app/src/../../secret.js",
            "tool\\cmd.py",
            "tests/*.py",
            "dist/file.js",
            "foo/vitest.config.ts",
            "Config/Auth.py",
            "setup.py",
            "generated/mod.rs",
        ] {
            assert!(!allowed(path, &policy), "{path}");
        }
        Ok(())
    }

    #[test]
    fn feature_inputs_are_additive_and_reserved() -> Result<()> {
        let policy = Policy::new("feature")?;
        let generator = "crates/kiln-luau/tests/stoke_bench_entities_2.rs";
        assert!(allowed(generator, &policy));
        for focus in ["performance", "differential", "project", "validation"] {
            assert!(!allowed(generator, &Policy::new(focus)?));
        }
        for path in [
            "scripts/bench.py",
            "tests/fixtures/input.json",
            "crates/foo/examples/report.rs",
            "src/product.rs",
        ] {
            assert!(allowed(path, &policy), "{path}");
        }
        for path in [
            "scripts/setup.py",
            "scripts/../test.py",
            "scripts/bench-pgo.luau",
            "ci/run.py",
            ".github/workflows/build.yml",
            "build.rs",
            "Cargo.toml",
            ".stoke.json",
            "tests/fixtures/package.json",
            "crates/kiln-luau/tests/stoke_bench_UPPER.rs",
        ] {
            assert!(!allowed(path, &policy), "{path}");
        }
        let target = repository()?;
        let repo = target.path();
        for file in [
            "scripts/bench.py",
            "tests/fixtures/input.json",
            "crates/kiln-luau/tests/pgo.rs",
            generator,
        ] {
            let path = repo.join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, "original\n")?;
            git(repo, &["add", file])?;
            git(repo, &["commit", "-m", "trusted input"])?;
            fs::write(&path, "changed\n")?;
            assert!(diff(repo, &head(repo, "main")?, &policy).is_err(), "{file}");
            fs::write(path, "original\n")?;
        }
        // A wave-scoped existing test may be modified, while unscoped tests remain read-only.
        let scoped_test = "crates/kiln-luau/tests/pgo.rs";
        let mut wave_policy = Policy::new("feature")?;
        wave_policy.wave_scope = vec![scoped_test.into()];
        fs::write(repo.join(scoped_test), "updated\n")?;
        let (_, paths) = diff(repo, &head(repo, "main")?, &wave_policy)?;
        assert_eq!(paths, [scoped_test]);
        fs::write(repo.join(scoped_test), "original\n")?;
        fs::write(repo.join(generator), "changed\n")?;
        assert!(diff(repo, &head(repo, "main")?, &wave_policy).is_err());
        fs::write(repo.join(generator), "original\n")?;
        // Ordinary tests asserting an "unsupported" placeholder may be updated in place.
        let placeholder = "tests/vif_stub.rs";
        fs::create_dir_all(repo.join("tests"))?;
        fs::write(
            repo.join(placeholder),
            "#[test] fn rejects() { assert!(err.contains(\"unsupported\")); }\n",
        )?;
        git(repo, &["add", placeholder])?;
        git(repo, &["commit", "-m", "placeholder test"])?;
        fs::write(
            repo.join(placeholder),
            "#[test] fn supported() { assert!(ok); }\n",
        )?;
        let (_, paths) = diff(repo, &head(repo, "main")?, &policy)?;
        assert_eq!(paths, [placeholder]);
        Ok(())
    }

    #[test]
    fn feature_runs_new_integration_tests_and_rejects_ignored_tests() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let base = head(repo, "main")?;
        let policy = Policy::new("feature")?;
        let work = checkout(repo, &base)?;
        let dir = work.path();
        let verify_work = || verify(repo, &base, &diff(dir, &base, &policy)?.0, &policy);
        fs::write(dir.join(LIB), "pub fn answer()->u8 { 42 }\n")?;
        assert!(
            verify_work()
                .unwrap_err()
                .to_string()
                .contains("integration test")
        );
        fs::create_dir(dir.join(TEST).parent().unwrap())?;
        let test = "#[test]\nfn regression() {\n    assert_eq!(kiln_ir::answer(), 42);\n}\n";
        fs::write(dir.join(TEST), format!("#[ignore]\n{test}"))?;
        assert!(
            verify_work()
                .unwrap_err()
                .to_string()
                .contains("did not execute")
        );
        fs::write(dir.join(TEST), test)?;
        let (_, evidence) = verify_work()?;
        assert!(evidence.contains("cargo test -p kiln-ir --locked --test regression"));
        Ok(())
    }

    #[test]
    fn feature_scripts_must_pass_discovery_in_the_clone() -> Result<()> {
        if command("python", Path::new("."))
            .arg("--version")
            .output()
            .is_err()
        {
            return Ok(());
        }
        let target = fixture()?;
        let repo = target.path();
        let base = head(repo, "main")?;
        let policy = Policy::new("feature")?;
        let work = checkout(repo, &base)?;
        let dir = work.path();
        fs::create_dir(dir.join("scripts"))?;
        let verify_work = || verify(repo, &base, &diff(dir, &base, &policy)?.0, &policy);
        fs::write(dir.join("scripts/counter.py"), "answer = 2\n")?;
        assert!(verify_work().unwrap_err().to_string().contains("unittest"));
        fs::write(
            dir.join("scripts/test_counter.py"),
            "import unittest, counter\nclass Tests(unittest.TestCase):\n    def test_answer(self):\n        self.assertEqual(counter.answer, 42)\n",
        )?;
        assert!(verify_work().unwrap_err().to_string().contains("failed"));
        fs::write(dir.join("scripts/counter.py"), "answer = 42\n")?;
        let (_, evidence) = verify_work()?;
        assert!(evidence.contains("unittest discover"));
        assert!(!evidence.contains("cargo test"));
        Ok(())
    }

    #[test]
    fn disjoint_rebase_fast_forwards_only_unrelated_clean_patches() -> Result<()> {
        let target = repository()?;
        let repo = target.path();
        fs::write(repo.join("a.rs"), "fn a() -> u8 { 1 }\n")?;
        fs::write(repo.join("b.rs"), "fn b() -> u8 { 1 }\n")?;
        git(repo, &["add", "."])?;
        git(repo, &["commit", "-m", "base"])?;
        let old_base = head(repo, "main")?;
        let policy = Policy::new("project")?;

        // Build patch touching only a.rs against old_base.
        let work = checkout(repo, &old_base)?;
        fs::write(work.path().join("a.rs"), "fn a() -> u8 { 2 }\n")?;
        let (patch, files) = diff(work.path(), &old_base, &policy)?;

        // Advance main on disjoint b.rs -> fast-forward succeeds.
        fs::write(repo.join("b.rs"), "fn b() -> u8 { 2 }\n")?;
        git(repo, &["add", "b.rs"])?;
        git(repo, &["commit", "-m", "disjoint"])?;
        let disjoint_base = head(repo, "main")?;
        assert!(
            disjoint_rebase(repo, &old_base, &disjoint_base, &patch, &files, &policy)?.is_some()
        );

        // Advance main touching a.rs -> overlap forces full recheck.
        fs::write(repo.join("a.rs"), "fn a() -> u8 { 9 }\n")?;
        git(repo, &["add", "a.rs"])?;
        git(repo, &["commit", "-m", "overlap"])?;
        let overlap_base = head(repo, "main")?;
        assert!(
            disjoint_rebase(repo, &old_base, &overlap_base, &patch, &files, &policy)?.is_none()
        );
        Ok(())
    }

    #[test]
    fn ordinary_cargo_project_retests_before_apply() -> Result<()> {
        let target = repository()?;
        let repo = target.path();
        fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname='counter'\nversion='0.1.0'\nedition='2024'\n",
        )?;
        fs::create_dir(repo.join("src"))?;
        fs::write(repo.join("src/lib.rs"), "pub fn answer()->u8 { 0 }\n")?;
        let mut cmd = command("cargo", repo);
        cmd.args(["generate-lockfile", "--offline"]);
        run_check(cmd, "generate lockfile")?;
        git(repo, &["add", "."])?;
        git(repo, &["commit", "-m", "ordinary crate"])?;
        let base = head(repo, "main")?;
        let policy = Policy::new("project")?;
        let work = checkout(repo, &base)?;
        let dir = work.path();
        fs::create_dir(dir.join("tests"))?;
        fs::write(
            dir.join("tests/counter.rs"),
            "#[test] fn answer(){assert_eq!(counter::answer(), 42)}\n",
        )?;
        let (broken, _) = diff(dir, &base, &policy)?;
        assert!(
            verify(repo, &base, &broken, &policy)
                .unwrap_err()
                .to_string()
                .contains("failed")
        );
        fs::write(dir.join("src/lib.rs"), "pub fn answer()->u8 { 42 }\n")?;
        let (patch, _) = diff(dir, &base, &policy)?;
        let (_, evidence) = verify(repo, &base, &patch, &policy)?;
        assert!(evidence.contains("cargo test"), "{evidence}");
        assert_eq!(head(repo, "main")?, base);
        let commit = apply(
            repo, "main", &base, &patch, "task-3", "Answer", &policy, None,
        )?;
        assert_eq!(head(repo, "main")?, commit);
        Ok(())
    }

    #[test]
    fn project_scope_is_checked_again_at_verify_and_apply() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let base = head(repo, "main")?;
        let work = checkout(repo, &base)?;
        let dir = work.path();
        let file = "crates/kiln-opt/src/pgo/pass.rs";
        fs::create_dir_all(dir.join(file).parent().unwrap())?;
        fs::write(dir.join(file), "pub fn pass() {}")?;
        let mut policy = Policy {
            focus: "performance".into(),
            benchmark_repair: None,
            game_benchmark: None,
            wave_scope: vec![],
            env: Default::default(),
            path_prepend: vec![],
            packages: vec!["kiln-opt".into()],
        };
        let (patch, paths) = diff(dir, &base, &policy)?;
        assert_eq!(paths, [file]);
        assert!(git(dir, &["diff", "--cached", "--name-only"])?.is_empty());
        assert!(!allowed(LIB, &policy));
        assert!(!allowed("crates/kiln-opt/Cargo.toml", &policy));
        assert!(!allowed("crates/kiln-opt/tests/../build.rs", &policy));
        assert!(!allowed("crates/kiln-luau/src/lib.rs", &policy));
        assert!(diff(dir, &base, &validation()).is_err());
        assert!(
            verify(repo, &base, &patch, &validation())
                .unwrap_err()
                .to_string()
                .contains(file)
        );
        assert!(
            apply(
                repo,
                "main",
                &base,
                &patch,
                "task-2",
                "Pass",
                &validation(),
                None
            )
            .unwrap_err()
            .to_string()
            .contains(file)
        );
        assert_eq!(head(repo, "main")?, base);
        policy.focus = "validation".into();
        assert!(check_policy(&policy).is_err());
        policy.focus = "differential".into();
        policy.packages.push("kiln-luau".into());
        check_policy(&policy)?;
        assert!(allowed("crates/kiln-luau/tests/regression.rs", &policy));
        policy.packages.push("--workspace".into());
        assert!(check_policy(&policy).is_err());
        policy.packages.clear();
        assert!(check_policy(&policy).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires Lean 4"]
    fn lean_candidate_is_rechecked_in_a_clean_checkout() -> Result<()> {
        let target = fixture()?;
        let root = target.path();
        let base = head(root, "main")?;
        let policy = Policy::new("lean")?;
        fs::create_dir(root.join("proofs"))?;
        fs::create_dir_all(root.join("crates/kiln-ir/tests"))?;
        fs::write(
            root.join("crates/kiln-ir/tests/proof_answer.rs"),
            "#[test] fn example() { assert_eq!(kiln_ir::answer(), 0); }",
        )?;
        let proof = root.join("proofs/Answer.lean");
        fs::write(&proof, "theorem result : (0 : Nat) = 0 := rfl")?;
        let (patch, _, _) = candidate_diff(root, &base, &policy, true)?;
        let (_, paths, summary) = tested_tree(root, &base, &patch, &policy)?;
        assert_eq!(paths.len(), 2);
        assert!(summary.contains("proof_answer.rs"));
        fs::write(&proof, "theorem result : False := by sorry")?;
        let (bad, _) = diff(root, &base, &policy)?;
        assert!(tested_tree(root, &base, &bad, &policy).is_err());
        Ok(())
    }

    #[test]
    fn lean_policy_only_accepts_proofs_and_new_correspondence_tests() -> Result<()> {
        let policy = Policy::new("lean")?;
        check_policy(&policy)?;
        assert!(allowed("proofs/Kiln/IR.lean", &policy));
        assert!(allowed("proofs/README.md", &policy));
        assert!(allowed("crates/kiln-opt/tests/proof_branch.rs", &policy));
        for path in [
            "lakefile.lean",
            "proofs/../Evil.lean",
            "proofs/IR.olean",
            "crates/kiln-opt/src/lib.rs",
            ".github/workflows/proof.yml",
        ] {
            assert!(!allowed(path, &policy));
        }
        let target = fixture()?;
        let root = target.path();
        let test = "crates/kiln-ir/tests/proof_model.rs";
        fs::create_dir_all(root.join("crates/kiln-ir/tests"))?;
        fs::write(root.join(test), "original")?;
        git(root, &["add", test])?;
        git(root, &["commit", "-m", "test"])?;
        fs::write(root.join(test), "replaced")?;
        assert!(diff(root, &head(root, "main")?, &policy).is_err());
        Ok(())
    }

    #[test]
    fn repair_may_only_modify_the_selected_existing_generator() -> Result<()> {
        let work = repository()?;
        let root = work.path();
        let bench = "crates/kiln-luau/tests/stoke_bench_loop.rs";
        let other = "crates/kiln-luau/tests/stoke_bench_other.rs";
        fs::create_dir_all(root.join(bench).parent().unwrap())?;
        fs::write(root.join(bench), "original")?;
        git(root, &["add", bench])?;
        git(root, &["commit", "-m", "original"])?;
        let base = revision(root)?;
        let mut policy = Policy::new("feature")?;
        fs::write(root.join(bench), "replacement")?;
        assert!(diff(root, &base, &policy).is_err());
        policy.benchmark_repair = Some(bench.into());
        assert_eq!(diff(root, &base, &policy)?.1, [bench]);
        fs::write(root.join(other), "new")?;
        assert!(diff(root, &base, &policy).is_err());
        fs::write(root.join(bench), "original")?;
        policy.benchmark_repair = Some(other.into());
        assert!(diff(root, &base, &policy).is_err());
        assert!(!allowed("crates/kiln-luau/src/lib.rs", &policy));
        assert!(!allowed("crates/kiln-luau/tests/pgo.rs", &policy));
        Ok(())
    }

    #[test]
    fn performance_fix_keeps_original_benchmark_without_touching_checkout() -> Result<()> {
        let target = fixture()?;
        let dir = target.path();
        let bench = "crates/kiln-luau/tests/stoke_bench_loop.rs";
        fs::create_dir_all(dir.join(bench).parent().unwrap())?;
        fs::write(dir.join(bench), "original")?;
        git(dir, &["add", bench])?;
        git(dir, &["commit", "-m", "benchmark"])?;
        let base = head(dir, "main")?;
        let policy = Policy::new("performance")?;
        fs::write(dir.join(bench), "edited")?;
        git(dir, &["add", bench])?;
        let staged = git(dir, &["write-tree"])?;
        fs::write(dir.join(LIB), "optimized")?;
        let (patch, paths, excluded) = candidate_diff(dir, &base, &policy, true)?;
        assert_eq!(excluded, [bench]);
        assert_eq!(paths, [LIB]);
        assert!(patch.contains("optimized") && !patch.contains(bench));
        assert_eq!(git(dir, &["write-tree"])?, staged);
        assert_eq!(fs::read_to_string(dir.join(bench))?, "edited");
        assert!(diff(dir, &base, &policy).is_err());
        fs::remove_file(dir.join(bench))?;
        assert!(candidate_diff(dir, &base, &policy, true).is_err());
        Ok(())
    }

    #[test]
    fn adding_a_generator_to_a_speedup_requests_separate_coverage() -> Result<()> {
        let target = fixture()?;
        let dir = target.path();
        let base = head(dir, "main")?;
        let path = dir.join("crates/kiln-luau/tests/stoke_bench_loop.rs");
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, "test")?;
        let err = diff(dir, &base, &Policy::new("performance")?).unwrap_err();
        assert!(err.is::<crate::agents::CoverageGap>());
        Ok(())
    }

    #[test]
    fn rejects_out_of_scope_edits_and_deleted_sources() -> Result<()> {
        let target = fixture()?;
        let dir = target.path();
        let base = head(dir, "main")?;
        assert!(head(dir, "dev").is_err());
        assert!(diff(dir, &base, &validation())?.0.is_empty());
        fs::write(dir.join("other"), "oops")?;
        assert!(diff(dir, &base, &validation()).is_err());
        fs::write(dir.join("other"), "base\n")?;
        fs::remove_file(dir.join(LIB))?;
        assert!(diff(dir, &base, &validation()).is_err());
        assert!(!allowed("crates/kiln-ir/src/../other.rs", &validation()));
        assert!(!allowed("crates/kiln-ir/tests/foo.sh", &validation()));
        Ok(())
    }

    #[test]
    fn apply_preserves_separate_edits_in_the_same_file() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let original = "pub fn answer()->u8 { 0 }\n// a\n// b\n// c\n// d\n// e\n";
        fs::write(repo.join(LIB), original)?;
        git(repo, &["commit", "-am", "add context"])?;
        let base = head(repo, "main")?;
        let work = checkout(repo, &base)?;
        let fixed = original.replace(" 0 ", " 42 ");
        fs::write(work.path().join(LIB), &fixed)?;
        let (patch, paths) = diff(work.path(), &base, &validation())?;
        fs::write(repo.join(LIB), format!("{original}// pending\n"))?;
        git(repo, &["add", LIB])?;
        assert!(!compatible(repo, &paths, &patch)?);
        git(repo, &["restore", "--staged", LIB])?;
        assert!(compatible(repo, &paths, &patch)?);
        let commit = apply(
            repo,
            "main",
            &base,
            &patch,
            "separate",
            "Fix the answer",
            &validation(),
            None,
        )?;
        assert_eq!(git(repo, &["show", &format!("{commit}:{LIB}")])?, fixed);
        assert_eq!(git(repo, &["show", &format!(":{LIB}")])?, fixed);
        assert_eq!(
            fs::read_to_string(repo.join(LIB))?.replace("\r\n", "\n"),
            format!("{fixed}// pending\n")
        );
        Ok(())
    }

    #[test]
    fn resolved_overlap_keeps_local_work_out_of_the_commit() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let base = head(repo, "main")?;
        let policy = validation();
        let original_fix = "pub fn answer()->u8 { 42 }\n";
        let local = "pub fn answer()->u8 { 0 } // existing work\n";
        let combined = "pub fn answer()->u8 { 42 } // existing work\n";
        let work = checkout(repo, &base)?;
        fs::write(work.path().join(LIB), original_fix)?;
        let (patch, paths) = diff(work.path(), &base, &policy)?;
        fs::write(work.path().join(LIB), combined)?;
        let (combined_patch, _) = diff(work.path(), &base, &policy)?;
        fs::write(repo.join(LIB), local)?;
        let res = resolve::prepare(
            repo,
            &base,
            &policy,
            &resolve::snapshot(repo, &policy)?,
            &combined_patch,
            &patch,
        )?;
        let ready = || can_land(repo, &paths, &patch, &policy, Some(&res));
        assert!(!compatible(repo, &paths, &patch)?);
        assert!(ready()?);
        fs::write(repo.join(LIB), format!("{local}// changed since review\n"))?;
        assert!(!ready()?);
        assert!(
            apply(
                repo,
                "main",
                &base,
                &patch,
                "stale",
                "Stale",
                &policy,
                Some(&res)
            )
            .is_err()
        );
        assert_eq!(head(repo, "main")?, base);
        fs::write(repo.join(LIB), local)?;
        git(repo, &["add", LIB])?;
        assert!(!ready()?);
        git(repo, &["restore", "--staged", LIB])?;
        let commit = apply(
            repo,
            "main",
            &base,
            &patch,
            "resolved",
            "Fix the answer",
            &policy,
            Some(&res),
        )?;
        assert_eq!(
            git(repo, &["show", &format!("{commit}:{LIB}")])?,
            original_fix
        );
        assert_eq!(git(repo, &["show", &format!(":{LIB}")])?, original_fix);
        assert_eq!(
            fs::read_to_string(repo.join(LIB))?.replace("\r\n", "\n"),
            combined
        );
        Ok(())
    }

    #[test]
    fn resolution_skips_untracked_and_ignored_collisions() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let paths = [LIB.to_string(), TEST.to_string()];
        assert!(!resolvable(repo, &paths)?);
        fs::write(repo.join(LIB), "pending")?;
        assert!(resolvable(repo, &paths)?);
        fs::create_dir_all(repo.join(TEST).parent().unwrap())?;
        fs::write(repo.join(TEST), "local test")?;
        assert!(!resolvable(repo, &paths)?);
        fs::write(repo.join(".gitignore"), format!("{TEST}\n"))?;
        assert!(!resolvable(repo, &paths)?);
        Ok(())
    }

    #[test]
    fn only_the_tested_tree_lands_and_user_edits_survive() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let base = head(repo, "main")?;
        fs::write(repo.join("other"), "staged\n")?;
        git(repo, &["add", "other"])?;
        fs::write(repo.join("other"), "unstaged\n")?;
        let work = checkout(repo, &base)?;
        let dir = work.path();
        assert!(git(dir, &["remote"])?.is_empty());
        assert_eq!(fs::read_to_string(dir.join("other"))?.trim(), "base");
        fs::create_dir_all(dir.join(TEST).parent().unwrap())?;
        fs::write(
            dir.join(TEST),
            "#[test] fn regression(){assert_eq!(kiln_ir::answer(),42)}\n",
        )?;
        let (broken, _) = diff(dir, &base, &validation())?;
        assert!(
            verify(repo, &base, &broken, &validation())
                .unwrap_err()
                .to_string()
                .contains("tests failed")
        );
        fs::write(dir.join(LIB), "pub fn answer()->u8 { 42 }\n")?;
        let (patch, paths) = diff(dir, &base, &validation())?;
        assert_eq!(paths, [LIB, TEST]);
        let land = || {
            apply(
                repo,
                "main",
                &base,
                &patch,
                "task-1",
                "Fix the answer",
                &validation(),
                None,
            )
        };
        fs::write(repo.join(LIB), "work in progress\n")?;
        assert!(land().unwrap_err().to_string().contains("local changes"));
        assert_eq!(head(repo, "main")?, base);
        git(repo, &["restore", "--", LIB])?;
        let commit = land()?;
        assert_eq!(head(repo, "main")?, commit);
        assert_eq!(git(repo, &["rev-parse", "HEAD^"])?.trim(), base);
        assert!(git(repo, &["log", "-1", "--format=%B"])?.contains("Stoke-Source: task-1"));
        assert_eq!(git(repo, &["show", ":other"])?.trim(), "staged");
        assert_eq!(fs::read_to_string(repo.join("other"))?.trim(), "unstaged");
        assert_eq!(git(repo, &["status", "--porcelain"])?.trim(), "MM other");
        assert!(land().is_err());
        Ok(())
    }

    #[test]
    fn stoke_attachments_directory_is_excluded_from_candidate_diff() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let base = head(repo, "main")?;
        let work = checkout(repo, &base)?;
        let dir = work.path();
        fs::create_dir_all(dir.join(".stoke-attachments"))?;
        fs::write(
            dir.join(".stoke-attachments/frame.png"),
            b"\x89PNG\r\n\x1a\nfake",
        )?;
        fs::write(dir.join(".stoke-attachments/frame.txt"), "Rendered frame")?;
        fs::create_dir_all(dir.join(".stoke-preview"))?;
        fs::write(
            dir.join(".stoke-preview/preview.png"),
            b"\x89PNG\r\n\x1a\nfake",
        )?;
        fs::write(dir.join(LIB), "pub fn answer()->u8 { 42 }\n")?;
        let (patch, paths, _) = candidate_diff(dir, &base, &validation(), true)?;
        assert_eq!(paths, [LIB]);
        assert!(!patch.contains(".stoke-attachments"));
        assert!(!patch.contains(".stoke-preview"));
        assert!(!patch.contains("frame.png"));
        assert!(!patch.contains("preview.png"));
        Ok(())
    }

    #[test]
    fn checkout_slot_pairs_stable_dirs_exclusively_and_reuses_cleanly() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let base = head(repo, "main")?;
        let slot0 = checkout_slot(repo, &base)?;
        let slot1 = checkout_slot(repo, &base)?;
        assert_ne!(slot0.path(), slot1.path());
        assert_ne!(slot0.target_dir(), slot1.target_dir());
        assert_eq!(slot0.path().file_name().and_then(|n| n.to_str()), Some("slot-0"));
        assert_eq!(slot1.path().file_name().and_then(|n| n.to_str()), Some("slot-1"));
        assert_eq!(
            slot0.target_dir().file_name().and_then(|n| n.to_str()),
            Some("stoke-target-0")
        );
        assert_eq!(
            slot1.target_dir().file_name().and_then(|n| n.to_str()),
            Some("stoke-target-1")
        );
        // Dirty slot0 with an untracked file and tracked edit, drop it, and verify clean reuse.
        fs::write(slot0.path().join("junk.tmp"), "dirty")?;
        fs::write(slot0.path().join(LIB), "dirty edit\n")?;
        let slot0_path = slot0.path().to_path_buf();
        drop(slot0);
        let reused = checkout_slot(repo, &base)?;
        assert_eq!(reused.path(), slot0_path);
        assert!(!reused.path().join("junk.tmp").exists());
        assert!(git(reused.path(), &["status", "--porcelain"])?.trim().is_empty());
        assert!(git(repo, &["status", "--porcelain"])?.trim().is_empty());
        drop(slot1);
        drop(reused);
        Ok(())
    }

    #[test]
    fn worker_target_dir_allocates_per_slot_cache_for_rust_repos_only() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let t0 = worker_target_dir(repo, 0).expect("rust repo target slot 0");
        let t1 = worker_target_dir(repo, 1).expect("rust repo target slot 1");
        assert_ne!(t0, t1);
        assert!(t0.is_dir());
        assert!(t1.is_dir());
        assert_eq!(t0.file_name().and_then(|n| n.to_str()), Some("stoke-worker-target-0"));
        assert_eq!(t1.file_name().and_then(|n| n.to_str()), Some("stoke-worker-target-1"));
        let non_rust = tempfile::tempdir()?;
        assert!(worker_target_dir(non_rust.path(), 0).is_none());
        Ok(())
    }

    #[test]
    fn wave_scope_permits_evidence_docs_binary_artifacts_and_project_env() -> Result<()> {
        let target = fixture()?;
        let repo = target.path();
        let base = head(repo, "main")?;
        let mut policy = Policy::new("feature")?;
        // Outside wave_scope, docs and binary artifacts remain rejected.
        assert!(!allowed("docs/evidence.md", &policy));
        assert!(!allowed("docs/assets/shot.png", &policy));
        assert!(!allowed("homebrew/game.elf", &policy));
        assert!(!allowed("fixtures/demo.sb3", &policy));

        policy.wave_scope = vec![
            "docs/evidence.md".into(),
            "docs/assets/shot.png".into(),
            "homebrew/game.elf".into(),
            "fixtures/demo.sb3".into(),
            "Cargo.toml".into(),
            "docs/secrets.txt".into(),
        ];
        assert!(allowed("docs/evidence.md", &policy));
        assert!(allowed("docs/assets/shot.png", &policy));
        assert!(allowed("homebrew/game.elf", &policy));
        assert!(allowed("fixtures/demo.sb3", &policy));
        // Manifests and secrets remain blocked even if listed in wave_scope.
        assert!(!allowed("Cargo.toml", &policy));
        assert!(!allowed("docs/secrets.txt", &policy));

        // End-to-end binary diff + tested_tree on a pure evidence + screenshot wave card.
        let work = checkout(repo, &base)?;
        fs::create_dir_all(work.path().join("docs/assets"))?;
        fs::write(work.path().join("docs/evidence.md"), "# Studio Run\nPASS\n")?;
        fs::write(
            work.path().join("docs/assets/shot.png"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
        )?;
        let (patch, paths) = diff(work.path(), &base, &policy)?;
        assert_eq!(paths, ["docs/assets/shot.png", "docs/evidence.md"]);
        assert!(patch.contains("GIT binary patch"));
        let (_tree, verified_paths, summary) = tested_tree(repo, &base, &patch, &policy)?;
        assert_eq!(verified_paths, paths);
        assert!(summary.contains("Verified wave evidence files"));

        // Verify project env injection reaches project_checks.
        let mut env = std::collections::BTreeMap::new();
        env.insert("STOKE_CUSTOM_TOOL_VAR".into(), "hello-world".into());
        let check_dir = tempfile::tempdir()?;
        let out = project_checks(
            check_dir.path(),
            check_dir.path(),
            &[vec![
                "python".into(),
                "-c".into(),
                "import os, sys; sys.exit(0 if os.environ.get('STOKE_CUSTOM_TOOL_VAR') == 'hello-world' else 1)".into(),
            ]],
            &env,
            &[],
        )?;
        assert!(out.contains("Passed:"));
        Ok(())
    }
}
