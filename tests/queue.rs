use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn reports_survive_restarts_deduplicate_and_retain_thread() {
    let root = tempfile::tempdir().unwrap();
    let cfg = root.path().join("config.json");
    fs::write(&cfg,json!({"state":root.path().join("state"),"repo":root.path().join("kiln"),"name":"Kiln","repository":"example/kiln","branch":"main","port":3939,"minutes":30}).to_string()).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_stoke"))
            .arg("--config")
            .arg(&cfg)
            .args(args)
            .env("T3CODE_THREAD_ID", "test-thread")
            .output()
            .unwrap()
    };
    let report = |project: &str, title: &str, evidence: &str, file: &str| {
        run(&[
            "report-issue",
            "--project",
            project,
            "--title",
            title,
            "--evidence",
            evidence,
            "--file",
            file,
        ])
    };
    let file = "crates/kiln-ir/src/lib.rs:9";
    for (project, title, duplicate) in [
        ("example/kiln", "Repeated values", false),
        ("Kiln", "repeated  VALUES", true),
    ] {
        let out = report(project, title, "specific observation", file);
        assert!(out.status.success(), "{:?}", out.stderr);
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(receipt["duplicate"], duplicate);
    }
    assert!(
        !report("unconnected", "test", "evidence", file)
            .status
            .success()
    );
    assert!(
        !report("Kiln", "test", "password=exampleonly", file)
            .status
            .success()
    );
    assert!(
        !report("Kiln", "test", "evidence", "crates/kiln-ir/../foo")
            .status
            .success()
    );
    let status: Value = serde_json::from_slice(&run(&["status"]).stdout).unwrap();
    assert_eq!(status["queued"].as_array().unwrap().len(), 1);
    assert_eq!(status["queued"][0]["report"]["thread_id"], "test-thread");
}
