//! WakeClaim conformance over one real journal (bd-svw08, ADR-0024).
//! Drive the real Brain, read its ordered effect journal, convert it with
//! `doorbell_rt::effect_trace::WakeClaimTrace`, and check the recording with
//! `spock trace` against `spec/doorbell/wake_claim.spock` (bd-82tyn: everystate
//! retired). A doctored second ring must be rejected with exit 14. The test
//! runs `spock` itself when it is on PATH (override with `FLYWHEEL_SPOCK`).

use doorbell_rt::{
    Brain, BrainConfig, BrainMsg, Effect, FileStore, MockHost, MockSink, SinkManager,
};

fn journal_rows(dir: &std::path::Path, workspace: &str) -> Vec<serde_json::Value> {
    let raw = std::fs::read_to_string(FileStore::new(dir).journal_file(workspace))
        .expect("brain journal");
    raw.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[tokio::test]
async fn recorded_wake_run_conforms_to_the_model() {
    let dir = std::env::temp_dir().join(format!("wake-claim-conform-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let workspace = "w";
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let mut host = MockHost::new(1_700_000_000);
    host.script.push_back(vec![Effect::Prompt {
        pin: "p".into(),
        line: "wake".into(),
        event_id: Some("w1".into()),
    }]);
    let (sink, _sent) = MockSink::new();
    let mut sinks = SinkManager::new(tx.clone());
    sinks.add_sink("hc", Box::new(sink));
    let brain = Brain::new(
        BrainConfig::new(workspace),
        host,
        FileStore::new(&dir),
        sinks,
    );
    let run = tokio::spawn(brain.run(rx));
    tx.send(BrainMsg::Watch("{}".into())).await.expect("watch");
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    tx.send(BrainMsg::Shutdown).await.expect("shutdown");
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run).await;

    // Crash before the receipt, then resume over the same journal: the real
    // replay writes the delivered terminal row the recording needs.
    let (tx2, rx2) = tokio::sync::mpsc::channel(16);
    let mut host2 = MockHost::new(1_700_000_001);
    host2
        .wake_owners
        .insert("w1".to_string(), workspace.to_string());
    let (sink2, _sent2) = MockSink::new();
    let mut sinks2 = SinkManager::new(tx2.clone());
    sinks2.add_sink("hc", Box::new(sink2));
    let brain2 = Brain::new(
        BrainConfig::new(workspace),
        host2,
        FileStore::new(&dir),
        sinks2,
    );
    let run2 = tokio::spawn(brain2.run(rx2));
    tx2.send(BrainMsg::Sweep { now: 1_700_000_002 })
        .await
        .expect("sweep");
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    tx2.send(BrainMsg::Shutdown).await.expect("shutdown2");
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run2).await;

    let mut trace = doorbell_rt::effect_trace::WakeClaimTrace::new();
    for row in journal_rows(&dir, workspace) {
        trace.observe(&row);
    }
    let parse_jsonl = |text: &str| -> Vec<serde_json::Value> {
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("trace json"))
            .collect()
    };
    let good = dir.join("good.jsonl");
    std::fs::write(&good, trace.jsonl()).expect("write good trace");
    if let Ok(path) = std::env::var("WAKE_CLAIM_TRACE_OUT") {
        std::fs::write(path, trace.jsonl()).expect("write repo trace");
    } else {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("spec/traces/WakeClaim.recorded.jsonl");
        assert_eq!(
            parse_jsonl(&std::fs::read_to_string(&fixture).expect("checked-in recorded trace")),
            parse_jsonl(&trace.jsonl()),
            "the recorded trace drifted from the real run; regenerate the fixture"
        );
    }
    let mut doctored = doorbell_rt::effect_trace::WakeClaimTrace::with_double_ring(true);
    for row in journal_rows(&dir, workspace) {
        doctored.observe(&row);
    }
    let bad = dir.join("double-ring.jsonl");
    std::fs::write(&bad, doctored.jsonl()).expect("write bad trace");

    let spock = std::env::var("FLYWHEEL_SPOCK").unwrap_or_else(|_| "spock".into());
    let spec =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/doorbell/wake_claim.spock");
    let conform = |trace: &std::path::Path| {
        std::process::Command::new(&spock)
            .arg("trace")
            .arg(&spec)
            .arg(trace)
            .arg("--model")
            .arg("fixed")
            .output()
    };
    let ok = match conform(&good) {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("spock binary not found; skipping spock trace check");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        Err(e) => panic!("spock trace: {e}"),
    };
    assert!(
        ok.status.success(),
        "recorded run must conform: {}{}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let no = conform(&bad).expect("spock trace");
    assert_eq!(
        no.status.code(),
        Some(14),
        "a second ring after Delivered must be rejected: {}",
        String::from_utf8_lossy(&no.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
