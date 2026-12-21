//! A small, standalone Lean project. Never load repository oleans, Lake
//! configuration, or a repository-selected toolchain.
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Seek},
    path::Path,
    time::{Duration, Instant},
};

pub fn allowed(path: &str) -> bool {
    let Some(name) = path
        .strip_prefix("proofs/")
        .and_then(|s| s.strip_suffix(".lean"))
    else {
        return false;
    };
    !matches!(
        name.split('/').next(),
        Some("Lean" | "Init" | "Std" | "Lake" | "StokeAudit")
    ) && name.split('/').all(|p| {
        p.starts_with(|c: char| c.is_ascii_alphabetic())
            && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

// A policy for trusted projects, not a sandbox for hostile Lean plugins.
// Audit compiled declarations as well, including dependencies via tactics.
fn stage(
    dir: &Path,
    root: &Path,
    out: &Path,
    modules: &mut BTreeMap<String, Vec<String>>,
) -> Result<()> {
    let forbidden = regex::Regex::new(
        r"(?x)\b(sorry|sorryAx|admit|axiom|axioms|unsafe|native_decide|native_decide\+|run_cmd|run_tac|elab|elab_rules|macro|macro_rules|syntax|initialize|builtin_initialize|set_option|extern|implemented_by|partial|meta|module)\b|\#(eval|run|exit|guard_msgs|include_str)\b",
    )?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            stage(&path, root, out, modules)?;
            continue;
        }
        let rel = path.strip_prefix(root)?;
        let file = rel
            .to_str()
            .context("Unsupported Lean path")?
            .replace('\\', "/");
        if !file.ends_with(".lean") {
            continue;
        }
        ensure!(
            kind.is_file() && allowed(&format!("proofs/{file}")),
            "Unsupported proof path {file}"
        );
        ensure!(
            modules.len() < 128 && entry.metadata()?.len() <= 1024 * 1024,
            "Proof project too large"
        );
        let contents = fs::read_to_string(&path)?;
        let mut deps = Vec::new();
        for line in contents
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with("--"))
        {
            if let Some(token) = forbidden.find(line) {
                anyhow::bail!("Unsupported Lean token {} in {file}", token.as_str());
            }
            if let Some(("import", rest)) = line.split_once(char::is_whitespace) {
                deps.push(
                    rest.split_whitespace()
                        .next()
                        .context("Missing import")?
                        .to_string(),
                );
            }
        }
        let dest = out.join(rel);
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::write(dest, contents)?;
        modules.insert(file.trim_end_matches(".lean").replace('/', "."), deps);
    }
    Ok(())
}

// Only the axioms used by Lean's standard classical logic are permitted.
// The audit runs separately so proof files cannot shadow its local names.
const AUDIT: &str = r#"
open Lean in
run_cmd do
  let env ← getEnv
  let mut count := 0
  for name in env.header.moduleNames, data in env.header.moduleData do
    if stokeModules.contains name.toString then
      for decl in data.constants do
        match decl with
        | .axiomInfo _ => throwError "unexpected axiom {decl.name}"
        | .thmInfo _ =>
          count := count + 1
          for ax in ← Lean.collectAxioms decl.name do
            unless [``propext, ``Quot.sound, ``Classical.choice].contains ax do
              throwError "unapproved axiom {ax} in {decl.name}"
        | _ => pure ()
  if count == 0 then throwError "expected at least one theorem"
"#;

