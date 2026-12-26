//! Programs that Kiln's own tests write, run against the results that these tests expect.
//! All checkouts are disposable. The caller runs crate tests first.
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(crate) fn run(command: &mut Command, cwd: &Path, timeout: Duration) -> Result<String> {
    let mut log = tempfile::tempfile()?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    // Only builds queue here.
    let _slot = if command.get_program() == "cargo" {
        command.env(crate::gate::HELD, "1");
        Some(crate::gate::acquire(|_| {})?)
    } else {
        None
    };
    let mut child = command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .spawn()
        .with_context(|| format!("Cannot run {}", command.get_program().to_string_lossy()))?;
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > timeout {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let _ = Command::new("taskkill.exe")
                    .args(["/PID", &child.id().to_string(), "/T", "/F"])
                    .creation_flags(0x08000000)
                    .output();
            }
            let _ = child.kill();
            let _ = child.wait();
            bail!("Kiln workload validation timed out");
        }
        thread::sleep(Duration::from_millis(100));
    };
    let offset = log.metadata()?.len().saturating_sub(4096);
    log.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    log.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    ensure!(
        status.success(),
        "Kiln workload validation failed: {}",
        text.trim()
    );
    Ok(text)
}

pub const LEGACY_NO_GAIN: &str = "No repeatable speedup. Require at least 5% lower median time and 13 of 15 rounds faster on a changed workload.";

#[derive(Debug)]
pub struct NoGain(pub(crate) String);
impl std::fmt::Display for NoGain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NoGain {}

pub(crate) fn failed_benchmark(error: &str) -> Option<&str> {
    let (_, tail) = error.split_once("panicked at ")?;
    let path = tail.split_once(':')?.0;
    let stem = path.rsplit(['/', '\\']).next()?.strip_suffix(".rs")?;
    (error.contains("stoke_bench_inputs") && crate::git::is_generator(&path.replace('\\', "/")))
        .then_some(stem)
}

// This probe never supplies evidence to the approval or timing paths. Keep
// the original assertions and capture the module before they can abort.
pub(crate) fn diagnose(repo: &Path, item: &crate::Item, stem: &str) -> Result<String> {
    let path = format!("crates/kiln-luau/tests/{stem}.rs");
    ensure!(crate::git::is_generator(&path), "Unknown benchmark");
    let baseline = crate::git::checkout(repo, &item.base)?;
    let a = baseline.path();
    generate(a, stem).context("Original benchmark did not pass on the unchanged base")?;
    let candidate = crate::git::checkout(repo, &item.base)?;
    let b = candidate.path();
    crate::git::run(b, None, &["apply", "--index", "-"], &item.patch)?;
    let tree = crate::git::git(b, &["write-tree"])?;
    let paths = crate::git::files(b, &item.base, tree.trim(), &item.policy()?)?;
    ensure!(
        paths == item.files && !paths.is_empty(),
        "Patch scope changed"
    );
    let fixture = fs::read_to_string(a.join(&path))?;
    ensure!(
        fixture == fs::read_to_string(b.join(&path))?,
        "Benchmark changed"
    );
    let marker = "let source = &module.module_source;";
    let mut observations = String::from("Original benchmark passed on the unpatched commit. ");
    let capture = fixture.matches(marker).count() == 1;
    if capture {
        let probe = format!(
            r#"{marker} std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/stoke-diagnostic.luau"), source).unwrap();"#
        );
        fs::write(b.join(&path), fixture.replacen(marker, &probe, 1))?;
    }
    let failure = generate(b, stem)
        .err()
        .context("Failure did not reproduce on the candidate")?;
    ensure!(
        failed_benchmark(&failure.to_string()) == Some(stem),
        "Could not reproduce the benchmark panic: {failure}"
    );
    fs::write(b.join(&path), &fixture)?;
    let dump = b.join("target/stoke-diagnostic.luau");
    if capture && dump.is_file() {
        let dest = b.join("target/stoke-bench");
        fs::create_dir_all(&dest)?;
        fs::copy(dump, dest.join(format!("{stem}.luau")))?;
        match replay(a, b, stem, "diagnose") {
            Ok(result) => {
                if result["mismatch"].is_number() {
                    return Ok(format!(
                        "Runtime regression. The original passed, but the patch changed {} for input {} in {stem}.",
                        result["function"], result["mismatch"]
                    ));
                }
                ensure!(result["checked"] == 256, "Incomplete replay");
                observations.push_str("All 256 tick results match the reference. ");
                if result["escape"] == true {
                    observations.push_str("All 256 escape probes match the baseline. ");
                }
                if result["exports"].as_array().is_some_and(|v| !v.is_empty()) {
                    observations.push_str(&format!("Export changes: {}. ", result["exports"]));
                } else {
                    observations.push_str("Same exported names and types. ");
                }
            }
            Err(e) => observations.push_str(&format!("Runtime replay inconclusive: {e}. ")),
        }
    } else {
        observations.push_str("No runtime replay available. ");
    }
    let assessment = crate::agents::diagnose_benchmark(
        b,
        &path,
        &item.patch,
        &failure.to_string(),
        &observations,
    );
    Ok(format!(
        "{} {}",
        assessment.unwrap_or_else(|e| format!("Inconclusive review: {e}.")),
        observations
    ))
}

