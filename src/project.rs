use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manual {
    checks: Vec<Vec<String>>,
}

// Call on the unmodified committed checkout, never on the agent's working tree.
pub fn checks(dir: &Path) -> Result<Vec<Vec<String>>> {
    let has = |name: &str| dir.join(name).is_file();
    if has(".stoke.json") {
        let file = dir.join(".stoke.json");
        ensure!(!file.is_symlink(), "A check definition cannot be a symlink");
        let manual: Manual = serde_json::from_slice(&fs::read(file)?)
            .context("Expected .stoke.json with a checks array of argument lists")?;
        ensure!(
            (1..=12).contains(&manual.checks.len()),
            "Provide 1 to 12 checks"
        );
        for argv in &manual.checks {
            let program = argv.first().context("Missing check executable")?;
            ensure!(
                !program.is_empty()
                    && program
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                    && !program.to_lowercase().ends_with(".cmd")
                    && !program.to_lowercase().ends_with(".bat")
                    && argv
                        .iter()
                        .all(|s| s.len() <= 2048 && !s.chars().any(char::is_control)),
                "Invalid check executable or arguments"
            );
        }
        return Ok(manual.checks);
    }
    let mut result = Vec::new();
    let mut add = |line: &str| result.push(line.split_whitespace().map(str::to_owned).collect());
    if has("Cargo.toml") {
        add(if has("Cargo.lock") {
            "cargo test --workspace --locked"
        } else {
            "cargo test --workspace"
        });
    }
    if has("go.mod") {
        add("go test ./...");
    }
    if has("pyproject.toml") || has("pytest.ini") || has("setup.py") || has("requirements.txt") {
        add("python -m pytest");
    }
    if has("package.json") {
        let pkg: V = serde_json::from_slice(&fs::read(dir.join("package.json"))?)?;
        if pkg["scripts"]["test"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && !s.contains("no test specified"))
        {
            if has("pnpm-lock.yaml") {
                add("pnpm install --frozen-lockfile --ignore-scripts");
                add("pnpm run test");
            } else if has("yarn.lock") {
                if pkg["packageManager"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("yarn@") && !s.starts_with("yarn@1."))
                {
                    add("yarn install --immutable --mode=skip-build");
                } else {
                    add("yarn install --frozen-lockfile --ignore-scripts");
                }
                add("yarn run test");
            } else if has("bun.lock") || has("bun.lockb") {
                add("bun install --frozen-lockfile --ignore-scripts");
                add("bun run test");
            } else {
                add(if has("package-lock.json") || has("npm-shrinkwrap.json") {
                    "npm ci --ignore-scripts"
                } else {
                    "npm install --ignore-scripts"
                });
                add("npm test");
            }
        }
    }
    ensure!(
        !result.is_empty(),
        "No test command detected. Commit .stoke.json with checks for this project, then try again."
    );
    Ok(result)
}

// Resolve workspace membership before applying the patch. Directory names
// need not match package names, and nested fixtures can have manifests too.
pub fn packages(dir: &Path) -> Result<Vec<(PathBuf, String)>> {
    let mut cmd = crate::git::command("cargo", dir);
    cmd.args([
        "metadata",
        "--no-deps",
        "--format-version",
        "1",
        "--offline",
    ]);
    if dir.join("Cargo.lock").is_file() {
        cmd.arg("--locked");
    }
    let out = cmd.output()?;
    ensure!(
        out.status.success(),
        "Cannot determine workspace packages: {:.500}",
        String::from_utf8_lossy(&out.stderr)
    );
    let metadata: V = serde_json::from_slice(&out.stdout)?;
    let root = dir.canonicalize()?;
    let mut packages = Vec::new();
    for package in metadata["packages"]
        .as_array()
        .context("Missing workspace packages")?
    {
        let manifest = Path::new(
            package["manifest_path"]
                .as_str()
                .context("Missing manifest")?,
        )
        .canonicalize()?;
        let path = manifest
            .parent()
            .context("Missing package directory")?
            .strip_prefix(&root)?;
        packages.push((
            path.to_owned(),
            package["name"]
                .as_str()
                .context("Missing package name")?
                .to_owned(),
        ));
    }
    packages.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    Ok(packages)
}