pub fn check(dir: &Path) -> Result<String> {
    let tool = std::env::var_os("STOKE_LEAN");
    #[cfg(windows)]
    let tool = tool.or_else(|| {
        let local = std::path::PathBuf::from(std::env::var_os("USERPROFILE")?)
            .join(".local/share/lean-4.37.1-windows/bin/lean.exe");
        local.is_file().then(|| local.into_os_string())
    });
    if let Some(path) = &tool {
        ensure!(
            Path::new(path).is_absolute(),
            "STOKE_LEAN must be an absolute path"
        );
    }
    let tool = tool
        .as_ref()
        .map_or(Ok("lean"), |v| v.to_str().context("Non-UTF-8 Lean path"))?;
    let scratch = tempfile::tempdir()?;
    let out = scratch.path();
    let mut modules = BTreeMap::new();
    let root = dir.join("proofs");
    ensure!(
        fs::symlink_metadata(&root)?.is_dir(),
        "Expected a proofs directory"
    );
    stage(&root, &root, out, &mut modules)?;
    ensure!(!modules.is_empty(), "No Lean proof modules found");
    let deadline = Instant::now() + Duration::from_secs(240);
    let compile = |name: &str| -> Result<()> {
        let path = name.replace('.', "/");
        let mut cmd = crate::agents::command(out, tool);
        let mut log = tempfile::tempfile()?;
        cmd.env("LEAN_PATH", out)
            .env_remove("LEAN_SRC_PATH")
            .env_remove("LEAN_SYSROOT")
            .args([
                "-j2",
                "-M4096",
                "-o",
                &format!("{path}.olean"),
                &format!("{path}.lean"),
            ])
            .stdout(log.try_clone()?);
        if let Err(err) = crate::agents::run(
            &mut cmd,
            "Lean",
            "",
            deadline.saturating_duration_since(Instant::now()),
        ) {
            log.rewind()?;
            let mut text = Vec::new();
            log.take(1600).read_to_end(&mut text)?;
            anyhow::bail!(
                "Lean check failed for {name}: {err} {}",
                String::from_utf8_lossy(&text)
            );
        }
        Ok(())
    };
    let mut done = BTreeSet::new();
    let mut audit = String::from("import Lean\n");
    while done.len() < modules.len() {
        let (name, _) = modules
            .iter()
            .find(|(name, deps)| {
                !done.contains(*name)
                    && deps
                        .iter()
                        .all(|d| !modules.contains_key(d) || done.contains(d))
            })
            .context("Cycle in Lean imports")?;
        compile(name)?;
        audit.push_str(&format!("import {name}\n"));
        done.insert(name.clone());
    }
    audit.push_str(&format!(
        "private def stokeModules : List String := {:?}\n",
        done.iter().collect::<Vec<_>>()
    ));
    fs::write(out.join("StokeAudit.lean"), audit + AUDIT)?;
    compile("StokeAudit")?;
    Ok(format!(
        "Lean checked {} modules and audited theorem axioms",
        done.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lean_paths_and_policy() -> Result<()> {
        assert!(allowed("proofs/Kiln/IR.lean"));
        for bad in [
            "proofs/../X.lean",
            "proofs/X.olean",
            "proofs/Init/X.lean",
            "proofs/Lake.lean",
            "lakefile.lean",
        ] {
            assert!(!allowed(bad));
        }
        let dir = tempfile::tempdir()?;
        let proofs = dir.path().join("proofs");
        fs::create_dir(&proofs)?;
        for bad in [
            "axiom foo : False",
            "theorem foo : False := by sorry",
            "run_cmd do pure ()",
            "theorem foo : True := by native_decide",
        ] {
            fs::write(proofs.join("Foo.lean"), bad)?;
            assert!(
                check(dir.path())
                    .unwrap_err()
                    .to_string()
                    .contains("Unsupported Lean token")
            );
        }
        Ok(())
    }
    #[test]
    #[ignore = "requires Lean 4 on PATH or STOKE_LEAN"]
    fn lean_checks_imports_and_proofs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let proofs = dir.path().join("proofs/Kiln");
        fs::create_dir_all(&proofs)?;
        fs::write(proofs.join("Defs.lean"), "def answer : Nat := 42\n")?;
        let file = proofs.join("Check.lean");
        fs::write(&file, "import Kiln.Defs\ntheorem ok : answer = 42 := rfl\n")?;
        check(dir.path())?;
        fs::write(
            &file,
            "import Kiln.Defs\ntheorem bad : answer = 41 := rfl\n",
        )?;
        assert!(check(dir.path()).is_err());
        Ok(())
    }
}
