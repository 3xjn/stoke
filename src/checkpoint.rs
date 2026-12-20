use super::*;

// A draft is private worker state, never an approved patch or a board field.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Candidate {
    scope: String,
    pub result: V,
    pub started_from: String,
    pub patch: String,
    pub files: Vec<String>,
    pub excluded: Vec<String>,
    pub attempts: u8,
    prior_failure: String,
}

impl Candidate {
    pub fn new(
        item: &Item,
        result: V,
        started_from: String,
        patch: String,
        files: Vec<String>,
        excluded: Vec<String>,
    ) -> Self {
        Self {
            scope: item.scope_key(),
            result,
            started_from,
            patch,
            files,
            excluded,
            attempts: 0,
            prior_failure: item.failure.clone(),
        }
    }
}

pub fn save(c: &Config, d: &Shared, item: &Item) -> Result<()> {
    let mut db = d.lock().unwrap();
    *db.items
        .iter_mut()
        .find(|i| i.id() == item.id())
        .context("Missing task")? = item.clone();
    c.save(&db)
}

fn verify_evidence(item: &Item, report: &V) -> Result<()> {
    if item.focus == "feature" {
        agents::verify_acceptance(report, &item.acceptance)?;
    }
    Ok(())
}

fn apply_brief(report: &mut V, reply: &V) -> Result<()> {
    let mut updated = report.clone();
    updated["summary"] = reply["summary"].clone();
    updated["brief"] = reply["brief"].clone();
    agents::execution(&updated)?;
    *report = updated;
    Ok(())
}