pub struct FeatureChecks {
    pub suites: Vec<Vec<String>>,
    pub tests: Vec<(Vec<String>, &'static str)>,
}

pub fn feature_checks(
    dir: &Path,
    paths: &[String],
    mut suites: Vec<Vec<String>>,
    packages: Option<&[(PathBuf, String)]>,
) -> Result<FeatureChecks> {
    let mut tests = Vec::new();
    let mut affected = std::collections::BTreeSet::new();
    let mut rust_test = false;
    let mut script_test = false;
    let mut generic_test = false;
    let mut scripts = false;
    let mut rust = false;
    let manual = dir.join(".stoke.json").is_file();
    let cargo = |name: &str| {
        let mut args = vec!["cargo".into(), "test".into(), "-p".into(), name.to_owned()];
        if dir.join("Cargo.lock").is_file() {
            args.push("--locked".into());
        }
        args
    };
    let assertion = regex::Regex::new(
        r"(?m)^\s*(?:#\[test\]\s*)?(?:fn\s+\w+\s*\(\)\s*\{\s*)?assert(?:_eq|_ne)?!\s*\(",
    )?;
    for path in paths {
        if let Some(file) = path.strip_prefix("scripts/") {
            scripts = true;
            if file.starts_with("test_") {
                let src = fs::read_to_string(dir.join(path))?;
                ensure!(
                    src.contains("TestCase")
                        && src.lines().any(|l| l.trim_start().starts_with("def test_"))
                        && src
                            .lines()
                            .any(|l| l.trim_start().starts_with("self.assert")),
                    "Add unittest tests with assertions to {path}"
                );
                tests.push((
                    [
                        "python", "-I", "-m", "unittest", "discover", "-s", "scripts", "-p", file,
                    ]
                    .map(str::to_owned)
                    .to_vec(),
                    r"(?m)^Ran [1-9][0-9]* tests? in [^\n]*\n\s*OK\r?$",
                ));
                script_test = true;
            }
            continue;
        }
        if let Some((root, name)) = packages.and_then(|all| {
            all.iter()
                .find(|(root, _)| Path::new(path).starts_with(root))
        }) {
            affected.insert(name);
            if path.ends_with(".rs") {
                rust = true;
                let rel = Path::new(path).strip_prefix(root)?;
                if rel.parent() == Some(Path::new("tests")) {
                    let stem = rel
                        .file_stem()
                        .and_then(|v| v.to_str())
                        .context("Invalid Rust test name")?;
                    ensure!(
                        stem.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
                        "Use a simple test filename in {path}"
                    );
                    let src = fs::read_to_string(dir.join(path))?;
                    let generator = stem.starts_with("stoke_bench_");
                    if generator || (src.contains("#[test]") && assertion.is_match(&src)) {
                        let mut args = cargo(name);
                        args.extend(["--test".into(), stem.to_owned()]);
                        let expected = if generator {
                            r"(?m)^test stoke_bench_inputs \.\.\. ok\r?$"
                        } else {
                            r"(?m)^test result: ok\. [1-9][0-9]* passed;"
                        };
                        tests.push((args, expected));
                        rust_test |= src.contains("#[test]") && assertion.is_match(&src);
                    }
                }
            }
        } else {
            ensure!(
                !path.ends_with(".rs") || manual,
                "Rust source outside the base workspace: {path}"
            );
            let file = path.rsplit('/').next().unwrap_or_default();
            if file.starts_with("test_")
                || file.contains("_test.")
                || file.contains(".test.")
                || file.contains(".spec.")
                || path
                    .split('/')
                    .any(|p| matches!(p, "tests" | "test" | "__tests__"))
            {
                if let Ok(src) = fs::read_to_string(dir.join(path)) {
                    generic_test |= src.lines().any(|line| {
                        let line = line.trim_start();
                        [
                            "assert ",
                            "assert(",
                            "assert.",
                            "assert_",
                            "expect(",
                            "self.assert",
                            "t.Error",
                            "t.Fatal",
                        ]
                        .iter()
                        .any(|s| line.starts_with(s))
                    });
                }
            }
        }
    }
    ensure!(
        !scripts || script_test,
        "Add scripts/test_<name>.py with unittest assertions for the new script"
    );
    ensure!(
        !rust || rust_test,
        "Add a new Rust tests/<name>.rs integration test with #[test] and assertions"
    );
    ensure!(
        rust_test || script_test || generic_test,
        "Add a new test file with meaningful assertions for the feature"
    );
    if packages.is_some() {
        // Explicit suites remain mandatory. Only narrow the auto-detected
        // Cargo command, and leave every other project check in place.
        if !manual && (!affected.is_empty() || paths.iter().all(|p| p.starts_with("scripts/"))) {
            suites.remove(0);
        }
        let shared_infra = paths.iter().any(|p| crate::git::is_shared_infra(p));
        // Full workspace checks already run on main after merge (health.rs).
        // For self-contained Rust feature cards with new integration tests,
        // run those tests, --lib (when src/ changed), and up to 3 matching
        // sibling test binaries instead of recompiling/running all 70 suites.
        if !manual && rust_test && !shared_infra && !affected.is_empty() {
            let mut seen_tests: std::collections::BTreeSet<String> = tests
                .iter()
                .filter_map(|(argv, _)| {
                    argv.windows(2)
                        .find(|w| w[0] == "--test")
                        .map(|w| w[1].clone())
                })
                .collect();
            for name in &affected {
                let Some((root, _)) = packages.unwrap().iter().find(|(_, n)| n == *name) else {
                    continue;
                };
                let src_touched = paths.iter().any(|p| {
                    let rel = Path::new(p).strip_prefix(root).ok();
                    rel.is_some_and(|r| r.starts_with("src"))
                });
                if src_touched {
                    let mut lib_cmd = cargo(name);
                    lib_cmd.push("--lib".into());
                    suites.push(lib_cmd);
                }
                let mut stems = Vec::new();
                for p in paths {
                    let Ok(rel) = Path::new(p).strip_prefix(root) else {
                        continue;
                    };
                    if rel.starts_with("tests") {
                        continue;
                    }
                    if let Some(stem) = rel.file_stem().and_then(|s| s.to_str())
                        && !stem.is_empty()
                        && !matches!(stem, "lib" | "main" | "mod")
                    {
                        stems.push(stem.to_ascii_lowercase());
                    }
                }
                let tests_dir = dir.join(root).join("tests");
                if !stems.is_empty()
                    && let Ok(entries) = fs::read_dir(&tests_dir)
                {
                    let mut siblings: Vec<String> = entries
                        .filter_map(|e| e.ok())
                        .filter_map(|e| {
                            let p = e.path();
                            if p.extension().and_then(|x| x.to_str()) != Some("rs") {
                                return None;
                            }
                            let stem = p.file_stem()?.to_str()?;
                            if stem.starts_with("stoke_bench_") || seen_tests.contains(stem) {
                                return None;
                            }
                            let low = stem.to_ascii_lowercase();
                            stems
                                .iter()
                                .any(|s| low == *s || low.starts_with(&format!("{s}_")))
                                .then(|| stem.to_owned())
                        })
                        .collect();
                    siblings.sort();
                    for stem in siblings.into_iter().take(3) {
                        seen_tests.insert(stem.clone());
                        let mut args = cargo(name);
                        args.extend(["--test".into(), stem]);
                        suites.push(args);
                    }
                }
            }
        } else {
            suites.extend(affected.into_iter().map(|name| cargo(name)));
        }
    }
    Ok(FeatureChecks { suites, tests })
}

pub fn milestone_checks(dir: &Path, touched: &[String]) -> Result<Vec<Vec<String>>> {
    let mut suites = checks(dir)?;
    if dir.join(".stoke.json").is_file() || !dir.join("Cargo.toml").is_file() || touched.is_empty()
    {
        return Ok(suites);
    }
    let all = packages(dir)?;
    let mut affected = std::collections::BTreeSet::new();
    for path in touched {
        if let Some((_, name)) = all
            .iter()
            .find(|(root, _)| Path::new(path).starts_with(root))
        {
            affected.insert(name.as_str());
        }
    }
    if affected.is_empty() || affected.len() == all.len() {
        return Ok(suites);
    }
    if let Some(pos) = suites
        .iter()
        .position(|cmd| cmd.first().is_some_and(|p| p == "cargo"))
    {
        suites.remove(pos);
    }
    let locked = dir.join("Cargo.lock").is_file();
    for name in affected {
        let mut args = vec!["cargo".into(), "test".into(), "-p".into(), name.to_owned()];
        if locked {
            args.push("--locked".into());
        }
        suites.push(args);
    }
    Ok(suites)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_only_present_suites_and_honors_explicit_checks() -> Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        assert!(checks(root).is_err());
        fs::write(
            root.join("package.json"),
            r#"{"scripts":{"test":"node --test"}}"#,
        )?;
        fs::write(root.join("pnpm-lock.yaml"), "")?;
        assert_eq!(checks(root)?[1], ["pnpm", "run", "test"]);
        for file in ["Cargo.toml", "Cargo.lock", "go.mod", "pytest.ini"] {
            fs::write(root.join(file), "")?;
        }
        let commands = checks(root)?;
        assert_eq!(commands.len(), 5);
        assert_eq!(commands[0], ["cargo", "test", "--workspace", "--locked"]);
        assert_eq!(commands[1], ["go", "test", "./..."]);
        assert_eq!(commands[2], ["python", "-m", "pytest"]);
        let custom = root.join(".stoke.json");
        fs::write(&custom, r#"{"checks":[["lune","run","tests"]]}"#)?;
        assert_eq!(checks(root)?, [vec!["lune", "run", "tests"]]);
        for bad in [
            r#"{"checks":[]}"#,
            r#"{"checks":[[]]}"#,
            r#"{"checks":[["../tool"]]}"#,
        ] {
            fs::write(&custom, bad)?;
            assert!(checks(root).is_err());
        }
        Ok(())
    }

    #[test]
    fn milestone_checks_narrow_cargo_workspace_to_touched_crates() -> Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n",
        )?;
        for name in ["a", "b"] {
            let pkg = root.join("crates").join(name);
            fs::create_dir_all(pkg.join("src"))?;
            fs::write(
                pkg.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            )?;
            fs::write(pkg.join("src/lib.rs"), "")?;
        }
        let narrowed = milestone_checks(root, &["crates/a/src/lib.rs".into()])?;
        assert_eq!(narrowed, vec![vec!["cargo", "test", "-p", "a"]]);
        let all = milestone_checks(
            root,
            &["crates/a/src/lib.rs".into(), "crates/b/src/lib.rs".into()],
        )?;
        assert_eq!(all, vec![vec!["cargo", "test", "--workspace"]]);
        let none = milestone_checks(root, &[])?;
        assert_eq!(none, vec![vec!["cargo", "test", "--workspace"]]);
        Ok(())
    }

    #[test]
    fn feature_checks_narrow_single_package_to_targeted_tests() -> Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        fs::create_dir_all(root.join("src"))?;
        fs::create_dir_all(root.join("tests"))?;
        fs::write(root.join("Cargo.toml"), "[package]\nname='demo'\nversion='0.1.0'\nedition='2024'\n")?;
        fs::write(root.join("Cargo.lock"), "")?;
        fs::write(root.join("src/vu1.rs"), "pub fn run() {}\n")?;
        fs::write(root.join("tests/vu1_new.rs"), "#[test]\nfn ok() { assert_eq!(1, 1); }\n")?;
        fs::write(root.join("tests/vu1_a.rs"), "#[test]\nfn a() {}\n")?;
        fs::write(root.join("tests/vu1_b.rs"), "#[test]\nfn b() {}\n")?;
        fs::write(root.join("tests/vu1_c.rs"), "#[test]\nfn c() {}\n")?;
        fs::write(root.join("tests/vu1_d.rs"), "#[test]\nfn d() {}\n")?;
        fs::write(root.join("tests/unrelated.rs"), "#[test]\nfn u() {}\n")?;
        let pkgs = vec![(PathBuf::new(), "demo".to_owned())];
        let paths = vec!["src/vu1.rs".to_owned(), "tests/vu1_new.rs".to_owned()];
        let plan = feature_checks(root, &paths, checks(root)?, Some(&pkgs))?;
        assert!(!plan.suites.iter().any(|s| s == &["cargo", "test", "-p", "demo", "--locked"]));
        assert!(plan.suites.iter().any(|s| s == &["cargo", "test", "-p", "demo", "--locked", "--lib"]));
        assert_eq!(
            plan.suites
                .iter()
                .filter(|s| s.windows(2).any(|w| w[0] == "--test"))
                .count(),
            3
        );
        assert!(plan.tests.iter().any(|(a, _)| a == &["cargo", "test", "-p", "demo", "--locked", "--test", "vu1_new"]));
        assert!(!plan.suites.iter().any(|s| s.iter().any(|a| a == "unrelated")));

        // Shared manifest edits still fall back to the full package suite.
        let wide = vec!["Cargo.toml".to_owned(), "tests/vu1_new.rs".to_owned()];
        let wide_plan = feature_checks(root, &wide, checks(root)?, Some(&pkgs))?;
        assert!(wide_plan.suites.iter().any(|s| s == &["cargo", "test", "-p", "demo", "--locked"]));
        Ok(())
    }
}
