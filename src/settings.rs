use super::*;

pub fn defaults() -> Vec<String> {
    vec!["project".into()]
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Work {
    pub project: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default, rename = "focus", skip_serializing)]
    legacy_focus: Vec<String>,
    pub paused: bool,
    #[serde(default)]
    revision: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    token: String,
    project: String,
    goal: String,
    paused: bool,
}
impl Work {
    pub fn load(c: &Config) -> Result<Self> {
        let file = c.state.join("work.json");
        let mut work = if file.try_exists()? {
            serde_json::from_slice(&fs::read(file)?)?
        } else {
            Self {
                project: c.repository.clone(),
                goal: String::new(),
                legacy_focus: vec![],
                paused: c.state.join("paused").try_exists()?,
                revision: 0,
            }
        };
        if work.goal.is_empty() && !work.legacy_focus.is_empty() {
            work.goal = work
                .legacy_focus
                .iter()
                .map(|f| match f.as_str() {
                    "performance" => "Speed up generated Luau in real workloads.",
                    "differential" => "Find cases where optimization changes program behavior.",
                    "validation" => "Find validation bugs in Kiln IR.",
                    _ => "",
                })
                .collect::<Vec<_>>()
                .join(" ");
        }
        work.legacy_focus.clear();
        work.validate(c)?;
        Ok(work)
    }
    fn validate(&self, c: &Config) -> Result<()> {
        ensure!(
            self.project == c.repository && !self.project.trim().is_empty(),
            "work settings belong to another project"
        );
        ensure!(
            !c.available.is_empty(),
            "no verification methods configured"
        );
        ensure!(
            self.goal.chars().count() <= 1000
                && !self
                    .goal
                    .chars()
                    .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t')),
            "invalid project goal"
        );
        Ok(())
    }
    fn token(&self, c: &Config, secret: &str) -> String {
        digest(&json!(["work", c.repo, c.branch, c.port, c.available, self, secret]).to_string())
    }
    pub fn public(&self, c: &Config, secret: &str) -> V {
        json!({"project":self.project,"goal":self.goal,"paused":self.paused,"token":self.token(c,secret)})
    }
    pub fn update(c: &Config, change: Option<(Change, &str)>, pause: Option<bool>) -> Result<()> {
        // Serialize CLI and desktop changes without touching the worker's queue.
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(c.state.join("work.lock"))?;
        lock.lock()?;
        let mut work = Self::load(c)?;
        if let Some((req, key)) = change {
            ensure!(
                work.project == req.project && req.token == work.token(c, key),
                "stale project settings"
            );
            work.goal = req.goal.trim().to_owned();
            work.paused = req.paused;
        }
        if let Some(value) = pause {
            work.paused = value;
        }
        work.validate(c)?;
        work.revision += 1;
        let mut f = tempfile::NamedTempFile::new_in(&c.state)?;
        serde_json::to_writer_pretty(&mut f, &work)?;
        f.flush()?;
        f.as_file().sync_all()?;
        f.persist(c.state.join("work.json"))?;
        Ok(())
    }
}

