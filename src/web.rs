use super::*;
use std::io::Read;
use tiny_http::{Header, Method, Request, Response};

pub fn import(c: &Config, file: &Path) -> Result<()> {
    ensure!(
        !c.db().try_exists()?,
        "refusing to replace an existing queue"
    );
    let snapshot: V = serde_json::from_slice(&fs::read(file)?)?;
    let legacy = Path::new(snapshot["archive"].as_str().context("missing archive")?);
    let mut db = c.read()?;
    db.next = serde_json::from_value(snapshot["next"].clone())?;
    fs::create_dir_all(c.state.join("archive"))?;
    let candidates = regex::Regex::new(r"(?i)\b[a-f0-9]{7,40}\b")?;
    for o in snapshot["orders"].as_array().context("missing orders")? {
        ensure!(
            o["reports"].is_array()
                && o["id"].is_string()
                && o["title"].is_string()
                && o["active"] != true,
            "finish active work first"
        );
        let mut order = o.clone();
        let obj = order.as_object_mut().unwrap();
        obj.remove("retry");
        let transfer = obj.remove("transfer");
        let mut item = Item {
            order,
            ..Default::default()
        };
        if let Some(t) = transfer {
            item.source = t["source"].as_str().context("source")?.into();
            item.files = serde_json::from_value(t["files"].clone())?;
            item.patch = t["patch"].as_str().unwrap_or_default().into();
            item.adapted = !item.patch.is_empty();
            if item.patch.is_empty() {
                item.patch = git::archive(legacy, &item.source)?["diff"]
                    .as_str()
                    .context("missing patch")?
                    .into();
            }
            item.evidence = item.order["brief"].to_string();
            match t["status"].as_str() {
                Some("applied") => {
                    item.commit = t["commit"].as_str().context("missing commit")?.into();
                    item.stage = Stage::Applied;
                }
                Some("ready" | "blocked") => {
                    item.stage = Stage::Checking;
                }
                _ => anyhow::bail!("finish active transfers first"),
            }
        }

        for id in candidates.find_iter(&json!([o["reports"], o["commits"]]).to_string()) {
            let file = c
                .state
                .join("archive")
                .join(format!("{}.json", id.as_str()));
            if !file.exists()
                && let Ok(patch) = git::archive(legacy, id.as_str())
            {
                fs::write(file, serde_json::to_vec(&patch)?)?;
            }
        }
        // An archived fix outside the transfer policy must earn a new review.
        // The migration may explicitly request a fresh, scoped investigation.
        if let Some(evidence) = snapshot["reinvestigate"].get(item.id()).and_then(V::as_str) {
            ensure!(
                item.stage == Stage::Archived && !evidence.is_empty(),
                "only untransferred findings may be reopened"
            );
            item.evidence = evidence.to_owned();
            item.stage = Stage::Queued;
            item.order["failed"] = false.into();
            item.order["reason"] = "".into();
        }
        db.items.push(item);
    }
    c.save(&db)?;
    println!("{}", json!({"imported":db.items.len(),"next":db.next}));
    Ok(())
}

fn live_actor<'a>(stage: &str, model: &'a str) -> &'a str {
    if !model.is_empty() {
        return model;
    }
    match stage {
        "review" => agents::GEMINI,
        "planning" => agents::GEMINI,
        "publishing" | "merge" | "merging" => "GitHub",
        _ => "Stoke",
    }
}

pub fn activity(c: &Config, db: &Db) -> V {
    let active: Vec<_> = db
        .active
        .iter()
        .chain(db.scouting.iter())
        .cloned()
        .map(|mut a| {
            if let Some(id) = db
                .items
                .iter()
                .find(|i| a["id"] == i.id())
                .and_then(|i| i.order.get("threadId"))
            {
                a["threadId"] = id.clone();
            }
            let stage = a["stage"].as_str().unwrap_or_default().to_owned();
            let model = a["model"].as_str().unwrap_or_default().to_owned();
            a["actor"] = live_actor(&stage, &model).into();
            a
        })
        .collect();
    let queued: Vec<_> = engine::queue(db, false, Utc::now())
        .into_iter()
        .map(|idx| &db.items[idx])
        .map(|i| {
            let mut v = json!({"id":i.id(),"title":i.title()});
            if let Some(report) = i.order.get("report") {
                v["report"] = report.clone()
            }
            v
        })
        .collect();
    let state = if c.state.join("drain").exists() {
        "draining"
    } else if Work::load(c).map_or(true, |w| w.paused) && active.is_empty() {
        "paused"
    } else if !active.is_empty() {
        "running"
    } else {
        "idle"
    };
    let pending = db
        .items
        .iter()
        .filter(|i| {
            matches!(i.stage, Stage::Ready | Stage::Blocked)
                && db.active_for(i.id()).is_none()
                && board::waiting_for(db, i).is_empty()
        })
        .count();
    let mut v = json!({"main":db.main,"probe":db.probe,"engine":"stoke","version":env!("CARGO_PKG_VERSION"),"state":state,"updated":Utc::now(),"workers":c.workers,"active":active,"queued":queued,
    "pending":pending,
    "discovery":{"minutes":c.minutes,"next":db.next},"scans":db.scans});
    if let Some(roadmap) = wave::summary(db) {
        v["roadmap"] = roadmap;
    }
    if db.cooling_down(Utc::now()) {
        v["cooldown"] = json!(db.execution_cooldown);
        v["error"] = "T3 missed multiple results. New runs will resume automatically after a short pause.".into();
    } else if !db.discovery_error.is_empty() {
        v["cooldown"] = json!(db.next);
        v["error"] = db.discovery_error.clone().into()
    }
    v
}

