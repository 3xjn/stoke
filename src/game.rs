//! Local, operator-configured game probe. Never take a command from a card or patch.
use crate::validation::{NoGain, run};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{path::Path, process::Command, sync::Mutex, time::Duration};

static STUDIO: Mutex<()> = Mutex::new(());

fn probe(driver: &Path, mode: &str, base: &Path, candidate: Option<&Path>) -> Result<Value> {
    let _lock = STUDIO.lock().unwrap();
    ensure!(
        driver.is_absolute() && driver.is_file(),
        "Missing trusted game benchmark driver"
    );
    let mut cmd = Command::new("python");
    cmd.arg("-I").arg(driver).arg(mode).arg(base);
    if let Some(dir) = candidate {
        cmd.arg(dir);
    }
    let output = run(
        &mut cmd,
        driver.parent().context("Missing game driver directory")?,
        Duration::from_secs(5400),
    )?;
    serde_json::from_str(output.trim()).context("Invalid game benchmark result")
}

pub fn profile(driver: &Path, base: &Path) -> Result<Value> {
    let data = probe(driver, "profile", base, None)?;
    let hot = data["hot"]
        .as_array()
        .context("Missing measured functions")?;
    ensure!(
        !hot.is_empty()
            && hot.iter().all(
                |r| r["function"].as_str().is_some_and(|k| !k.trim().is_empty())
                    && r["calls"].as_u64().is_some_and(|v| v > 0)
                    && r["percent"].as_f64().is_some_and(|p| p > 0. && p <= 100.)
            ),
        "Invalid game profile"
    );
    Ok(data)
}

pub fn supported(task: &Value, profile: &Value) -> bool {
    task["check"] != "performance"
        || task["action"] != "new"
        || profile["hot"].as_array().is_some_and(|rows| {
            rows.iter().any(|r| {
                r["function"].as_str().is_some_and(|name| {
                    !name.is_empty() && task["evidence"].as_str().unwrap_or("").contains(name)
                })
            })
        })
}

pub fn compare(driver: &Path, base: &Path, candidate: &Path) -> Result<String> {
    let data = probe(driver, "compare", base, Some(candidate))?;
    verdict(&data)
}

struct Timing {
    summary: String,
    won: bool,
    regressed: bool,
}

fn timing(data: &Value) -> Result<Timing> {
    let name = data["name"]
        .as_str()
        .filter(|n| !n.trim().is_empty())
        .context("Missing workload name")?;
    let rounds = data["rounds"]
        .as_array()
        .context("Missing paired game measurements")?;
    ensure!(rounds.len() == 15, "Expected 15 game replay pairs");
    let mut ratios = Vec::new();
    for pair in rounds {
        let values = pair.as_array().context("Missing game timing pair")?;
        ensure!(values.len() == 2, "Incomplete game timing pair");
        let time = |n: usize| {
            values[n]
                .as_f64()
                .filter(|t| *t > 0.)
                .context("Invalid replay time")
        };
        ratios.push(time(1)? / time(0)?);
    }
    ratios.sort_by(f64::total_cmp);
    let median = ratios[7];
    let losses = ratios.iter().filter(|v| **v > 1.).count();
    let wins = ratios.iter().filter(|v| **v < 1.).count();
    Ok(Timing {
        summary: format!(
            "{name}: {:+.3}% median paired time, {wins}/15 faster.",
            (median - 1.) * 100.
        ),
        won: wins >= 13 && median < 1.,
        regressed: losses >= 13 || median >= 1.05,
    })
}

fn verdict(data: &Value) -> Result<String> {
    if data["identical"] == true {
        return Err(NoGain("The game build was unchanged. No speedup demonstrated.".into()).into());
    }
    let ticks = data["ticks"]
        .as_u64()
        .filter(|v| *v > 0)
        .context("Missing replay length")?;
    let game = timing(data)?;
    let mut summary = format!("{ticks} matched ticks per pair. {}", game.summary);
    let mut won = game.won;
    let mut regression = game.regressed;
    if let Some(operation) = data.get("operation") {
        let calls = operation["calls"]
            .as_u64()
            .filter(|v| *v > 0)
            .context("No verified operation calls")?;
        let op = timing(operation)?;
        summary.push_str(&format!(
            " Operation ({calls} calls per run) {}",
            op.summary
        ));
        regression |= op.regressed;
        if !game.won && op.won {
            summary.push_str(" Operation-only win. Whole-game improvement unproven.");
        }
        won |= op.won;
    }
    if regression {
        return Err(NoGain(format!("Regression detected. {summary}")).into());
    }
    if !won {
        return Err(NoGain(format!("No repeatable improvement. {summary}")).into());
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn game_gate_requires_complete_consistent_real_wins() {
        let mut v = json!({"ticks":5040,"name":"real","rounds":vec![[100,95];15]});
        v["rounds"][0] = json!([100, 101]);
        v["rounds"][1] = json!([100, 100]);
        assert!(verdict(&v).is_ok());
        v["rounds"][2] = json!([100, 101]);
        assert!(verdict(&v).unwrap_err().is::<NoGain>());
        v["rounds"] = json!(vec![[100, 100]; 15]);
        assert!(verdict(&v).unwrap_err().is::<NoGain>());
        v["rounds"][0] = json!([0, 1]);
        assert!(!verdict(&v).unwrap_err().is::<NoGain>());
        v["rounds"] = json!(vec![[100, 80]; 14]);
        assert!(!verdict(&v).unwrap_err().is::<NoGain>());
        assert!(
            verdict(&json!({"identical":true}))
                .unwrap_err()
                .is::<NoGain>()
        );
    }
    #[test]
    fn small_wins_qualify_but_neither_route_can_hide_regressions() {
        let mut data = json!({"ticks":5040,"name":"game","rounds":vec![[1000,999];15]});
        assert!(verdict(&data).is_ok());
        data["rounds"] = json!(vec![[1000, 1000]; 15]);
        data["operation"] = json!({"name":"collision","calls":1200,"rounds":vec![[1000,998];15]});
        assert!(verdict(&data).unwrap().contains("Operation-only"));
        data["operation"]["calls"] = 0.into();
        assert!(!verdict(&data).unwrap_err().is::<NoGain>());
        data["operation"]["calls"] = 1200.into();
        data["rounds"] = json!(vec![[1000, 1001]; 15]);
        assert!(verdict(&data).unwrap_err().is::<NoGain>());
        data["rounds"] = json!(vec![[1000, 990]; 15]);
        data["operation"]["rounds"] = json!(vec![[1000, 1001]; 15]);
        assert!(verdict(&data).unwrap_err().is::<NoGain>());
    }
    #[test]
    fn discovery_requires_a_hot_function_for_new_speedups() {
        let p = json!({"hot":[{"function":"run_player"}]});
        let mut t = json!({"check":"performance","action":"new","evidence":"small loop"});
        assert!(!supported(&t, &p));
        t["evidence"] = "cost in run_player".into();
        assert!(supported(&t, &p));
        t["check"] = "differential".into();
        assert!(supported(&t, &Value::Null));
    }
}