pub struct Policy {
    pub packages: Vec<String>,
    pub focus: String,
    pub benchmark_repair: Option<String>,
    pub game_benchmark: Option<PathBuf>,
    pub wave_scope: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
    pub path_prepend: Vec<String>,
}
impl Policy {
    pub fn new(focus: &str) -> Result<Self> {
        let packages = match focus {
            "project" | "feature" | "lean" => vec![],
            "validation" => vec!["kiln-ir"],
            "performance" | "differential" => vec!["kiln-ir", "kiln-opt", "kiln-luau"],
            _ => anyhow::bail!("unknown validation policy: {focus}"),
        };
        Ok(Self {
            focus: focus.into(),
            benchmark_repair: None,
            game_benchmark: None,
            wave_scope: vec![],
            env: std::collections::BTreeMap::new(),
            path_prepend: vec![],
            packages: packages.into_iter().map(String::from).collect(),
        })
    }
    pub fn with_env(
        mut self,
        env: &std::collections::BTreeMap<String, String>,
        path_prepend: &[String],
    ) -> Self {
        self.env = env.clone();
        self.path_prepend = path_prepend.to_vec();
        self
    }
    pub fn goal(&self) -> &'static str {
        match self.focus.as_str() {
            "lean" => {
                "Model semantics and prove transformations in Lean 4 under proofs/. Use for explicit formal proof tasks. No optimizer implementation changes."
            }
            "feature" => {
                "Deliver one useful, testable increment toward the project goal. Independent benchmark tooling and fixtures are welcome. Preserve existing benchmarks, tests, fixtures, build, CI and verification commands."
            }
            "project" => {
                "Find a concrete, reproducible defect or measurable improvement in the project, guided by its goal. Respect its documented conventions and existing test suite."
            }
            "performance" => {
                "Speed up generated Luau on the existing monomorphic-entities, bimorphic-entities or untyped-dispatch workloads, or eligible existing crates/kiln-luau/tests/stoke_bench_*.rs workloads. Examine the generator in crates/kiln-luau/tests/pgo.rs, docs/pgo.md, optimizer and Luau emitter. Identify a specific repeated cost and a measurable opportunity. Focus on actual runtime, not compilation time or validation. Do not change benchmark inputs, timings, harnesses or existing expectations. No special casing fixtures. Keep all observable behavior unchanged."
            }
            "differential" => {
                "Find a concrete program where optimized and unoptimized Luau disagree. Examine crates/kiln-luau/tests/optimization.rs and kiln-opt passes. Compare return values, signed zero, side effects, errors or evaluation order. Require a reproducible discrepancy with identical input in Lune. Exclude validation, diagnostic wording and style."
            }
            _ => {
                "Find a correctness issue in Kiln IR parser, verifier or semantics at a boundary, supported by actual source evidence."
            }
        }
    }
    pub fn proof(&self) -> &'static str {
        if self.benchmark_repair.is_some() {
            return "Show which assertion pins an implementation detail and why it is obsolete. Prove that the replacement still checks the intended behavior. Preserve the exact workload and its independent expected results.";
        }
        match self.focus.as_str() {
            "lean" => {
                "Run stoke check-lean from the checkout root and report the theorem names, model assumptions, correspondence with real code and remaining gaps."
            }
            "feature" => {
                "Add a new test file with meaningful assertions about the behavior delivered. For Rust add a package tests/<name>.rs integration test with #[test] and assert!, assert_eq! or assert_ne!. For new scripts/<name>.py add scripts/test_<name>.py with unittest.TestCase, def test_... and self.assert... . Existing scripts and test files are read-only. Run the relevant checks and report measured evidence. Leave no edits if you cannot verify the result."
            }
            "performance" if self.game_benchmark.is_some() => {
                "Cite a measured game hotspot and identify the part of its cost the compiler can affect. Add focused semantic coverage. Stoke runs the existing benchmarks, then independently recompiles the real game with both compilers. Require matching replay state and lower median time with 13/15 wins on either the game or an operation independently measured during gameplay. No fixed minimum gain. Reject regressions and distinguish operation-only wins. Do not claim FPS gains. If no safe improvement exists leave no edits and return clear."
            }
            "performance" => {
                "Demonstrate a specific missed optimization and add focused semantic coverage. Measure the relevant workload before and after when possible. Stoke independently benchmarks the candidate against its parent and rejects noise and regressions. Do not invent gains. If no safe improvement exists leave no edits and return clear."
            }
            "differential" => {
                "First add a failing differential regression test comparing compile_unoptimized and compile on identical input under Lune, then fix it and rerun. Preserve the test and cite the exact differing behavior before and after."
            }
            "project" => {
                "Reproduce the problem before editing. Add focused regression coverage where possible, preserve existing assertions, and run the project checks. Report observed results and command names. Leave no changes if the finding cannot be verified."
            }
            _ => "Reproduce the defect with a failing regression test first.",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn project(root: &Path, name: &str) -> Config {
        let state = root.join(name);
        fs::create_dir_all(&state).unwrap();
        Config {
            name: name.into(),
            repository: name.into(),
            repo: root.join(format!("{name}-repo")),
            branch: "main".into(),
            state,
            port: 3939,
            minutes: 30,
            workers: 1,
            auto_pr: None,
            auto_merge: false,
            game_benchmark: None,
            local_probe: None,
            helium_execution: false,
            gemini_discovery: false,
            discovery: true,
            t3_bridge: PathBuf::new(),
            env: Default::default(),
            path_prepend: vec![],
            available: vec![
                "validation".into(),
                "differential".into(),
                "performance".into(),
            ],
        }
    }
    #[test]
    fn independent_settings_and_stale_updates() -> Result<()> {
        let root = tempfile::tempdir()?;
        let a = project(root.path(), "a");
        let b = project(root.path(), "b");
        let first = Work::load(&a)?;
        let request = || Change {
            token: first.token(&a, "s"),
            project: "a".into(),
            goal: " Make crowded scenes faster. ".into(),
            paused: true,
        };
        assert!(Work::update(&b, Some((request(), "s")), None).is_err());
        assert!(
            Work::update(
                &a,
                Some((
                    Change {
                        goal: "x".repeat(1001),
                        ..request()
                    },
                    "s"
                )),
                None
            )
            .is_err()
        );
        Work::update(&a, Some((request(), "s")), None)?;
        assert!(Work::update(&a, Some((request(), "s")), None).is_err());
        let changed = Work::load(&a)?;
        assert!(changed.paused);
        assert_eq!(changed.goal, "Make crowded scenes faster.");
        assert!(!Work::load(&b)?.paused);
        assert!(Work::load(&b)?.goal.is_empty());
        Work::update(
            &a,
            Some((
                Change {
                    goal: String::new(),
                    token: changed.token(&a, "s"),
                    ..request()
                },
                "s",
            )),
            None,
        )?;
        assert!(Work::load(&a)?.goal.is_empty());
        Ok(())
    }
}
