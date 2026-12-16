//! Kiln's PGO fixtures, measured against a trusted copy of the same branch.
//! Both arguments are disposable checkouts. The caller runs crate tests first.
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

const GENERATOR: &str = "crates/kiln-luau/tests/pgo.rs";
const FIXTURES: &str = "target/pgo-bench";

fn run(command: &mut Command, cwd: &Path, timeout: Duration) -> Result<String> {
    let mut log = tempfile::tempfile()?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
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

fn benchmark_report(data: &Value, require_gain: bool) -> Result<String> {
    ensure!(
        data["comparisons"] == 2_161_080,
        "Incomplete differential check"
    );
    let errors = data["errorsBefore"]
        .as_u64()
        .context("Missing reference result")?;
    if !require_gain {
        return Ok(if errors == 0 {
            "All 2,161,080 results matched the reference in both builds.".into()
        } else {
            format!("Reference mismatches fell from {errors} to 0 across 2,161,080 checks.")
        });
    }
    ensure!(
        errors == 0,
        "Performance baseline disagrees with the reference"
    );
    let mut best = None;
    let mut ratio = 1.0;
    // Identical bytecode is never a gain. Lune encodes an empty table as {}.
    for row in data["measurements"].as_array().into_iter().flatten() {
        let name = row["name"].as_str().context("Missing workload name")?;
        let time = row["ratio"].as_f64().context("Missing paired timing")?;
        let wins = row["wins"].as_u64().context("Missing round count")?;
        ensure!(time > 0. && wins <= 15, "Invalid measurements");
        ensure!(
            time < 1.05,
            "{name} took {:.1}% longer than the baseline.",
            (time - 1.) * 100.
        );
        if wins >= 13 && time <= 0.95 && time < ratio {
            ratio = time;
            best = Some(format!(
                "{name}: {:.1}% less time per tick ({wins}/15 rounds faster). All 2,161,080 checks matched.",
                (1. - time) * 100.
            ));
        }
    }
    best.context("No repeatable speedup. Require at least 5% lower median time and 13 of 15 rounds faster on a changed workload.")
}

pub fn compare(base: &Path, candidate: &Path, require_gain: bool) -> Result<String> {
    ensure!(
        base.canonicalize()? != candidate.canonicalize()?,
        "Independent checkouts required"
    );
    ensure!(
        fs::read(base.join(GENERATOR))? == fs::read(candidate.join(GENERATOR))?,
        "The candidate changed the benchmark generator"
    );
    for dir in [base, candidate] {
        let output = run(
            Command::new("cargo")
                .args([
                    "test",
                    "--locked",
                    "--quiet",
                    "-p",
                    "kiln-luau",
                    "--test",
                    "pgo",
                    "pgo_bench_inputs",
                    "--",
                    "--ignored",
                    "--exact",
                ])
                .env("CARGO_TARGET_DIR", dir.canonicalize()?.join("target")),
            dir,
            Duration::from_secs(600),
        )?;
        ensure!(
            output.contains("1 passed;"),
            "Kiln did not generate benchmark inputs"
        );
    }
    let a = base.join(FIXTURES);
    let b = candidate.join(FIXTURES);
    ensure!(
        fs::read(a.join("manifest.json"))? == fs::read(b.join("manifest.json"))?,
        "Workload manifests differ"
    );
    for task in [
        "monomorphic-entities",
        "bimorphic-entities",
        "untyped-dispatch",
    ] {
        for kind in ["ir", "profile"] {
            let file = format!("{task}-{kind}.json");
            ensure!(
                fs::read(a.join(&file))? == fs::read(b.join(&file))?,
                "Input mismatch: {file}"
            );
        }
    }
    let temp = tempfile::tempdir()?;
    fs::write(
        temp.path().join("compare.luau"),
        include_bytes!("../validation/kiln.luau"),
    )?;
    let output = run(
        Command::new("lune")
            .args(["run", "compare.luau"])
            .arg(std::path::absolute(a)?)
            .arg(std::path::absolute(b)?)
            .arg(if require_gain {
                "performance"
            } else {
                "differential"
            }),
        temp.path(),
        Duration::from_secs(120),
    )?;
    let data: Value = serde_json::from_str(output.trim()).context("Invalid workload results")?;
    benchmark_report(&data, require_gain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timing_gate_requires_consistent_gains_without_regressions() {
        let mut data = json!({"comparisons":2161080,"errorsBefore":0,"measurements":[]});
        assert!(benchmark_report(&data, true).is_err());
        data["measurements"] = json!([{"name":"A","ratio":0.93,"wins":12}]);
        assert!(benchmark_report(&data, true).is_err());
        data["measurements"][0]["wins"] = 13.into();
        assert!(benchmark_report(&data, true).unwrap().contains("7.0%"));
        data["measurements"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"B","ratio":1.06,"wins":1}));
        assert!(benchmark_report(&data, true).is_err());
    }

    #[test]
    #[ignore = "requires STOKE_BASE and STOKE_CANDIDATE pointing to disposable copies of the same Kiln commit, plus Cargo and Lune"]
    fn identical_builds_match_but_do_not_qualify_for_a_speedup() -> Result<()> {
        let a = std::env::var("STOKE_BASE")?;
        let b = std::env::var("STOKE_CANDIDATE")?;
        println!("{}", compare(Path::new(&a), Path::new(&b), false)?);
        let err = compare(Path::new(&a), Path::new(&b), true).unwrap_err();
        ensure!(err.to_string().contains("No repeatable speedup"), "{err}");
        Ok(())
    }
}