fn token(secret: &str, i: &Item, action: &str) -> String {
    digest(
        &json!([
            action,
            i.id(),
            i.revision,
            i.focus,
            i.source,
            i.base,
            digest(&i.patch),
            i.resolution.as_ref().map(|r| [
                digest(&r.local),
                digest(&r.combined),
                digest(&r.delta)
            ]),
            secret
        ])
        .to_string(),
    )
}

fn view(c: &Config, db: &Db, i: &Item, secret: &str, base: &str) -> V {
    let mut o = i.order.clone();
    if o.get("attachments")
        .and_then(V::as_array)
        .is_none_or(Vec::is_empty)
        && let Some(file) = o["preview"]["file"].as_str()
        && let Some((kind, mime, _)) = safe_media_file(file)
    {
        let mut entry = json!({ "file": file, "kind": kind, "mime": mime });
        if let Some(caption) = o["preview"]["caption"].as_str() {
            entry["caption"] = caption.into();
        }
        o["attachments"] = json!([entry]);
    }
    let active = db.active_for(i.id());
    let waiting = board::waiting_for(db, i);
    board::annotate(i, active, &waiting, &mut o);
    if let Some(a) = active {
        let stage = a["stage"].as_str().unwrap_or_default();
        let model = a["model"].as_str().unwrap_or_default();
        let mut live = json!({
            "stage": stage,
            "actor": live_actor(stage, model),
        });
        if let Some(started) = a["startedAt"].as_str() {
            live["startedAt"] = started.into();
        }
        o["live"] = live;
    } else if i.stage == Stage::Ready
        && c.auto_merge
        && i.publish_to == c.auto_pr
        && i.order["pullRequest"]["status"] != "blocked"
    {
        o["live"] = json!({
            "stage": if publish::busy(c, i) { "publishing" } else { "merging" },
            "actor": "GitHub",
        });
    }
    if !waiting.is_empty() && !matches!(i.stage, Stage::Applied | Stage::Archived | Stage::Clear) {
        let names = waiting
            .iter()
            .map(|id| {
                db.items
                    .iter()
                    .find(|x| x.id() == *id)
                    .map_or(*id, |x| x.title())
            })
            .collect::<Vec<_>>();
        let mut description = if names.len() == 1 {
            format!("Waiting for “{}” to land on {}.", names[0], c.branch)
        } else {
            format!(
                "Waiting for these cards to land on {}\n• {}",
                c.branch,
                names.join("\n• ")
            )
        };
        let detail = o["description"].as_str().unwrap_or(&i.evidence);
        if !detail.is_empty() && Some(detail) != i.order["report"]["evidence"].as_str() {
            description.push_str("\n\n");
            description.push_str(detail);
        }
        o["description"] = description.into();
        o["waitingFor"] = json!(waiting);
        return o;
    }
    if !i.acceptance.is_empty() {
        o["acceptance"] = json!(i.acceptance);
    }
    if i.check_input_at.is_some() && active.is_none() {
        o["waitingForInput"] = json!(true);
        return o;
    }
    if i.stage == Stage::Clear {
        o["clear"] = json!(true);
    }
    if matches!(i.stage, Stage::Archived | Stage::Clear)
        || (i.stage == Stage::Queued && i.patch.is_empty() && i.attempts == 0)
    {
        return o;
    }
    let mut t = json!({"source":i.source,"files":i.files,"target":c.name,"branch":c.branch,"adapted":i.adapted});
    if !i.patch.is_empty() {
        t["patch"] = i.patch.clone().into();
    }
    match i.stage {
        Stage::Applied => {
            t["status"] = "applied".into();
            t["commit"] = i.commit.clone().into();
        }
        Stage::Apply => {
            t["status"] = "testing".into();
            t["message"] = if active.is_some() {
                "Retesting before the local commit."
            } else {
                "Your Apply request is queued."
            }
            .into();
        }
        Stage::Ready if c.auto_merge => {
            let message = if i.publish_to != c.auto_pr {
                "This older proposal is local only. It needs a new GitHub review."
            } else if let Some(msg) = i.order["pullRequest"]["message"].as_str() {
                msg
            } else if publish::pending(c, i) {
                "Waiting for GitHub checks and merge requirements."
            } else {
                "Waiting for GitHub verification and merge."
            };
            t["message"] = message.into();
            t["status"] =
                if i.order["pullRequest"]["status"] == "blocked" || i.publish_to != c.auto_pr {
                    t["dismiss"] = token(secret, i, "dismiss").into();
                    "blocked"
                } else {
                    "testing"
                }
                .into();
        }
        Stage::Ready if active.is_some() || publish::busy(c, i) => {
            o["pullRequest"] = json!({"status":"publishing"});
            t["status"] = "testing".into();
        }
        Stage::Ready if i.scope_verified() && i.base == base && !base.is_empty() => {
            if i.policy()
                .and_then(|p| git::can_land(&c.repo, &i.files, &i.patch, &p, i.resolution.as_ref()))
                .unwrap_or(false)
            {
                t["status"] = "ready".into();
                t["token"] = token(secret, i, "apply").into();
                t["dismiss"] = token(secret, i, "dismiss").into();
                if i.resolution.is_some() {
                    t["message"]="Conflict resolved and tested with local edits. Apply commits only the original fix and preserves the local work as unstaged changes.".into();
                }
            } else {
                t["status"] = "blocked".into();
                t["dismiss"] = token(secret, i, "dismiss").into();
                t["message"]="Local changes overlap this patch or affect the index. Stoke will recheck automatically when the files change.".into();
            }
        }
        Stage::Blocked if active.is_none() => {
            t["status"] = "blocked".into();
            t["message"] = format!(
                "{} Check Agent reports before retrying.",
                i.failure.chars().take(240).collect::<String>()
            )
            .into();
            t["retry"] = token(secret, i, "retry-recovery").into();
            t["dismiss"] = token(secret, i, "dismiss").into();
        }
        _ => {
            t["status"] = "recovering".into();
            t["message"] = if Work::load(c).map_or(true, |w| w.paused) && active.is_none() {
                "Paused. Resume Stoke to continue verification.".to_string()
            } else if base.is_empty() {
                format!("Waiting for the {} branch.", c.branch)
            } else {
                match active.and_then(|a| a["stage"].as_str()) {
                    Some("investigating benchmark") => "Investigating the failed benchmark.".into(),
                    Some("testing") => "Testing in an isolated copy.".into(),
                    Some("review") => "Independent review in progress.".into(),
                    Some("resolving") => {
                        "Reconciling the fix with local edits in an isolated copy.".into()
                    }
                    Some("repair") => format!("Repair attempt {} of 2.", i.attempts.max(1)),
                    Some("reconnecting") => {
                        "Reconnecting to the existing T3 task automatically.".into()
                    }
                    Some("execute") => "Working on the requested task.".into(),
                    Some("selecting checks") => {
                        "Checking whether the project can verify this task.".into()
                    }
                    _ if i.stage == Stage::Checking => {
                        "Queued to retest the patch on the current branch.".into()
                    }
                    _ if i.pending.is_some() => "Waiting to resume the existing thread.".into(),
                    _ if i.stage == Stage::Queued => "Queued to retry the task.".into(),
                    _ => "Waiting for a new review.".into(),
                }
            }
            .into();
        }
    }
    o["transfer"] = t;
    o
}