fn generate(dir: &Path, stem: &str) -> Result<()> {
    let output = run(
        Command::new("cargo")
            .args([
                "test",
                "--locked",
                "--quiet",
                "-p",
                "kiln-luau",
                "--test",
                stem,
                "--",
                "--exact",
                "stoke_bench_inputs",
            ])
            .env("CARGO_TARGET_DIR", dir.canonicalize()?.join("target")),
        dir,
        Duration::from_secs(600),
    )?;
    ensure!(
        output.contains("1 passed;"),
        "Missing runnable stoke_bench_inputs test in {stem}"
    );
    Ok(())
}

/// Runs the programs that the workload tests of `dir` wrote. Their results must be the expected ones.
pub(crate) fn check_workloads(dir: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in fs::read_dir(dir.join("crates/kiln-luau/tests"))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if crate::git::is_generator(&format!("crates/kiln-luau/tests/{name}")) {
            check_workload(dir, name.trim_end_matches(".rs"))?;
            count += 1;
        }
    }
    Ok(count)
}

fn check_workload(dir: &Path, stem: &str) -> Result<()> {
    check_oracle(dir, dir, stem)?;
    let result = replay(dir, dir, stem, "check")?;
    ensure!(result["checked"] == 256, "Incomplete {stem} validation");
    Ok(())
}

fn check_oracle(a: &Path, b: &Path, stem: &str) -> Result<()> {
    let dir = |root: &Path| root.join("target/stoke-bench");
    let oracle = |root: &Path| fs::read(dir(root).join(format!("{stem}.json")));
    let bytes = oracle(a)?;
    ensure!(bytes == oracle(b)?, "{stem} changed its expected results");
    let expected: Vec<f64> = serde_json::from_slice(&bytes)?;
    ensure!(
        expected.len() == 256 && expected.iter().all(|v| v.is_finite()),
        "Expected 256 finite numbers for {stem}"
    );
    Ok(())
}

fn replay(a: &Path, b: &Path, stem: &str, mode: &str) -> Result<Value> {
    let dir = |root: &Path| root.join("target/stoke-bench");
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("check.luau"),
        include_bytes!("../validation/kiln.luau"),
    )?;
    let output = run(
        Command::new("lune")
            .args(["run", "check.luau"])
            .arg(dir(a))
            .arg(dir(b))
            .arg(mode)
            .arg(stem),
        tmp.path(),
        Duration::from_secs(120),
    )?;
    let result: Value = serde_json::from_str(output.trim())?;
    Ok(result)
}

