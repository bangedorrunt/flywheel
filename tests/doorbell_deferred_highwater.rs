//! bd-doorbell-deferred-highwater-1yzgl: a pulled mail must not ring at the
//! idle edge. Uses a real toron store (sandboxed CLI) for the cursor answer,
//! then folds the real watch line through the pure doorbell core.
//!
//! governed-by: ADR-0005

use doorbell_core::{
    DoorbellAction, DoorbellModel, DoorbellMsg, SelfIndex, tick, watch_created_at,
};
use flywheel_test_sandbox::TestSandbox;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn toron_bin() -> PathBuf {
    if let Ok(p) = std::env::var("TORON_BIN") {
        return PathBuf::from(p);
    }
    let sibling = repo_root()
        .parent()
        .unwrap_or(Path::new("/Users/bangedorrunt/workspace"))
        .join("toron/target/debug/toron");
    assert!(
        sibling.exists(),
        "toron CLI not found at {} — set TORON_BIN or build the sibling toron",
        sibling.display()
    );
    sibling
}

fn toron_run(sandbox: &TestSandbox, data_dir: &Path, args: &[&str]) -> Output {
    sandbox
        .command(toron_bin())
        .args(args)
        .arg("--json")
        .env("TORON_DATA_DIR", data_dir)
        .env("TORON_MCP_DATA_DIR", data_dir)
        .env("TORON_WAKE_SOCK", data_dir.join("wake.sock"))
        .output()
        .unwrap_or_else(|e| panic!("spawn toron {}: {e}", toron_bin().display()))
}

async fn register(data_dir: &Path, project: &str, names: &[&str]) {
    use toron_core::bus::in_process::{InProcessBus, InProcessBusConfig};
    use toron_core::index::schema;
    use toron_core::mailbox::Mailbox;
    use toron_core::nostr::identity::AgentProfile;
    std::fs::create_dir_all(data_dir).expect("mkdir");
    let db = data_dir.join("index.sqlite");
    let pool = schema::connect(db.to_str().unwrap())
        .await
        .expect("connect");
    schema::migrate(&pool).await.expect("migrate");
    let bus = InProcessBus::open(pool.clone(), InProcessBusConfig::default())
        .await
        .expect("bus");
    let mailbox = Mailbox::new(Arc::new(bus), data_dir.to_path_buf(), None).with_index_pool(pool);
    for name in names {
        mailbox
            .register_agent(project, &AgentProfile::new(*name))
            .await
            .expect("register");
    }
}

async fn cursor(data_dir: &Path, project: &str, pin: &str) -> (i64, Vec<String>) {
    use toron_core::bus::in_process::{InProcessBus, InProcessBusConfig};
    use toron_core::index::schema;
    use toron_core::mailbox::Mailbox;
    let db = data_dir.join("index.sqlite");
    let pool = schema::connect(db.to_str().unwrap())
        .await
        .expect("connect");
    let bus = InProcessBus::open(pool.clone(), InProcessBusConfig::default())
        .await
        .expect("bus");
    let mailbox = Mailbox::new(Arc::new(bus), data_dir.to_path_buf(), None).with_index_pool(pool);
    let pos = mailbox.cursor_position(project, pin).await.expect("cursor");
    (pos.cursor_us, pos.cursor_ids)
}

fn tag_value(ev: &serde_json::Value, name: &str) -> Option<String> {
    ev["tags"].as_array()?.iter().find_map(|t| {
        let a = t.as_array()?;
        if a.first()?.as_str()? != name {
            return None;
        }
        a.get(1)?.as_str().map(str::to_string)
    })
}