// A malformed repair response can leave the previous rejected patch on
// disk. Keep the reviewer's feedback attached to that patch until replaced.
fn retry_stage(item: &mut Item) -> Stage {
    if let Some(saved) = &mut item.report_checkpoint {
        saved.attempts = 0;
        return Stage::Queued;
    }
    if item.reconciling.is_some() || item.pending.is_some() || item.patch.is_empty() {
        return Stage::Queued;
    }
    if !item.order["adoptedCommits"].is_array()
        && let Some(reason) = item.order["reports"].as_array().and_then(|reports| {
            reports
                .iter()
                .rev()
                .take_while(|r| !matches!(r["skill"].as_str(), Some("execute" | "review")))
                .filter(|r| r["skill"] == "check")
                .filter_map(|r| r["summary"].as_str())
                .find(|s| s.starts_with("Independent review rejected the fix:"))
        })
    {
        item.failure = reason.to_owned();
        return Stage::Queued;
    }
    Stage::Checking
}

fn action(c: &Config, d: &Shared, secret: &str, id: &str, op: &str, raw: &str) -> Result<()> {
    let mut db = d.lock().unwrap();
    ensure!(!c.state.join("drain").exists(), "draining");
    ensure!(db.active_for(id).is_none(), "Task already running");
    ensure!(
        op == "dismiss"
            || db
                .items
                .iter()
                .find(|i| i.id() == id)
                .is_some_and(|i| board::waiting_for(&db, i).is_empty()),
        "Waiting for prerequisites to land"
    );
    let idx = db
        .items
        .iter()
        .position(|i| i.id() == id)
        .context("unknown task")?;
    ensure!(
        raw.len() == 64 && raw == token(secret, &db.items[idx], op),
        "stale approval"
    );
    let old_items = db.items.clone();
    let item = &mut db.items[idx];
    let mut dismissed_id: Option<String> = None;
    match (op, &item.stage) {
        ("apply", Stage::Ready) => {
            ensure!(
                !c.auto_merge,
                "Local Apply is disabled for GitHub merge projects"
            );
            ensure!(item.scope_verified(), "The task needs a new review");
            ensure!(!publish::busy(c, item), "Publishing this fix");
            ensure!(
                git::head(&c.repo, &c.branch)? == item.base
                    && git::can_land(
                        &c.repo,
                        &item.files,
                        &item.patch,
                        &c.policy_for(item)?,
                        item.resolution.as_ref()
                    )?,
                "target changed"
            );
            item.apply_tip = None;
            item.stage = Stage::Apply;
        }
        ("retry-recovery", Stage::Blocked) => {
            if item.order["scopeBlocked"] == true {
                item.restart_scope();
            }
            item.attempts = 0;
            item.stage = retry_stage(item);
        }
        ("dismiss", Stage::Blocked | Stage::Ready) => {
            ensure!(!publish::busy(c, item), "Publishing this fix");
            ensure!(
                !item.order["pullRequest"].is_object()
                    || item.order["pullRequest"]["status"] == "blocked",
                "Pull request is still active"
            );
            dismissed_id = Some(item.id().to_owned());
            item.stage = Stage::Archived;
            item.pending = None;
            item.reconciling = None;
            item.resolution = None;
            item.check_input_at = None;
            item.order["dismissed"] = true.into();
            item.order["reason"] = "Dismissed from review.".into();
            item.report("dismiss", "Stoke", "Dismissed from review.");
        }
        _ => anyhow::bail!("unavailable"),
    }
    item.revision += 1;
    if let Some(dismissed) = dismissed_id {
        for other in &mut db.items {
            if let Some(deps) = other.order["dependsOn"].as_array_mut() {
                deps.retain(|v| v.as_str() != Some(dismissed.as_str()));
            }
        }
    }
    if let Err(e) = c.save(&db) {
        db.items = old_items;
        return Err(e);
    }
    Ok(())
}
const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_VIDEO_BYTES: u64 = 25 * 1024 * 1024;
const MAX_ATTACHMENTS: usize = 4;