pub fn validate(
    c: &Config,
    d: &Shared,
    item: &mut Item,
    mut draft: Candidate,
    correct: impl FnOnce(&Path, &V, &[String], &str) -> Result<V>,
) -> Result<Candidate> {
    if draft.scope != item.scope_key() || item.pending.is_some() {
        item.stage = Stage::Blocked;
        anyhow::bail!("Task changed since capture. Cannot reuse this report.");
    }
    agents::execution_scope(&draft.result)?;
    let presentation = agents::execution(&draft.result);
    let brief_error = presentation.is_err();
    if let Err(error) = presentation.and_then(|_| verify_evidence(item, &draft.result)) {
        ensure!(draft.attempts < 2, "Report correction attempts exhausted");
        draft.attempts += 1;
        item.reviewed_scope.clear();
        item.report_checkpoint = Some(draft.clone());
        let reason = error.to_string();
        item.report("check", "Stoke", &reason);
        save(c, d, item)?;
        engine::progress(
            c,
            d,
            item.id(),
            item.title(),
            "correcting report",
            agents::SONNET,
        )?;
        if brief_error {
            let reply = agents::correct_brief(&c.repo, &draft.result, &reason)?;
            apply_brief(&mut draft.result, &reply)?;
            item.report_checkpoint = Some(draft.clone());
        } else {
            let reply = correct(&c.repo, &draft.result, &item.acceptance, &reason)
                .with_context(|| format!("Report correction failed after {reason}"))?;
            draft.result["acceptance_evidence"] = reply["acceptance_evidence"].clone();
        }
        verify_evidence(item, &draft.result)?;
        item.failure.clone_from(&draft.prior_failure);
        item.report_checkpoint = None;
        item.report(
            "check",
            "Stoke",
            "Corrected the report for the saved candidate.",
        );
    }
    Ok(draft)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(root: &Path) -> Result<(Config, Shared, Item, Candidate)> {
        let c: Config = serde_json::from_value(
            json!({"name":"test","repository":"demo","repo":root,"state":root,"branch":"main","minutes":30,"port":4021}),
        )?;
        let mut i = Item::new("sdk", "test handles", String::new());
        i.focus = "feature".into();
        i.acceptance = vec!["Swapped handles remain live in a loop".into()];
        i.failure = "Prior independent rejection".into();
        i.patch = "older patch".into();
        i.attempts = 2;
        let draft = Candidate::new(
            &i,
            json!({"status":"fixed","scope":"matched","scope_evidence":"Tested a loop with swapped handles.","brief":{"issue":"loop","fix":"swap","verification":"test"},"summary":"tested handles","acceptance_evidence":["x".repeat(522)]}),
            "base".into(),
            "saved candidate".into(),
            vec!["sdk.rs".into()],
            vec![],
        );
        let mut db = c.read()?;
        db.items.push(i.clone());
        Ok((c, Arc::new(Mutex::new(db)), i, draft))
    }

    #[test]
    fn interrupted_correction_resumes_only_the_report() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (c, d, mut i, draft) = fixture(root.path())?;
        assert!(
            validate(&c, &d, &mut i, draft, |_, _, _, reason| {
                assert!(reason.contains("522"));
                let saved = c.read()?.items.remove(0).report_checkpoint.unwrap();
                assert_eq!(saved.patch, "saved candidate");
                assert_eq!(saved.attempts, 1);
                anyhow::bail!("connection lost")
            })
            .is_err()
        );
        let db = c.read()?;
        let mut i = db.items[0].clone();
        let d = Arc::new(Mutex::new(db));
        let saved = i.report_checkpoint.clone().unwrap();
        let restored = validate(&c, &d, &mut i, saved, |_, result, _, _| {
            assert_eq!(
                result["acceptance_evidence"][0].as_str().unwrap().len(),
                522
            );
            Ok(json!({"acceptance_evidence":["Loop regression test passed for swapped handles."]}))
        })?;
        assert_eq!(restored.patch, "saved candidate");
        assert_eq!(restored.started_from, "base");
        assert_eq!(restored.result["status"], "fixed");
        assert!(i.report_checkpoint.is_none());
        assert_eq!(i.failure, "Prior independent rejection");
        assert_eq!(i.attempts, 2);
        assert!(!i.scope_verified());
        assert_eq!(i.stage, Stage::Queued);
        Ok(())
    }

    #[test]
    fn repeated_invalid_corrections_are_bounded_and_never_approve() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (c, d, mut i, mut draft) = fixture(root.path())?;
        for n in 1..=2 {
            assert!(
                validate(&c, &d, &mut i, draft, |_, _, _, _| Ok(
                    json!({"acceptance_evidence":[]})
                ))
                .is_err()
            );
            draft = c.read()?.items.remove(0).report_checkpoint.unwrap();
            assert_eq!(draft.attempts, n);
        }
        assert!(validate(&c, &d, &mut i, draft, |_, _, _, _| panic!("extra call")).is_err());
        assert!(!i.scope_verified());
        assert_eq!(i.patch, "older patch");
        Ok(())
    }

    #[test]
    fn brief_repair_cannot_change_verdict_or_evidence() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (_, _, _, mut draft) = fixture(root.path())?;
        draft.result["brief"]["fix"] = "x".repeat(141).into();
        assert!(agents::execution(&draft.result).is_err());
        let mut reply = draft.result.clone();
        reply["status"] = "clear".into();
        reply["acceptance_evidence"] = json!([]);
        assert!(apply_brief(&mut draft.result, &reply).is_err());
        reply["brief"]["fix"] = "Corrected loop handling.".into();
        apply_brief(&mut draft.result, &reply)?;
        assert_eq!(draft.result["status"], "fixed");
        assert_eq!(
            draft.result["acceptance_evidence"][0]
                .as_str()
                .unwrap()
                .len(),
            522
        );
        Ok(())
    }

    #[test]
    fn changed_criteria_cannot_reuse_a_saved_candidate() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (c, d, mut i, draft) = fixture(root.path())?;
        i.acceptance.push("New requirement after capture".into());
        assert!(validate(&c, &d, &mut i, draft, |_, _, _, _| panic!("stale report")).is_err());
        assert_eq!(i.stage, Stage::Blocked);
        Ok(())
    }
}
