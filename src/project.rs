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
}
