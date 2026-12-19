use crate::git::{self, files, git, run};
use crate::{Policy, Resolution};
use anyhow::{Result, ensure};
use std::path::Path;

/// Read only tracked, unstaged source modifications in paths covered by this check.
/// Untracked files (including attachments) and other packages stay private.
pub fn snapshot(repo: &Path, policy: &Policy) -> Result<String> {
    let status = git(
        repo,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=no",
            "--ignore-submodules=all",
        ],
    )?;
    let mut args = vec![
        "diff",
        "--full-index",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--",
    ];
    let mut found = false;
    for line in status.split_terminator('\0') {
        let Some(path) = line.get(3..) else { continue };
        if !git::allowed(path, policy) {
            continue;
        }
        ensure!(
            line.starts_with(" M "),
            "Automatic resolution requires unstaged edits only. Check {path}."
        );
        args.push(path);
        found = true;
    }
    if !found {
        return Ok(String::new());
    }
    let patch = git(repo, &args)?;
    ensure!(
        patch.len() <= 480 * 1024,
        "Local changes are too large to review safely"
    );
    Ok(patch)
}

// These index operations are only used inside a disposable clone.
fn patched(dir: &Path, base: &str, patch: &str) -> Result<String> {
    run(dir, None, &["read-tree", base], "")?;
    run(dir, None, &["apply", "--cached", "-"], patch)?;
    Ok(git(dir, &["write-tree"])?.trim().into())
}

/// Make the local edits the benchmark baseline without creating a commit or
/// writing any objects in the project repository.
fn baseline(dir: &Path, base: &str, policy: &Policy, local: &str) -> Result<(String, Vec<String>)> {
    let tree = patched(dir, base, local)?;
    let paths = files(dir, base, &tree, policy)?;
    ensure!(!paths.is_empty(), "Missing local edits to reconcile");
    let head = run(
        dir,
        None,
        &[
            "-c",
            "user.name=stoke",
            "-c",
            "user.email=stoke@localhost",
            "commit-tree",
            &tree,
            "-p",
            base,
        ],
        "Local verification baseline\n",
    )?;
    let head = head.trim().to_owned();
    git(dir, &["update-ref", "HEAD", &head, base])?;
    Ok((head, paths))
}

pub fn prepare(
    repo: &Path,
    base: &str,
    policy: &Policy,
    local: &str,
    combined: &str,
    original: &str,
) -> Result<Resolution> {
    let work = git::checkout(repo, base)?;
    let dir = work.path();
    let approved = patched(dir, base, original)?;
    let original_paths = files(dir, base, &approved, policy)?;
    let merged = patched(dir, base, combined)?;
    let (head, local_paths) = baseline(dir, base, policy, local)?;

    // Both sides of the merge must survive. Paths changed on only one side
    // must match it exactly. Only overlapping files may require judgement.
    ensure!(
        files(dir, &approved, &merged, policy)? == local_paths,
        "The resolution changed the reviewed patch outside local edits or dropped a local file"
    );
    ensure!(
        files(dir, &head, &merged, policy)? == original_paths,
        "The resolution changed unrelated local files or dropped a reviewed change"
    );

    // The working directory still contains the original committed files.
    run(dir, None, &["apply", "-"], combined)?;
    let (delta, paths) = git::diff(dir, &head, policy)?;
    ensure!(
        paths == original_paths && patched(dir, &head, &delta)? == merged,
        "The local patch did not reproduce the reconciled tree"
    );
    Ok(Resolution {
        local: local.into(),
        combined: combined.into(),
        delta,
    })
}

pub fn verify(repo: &Path, base: &str, policy: &Policy, res: &Resolution) -> Result<String> {
    let work = git::checkout(repo, base)?;
    let dir = work.path();
    let merged = patched(dir, base, &res.combined)?;
    let (head, _) = baseline(dir, base, policy, &res.local)?;
    ensure!(
        patched(dir, &head, &res.delta)? == merged,
        "The working patch no longer produces the reviewed resolution"
    );
    let (_, measurement) = git::verify(dir, &head, &res.delta, policy)?;
    Ok(measurement)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolution_preserves_the_scope_of_both_sides() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let repo = fixture.path();
        git(repo, &["init", "-b", "main"])?;
        let policy = Policy::new("validation")?;
        let lib = "crates/kiln-ir/src/lib.rs";
        let test = "crates/kiln-ir/tests/local.rs";
        for path in [lib, test] {
            fs::create_dir_all(repo.join(path).parent().unwrap())?;
            fs::write(repo.join(path), "// original\n")?;
        }
        fs::write(repo.join("notes"), "original\n")?;
        git(repo, &["add", "."])?;
        git(
            repo,
            &[
                "-c",
                "user.name=stoke",
                "-c",
                "user.email=stoke@localhost",
                "commit",
                "-m",
                "base",
            ],
        )?;
        let base = git::head(repo, "main")?;
        fs::write(repo.join("notes"), "private\n")?;
        fs::write(repo.join("crates/kiln-ir/src/untracked.rs"), "// private\n")?;
        fs::write(repo.join(lib), "// approved\n")?;
        let approved = snapshot(repo, &policy)?;
        fs::write(repo.join(lib), "// local\n")?;
        fs::write(repo.join(test), "// local test\n")?;
        let local = snapshot(repo, &policy)?;
        assert!(!local.contains("private"));
        assert!(local.contains(test));

        fs::write(repo.join(lib), "// local and approved\n")?;
        let combined = snapshot(repo, &policy)?;
        let mut resolution = prepare(repo, &base, &policy, &local, &combined, &approved)?;
        assert!(
            resolution
                .delta
                .contains("-// local\n+// local and approved")
        );
        assert!(!resolution.delta.contains(test));
        assert_eq!(git::head(repo, "main")?, base);
        assert_eq!(snapshot(repo, &policy)?, combined);
        assert!(prepare(repo, &base, &policy, &local, &approved, &approved).is_err());
        fs::write(repo.join(test), "// unexpected rewrite\n")?;
        let bad = snapshot(repo, &policy)?;
        assert!(prepare(repo, &base, &policy, &local, &bad, &approved).is_err());
        resolution.delta = resolution.delta.replace("local and approved", "different");
        assert!(
            verify(repo, &base, &policy, &resolution)
                .unwrap_err()
                .to_string()
                .contains("reviewed resolution")
        );
        git(repo, &["add", lib])?;
        assert!(snapshot(repo, &policy).is_err());
        Ok(())
    }
}