pub(crate) fn check_added_benchmarks(dir: &Path, paths: &[String]) -> Result<()> {
    for path in paths.iter().filter(|p| crate::git::is_generator(p)) {
        let stem = Path::new(path).file_stem().unwrap().to_str().unwrap();
        generate(dir, stem)?;
        check_workload(dir, stem)?;
    }
    Ok(())
}

// Only a postcondition on compiler output may be replaced. Parsing the actual
// statements keeps comments, assertion messages and disabled code from counting
// as evidence. Independent review must still establish the new predicate's intent.
#[derive(Default)]
struct ShapeProbe {
    output: bool,
    probe: bool,
    invalid: bool,
}

impl<'a> syn::visit::Visit<'a> for ShapeProbe {
    fn visit_expr(&mut self, expr: &'a syn::Expr) {
        use syn::Expr::*;
        match expr {
            Path(p) => {
                self.output |= p.path.get_ident().is_some_and(|id| {
                    matches!(
                        id.to_string().as_str(),
                        "emitted" | "source" | "written" | "tick_src" | "in_loop" | "probe_src"
                    )
                });
            }
            Field(f) => {
                if let syn::Member::Named(name) = &f.member {
                    self.output |= name == "module_source"
                        || name == "function_source"
                        || name == "optimizations";
                }
            }
            Call(c) => {
                let Path(f) = &*c.func else {
                    self.invalid = true;
                    return;
                };
                if f.path == syn::parse_quote!(kiln_opt::optimize) || f.path.is_ident("new_tables")
                {
                    self.output = true;
                    self.probe = true;
                } else if !f.path.is_ident("Some") {
                    self.invalid = true;
                }
            }
            MethodCall(m) => match m.method.to_string().as_str() {
                "contains" | "starts_with" | "ends_with" | "matches" | "find" => self.probe = true,
                "count" | "iter" | "all" | "any" | "as_deref" | "unwrap" | "len" | "get" => (),
                _ => self.invalid = true,
            },
            Lit(l) => {
                self.invalid |= matches!(l.lit, syn::Lit::Bool(_))
                    || matches!(&l.lit, syn::Lit::Str(s) if s.value().is_empty());
            }
            Binary(b) => {
                self.invalid |= b.left == b.right
                    || matches!((&*b.left, &*b.right), (Lit(_), Lit(_)))
                    || matches!(&*b.right, Unary(u) if u.expr == b.left)
                    || matches!(&*b.left, Unary(u) if u.expr == b.right);
            }
            Unary(_) | Reference(_) | Paren(_) | Index(_) | Range(_) | Closure(_) => (),
            _ => self.invalid = true,
        }
        syn::visit::visit_expr(self, expr);
    }
}

fn shape_assertion(statement: &syn::Stmt, original: bool) -> bool {
    use syn::{Expr, Stmt, Token, punctuated::Punctuated, visit::Visit};
    let mut probe = ShapeProbe::default();
    match statement {
        Stmt::Macro(m) if m.attrs.is_empty() => {
            let path = &m.mac.path;
            let n = if path.is_ident("assert") {
                1
            } else if path.is_ident("assert_eq") || path.is_ident("assert_ne") {
                2
            } else {
                return false;
            };
            let Ok(args) = m
                .mac
                .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
            else {
                return false;
            };
            if args.len() < n || (n == 2 && args[0] == args[1]) {
                return false;
            }
            for arg in args.iter().take(n) {
                probe.visit_expr(arg);
            }
        }
        // Some generators call a helper twice. Protect the input assertion,
        // and allow only the one inspecting optimized IR to be replaced.
        Stmt::Expr(Expr::Call(c), _)
            if original
                && matches!(&*c.func, Expr::Path(f) if f.path.get_ident().is_some_and(|id| id.to_string().starts_with("assert_"))) =>
        {
            for arg in &c.args {
                probe.visit_expr(arg);
            }
        }
        _ => return false,
    }
    probe.output && probe.probe && !probe.invalid
}