fn media_info(ext: &str) -> Option<(&'static str, &'static str, u64)> {
    match ext {
        "png" => Some(("image", "image/png", MAX_IMAGE_BYTES)),
        "jpg" | "jpeg" => Some(("image", "image/jpeg", MAX_IMAGE_BYTES)),
        "webp" => Some(("image", "image/webp", MAX_IMAGE_BYTES)),
        "gif" => Some(("image", "image/gif", MAX_IMAGE_BYTES)),
        "svg" => Some(("image", "image/svg+xml", MAX_IMAGE_BYTES)),
        "mp4" => Some(("video", "video/mp4", MAX_VIDEO_BYTES)),
        "webm" => Some(("video", "video/webm", MAX_VIDEO_BYTES)),
        _ => None,
    }
}

fn safe_media_file(file: &str) -> Option<(&'static str, &'static str, u64)> {
    if file.is_empty()
        || file.len() > 160
        || file.starts_with('.')
        || file.contains("..")
        || !file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    let (_, ext) = file.rsplit_once('.')?;
    media_info(&ext.to_ascii_lowercase())
}

fn valid_media_bytes(ext: &str, bytes: &[u8]) -> bool {
    let Some((_, _, max_bytes)) = media_info(ext) else {
        return false;
    };
    if bytes.is_empty() || bytes.len() as u64 > max_bytes {
        return false;
    }
    match ext {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" | "jpeg" => {
            bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF
        }
        "webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        "gif" => bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")),
        "mp4" => bytes.len() >= 12 && &bytes[4..8] == b"ftyp",
        "webm" => bytes.len() >= 4 && bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]),
        "svg" => {
            let Ok(text) = std::str::from_utf8(bytes) else {
                return false;
            };
            let lower = text.to_ascii_lowercase();
            if !lower.contains("<svg") {
                return false;
            }
            for banned in [
                "<script",
                "javascript:",
                "<foreignobject",
                "<iframe",
                "<embed",
                "<object",
                "data:text/html",
            ] {
                if lower.contains(banned) {
                    return false;
                }
            }
            !regex::Regex::new(r"(?i)[\s/]on[a-z]+\s*=")
                .unwrap()
                .is_match(text)
        }
        _ => false,
    }
}

fn read_caption(path: &Path) -> Option<String> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file() && m.len() <= 2048)
        .and_then(|_| fs::read_to_string(path).ok())
        .map(|raw| {
            raw.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(200)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
}

fn collect_from_dir(media_dir: &Path, legacy: bool) -> Vec<(String, String, &'static str, &'static str, Vec<u8>, Option<String>)> {
    let Ok(dir_meta) = fs::symlink_metadata(media_dir) else {
        return Vec::new();
    };
    if !dir_meta.file_type().is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(media_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    names.sort();

    let mut out = Vec::new();
    for name in names {
        if out.len() >= MAX_ATTACHMENTS {
            break;
        }
        let Some((stem, raw_ext)) = name.rsplit_once('.') else {
            continue;
        };
        let ext = raw_ext.to_ascii_lowercase();
        let Some((kind, mime, max_bytes)) = media_info(&ext) else {
            continue;
        };
        if legacy && stem != "preview" {
            continue;
        }
        let path = media_dir.join(&name);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > max_bytes {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if !valid_media_bytes(&ext, &bytes) {
            continue;
        }
        let caption = read_caption(&media_dir.join(format!("{stem}.txt")))
            .or_else(|| legacy.then(|| read_caption(&media_dir.join("caption.txt"))).flatten());
        out.push((name, ext, kind, mime, bytes, caption));
    }
    out
}

pub(crate) fn collect_attachments(c: &Config, item: &mut Item, dir: &Path) {
    let mut collected = collect_from_dir(&dir.join(".stoke-attachments"), false);
    if collected.is_empty() {
        collected = collect_from_dir(&dir.join(".stoke-preview"), true);
    }
    if collected.is_empty() {
        return;
    }
    let dest_dir = c.state.join("media");
    if fs::create_dir_all(&dest_dir).is_err() {
        return;
    }
    let safe_id: String = item
        .id()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '-'
            }
        })
        .take(80)
        .collect();

    let mut old_files: Vec<String> = item.order["attachments"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v["file"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if let Some(old_preview) = item.order["preview"]["file"].as_str() {
        old_files.push(old_preview.to_owned());
    }

    let mut entries = Vec::new();
    let mut new_files = Vec::new();
    for (idx, (orig_name, ext, kind, mime, bytes, caption)) in collected.into_iter().enumerate() {
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let filename = format!("{safe_id}-{idx}-{}.{}", &hash[..10], ext);
        if fs::write(dest_dir.join(&filename), &bytes).is_err() {
            continue;
        }
        let mut entry = json!({
            "file": filename,
            "kind": kind,
            "mime": mime,
            "name": orig_name,
        });
        if let Some(caption) = caption {
            entry["caption"] = caption.into();
        }
        new_files.push(filename);
        entries.push(entry);
    }
    if entries.is_empty() {
        return;
    }
    for old in old_files {
        if !new_files.iter().any(|f| f == &old) && safe_media_file(&old).is_some() {
            let _ = fs::remove_file(dest_dir.join(&old));
            let _ = fs::remove_file(c.state.join("previews").join(&old));
        }
    }
    item.order["attachments"] = json!(entries);
    if let Some(map) = item.order.as_object_mut() {
        map.remove("preview");
    }
}

fn parse_byte_range(header: &str, total: usize) -> Option<(usize, usize)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || total == 0 {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    if start_s.is_empty() {
        let suffix: usize = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        Some((start, total - 1))
    } else {
        let start: usize = start_s.parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if end_s.is_empty() {
            total - 1
        } else {
            end_s.parse::<usize>().ok()?.min(total - 1)
        };
        (start <= end).then_some((start, end))
    }
}

fn serve_media(req: Request, c: &Config, file: &str) -> Result<()> {
    let Some((_, mime, max_bytes)) = safe_media_file(file) else {
        return respond(req, 404, V::Null);
    };
    let primary = c.state.join("media").join(file);
    let legacy = c.state.join("previews").join(file);
    let path = if fs::symlink_metadata(&primary).is_ok() {
        primary
    } else {
        legacy
    };
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return respond(req, 404, V::Null);
    };
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return respond(req, 404, V::Null);
    }
    let Ok(bytes) = fs::read(&path) else {
        return respond(req, 404, V::Null);
    };
    let total = bytes.len();
    let range_hdr = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.as_str().to_owned());

    let mut response = if let Some(hdr) = range_hdr {
        if let Some((start, end)) = parse_byte_range(&hdr, total) {
            let mut r = Response::from_data(bytes[start..=end].to_vec()).with_status_code(206);
            r.add_header(
                Header::from_bytes("Content-Range", format!("bytes {start}-{end}/{total}"))
                    .unwrap(),
            );
            r
        } else {
            let mut r = Response::from_data(Vec::new()).with_status_code(416);
            r.add_header(Header::from_bytes("Content-Range", format!("bytes */{total}")).unwrap());
            req.respond(r)?;
            return Ok(());
        }
    } else {
        Response::from_data(bytes).with_status_code(200)
    };
    for (k, v) in [
        ("Content-Type", mime),
        ("Accept-Ranges", "bytes"),
        ("Cache-Control", "public, max-age=86400, immutable"),
        ("X-Content-Type-Options", "nosniff"),
        ("Access-Control-Allow-Origin", "t3code://app"),
        ("Cross-Origin-Resource-Policy", "cross-origin"),
    ] {
        response.add_header(Header::from_bytes(k, v).unwrap());
    }
    if mime == "image/svg+xml" {
        response.add_header(
            Header::from_bytes(
                "Content-Security-Policy",
                "default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; sandbox",
            )
            .unwrap(),
        );
    }
    req.respond(response)?;
    Ok(())
}