#[tokio::test]
async fn a_pulled_mail_does_not_ring_at_the_idle_edge() {
    let sandbox = TestSandbox::new();
    let dir = sandbox.root().join("toron-live");
    let project = "doorbell-pulled-mail";
    let sender = "SageDusk";
    let pin = "PearlBeaver";
    register(&dir, project, &[sender, pin]).await;

    let sent = toron_run(
        &sandbox,
        &dir,
        &[
            "mail",
            "send",
            "--project",
            project,
            "--as",
            sender,
            "--to",
            pin,
            "--subject",
            "pulled before idle",
            "--body",
            "M3",
        ],
    );
    assert!(
        sent.status.success(),
        "mail send: {}",
        String::from_utf8_lossy(&sent.stderr)
    );

    let watched = toron_run(
        &sandbox,
        &dir,
        &[
            "watch",
            "--project",
            project,
            "--kinds",
            "9",
            "--once",
            "--timeout-ms",
            "15000",
        ],
    );
    let watch_txt = String::from_utf8_lossy(&watched.stdout);
    let line = watch_txt
        .lines()
        .find(|l| l.trim().starts_with('{'))
        .unwrap_or_else(|| panic!("watch stdout has no JSON line: {watch_txt}"))
        .to_string();
    let ev: serde_json::Value = serde_json::from_str(&line).expect("watch JSON");
    let npub = tag_value(&ev, "p").expect("recipient p tag");

    let pulled = toron_run(&sandbox, &dir, &["next", "--project", project, "--as", pin]);
    assert!(
        pulled.status.success(),
        "toron next: {}",
        String::from_utf8_lossy(&pulled.stderr)
    );
    let (cursor_us, cursor_ids) = cursor(&dir, project, pin).await;
    assert!(cursor_us > 0, "real pull advanced the cursor: {cursor_us}");
    assert!(
        !cursor_ids.is_empty(),
        "real pull recorded the rumor id at the cursor second"
    );

    let mut index = SelfIndex::default();
    index.insert_pin(pin.to_string(), Some(npub.clone()));
    let created_us = watch_created_at(&line).expect("watch created_at") as i64 * 1_000_000;
    let mut model = DoorbellModel {
        index,
        project: project.to_string(),
        statuses: [(pin.to_string(), "working".to_string())].into(),
        ..Default::default()
    };
    model.events_door_pins.insert(pin.to_string());
    let (parked, watch_actions) = tick(&model, &DoorbellMsg::WatchNdjson { line });
    assert!(
        watch_actions
            .iter()
            .all(|a| !matches!(a, DoorbellAction::Prompt { .. })),
        "arrival of an events-door mail stays silent: {watch_actions:?}"
    );
    let sweep_us = created_us as u64 + doorbell_core::EVENTS_ACK_BOUND_US + 1;
    let mut idle = parked;
    idle.statuses.insert(pin.to_string(), "idle".to_string());
    let (draining, sweep_actions) = tick(&idle, &DoorbellMsg::Sweep { now_us: sweep_us });
    assert!(
        sweep_actions
            .iter()
            .any(|a| matches!(a, DoorbellAction::ReadToronCursor { .. })),
        "idle edge asks for the real cursor: {sweep_actions:?}"
    );
    let (_, actions) = tick(
        &draining,
        &DoorbellMsg::ToronCursor {
            pin: pin.to_string(),
            cursor_us: Some(cursor_us),
            cursor_ids: cursor_ids.clone(),
            read_at_secs: sweep_us / 1_000_000,
        },
    );
    let prompts: Vec<_> = actions
        .iter()
        .filter(|a| matches!(a, DoorbellAction::Prompt { .. }))
        .collect();
    assert!(
        prompts.is_empty(),
        "the mail was pulled; the idle edge must not ring: {prompts:?} actions={actions:?}"
    );

    // Same rumor id, but the wake event's whole-second stamp lands one second
    // after the mail's exact created_ts_us (the send-answer stamp). The id is
    // in cursor_ids, so the mail was pulled even though the stamps differ.
    let mut keyless = ev.clone();
    keyless["created_at"] = serde_json::json!(ev["created_at"].as_u64().expect("secs") + 1);
    let keyless_line = serde_json::to_string(&keyless).expect("keyless line");
    let mut index = SelfIndex::default();
    index.insert_pin(pin.to_string(), Some(npub.clone()));
    let mut model = DoorbellModel {
        index,
        project: project.to_string(),
        statuses: [(pin.to_string(), "working".to_string())].into(),
        ..Default::default()
    };
    model.events_door_pins.insert(pin.to_string());
    let (parked, _) = tick(&model, &DoorbellMsg::WatchNdjson { line: keyless_line });
    let mut idle = parked;
    idle.statuses.insert(pin.to_string(), "idle".to_string());
    let skewed_sweep = (ev["created_at"].as_u64().expect("secs") + 1) as i64 * 1_000_000
        + doorbell_core::EVENTS_ACK_BOUND_US as i64
        + 1;
    let (draining, sweep_actions) = tick(
        &idle,
        &DoorbellMsg::Sweep {
            now_us: skewed_sweep as u64,
        },
    );
    assert!(
        sweep_actions
            .iter()
            .any(|a| matches!(a, DoorbellAction::ReadToronCursor { .. })),
        "skewed wake also asks for a read: {sweep_actions:?}"
    );
    let (_, actions) = tick(
        &draining,
        &DoorbellMsg::ToronCursor {
            pin: pin.to_string(),
            cursor_us: Some(cursor_us),
            cursor_ids,
            read_at_secs: skewed_sweep as u64 / 1_000_000,
        },
    );
    let prompts: Vec<_> = actions
        .iter()
        .filter(|a| matches!(a, DoorbellAction::Prompt { .. }))
        .collect();
    assert!(
        prompts.is_empty(),
        "rumor-id wake key was pulled; the idle edge must not ring: {prompts:?} actions={actions:?}"
    );
}
