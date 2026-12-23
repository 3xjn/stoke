//! Generic operator-configured local verification probe.
//! Keeps private targets (games, ROMs, proprietary fixtures, local paths) outside the
//! public repository while automatically feeding sanitized generic cards back into Stoke
//! until the target passes on the current branch.
use super::*;
use std::process::Command;

const RECHECK_MINUTES: i64 = 15;
const TIMEOUT_SECS: u64 = 180;

#[derive(Default, Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Unknown,
    Pass,
    Fail,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct State {
    pub commit: String,
    pub status: Status,
    pub stage: String,
    pub summary: String,
    pub checked_at: DateTime<Utc>,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_card: Option<String>,
}

pub fn is_probe_card(i: &Item) -> bool {
    i.order["localProbe"] == true
}

/// Hard safety gate: never let local paths or private bundle filenames enter a public card.
pub fn has_local_leak(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    if low.contains("/users/") || low.contains("/home/") || low.contains("\\users\\") {
        return true;
    }
    let bytes = low.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
        {
            return true;
        }
    }
    const PRIVATE_EXTS: &[&str] = &[
        ".iso", ".bin", ".chd", ".cso", ".rvz", ".wbfs", ".gcm", ".sb3", ".rbxl", ".rbxm", ".cue",
    ];
    let ext_re = regex::Regex::new(r"[a-z0-9_.-]+\.[a-z0-9]+").unwrap();
    for m in ext_re.find_iter(&low) {
        let tok = m.as_str();
        if PRIVATE_EXTS.iter().any(|ext| tok.ends_with(ext)) {
            return true;
        }
    }
    false
}

fn run_driver(driver: &Path, checkout: &Path) -> Result<V> {
    ensure!(
        driver.is_absolute() && driver.is_file(),
        "Missing configured local_probe driver"
    );
    let mut cmd = Command::new("python");
    cmd.arg("-I").arg(driver).arg(checkout);
    let output = validation::run(
        &mut cmd,
        driver.parent().context("Missing local_probe directory")?,
        Duration::from_secs(TIMEOUT_SECS),
    )?;
    serde_json::from_str(output.trim()).context("Invalid local_probe JSON output")
}

pub fn poll(c: &Config, d: &Shared) -> Result<()> {
    let Some(driver) = &c.local_probe else {
        return Ok(());
    };
    if Work::load(c)?.paused || c.state.join("drain").exists() {
        return Ok(());
    }
    let tip = engine::target(c)?;
    {
        let db = d.lock().unwrap();
        if health::red(&db) {
            return Ok(());
        }
        let open = db.items.iter().any(|i| {
            is_probe_card(i)
                && !matches!(
                    i.stage,
                    Stage::Archived | Stage::Applied | Stage::Clear | Stage::Blocked
                )
        });
        if open {
            return Ok(());
        }
        let now = Utc::now();
        if db.probe.as_ref().is_some_and(|p| {
            p.commit == tip
                && (p.status == Status::Pass
                    || now - p.checked_at < chrono::Duration::minutes(RECHECK_MINUTES))
        }) {
            return Ok(());
        }
    }
    let slot = git::checkout_slot(&c.repo, &tip)?;
    let raw = match run_driver(driver, slot.path()) {
        Ok(v) => v,
        Err(e) => {
            let mut db = d.lock().unwrap();
            db.probe = Some(State {
                commit: tip,
                status: Status::Unknown,
                stage: "driver_error".into(),
                summary: format!("{e:#}").chars().take(400).collect(),
                checked_at: Utc::now(),
                fingerprint: String::new(),
                last_card: db.probe.as_ref().and_then(|p| p.last_card.clone()),
            });
            return c.save(&db);
        }
    };
    let status_str = raw["status"].as_str().unwrap_or("unknown");
    let stage = raw["stage"].as_str().unwrap_or("").chars().take(120).collect::<String>();
    let summary = raw["summary"].as_str().unwrap_or("").chars().take(600).collect::<String>();
    let evidence = raw["evidence"].as_str().unwrap_or("").chars().take(4000).collect::<String>();
    if status_str == "pass" {
        let mut db = d.lock().unwrap();
        db.probe = Some(State {
            commit: tip,
            status: Status::Pass,
            stage,
            summary,
            checked_at: Utc::now(),
            fingerprint: String::new(),
            last_card: None,
        });
        return c.save(&db);
    }
    ensure!(status_str == "fail", "local_probe returned invalid status: {status_str}");
    let fp = digest(&format!("{stage}\n{summary}"))[..16].to_owned();
    let already_filed = {
        let db = d.lock().unwrap();
        db.items.iter().any(|i| {
            is_probe_card(i)
                && i.order["probeFingerprint"] == fp
                && i.base == tip
                && matches!(i.stage, Stage::Blocked | Stage::Applied | Stage::Clear)
        })
    };
    if already_filed {
        let mut db = d.lock().unwrap();
        db.probe = Some(State {
            commit: tip,
            status: Status::Fail,
            stage,
            summary,
            checked_at: Utc::now(),
            fingerprint: fp,
            last_card: db.probe.as_ref().and_then(|p| p.last_card.clone()),
        });
        return c.save(&db);
    }
    let goal = Work::load(c)?.goal;
    let card = agents::sanitize_probe(slot.path(), &goal, &stage, &summary, &evidence, &c.available)?;
    let mut last_card = None;
    let mut db = d.lock().unwrap();
    if let Some(task) = card {
        let title = task["title"].as_str().unwrap_or("").trim();
        let pub_ev = task["evidence"].as_str().unwrap_or("").trim();
        let check = task["check"].as_str().unwrap_or("auto");
        if !title.is_empty()
            && !pub_ev.is_empty()
            && !has_local_leak(title)
            && !has_local_leak(pub_ev)
            && !db.items.iter().any(|i| i.title().eq_ignore_ascii_case(title))
        {
            let id = format!("probe-{}", &nonce()[..12]);
            let mut i = Item::new(&id, title, pub_ev.into());
            i.focus = if c.available.iter().any(|f| f == check) {
                check.into()
            } else {
                "auto".into()
            };
            i.base = tip.clone();
            i.publish_to = c.auto_pr.clone();
            i.order["localProbe"] = true.into();
            i.order["priority"] = true.into();
            i.order["probeFingerprint"] = fp.clone().into();
            last_card = Some(id.clone());
            db.items.insert(0, i);
            eprintln!("{} local_probe queued {id}: {title}", Utc::now());
        } else if has_local_leak(title) || has_local_leak(pub_ev) {
            eprintln!("{} local_probe rejected sanitized card containing private path/asset", Utc::now());
        }
    }
    db.probe = Some(State {
        commit: tip,
        status: Status::Fail,
        stage,
        summary,
        checked_at: Utc::now(),
        fingerprint: fp,
        last_card,
    });
    c.save(&db)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_filter_blocks_paths_and_private_bundles() {
        assert!(has_local_leak(r"Failed opening C:\games\title.iso"));
        assert!(has_local_leak("Read C:/Users/dev/project/file.rs"));
        assert!(has_local_leak("Loaded /home/me/test.sb3"));
        assert!(has_local_leak("Missing game.rbxl fixture"));
        assert!(has_local_leak("Check dump.bin offset 0x10"));
        assert!(!has_local_leak("Fix runtime/ee.luau GS_CSR bit 14 default"));
        assert!(!has_local_leak("Add standalone runtime/sif_rpc.luau with tests/sif_rpc.rs"));
    }
}