pub(crate) fn respond(req: Request, code: u16, data: V) -> Result<()> {
    let mut response = Response::from_string(data.to_string()).with_status_code(code);
    for (k, v) in [
        ("Cache-Control", "no-store"),
        ("Content-Type", "application/json; charset=utf-8"),
        ("Access-Control-Allow-Origin", "t3code://app"),
    ] {
        response.add_header(Header::from_bytes(k, v).unwrap());
    }
    req.respond(response)?;
    Ok(())
}
pub fn allowed(req: &Request, port: u16) -> bool {
    let host = format!("127.0.0.1:{port}");
    let local = format!("localhost:{port}");
    req.headers().iter().any(|h| {
        h.field.equiv("Host") && [host.as_str(), local.as_str()].contains(&h.value.as_str())
    }) && req
        .headers()
        .iter()
        .all(|h| !h.field.equiv("Origin") || h.value == "t3code://app")
}
pub fn handle(mut req: Request, c: &Config, d: &Shared, secret: &str) -> Result<()> {
    if !allowed(&req, c.port) {
        return respond(req, 403, V::Null);
    }
    let path = req.url().to_owned();
    let parts: Vec<_> = path.split('/').collect();
    let (code, body) = match (req.method().clone(), parts.as_slice()) {
        (Method::Get, ["", "api", "history", "activity"]) => {
            let mut body = activity(c, &d.lock().unwrap());
            body["settings"] = Work::load(c)?.public(c, secret);
            (200, body)
        }
        (Method::Post, ["", "api", "history", "board"]) => {
            let mut raw = Vec::new();
            req.as_reader().take(65537).read_to_end(&mut raw)?;
            if raw.len() > 65536 {
                return respond(req, 413, json!({"error":"Card too large"}));
            }
            match board::change(c, d, secret, &raw) {
                Ok(receipt) => (200, receipt),
                Err(err) => (409, json!({"error":err.to_string()})),
            }
        }
        (Method::Post, ["", "api", "history", "settings"]) => {
            let mut raw = Vec::new();
            req.as_reader().take(16385).read_to_end(&mut raw)?;
            if raw.len() <= 16384
                && let Ok(change) = serde_json::from_slice(&raw)
                && Work::update(c, Some((change, secret)), None).is_ok()
            {
                (200, Work::load(c)?.public(c, secret))
            } else {
                (
                    409,
                    json!({"error":"Refresh project settings and try again."}),
                )
            }
        }
        (Method::Get, ["", "api", "history"]) => {
            let base = git::head(&c.repo, &c.branch).unwrap_or_default();
            let db = {
                let mut db = d.lock().unwrap();
                // Agents can add cards while the execution worker is waiting for T3.
                if reports::collect(c, &mut db)? {
                    c.save(&db)?;
                }
                db.clone()
            };
            let positions = board::positions(&db);
            (
                200,
                V::Array(
                    db.items
                        .iter()
                        .enumerate()
                        .map(|(idx, i)| {
                            let mut order = view(c, &db, i, secret, &base);
                            if let Some(pos) = positions[idx] {
                                order["queuePosition"] = pos.into();
                            }
                            order
                        })
                        .collect(),
                ),
            )
        }
        (Method::Get, ["", "api", "history", "media" | "preview", file]) => {
            return serve_media(req, c, file);
        }
        (Method::Get, ["", "api", "history", "commit", sha])
            if (7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            match fs::read(c.state.join("archive").join(format!("{sha}.json"))) {
                Ok(bytes) => (200, serde_json::from_slice(&bytes)?),
                Err(_) => (404, V::Null),
            }
        }
        (Method::Post, ["", "api", "history", id, op]) => {
            let mut raw = String::new();
            if req.body_length() == Some(64)
                && req.as_reader().take(65).read_to_string(&mut raw).is_ok()
                && action(c, d, secret, id, op, &raw).is_ok()
            {
                (202, json!({"status":"queued"}))
            } else {
                (
                    409,
                    json!({"error":"Refresh the Inbox and review the current fix."}),
                )
            }
        }
        _ => (404, V::Null),
    };
    respond(req, code, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retries_repair_the_rejected_candidate_only_until_it_is_replaced() {
        let mut item = Item::new("id", "test", String::new());
        item.patch = "old".into();
        let rejection = "Independent review rejected the fix: a skipped loop passes the test";
        item.report("execute", "worker", "first proposal");
        item.report("check", "Stoke", rejection);
        item.report(
            "check",
            "Stoke",
            "Missing or invalid verification in provider reply",
        );
        assert_eq!(retry_stage(&mut item), Stage::Queued);
        assert_eq!(item.failure, rejection);
        item.order["adoptedCommits"] = json!(["commit"]);
        assert_eq!(retry_stage(&mut item), Stage::Checking);
        item.order.as_object_mut().unwrap().remove("adoptedCommits");
        item.patch = "new".into();
        item.report("execute", "worker", "second proposal");
        assert_eq!(retry_stage(&mut item), Stage::Checking);
    }

    #[test]
    fn recovering_parent_waits_without_review_or_backlog_actions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let c: Config = serde_json::from_value(json!({
            "repo":root.path(),"state":root.path(),"name":"demo","repository":"demo",
            "port":3939,"branch":"main","minutes":30
        }))?;
        let mut db = c.read()?;
        let mut parent = Item::new("optimization", "Optimization", "Speed up loops".into());
        parent.stage = Stage::Blocked;
        parent.patch = "saved patch".into();
        let retry = token("secret", &parent, "retry-recovery");
        let mut child = Item::new("benchmark", "Verify loop workload", String::new());
        child.order["report"] = json!({"unblocks":{"id":parent.id(),"revision":parent.revision}});
        db.items = vec![parent, child];
        let card = view(&c, &db, &db.items[0], "secret", "tip");
        assert_eq!(card["boardStage"], "backlog");
        assert_eq!(card["waitingFor"], json!(["benchmark"]));
        assert_eq!(
            card["description"],
            "Waiting for “Verify loop workload” to land on main.\n\nSpeed up loops"
        );
        assert!(card["workStatus"].is_null() && card["transfer"].is_null());
        assert!(card["backlog"].is_null() && card["manualCard"].is_null());
        assert_eq!(activity(&c, &db)["pending"], 0);
        assert_eq!(board::positions(&db), vec![None, Some(1)]);
        let shared = Arc::new(Mutex::new(db));
        let err = action(
            &c,
            &shared,
            "secret",
            "optimization",
            "retry-recovery",
            &retry,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Waiting for prerequisites"));
        Ok(())
    }

    #[test]
    fn unmet_dependencies_are_backlog_not_failed_transfers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let c: Config = serde_json::from_value(json!({
            "repo":root.path(),"state":root.path(),"name":"demo","repository":"demo",
            "port":3939,"branch":"main","minutes":30
        }))?;
        let mut db = c.read()?;
        db.items
            .push(Item::new("rust", "Rust frontend", String::new()));
        db.items.push(Item::new("sdk", "Roblox SDK", String::new()));
        let mut item = Item::new("bindings", "Bindings", "Build bindings".into());
        item.order["report"] = json!({"evidence":"Build bindings"});
        item.order["dependsOn"] = json!(["rust", "sdk"]);
        let card = view(&c, &db, &item, "secret", "tip");
        assert_eq!(card["boardStage"], "backlog");
        assert_eq!(card["waitingFor"], json!(["rust", "sdk"]));
        assert_eq!(
            card["description"],
            "Waiting for these cards to land on main\n• Rust frontend\n• Roblox SDK"
        );
        assert!(card["workStatus"].is_null() && card["transfer"].is_null());
        db.set_active(json!({"id":"sdk", "stage":"reconnecting"}));
        let sdk = view(&c, &db, &db.items[1], "secret", "tip");
        assert_eq!(sdk["workStatus"], "reconnecting");
        assert_eq!(sdk["boardStage"], "working");
        Ok(())
    }

    #[test]
    fn an_approval_is_specific_to_one_action_and_one_version() {
        let mut i = Item::new("order", "title", "evidence".into());
        i.patch = "original".into();
        i.base = "branch tip".into();
        let approval = token("secret", &i, "apply");
        assert_ne!(approval, token("secret", &i, "retry-recovery"));
        assert_ne!(approval, token("new session", &i, "apply"));
        i.patch = "changed".into();
        assert_ne!(approval, token("secret", &i, "apply"));
        i.patch = "original".into();
        i.base = "new tip".into();
        assert_ne!(approval, token("secret", &i, "apply"));
        i.base = "branch tip".into();
        i.resolution = Some(Resolution::default());
        let resolved = token("secret", &i, "apply");
        assert_ne!(approval, resolved);
        i.resolution.as_mut().unwrap().delta = "edited".into();
        assert_ne!(resolved, token("secret", &i, "apply"));
        i.resolution = None;
        i.revision += 1;
        assert_ne!(approval, token("secret", &i, "apply"));
    }
    #[test]
    fn two_workers_and_scout_keep_distinct_activity_and_approvals() -> Result<()> {
        let root = tempfile::tempdir()?;
        let c: Config = serde_json::from_value(json!({
            "repo":root.path(),"state":root.path(),"name":"demo","repository":"demo",
            "port":3939,"branch":"main","minutes":30,"workers":2
        }))?;
        let mut db = c.read()?;
        let mut first = Item::new("first", "First", String::new());
        first.order["threadId"] = "thread-a".into();
        let mut second = Item::new("second", "Second", String::new());
        second.order["threadId"] = "thread-b".into();
        second.stage = Stage::Blocked;
        let approval = token("secret", &second, "retry-recovery");
        db.items = vec![second, first, Item::new("next", "Next", String::new())];
        db.set_active(json!({"id":"first","title":"First","stage":"review","model":"a"}));
        db.set_active(
            json!({"id":"second","title":"Second","stage":"investigating benchmark","model":"b"}),
        );
        db.scouting = Some(json!({"id":"schedule","stage":"schedule","title":"Scan","model":"c"}));

        let status = activity(&c, &db);
        assert_eq!(status["workers"], 2);
        let jobs = status["active"].as_array().unwrap();
        assert_eq!(jobs.len(), 3);
        let task = |id: &str| jobs.iter().find(|a| a["id"] == id).unwrap();
        assert_eq!(task("first")["threadId"], "thread-a");
        assert_eq!(task("second")["threadId"], "thread-b");
        assert_eq!(task("schedule")["stage"], "schedule");
        assert_eq!(status["queued"], json!([{"id":"next","title":"Next"}]));
        assert_eq!(status["pending"], 0);
        let diagnosis = view(&c, &db, &db.items[0], "secret", "base");
        assert_eq!(diagnosis["boardStage"], "working");
        assert!(diagnosis["transfer"].get("retry").is_none());
        assert_eq!(
            view(&c, &db, &db.items[1], "secret", "base")["workStatus"],
            "review"
        );

        let shared = Arc::new(Mutex::new(db));
        let retry = || action(&c, &shared, "secret", "second", "retry-recovery", &approval);
        assert!(retry().is_err());
        shared.lock().unwrap().finish("second");
        retry()?;
        assert!(c.read()?.active_for("first").is_some());
        Ok(())
    }

    #[test]
    fn retry_does_not_authorize_apply_and_survives_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let c = Config {
            name: "Kiln".into(),
            repository: "org/kiln".into(),
            state: root.path().to_owned(),
            repo: root.path().join("repo"),
            branch: "main".into(),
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
            available: settings::defaults(),
        };
        let mut db = c.read()?;
        let mut i = Item::new("order", "title", "evidence".into());
        i.stage = Stage::Blocked;
        i.failure = "rejected".into();
        i.attempts = 3;
        let retry = token("secret", &i, "retry-recovery");
        let v = view(&c, &db, &i, "secret", "tip");
        assert!(v["transfer"].get("token").is_none());
        db.items.push(i);
        let shared = Arc::new(Mutex::new(db));
        assert!(action(&c, &shared, "secret", "order", "apply", &retry).is_err());
        action(&c, &shared, "secret", "order", "retry-recovery", &retry)?;
        assert!(action(&c, &shared, "secret", "order", "retry-recovery", &retry).is_err());
        let db = c.read()?;
        assert_eq!(db.items[0].stage, Stage::Queued);
        assert_eq!(db.items[0].attempts, 0);

        // Retrying a scope-blocked wave card must preserve its planned acceptance criteria.
        let mut wave_card = Item::new("wave-1", "Playtest", "ev".into());
        wave_card.stage = Stage::Blocked;
        wave_card.order["scopeBlocked"] = true.into();
        wave_card.order["wave"] = json!({"milestone": 3, "scope": ["docs/evidence.md"]});
        wave_card.acceptance = vec!["Record real Studio run.".into()];
        let wave_retry = token("secret", &wave_card, "retry-recovery");
        shared.lock().unwrap().items.push(wave_card);
        action(&c, &shared, "secret", "wave-1", "retry-recovery", &wave_retry)?;
        let db = c.read()?;
        let retried = db.items.iter().find(|x| x.id() == "wave-1").unwrap();
        assert_eq!(retried.stage, Stage::Queued);
        assert_eq!(retried.acceptance, vec!["Record real Studio run."]);
        Ok(())
    }

    #[test]
    fn dismiss_archives_blocked_card_and_unblocks_dependents() -> Result<()> {
        let root = tempfile::tempdir()?;
        let c = Config {
            name: "PS2lift".into(),
            repository: "3xjn/ps2lift".into(),
            state: root.path().to_owned(),
            repo: root.path().join("repo"),
            branch: "main".into(),
            port: 3940,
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
            available: settings::defaults(),
        };
        let mut db = c.read()?;
        let mut blocked = Item::new("scan-stale", "Old COP1 scan", "evidence".into());
        blocked.stage = Stage::Blocked;
        blocked.failure = "Independent review rejected the fix".into();
        let mut dependent = Item::new("report-next", "Follow up", "evidence".into());
        dependent.order["dependsOn"] = json!(["scan-stale"]);
        let v = view(&c, &db, &blocked, "secret", "tip");
        let dismiss = v["transfer"]["dismiss"]
            .as_str()
            .context("missing dismiss token")?
            .to_owned();
        let retry = v["transfer"]["retry"]
            .as_str()
            .context("missing retry token")?
            .to_owned();
        db.items.push(blocked);
        db.items.push(dependent);
        let shared = Arc::new(Mutex::new(db));
        // Wrong action token is rejected.
        assert!(action(&c, &shared, "secret", "scan-stale", "dismiss", &retry).is_err());
        action(&c, &shared, "secret", "scan-stale", "dismiss", &dismiss)?;
        // Token cannot be replayed after archiving.
        assert!(action(&c, &shared, "secret", "scan-stale", "dismiss", &dismiss).is_err());
        let saved = c.read()?;
        assert_eq!(saved.items[0].stage, Stage::Archived);
        assert_eq!(saved.items[0].order["dismissed"], true);
        assert_eq!(saved.items[1].order["dependsOn"], json!([]));
        Ok(())
    }

    #[test]
    fn media_attachment_collection_validates_images_videos_svg_and_traversal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let c: Config = serde_json::from_value(json!({
            "repo":root.path(),"state":root.path(),"name":"demo","repository":"demo",
            "port":3939,"branch":"main","minutes":30
        }))?;
        let mut item = Item::new("report-abc123", "Render textured quad", String::new());

        // Safe filename checks
        assert_eq!(
            safe_media_file("report-abc123-0-deadbeef01.png").map(|(k, m, _)| (k, m)),
            Some(("image", "image/png"))
        );
        assert_eq!(
            safe_media_file("clip.mp4").map(|(k, m, _)| (k, m)),
            Some(("video", "video/mp4"))
        );
        assert_eq!(
            safe_media_file("clip.webm").map(|(k, m, _)| (k, m)),
            Some(("video", "video/webm"))
        );
        assert_eq!(
            safe_media_file("frame.svg").map(|(k, m, _)| (k, m)),
            Some(("image", "image/svg+xml"))
        );
        assert_eq!(safe_media_file("../escape.png"), None);
        assert_eq!(safe_media_file(".hidden.png"), None);
        assert_eq!(safe_media_file("sub/file.png"), None);
        assert_eq!(safe_media_file("index.html"), None);

        // Byte-range parsing for video streaming
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_byte_range("bytes=1000-1001", 1000), None);

        // Reject invalid PNG / MP4 magic bytes and unsafe SVG
        let dir = work.path().join(".stoke-attachments");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("bad.png"), b"not a png")?;
        fs::write(dir.join("bad.mp4"), b"not an mp4 file")?;
        fs::write(
            dir.join("xss.svg"),
            "<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>",
        )?;
        fs::write(dir.join("ev.svg"), "<svg onload='alert(1)'></svg>")?;
        collect_attachments(&c, &mut item, work.path());
        assert!(item.order.get("attachments").is_none());

        // Accept valid PNG + MP4 with matching per-file captions
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let mp4 = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00";
        fs::write(dir.join("01-frame.png"), png)?;
        fs::write(
            dir.join("01-frame.txt"),
            "  Textured   PS2   corridor\nrendered at 160x120  ",
        )?;
        fs::write(dir.join("02-clip.mp4"), mp4)?;
        fs::write(dir.join("02-clip.txt"), "Live rotation capture")?;
        collect_attachments(&c, &mut item, work.path());

        let list = item.order["attachments"]
            .as_array()
            .expect("attachments array");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["kind"], "image");
        assert_eq!(list[0]["mime"], "image/png");
        assert_eq!(
            list[0]["caption"],
            "Textured PS2 corridor rendered at 160x120"
        );
        assert_eq!(list[1]["kind"], "video");
        assert_eq!(list[1]["mime"], "video/mp4");
        assert_eq!(list[1]["caption"], "Live rotation capture");
        let first_png = list[0]["file"].as_str().unwrap().to_owned();
        let first_mp4 = list[1]["file"].as_str().unwrap().to_owned();
        assert_eq!(fs::read(root.path().join("media").join(&first_png))?, png);
        assert_eq!(fs::read(root.path().join("media").join(&first_mp4))?, mp4);

        // Updating attachments removes replaced files
        fs::remove_file(dir.join("02-clip.mp4"))?;
        let png2 = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR2";
        fs::write(dir.join("01-frame.png"), png2)?;
        collect_attachments(&c, &mut item, work.path());
        let list2 = item.order["attachments"].as_array().unwrap();
        assert_eq!(list2.len(), 1);
        let second_png = list2[0]["file"].as_str().unwrap().to_owned();
        assert_ne!(first_png, second_png);
        assert!(!root.path().join("media").join(&first_png).exists());
        assert!(!root.path().join("media").join(&first_mp4).exists());
        assert_eq!(fs::read(root.path().join("media").join(&second_png))?, png2);
        Ok(())
    }

    #[test]
    fn live_progress_tracks_stage_actor_and_preserves_started_at_within_stage() -> Result<()> {
        let root = tempfile::tempdir()?;
        let c: Config = serde_json::from_value(json!({
            "repo":root.path(),"state":root.path(),"name":"demo","repository":"demo",
            "port":3939,"branch":"main","minutes":30
        }))?;
        let mut db = c.read()?;
        let item = Item::new("report-live", "Live card", "ev".into());
        db.items.push(item.clone());
        db.set_active(json!({"id":"report-live","title":"Live card","stage":"execute","model":"gemini-helium"}));
        let first_started = db.active[0]["startedAt"]
            .as_str()
            .expect("startedAt set")
            .to_owned();
        // Refreshing same stage preserves startedAt.
        db.set_active(json!({"id":"report-live","title":"Live card","stage":"execute","model":"gemini-helium","threadId":"t1"}));
        assert_eq!(db.active[0]["startedAt"], first_started);
        let v_exec = view(&c, &db, &db.items[0], "secret", "tip");
        assert_eq!(v_exec["live"]["stage"], "execute");
        assert_eq!(v_exec["live"]["actor"], "gemini-helium");
        assert_eq!(v_exec["live"]["startedAt"], first_started);
        // Changing stage infers actor ("Stoke" for testing) and stamps startedAt.
        db.set_active(json!({"id":"report-live","title":"Live card","stage":"testing","model":""}));
        let v_test = view(&c, &db, &db.items[0], "secret", "tip");
        assert_eq!(v_test["live"]["stage"], "testing");
        assert_eq!(v_test["live"]["actor"], "Stoke");
        assert!(v_test["live"]["startedAt"].is_string());
        Ok(())
    }
}