fn check_assertion_edits(before: &str, after: &str) -> Result<usize> {
    fn restore(old: &syn::Block, new: &mut syn::Block) -> usize {
        use syn::{Expr::ForLoop, Stmt::Expr};
        let mut count = 0;
        for (a, b) in old.stmts.iter().zip(&mut new.stmts) {
            if a == b {
                continue;
            }
            if shape_assertion(a, true) && shape_assertion(b, false) {
                *b = a.clone();
                count += 1;
            } else if let (Expr(ForLoop(x), _), Expr(ForLoop(y), _)) = (a, b) {
                count += restore(&x.body, &mut y.body);
            }
        }
        count
    }
    let old = syn::parse_file(before)?;
    let mut new = syn::parse_file(after)?;
    let mut count = 0;
    for (a, b) in old.items.iter().zip(&mut new.items) {
        if let (syn::Item::Fn(a), syn::Item::Fn(b)) = (a, b)
            && a.attrs.iter().any(|attr| attr.path().is_ident("test"))
        {
            count += restore(&a.block, &mut b.block);
        }
    }
    ensure!(
        count > 0 && old == new,
        "Replace only obsolete compiler-shape assertions in place. Preserve all test bodies, inputs, oracles, runtime checks and helpers."
    );
    Ok(count)
}

fn benchmark_suite(root: &Path, stem: &str) -> Result<Vec<String>> {
    let out = root.join("target/stoke-bench");
    for ext in ["json", "luau"] {
        ensure!(
            !out.join(format!("{stem}.{ext}")).try_exists()?,
            "Stale {stem} fixture"
        );
    }
    let log = run(
        Command::new("cargo")
            .args([
                "test",
                "--locked",
                "--quiet",
                "-p",
                "kiln-luau",
                "--test",
                stem,
                "--",
                "--test-threads=1",
                "--format=pretty",
            ])
            .env("CARGO_TARGET_DIR", root.canonicalize()?.join("target")),
        root,
        Duration::from_secs(600),
    )?;
    let tests: Vec<_> = log
        .lines()
        .filter_map(|line| line.strip_prefix("test ")?.strip_suffix(" ... ok"))
        .map(str::to_owned)
        .collect();
    ensure!(
        tests.iter().any(|name| name == "stoke_bench_inputs")
            && log.contains(&format!(
                "test result: ok. {} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
                tests.len()
            )),
        "Require all tests in {stem} to run and pass, including stoke_bench_inputs"
    );
    Ok(tests)
}

