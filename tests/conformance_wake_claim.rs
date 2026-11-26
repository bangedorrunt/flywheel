//! WakeClaim conformance over one real journal (bd-svw08, ADR-0024).
//! Drive the real Brain, read its ordered effect journal, convert it with
//! `doorbell_rt::effect_trace::WakeClaimTrace`, and check the recording with
//! `everystate conform`. A doctored second ring must be rejected with exit 20.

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
    let good = dir.join("good.jsonl");
    std::fs::write(&good, trace.jsonl()).expect("write good trace");
    if let Ok(path) = std::env::var("WAKE_CLAIM_TRACE_OUT") {
        std::fs::write(path, trace.jsonl()).expect("write repo trace");
    }
    let mut doctored = doorbell_rt::effect_trace::WakeClaimTrace::with_double_ring(true);
    for row in journal_rows(&dir, workspace) {
        doctored.observe(&row);
    }
    let bad = dir.join("double-ring.jsonl");
    std::fs::write(&bad, doctored.jsonl()).expect("write bad trace");

    let Some(checker) = std::env::var("FLYWHEEL_EVERYSTATE").ok() else {
        return;
    };
    let models = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".agents/skills/verify-protocol-tla/models");
    let conform = |trace: &std::path::Path| {
        std::process::Command::new(&checker)
            .arg("conform")
            .arg("-trace")
            .arg(trace)
            .arg("-config")
            .arg(models.join("WakeClaim.cfg"))
            .arg(models.join("WakeClaim.tla"))
            .output()
            .expect("everystate conform")
    };
    let ok = conform(&good);
    assert!(
        ok.status.success(),
        "recorded run must conform: {}",
        String::from_utf8_lossy(&ok.stdout)
    );
    let no = conform(&bad);
    assert_eq!(
        no.status.code(),
        Some(20),
        "a second ring after Delivered must be rejected: {}",
        String::from_utf8_lossy(&no.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