pub(crate) fn check_benchmark_repair(base: &Path, candidate: &Path, path: &str) -> Result<String> {
    ensure!(crate::git::is_generator(path), "Unknown benchmark");
    ensure!(
        base.canonicalize()? != candidate.canonicalize()?,
        "Independent checkouts required"
    );
    let stem = Path::new(path).file_stem().unwrap().to_str().unwrap();
    let edits = check_assertion_edits(
        &fs::read_to_string(base.join(path))?,
        &fs::read_to_string(candidate.join(path))?,
    )?;
    let tests =
        benchmark_suite(base, stem).context("The original benchmark must pass before repair")?;
    ensure!(
        tests == benchmark_suite(candidate, stem)?,
        "Test coverage changed for {stem}"
    );
    // Compare the two inputs consumed by Stoke, never noisy timing sidecars.
    let module = |root: &Path| fs::read(root.join(format!("target/stoke-bench/{stem}.luau")));
    ensure!(
        module(base)? == module(candidate)?,
        "Changed generated program for {stem}"
    );
    check_oracle(base, candidate, stem)?;
    let result = replay(base, candidate, stem, "diagnose")?;
    ensure!(
        result["checked"] == 256 && result["mismatch"].is_null(),
        "Incomplete replay for {stem}"
    );
    Ok(format!(
        "Revised {edits} assertion(s) in {stem}. Both builds passed {} test(s) and produced identical Luau and expected results. All 256 inputs matched{}",
        tests.len(),
        if result["escape"] == true {
            " with 256 matching escape probes"
        } else {
            ""
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repairs_preserve_the_workload_oracle_and_every_test() -> Result<()> {
        let original = r#"
            fn model(i: i64) -> i64 { i + 1 }
            #[test]
            fn stoke_bench_inputs() {
                let function = fixture(256);
                assert_shape(&function);
                assert_shape(&kiln_opt::optimize(&function).unwrap().0);
                assert!(!emitted[..test].contains(" * "));
                assert_eq!(source.matches("ValueABI.f_rem(").count(), 2);
                for pass in ["inline_small"] {
                    assert!(!module.optimizations.iter().any(|p| p.contains(pass)));
                }
                assert_eq!(actual, expected);
                fs::write(path, source).unwrap();
            }
            #[test]
            fn edge_cases() {
                assert!(emitted.module_source.contains("ValueABI.f_rem("));
                assert!(lines[cases.len()].starts_with("false"));
            }
        "#;
        let updated = original
            .replace("assert_shape(&kiln_opt::optimize(&function).unwrap().0);",
                r#"assert!(kiln_opt::optimize(&function).unwrap().0.blocks.iter().any(|b| b.handler.as_deref() == Some("catch")));"#)
            .replace(r#"assert!(!emitted[..test].contains(" * "));"#, r#"assert_eq!(emitted.matches(" * ").count(), 2);"#)
            .replace(r#"source.matches("ValueABI.f_rem(").count()"#, r#"source.matches("ValueABI.f_rem(").count() + source.matches("math.fmod(").count()"#)
            .replace(r#"emitted.module_source.contains("ValueABI.f_rem(")"#, r#"emitted.module_source.contains("ValueABI.f_rem(") || emitted.module_source.contains("math.fmod(")"#);
        assert_eq!(check_assertion_edits(original, &updated)?, 4);
        for (from, to) in [
            ("i + 1", "i"),
            ("fixture(256)", "fixture(1)"),
            ("assert_shape(&function);", ""),
            (
                "assert_eq!(actual, expected);",
                "assert_eq!(actual, actual);",
            ),
            ("path, source", "path, fallback"),
            ("fn edge_cases", "#[ignore] fn edge_cases"),
            (r#"lines[cases.len()].starts_with("false")"#, "true"),
            (r#"["inline_small"]"#, r#"["other"]"#),
        ] {
            assert!(
                check_assertion_edits(original, &updated.replace(from, to)).is_err(),
                "{from}"
            );
        }
        for invalid in [
            "",
            r#"assert!(true, "source.contains");"#,
            r#"assert!(source.contains(""));"#,
            r#"assert!(source.contains("new") || true);"#,
            r#"assert_eq!(source.matches(" * ").count(), source.matches(" * ").count());"#,
            r#"if enabled { assert!(emitted.contains(" * ")); }"#,
        ] {
            let bad = updated.replace(r#"assert_eq!(emitted.matches(" * ").count(), 2);"#, invalid);
            assert!(check_assertion_edits(original, &bad).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn repair_replays_fresh_fixtures_and_runs_sibling_tests() -> Result<()> {
        if Command::new("lune").arg("--version").output().is_err() {
            return Ok(());
        }
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let path = "crates/kiln-luau/tests/stoke_bench_example.rs";
        let before = r#"
            #[test]
            fn stoke_bench_inputs() {
                let source = "--!optimize 2\nreturn function() return {tick=function(i) return i end, escape_probe=function(i) return i end} end";
                assert!(source.contains("tick=function"));
                std::fs::create_dir_all("target/stoke-bench").unwrap();
                std::fs::write("target/stoke-bench/stoke_bench_example.luau", source).unwrap();
                std::fs::write("target/stoke-bench/stoke_bench_example.json", format!("{:?}", (1..=256).collect::<Vec<_>>())).unwrap();
            }
            #[test] fn edge_case() { assert_eq!(1.0, 1.0); }
        "#;
        let after = before.replace(
            r#"source.contains("tick=function")"#,
            r#"source.contains("tick=function") || source.contains("tick = function")"#,
        );
        for (root, text) in [(a.path(), before), (b.path(), &after)] {
            fs::create_dir_all(root.join(path).parent().unwrap())?;
            fs::write(root.join(path), text)?;
            fs::write(
                root.join("Cargo.toml"),
                format!(
                    "[package]\nname='kiln-luau'\nversion='0.1.0'\nedition='2024'\n[[test]]\nname='stoke_bench_example'\npath='{path}'\n"
                ),
            )?;
            run(
                Command::new("cargo").args(["generate-lockfile", "--offline"]),
                root,
                Duration::from_secs(60),
            )?;
        }
        let proof = check_benchmark_repair(a.path(), b.path(), path)?;
        assert!(
            proof.contains("Both builds passed 2") && proof.contains("256 matching escape probes")
        );
        assert!(benchmark_suite(a.path(), "stoke_bench_example").is_err());
        Ok(())
    }

    #[test]
    fn workloads_must_give_their_expected_results() -> Result<()> {
        if Command::new("lune").arg("--version").output().is_err() {
            return Ok(());
        }
        let repo = tempfile::tempdir()?;
        let tests = repo.path().join("crates/kiln-luau/tests");
        let out = repo.path().join("target/stoke-bench");
        fs::create_dir_all(&tests)?;
        fs::create_dir_all(&out)?;
        fs::write(tests.join("pgo.rs"), "")?;
        assert_eq!(check_workloads(repo.path())?, 0);
        fs::write(tests.join("stoke_bench_grid.rs"), "")?;
        assert!(check_workloads(repo.path()).is_err(), "nothing written");
        fs::write(
            out.join("stoke_bench_grid.json"),
            serde_json::to_vec(&(1..=256).map(|i| i * 2).collect::<Vec<_>>())?,
        )?;
        let tick = |expr: &str| {
            fs::write(
                out.join("stoke_bench_grid.luau"),
                format!(
                    "--!optimize 2\nreturn function() return {{tick=function(i) return {expr} end}} end"
                ),
            )
        };
        tick("i + i")?;
        assert_eq!(check_workloads(repo.path())?, 1);
        tick("if i == 200 then 1 else i + i")?;
        assert!(check_workloads(repo.path()).is_err(), "wrong result");
        Ok(())
    }

    #[test]
    fn diagnostic_replay_distinguishes_wrong_values_and_changed_exports() -> Result<()> {
        if Command::new("lune").arg("--version").output().is_err() {
            return Ok(());
        }
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let write = |root: &Path, tick: &str, probe: &str| -> Result<()> {
            let dir = root.join("target/stoke-bench");
            fs::create_dir_all(&dir)?;
            fs::write(
                dir.join("case.luau"),
                format!(
                    "--!optimize 2\nreturn function() return {{tick=function(i) return {tick} end, escape_probe={probe}}} end"
                ),
            )?;
            Ok(())
        };
        let probe = "function(i) return i end";
        write(a.path(), "i", probe)?;
        fs::write(
            a.path().join("target/stoke-bench/case.json"),
            serde_json::to_vec(&(1..=256).collect::<Vec<_>>())?,
        )?;
        let check = || replay(a.path(), b.path(), "case", "diagnose");
        write(b.path(), "i", probe)?;
        assert_eq!(check()?["escape"], true);
        write(b.path(), "i", "nil")?;
        assert_eq!(
            check()?["exports"],
            json!(["missing or changed escape_probe"])
        );
        write(b.path(), "i", "function(i) return i + 1 end")?;
        assert_eq!(check()?["function"], "escape_probe");
        write(b.path(), "if i == 17 then 5 else i", probe)?;
        assert_eq!(check()?["mismatch"], 17);
        Ok(())
    }
}
