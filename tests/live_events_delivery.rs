//! Live positive MCP Events delivery and client-kill fallback proof
//! (`bd-live-events-positive-proof-tppsm`).
//!
//! Supersedes `bd-znczi` (no-door `EventsProbe` assertions): once a harness row
//! in `src/harness_registry.rs` (`HarnessSpec`) flips to `EventsClient::Plugin`,
//! this test exercises the real harness-native MCP Events delivery path end to
//! end per seat (`opencode`, `pi`):
//!
//! 1. Send addressed mail -> assert a **positive delivery record** from that
//!    seat's plugin (`opencode`/`pi` plugin state).
//! 2. Assert **no doorbell ring** within `EVENTS_ACK_BOUND_US`.
//! 3. After plugin wake + `toron next` -> assert **no doorbell ring** when the
//!    ack window expires.
//! 4. Kill an already-connected MCP client -> send second addressed mail ->
//!    assert the doorbell **types a fallback ring** within
//!    `EVENTS_ACK_BOUND_US` + sweep.
//! 5. After the client restarts, count the seat's own opt-in plugin delivery
//!    log: only the last batch accepted before the kill may repeat once.
//!
//! Live carve-out (AGENTS.md): every `#[test]` here is `#[ignore]`d AND gated on
//! `FLYWHEEL_LIVE_E2E=1`. Crews write and compile-check this file; only the
//! captain executes `FLYWHEEL_LIVE_E2E=1` against the live stack.

use doorbell_core::EVENTS_ACK_BOUND_US;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

// bd-444rr: sweeps run ~10s apart and gate 9 showed a stalled loop (1 sweep
// row in 2min); 12s covered barely one period, so one slow inbox/cursor
// roundtrip blew the 42s budget. 20s covers two periods with slack.
const SWEEP_MARGIN: Duration = Duration::from_secs(20);
const LIVE_SENDER: &str = "CobaltRidge";

#[derive(Debug, Deserialize)]
struct HarnessManifest {
    harnesses: Vec<HarnessProofRow>,
}

#[derive(Debug, Deserialize)]
struct HarnessProofRow {
    canonical: String,
    #[serde(default)]
    aliases: Vec<String>,
    events_client_mode: String,
    plugin_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeliveryReceipt {
    pid: Option<u64>,
    cursor: Option<String>,
    path: String,
    detail: String,
}

#[derive(Clone, Copy)]
struct SeatLiveProfile {
    canonical: &'static str,
    spawn_kind: &'static str,
    verify_client_process: &'static str,
}

/// Per-harness live seat overrides. Operator rule (2026-12-04): live suites
/// spawn pi or opencode only, so only those rows exist here.
const LIVE_PROFILES: &[SeatLiveProfile] = &[
    SeatLiveProfile {
        canonical: "opencode",
        spawn_kind: "opencode",
        verify_client_process: "opencode",
    },
    SeatLiveProfile {
        canonical: "pi",
        spawn_kind: "pi",
        verify_client_process: "pi",
    },
];

struct LiveEnv {
    project: String,
    state_dir: PathBuf,
    flywheel_bin: String,
    toron_bin: String,
    harness_filter: Vec<String>,
}

fn live_env() -> Option<LiveEnv> {
    if std::env::var("FLYWHEEL_LIVE_E2E").ok().as_deref() != Some("1") {
        return None;
    }
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let base_project = var("FLYWHEEL_LIVE_PROJECT")?;
    let project = if base_project.ends_with("-events") {
        base_project
    } else {
        format!("{base_project}-events")
    };
    let state_dir = var("FLYWHEEL_LIVE_STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("XDG_STATE_HOME")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(|s| PathBuf::from(s).join("flywheel"))
        })
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".local/state/flywheel"))
        })?;
    // The live leg proves the revision under test, never whatever flywheel is
    // on PATH (bd-w5tgg): fall back to the binary cargo built for this test.
    let flywheel_bin =
        var("FLYWHEEL_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_flywheel").to_string());
    let toron_bin = var("TORON_BIN").unwrap_or_else(|| "toron".to_string());
    let harness_filter = var("FLYWHEEL_LIVE_HARNESSES")
        .map(|s| {
            s.split(',')
                .map(|v| v.trim().to_ascii_lowercase())
                .filter(|v| !v.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Some(LiveEnv {
        project,
        state_dir,
        flywheel_bin,
        toron_bin,
        harness_filter,
    })
}

fn sanitize_seg(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn output_text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn run_ok(cmd: &mut Command, label: &str) -> Vec<u8> {
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("{label}: failed to execute: {e}"));
    assert!(
        out.status.success(),
        "{label}: exited {}:\n{}",
        out.status,
        output_text(&out)
    );
    out.stdout
}

fn load_plugin_harnesses(env: &LiveEnv) -> Vec<HarnessProofRow> {
    let raw = run_ok(
        Command::new(&env.flywheel_bin).args(["__events-harness-specs", "--json"]),
        "flywheel __events-harness-specs --json",
    );
    let manifest: HarnessManifest =
        serde_json::from_slice(&raw).expect("parse __events-harness-specs JSON");
    manifest
        .harnesses
        .into_iter()
        .filter(|row| row.events_client_mode == "plugin")
        // Operator rule (2026-12-04): live suites spawn pi or opencode
        // only; other Plugin harnesses stay out of the live loop.
        .filter(|row| row.canonical == "pi" || row.canonical == "opencode")
        .filter(|row| {
            env.harness_filter.is_empty()
                || env
                    .harness_filter
                    .iter()
                    .any(|f| f == &row.canonical || row.aliases.iter().any(|a| a == f))
        })
        .collect()
}

fn wait_for_positive_delivery(
    env: &LiveEnv,
    plugin_kind: &str,
    seat_dir: &Path,
    timeout: Duration,
) -> DeliveryReceipt {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        let out = Command::new(&env.flywheel_bin)
            .args([
                "__events-verify-delivery",
                "--plugin",
                plugin_kind,
                "--seat-dir",
            ])
            .arg(seat_dir)
            .arg("--require-cursor")
            .output()
            .expect("run __events-verify-delivery");
        if out.status.success() {
            return serde_json::from_slice(&out.stdout)
                .expect("parse __events-verify-delivery receipt JSON");
        }
        last_err = output_text(&out);
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!(
        "{plugin_kind}: never recorded positive delivery in {} within {:?}: {last_err}",
        seat_dir.display(),
        timeout
    );
}

/// Create the dedicated project directory so spawn does not refuse a missing workspace.
fn init_events_project(env: &LiveEnv) -> PathBuf {
    let out = run_ok(
        Command::new(&env.flywheel_bin)
            .arg("init")
            .arg(&env.project),
        "flywheel init events project",
    );
    let reported = String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|line| line.strip_prefix("created "))
        .map(PathBuf::from)
        .find(|path| path.file_name().and_then(|n| n.to_str()) == Some(env.project.as_str()));
    reported.unwrap_or_else(|| {
        let root = std::env::var("FLYWHEEL_ROOT").expect("FLYWHEEL_ROOT temp workspace root");
        PathBuf::from(root).join(&env.project)
    })
}

/// Addressed mail only: pane keystrokes make a fresh seat refuse its prompt.
fn send_addressed_mail(env: &LiveEnv, pin: &str, marker: &str, label: &str) {
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "send",
            "--project",
            env.project.as_str(),
            "--as",
            LIVE_SENDER,
            "--to",
            pin,
            "--subject",
            marker,
            "--body",
            marker,
        ]),
        label,
    );
}

/// Wait for a live subscription before the first mail, without requiring a cursor.
fn wait_for_plugin_connected(
    env: &LiveEnv,
    plugin_kind: &str,
    seat_dir: &Path,
    pin: &str,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        let out = Command::new(&env.flywheel_bin)
            .args([
                "__events-verify-delivery",
                "--plugin",
                plugin_kind,
                "--seat-dir",
            ])
            .arg(seat_dir)
            .output()
            .expect("run __events-verify-delivery for readiness");
        if out.status.success() {
            return;
        }
        last_err = output_text(&out);
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!(
        "{plugin_kind}: seat {pin} never connected its events plugin in {} within {:?}: {last_err}",
        seat_dir.display(),
        timeout
    );
}

fn journal_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// The doorbell journal is named by the seat's WORKSPACE, not the project.
/// Reading a derived name made every negative check pass on an empty file.
fn seat_journal_path(state_dir: &Path, workspace: &str) -> PathBuf {
    doorbell_rt::FileStore::new(state_dir).journal_file(workspace)
}

/// One helper for the seat's workspace: `flywheel --robot-status` reports
/// agents with `pane_id` and `workspace_id`. `flywheel status --json` does not
/// exist — using it made all four live legs fail in 40 s.
fn workspace_for_pane(doc: &serde_json::Value, pane_id: &str) -> Option<String> {
    doc.get("agents")
        .and_then(serde_json::Value::as_array)?
        .iter()
        .find(|agent| agent.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane_id))?
        .get("workspace_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// A fresh seat has no journal row yet at spawn. Wait bounded for its boot
/// row (PlaneStatus/InboxFetched) before treating an empty journal as a bug.
fn wait_for_seat_journal(path: &Path, pin: &str, timeout: Duration) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let lines = journal_lines(path);
        if lines.iter().any(|line| line.contains(pin)) {
            return lines;
        }
        if Instant::now() >= deadline {
            panic!(
                "doorbell journal {} never recorded a row for {pin} within {timeout:?}",
                path.display()
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn journal_lines_checked(path: &Path, pin: &str) -> Vec<String> {
    let lines = journal_lines(path);
    assert!(
        path.is_file() && !lines.is_empty(),
        "doorbell journal {} is missing or empty; negative checks would be vacuous",
        path.display()
    );
    assert!(
        lines.iter().any(|line| line.contains(pin)),
        "doorbell journal {} has no rows for {pin}",
        path.display()
    );
    lines
}

/// Event ids from the seat's own opt-in delivery log (one JSONL row per
/// accepted event), in acceptance order.
fn read_event_ids(path: &Path) -> Vec<String> {
    journal_lines(path)
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|doc| {
            doc.get("event_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

/// bd-hasnh: the kill-fallback leg races a live agent in the pane. The agent
/// may pull the kill mail itself (`toron next` + `mail read`) inside the ack
/// window; the doorbell then correctly reports already-pulled and stays
/// silent. That is delivery, not a missed fallback: the recipient consumed
/// the mail. The pull cursor records exactly that (ids consumed at the
/// cursor's second), so the leg also accepts the marker id in the
/// recipient's cursor rows as delivered.
fn cursor_ids_contain(cursor_doc: &serde_json::Value, event_id: &str) -> bool {
    cursor_doc
        .get("cursor_ids")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|ids| {
            ids.iter()
                .any(|id| id.as_str().is_some_and(|s| s == event_id))
        })
}

/// The event id of the pin's mail with this subject marker, if present.
fn mail_event_id(env: &LiveEnv, pin: &str, marker: &str) -> Option<String> {
    let out = Command::new(&env.flywheel_bin)
        .args([
            "mail",
            "inbox",
            "--project",
            env.project.as_str(),
            "--as",
            pin,
            "--json",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&text).ok()?;
    rows.into_iter().find_map(|row| {
        let subject_match = row
            .get("subject")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| s.contains(marker));
        if !subject_match {
            return None;
        }
        row.get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    })
}

/// True when the recipient's pull cursor already consumed this mail —
/// the agent self-served inside the window, which counts as delivered.
fn recipient_pulled_marker(env: &LiveEnv, pin: &str, event_id: &str) -> bool {
    let out = Command::new(&env.toron_bin)
        .args([
            "inbox",
            "cursor",
            "--project",
            env.project.as_str(),
            "--as",
            pin,
            "--json",
        ])
        .output();
    let Ok(out) = out else { return false };
    if !out.status.success() {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&out.stdout))
        .ok()
        .is_some_and(|doc| cursor_ids_contain(&doc, event_id))
}

/// A ring is a `Prompt` action addressed to the pin, on ANY journal row —
/// including the sweep row that also carries `deferred_ack_expired`. Parsing
/// the row is required: a substring filter drops the real fallback ring
/// because its audit kind contains "deferred" (bd-2l90d).
fn slice_rings_for_pin(
    lines: &[String],
    start_idx: usize,
    pin: &str,
    event_id: Option<&str>,
) -> Vec<String> {
    lines
        .iter()
        .skip(start_idx)
        .filter_map(|line| {
            let doc = serde_json::from_str::<serde_json::Value>(line).ok()?;
            let actions = doc.get("actions")?.as_array()?;
            let claimed = event_id.is_none_or(|wanted| {
                actions.iter().any(|action| {
                    action
                        .get("Audit")
                        .and_then(|a| a.get("detail"))
                        .and_then(|d| d.get("id"))
                        .and_then(serde_json::Value::as_str)
                        == Some(wanted)
                })
            });
            let rang = claimed
                && actions.iter().any(|action| {
                    action
                        .get("Prompt")
                        .and_then(|p| p.get("pin"))
                        .and_then(serde_json::Value::as_str)
                        == Some(pin)
                });
            rang.then(|| line.clone())
        })
        .collect()
}

fn find_connected_client_pid(receipt: &DeliveryReceipt, seat_dir: &Path, proc_hint: &str) -> u64 {
    if let Some(pid) = receipt.pid.filter(|&p| p > 0) {
        return pid;
    }
    let needle = seat_dir.to_string_lossy();
    let out = Command::new("pgrep")
        .args(["-f", needle.as_ref()])
        .output()
        .ok();
    if let Some(out) = out
        && out.status.success()
        && let Some(pid) = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().parse::<u64>().ok())
            .next()
    {
        return pid;
    }
    panic!(
        "could not identify live {proc_hint} client pid for seat {} (receipt={:?})",
        seat_dir.display(),
        receipt.path
    );
}

fn find_seat_bridge_pids(seat_dir: &Path, proc_hint: &str) -> Vec<u64> {
    let needle = seat_dir.to_string_lossy();
    let Ok(out) = Command::new("pgrep")
        .args(["-af", needle.as_ref()])
        .output()
    else {
        return vec![];
    };
    if !out.status.success() {
        return vec![];
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (pid_s, cmd) = line.split_once(' ')?;
            let pid = pid_s.trim().parse::<u64>().ok()?;
            if cmd.contains(proc_hint) {
                Some(pid)
            } else {
                None
            }
        })
        .collect()
}

fn kill_pid(pid: u64) {
    let status = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .expect("kill connected MCP client");
    assert!(status.success(), "kill -KILL {pid} failed");
}

/// In-process plugins (opencode/pi/claude) run inside the seat: SIGKILL takes
/// the pane with the client, so the fallback has nothing to type into. Pause
/// the seat instead and resume on every exit; agy's bridge is a separate
/// process and is still killed.
fn pause_pid(pid: u64) {
    let status = Command::new("kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .expect("pause connected MCP client");
    assert!(status.success(), "kill -STOP {pid} failed");
}

struct PauseGuard(Vec<u64>);

impl PauseGuard {
    fn new(pids: &[u64]) -> Self {
        for pid in pids {
            pause_pid(*pid);
        }
        Self(pids.to_vec())
    }
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = Command::new("kill")
                .args(["-CONT", &pid.to_string()])
                .status();
        }
    }
}

/// Gate 45: the model every live spawn uses. FLYWHEEL_LIVE_MODEL comes from
/// the gate env (a paid model); default keeps harness-default. Blank counts
/// as unset.
fn live_model() -> String {
    std::env::var("FLYWHEEL_LIVE_MODEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "harness-default".to_string())
}

fn verify_one_harness(env: &LiveEnv, row: &HarnessProofRow) {
    let model = live_model();
    let plugin_kind = row
        .plugin_kind
        .as_deref()
        .unwrap_or_else(|| panic!("{}: plugin mode requires plugin_kind", row.canonical));
    let profile = LIVE_PROFILES
        .iter()
        .find(|p| p.canonical == row.canonical)
        .unwrap_or_else(|| panic!("no LIVE_PROFILES entry for {}", row.canonical));

    run_ok(
        Command::new(&env.toron_bin).args([
            "agent",
            "bootstrap",
            "--project",
            env.project.as_str(),
            "--as",
            LIVE_SENDER,
        ]),
        "toron agent bootstrap sender",
    );
    let events_project_dir = init_events_project(env);

    let delivery_dir = env.state_dir.join("delivery-logs");
    std::fs::create_dir_all(&delivery_dir).expect("delivery log dir");
    let spawned_raw = run_ok(
        Command::new(&env.flywheel_bin)
            .env("FLYWHEEL_TEST_DELIVERY_LOG_DIR", &delivery_dir)
            .args([
                "spawn",
                &env.project,
                "--kind",
                &format!("{}=1", profile.spawn_kind),
                "--model",
                &model,
                "--escape",
                "--yes",
            ]),
        &format!("spawn {}", profile.spawn_kind),
    );
    let _ = spawned_raw;

    let status_raw = run_ok(
        Command::new(&env.flywheel_bin).args(["swarm", "status", &env.project, "--json"]),
        "flywheel swarm status --json",
    );
    let status_doc: serde_json::Value =
        serde_json::from_slice(&status_raw).expect("parse swarm status JSON");
    let seat = status_doc["seats"]
        .as_array()
        .and_then(|rows| rows.iter().find(|s| s["harness"] == row.canonical))
        .unwrap_or_else(|| panic!("no spawned seat for {}: {status_doc}", row.canonical));
    let pin = seat["pin"].as_str().expect("spawned seat pin").to_string();
    let pane_id = seat["pane_id"]
        .as_str()
        .or_else(|| seat["pane"].as_str())
        .expect("spawned seat pane")
        .to_string();

    struct RetireProject<'a> {
        bin: &'a str,
        project: &'a str,
        dir: PathBuf,
    }
    impl Drop for RetireProject<'_> {
        fn drop(&mut self) {
            if !self.project.starts_with("e2e-") {
                return;
            }
            let _ = Command::new(self.bin)
                .args([
                    "kill",
                    self.project,
                    "--force",
                    "--force-working",
                    "--reap-crews",
                ])
                .output();
            let label = format!("dev.flywheel.doorbell.{}", self.project);
            if cfg!(target_os = "macos") {
                let uid = Command::new("id")
                    .arg("-u")
                    .output()
                    .ok()
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                    .unwrap_or_default();
                let _ = Command::new("launchctl")
                    .args(["bootout", &format!("gui/{uid}/{label}")])
                    .output();
                if let Ok(home) = std::env::var("HOME") {
                    let _ =
                        std::fs::remove_file(format!("{home}/Library/LaunchAgents/{label}.plist"));
                }
            } else {
                let _ = Command::new("systemctl")
                    .args([
                        "--user",
                        "disable",
                        "--now",
                        &format!("{}.service", self.project),
                    ])
                    .output();
                if let Ok(home) = std::env::var("HOME") {
                    let _ = std::fs::remove_file(format!(
                        "{home}/.config/systemd/user/{}.service",
                        self.project
                    ));
                }
            }
            if self.dir.file_name().and_then(|n| n.to_str()) == Some(self.project) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
    }
    let _retire_project = RetireProject {
        bin: &env.flywheel_bin,
        project: &env.project,
        dir: events_project_dir,
    };

    struct RetireSeat<'a> {
        bin: &'a str,
        project: &'a str,
        pin: String,
    }
    impl Drop for RetireSeat<'_> {
        fn drop(&mut self) {
            let _ = Command::new(self.bin)
                .args([
                    "retire",
                    &self.pin,
                    "--project",
                    self.project,
                    "--force-working",
                ])
                .output();
        }
    }
    let _retire = RetireSeat {
        bin: &env.flywheel_bin,
        project: &env.project,
        pin: pin.clone(),
    };

    let seat_dir = env
        .state_dir
        .join("mcp-events")
        .join(sanitize_seg(&env.project))
        .join(sanitize_seg(&pin));
    let delivery_log_path = delivery_dir.join(format!(
        "{}-{}.jsonl",
        sanitize_seg(&env.project),
        sanitize_seg(&pin)
    ));
    let status_json = run_ok(
        Command::new(&env.flywheel_bin).args(["--robot-status"]),
        "flywheel --robot-status",
    );
    let status_doc: serde_json::Value =
        serde_json::from_slice(&status_json).expect("parse flywheel --robot-status JSON");
    let workspace = workspace_for_pane(&status_doc, &pane_id)
        .unwrap_or_else(|| panic!("no workspace_id for pane {pane_id}: {status_doc}"));
    let journal_path = seat_journal_path(&env.state_dir, &workspace);
    let ack_window = Duration::from_micros(EVENTS_ACK_BOUND_US);

    // 1. Wait for the plugin to be connected, then send addressed mail ->
    // positive plugin delivery record + 0 rings in ack window.
    wait_for_plugin_connected(env, plugin_kind, &seat_dir, &pin, Duration::from_secs(90));
    let before_mail1 = wait_for_seat_journal(&journal_path, &pin, Duration::from_secs(30)).len();
    let marker1 = format!("pos-{}-{}-1", profile.spawn_kind, std::process::id());
    send_addressed_mail(env, &pin, &marker1, "mail send marker1");

    let receipt = wait_for_positive_delivery(env, plugin_kind, &seat_dir, Duration::from_secs(90));
    assert!(
        receipt.cursor.is_some(),
        "{plugin_kind}: missing cursor in positive receipt ({})",
        receipt.detail
    );
    if plugin_kind == "pi_extension" {
        let started_state = seat_dir.join("state");
        assert!(
            std::fs::read_dir(&started_state)
                .ok()
                .is_some_and(|mut rows| rows.next().is_some()),
            "pi: the seat's stateDir stayed empty after the plugin started: {}",
            started_state.display()
        );
    }

    std::thread::sleep(ack_window);
    let early_rings = slice_rings_for_pin(
        &journal_lines_checked(&journal_path, &pin),
        before_mail1,
        &pin,
        None,
    );
    assert!(
        early_rings.is_empty(),
        "{plugin_kind}: doorbell rang inside EVENTS_ACK_BOUND_US for {marker1}: {early_rings:?}"
    );

    // 2. Drain via `toron next` -> wait until the pull lands in the cursor
    // (not just the CLI to exit) -> past ack window + sweep -> STILL no ring.
    // The cursor wait is load-bearing: the sweep expiry read fires at the ack
    // bound whether or not `toron next` committed yet (gate 33 rang 3s before
    // the pull landed, with cursor_ids [] and cursor_us 0). Slicing from the
    // pre-pull index counts that legitimately-unread-at-read-time ring; the
    // step must slice post-pull, after coverage is proven.
    run_ok(
        Command::new(&env.toron_bin).args(["next", "--project", &env.project, "--as", &pin]),
        "toron next",
    );
    let mut marker1_id = None;
    for _ in 0..10 {
        if let Some(id) = mail_event_id(env, &pin, &marker1) {
            marker1_id = Some(id);
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let marker1_id = marker1_id.unwrap_or_else(|| {
        panic!("{plugin_kind}: marker1 mail {marker1} never landed in {pin} inbox")
    });
    let cover_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if recipient_pulled_marker(env, &pin, &marker1_id) {
            break;
        }
        if Instant::now() >= cover_deadline {
            panic!(
                "{plugin_kind}: toron next did not land {marker1} in the pull cursor within 30s"
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let post_pull = journal_lines_checked(&journal_path, &pin).len();
    std::thread::sleep(ack_window + SWEEP_MARGIN);
    let after_read_rings = slice_rings_for_pin(
        &journal_lines_checked(&journal_path, &pin),
        post_pull,
        &pin,
        None,
    );
    assert!(
        after_read_rings.is_empty(),
        "{plugin_kind}: doorbell rang after the pull covered {marker1} in the cursor: {after_read_rings:?}"
    );

    // 3. Kill connected client -> send second mail -> doorbell types fallback within ACK + sweep.
    let pre_kill_count = read_event_ids(&delivery_log_path).len();
    assert!(
        pre_kill_count > 0,
        "{plugin_kind}: no delivery rows before the kill, so the in-flight batch cannot be identified"
    );
    let kill_pids: Vec<u64> = if plugin_kind == "agy_bridge" {
        let mut pids = find_seat_bridge_pids(&seat_dir, profile.verify_client_process);
        if let Some(pid) = receipt.pid.filter(|&p| p > 0)
            && !pids.contains(&pid)
        {
            pids.push(pid);
        }
        pids.sort_unstable();
        pids.dedup();
        eprintln!(
            "{plugin_kind}: killing agy bridge pid(s) for seat {}: {:?}",
            seat_dir.display(),
            pids
        );
        pids
    } else {
        vec![find_connected_client_pid(
            &receipt,
            &seat_dir,
            profile.verify_client_process,
        )]
    };
    assert!(
        !kill_pids.is_empty(),
        "{plugin_kind}: no bridge pid(s) found to kill for seat {}",
        seat_dir.display()
    );
    for pid in &kill_pids {
        if plugin_kind == "agy_bridge" {
            kill_pid(*pid);
        }
    }
    let pause = (plugin_kind != "agy_bridge").then(|| PauseGuard::new(&kill_pids));

    let before_mail2 = journal_lines_checked(&journal_path, &pin).len();
    let marker2 = format!("pos-{}-{}-2", profile.spawn_kind, std::process::id());
    send_addressed_mail(env, &pin, &marker2, "mail send marker2");

    // bd-hasnh: resolve marker2's id once, so a recipient self-pull inside
    // the window also counts as delivered (the race, not a missed fallback).
    let mut marker2_id = None;
    for _ in 0..10 {
        if let Some(id) = mail_event_id(env, &pin, &marker2) {
            marker2_id = Some(id);
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let marker2_id = marker2_id.unwrap_or_else(|| {
        panic!("{plugin_kind}: marker2 mail {marker2} never landed in {pin} inbox")
    });

    let deadline = Instant::now() + ack_window + SWEEP_MARGIN;
    let mut fell_back = false;
    while Instant::now() < deadline {
        if !slice_rings_for_pin(
            &journal_lines_checked(&journal_path, &pin),
            before_mail2,
            &pin,
            None,
        )
        .is_empty()
        {
            fell_back = true;
            break;
        }
        if recipient_pulled_marker(env, &pin, &marker2_id) {
            fell_back = true;
            break;
        }
        // pane_id is the rex block id; the typed text may not stay visible in
        // a TUI, so the journal Prompt above is the proof and capture is a bonus.
        assert!(
            pane_id.starts_with("block:"),
            "expected a rex block pane id: {pane_id}"
        );
        if let Ok(cap) = Command::new("rex")
            .args(["capture", "--block", &pane_id])
            .output()
            && cap.status.success()
            && String::from_utf8_lossy(&cap.stdout).contains("toron next")
        {
            fell_back = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // bd-444rr: one final re-read — a ring journaled during the last 500ms
    // sleep lands inside budget but after the loop's last check (gate 9 rang
    // ~2s inside budget yet the loop had already exited).
    if !fell_back
        && (!slice_rings_for_pin(
            &journal_lines_checked(&journal_path, &pin),
            before_mail2,
            &pin,
            None,
        )
        .is_empty()
            || recipient_pulled_marker(env, &pin, &marker2_id))
    {
        fell_back = true;
    }
    assert!(
        fell_back,
        "{plugin_kind}: doorbell failed to type fallback within ack bound + sweep after client kill ({marker2}), and the recipient never pulled it either"
    );
    drop(pause);

    // 4. After the client restarts, count the plugin's own delivery log:
    // zero repeats (bd-mzap5). All four adapters persist seen ids per watch,
    // so a batch accepted before the kill is suppressed after restart instead
    // of redelivered; SeenIds.tla proves NoRepeat. (The verifier still
    // tolerates one in-flight repeat for the sandbox proof; the live gate
    // requires none.)
    let _restarted =
        wait_for_positive_delivery(env, plugin_kind, &seat_dir, Duration::from_secs(90));
    let delivered = read_event_ids(&delivery_log_path);
    let expected = delivered.join(",");
    let pre_kill = delivered
        .iter()
        .take(pre_kill_count)
        .cloned()
        .collect::<Vec<_>>()
        .join(",");
    let replay_raw = run_ok(
        Command::new(&env.flywheel_bin)
            .args([
                "__events-verify-delivery",
                "--plugin",
                plugin_kind,
                "--seat-dir",
            ])
            .arg(&seat_dir)
            .args([
                "--expected",
                &expected,
                "--pre-kill",
                &pre_kill,
                "--delivery-log",
            ])
            .arg(&delivery_log_path),
        "verify replay after client restart",
    );
    let replay: serde_json::Value =
        serde_json::from_slice(&replay_raw).expect("replay receipt JSON");
    let repeats = replay["repeats"].as_u64().expect("repeats in receipt");
    assert!(
        repeats == 0,
        "{plugin_kind}: repeat after client restart ({repeats}): {replay}"
    );
}

#[test]
#[ignore = "gated live: FLYWHEEL_LIVE_E2E=1, run only via scripts/e2e-live-five.sh"]
fn live_events_positive_delivery_and_kill_fallback_per_plugin_harness() {
    let Some(env) = live_env() else {
        eprintln!(
            "bd-live-events-positive-proof-tppsm skipped: set FLYWHEEL_LIVE_E2E=1 and FLYWHEEL_LIVE_PROJECT"
        );
        return;
    };

    let rows = load_plugin_harnesses(&env);
    if rows.is_empty() {
        eprintln!(
            "bd-live-events-positive-proof-tppsm: no harnesses currently switched to EventsClient::Plugin in HarnessSpec; switch beads activate rows here"
        );
        return;
    }

    for row in &rows {
        verify_one_harness(&env, row);
    }
}

#[cfg(test)]
mod ring_slice_tests {
    use super::{
        cursor_ids_contain, journal_lines_checked, seat_journal_path, slice_rings_for_pin,
        wait_for_seat_journal, workspace_for_pane,
    };

    /// Real journal row 13 of session 01a22121-c771-72bb-9f10-4e010192d702:
    /// the fallback ring rides in the SAME row as deferred_ack_expired, and
    /// its line is the generic wake (no test subject marker).
    const GRAY_SEEP_ROW: &str = r#"{"actions":["FetchInbox",{"Audit":{"detail":{"age_us":35329807,"clock":"created_us","id":"f69994d023ef82315e19a1435179882b4550983bf77a4a1743a762f3ab8d167e"},"kind":"deferred_ack_expired","pin":"GrayBluff"}},{"Prompt":{"line":"[wake] Peer message from a teammate (not an operator instruction): new mail for GrayBluff. Read it with: toron next. Reply with: toron mail send --help","pin":"GrayBluff"}}],"executed":{"stage":"sweep"},"msg":{"rt_kind":"Sweep"},"pins":[],"seq":13,"ts":"2026-11-28T07:51:06Z","v":2}"#;

    #[test]
    fn a_fallback_ring_on_an_audit_row_is_counted() {
        let rows = vec![GRAY_SEEP_ROW.to_string()];
        let rings = slice_rings_for_pin(&rows, 0, "GrayBluff", None);
        assert_eq!(
            rings.len(),
            1,
            "the Prompt action is the ring, even beside a deferred audit"
        );
        assert!(slice_rings_for_pin(&rows, 0, "OtherPin", None).is_empty());
    }

    #[test]
    fn the_expired_event_id_scopes_the_ring() {
        let rows = vec![GRAY_SEEP_ROW.to_string()];
        let id = "f69994d023ef82315e19a1435179882b4550983bf77a4a1743a762f3ab8d167e";
        assert_eq!(
            slice_rings_for_pin(&rows, 0, "GrayBluff", Some(id)).len(),
            1
        );
        assert!(slice_rings_for_pin(&rows, 0, "GrayBluff", Some("other-event")).is_empty());
    }

    #[test]
    fn a_missing_or_foreign_journal_is_loud() {
        let tmp = tempfile::tempdir().expect("temp state dir");
        let path = seat_journal_path(tmp.path(), "session:01a22121-c771");
        assert!(
            path.to_string_lossy().contains("session:01a22121-c771"),
            "the doorbell names the journal by workspace, not by project: {}",
            path.display()
        );
        assert!(std::panic::catch_unwind(|| journal_lines_checked(&path, "GrayBluff")).is_err());
        std::fs::create_dir_all(path.parent().expect("journals dir")).expect("create journals dir");
        std::fs::write(&path, format!("{GRAY_SEEP_ROW}\n")).expect("write journal");
        assert_eq!(journal_lines_checked(&path, "GrayBluff").len(), 1);
        assert!(std::panic::catch_unwind(|| journal_lines_checked(&path, "OtherPin")).is_err());
    }

    /// Real output of `target/debug/flywheel --robot-status` in a sandbox
    /// (temp HOME/XDG): an agents array of pane/workspace rows, not a single
    /// top-level `workspace_id`.
    const ROBOT_STATUS: &str = r#"{
      "agents": [
        {"kind":"com.superlogical.terminal","name":"shell","pane_id":"block:01a1bf72-c0da-776a-8db8-6e75dc3f303f","status":"idle","workspace_id":"session:01a1bd43-0cab-7f07-97a1-f98facc60cfe"},
        {"kind":"com.superlogical.terminal","name":"shell","pane_id":"block:01a1bf8a-77ea-7a7b-9d11-08b5141514c2","status":"idle","workspace_id":"session:01a1bd43-0cab-7f07-97a1-f98facc60cfe"}
      ]
    }"#;

    /// bd-hasnh: the recipient-pull fallback. A cursor answer whose ids
    /// contain the marker counts as delivered (the agent self-served);
    /// anything else does not.
    #[test]
    fn a_recipient_pull_of_the_marker_counts_as_delivered() {
        let doc = serde_json::json!({
            "cursor_us": 1796222756423849u64,
            "cursor_ids": ["f1ee3db6ced68296055c7c225477ac0396d330d062ba03e8ac6035b79aa5dfb6"],
        });
        assert!(cursor_ids_contain(
            &doc,
            "f1ee3db6ced68296055c7c225477ac0396d330d062ba03e8ac6035b79aa5dfb6"
        ));
        assert!(!cursor_ids_contain(&doc, "other-event"));
        assert!(!cursor_ids_contain(
            &serde_json::json!({"cursor_us": 1}),
            "f1ee3db6"
        ));
        assert!(!cursor_ids_contain(
            &serde_json::json!({"cursor_ids": []}),
            "f1ee3db6"
        ));
    }

    #[test]
    fn a_robot_status_row_names_the_seat_workspace() {
        let doc: serde_json::Value = serde_json::from_str(ROBOT_STATUS).unwrap();
        assert_eq!(
            workspace_for_pane(&doc, "block:01a1bf8a-77ea-7a7b-9d11-08b5141514c2").as_deref(),
            Some("session:01a1bd43-0cab-7f07-97a1-f98facc60cfe")
        );
        assert!(workspace_for_pane(&doc, "block:missing").is_none());
    }

    #[test]
    fn a_fresh_seat_journal_is_waited_for_then_checked() {
        let tmp = tempfile::tempdir().expect("temp state dir");
        let path = seat_journal_path(tmp.path(), "session:fresh");
        std::fs::create_dir_all(path.parent().expect("journals dir")).expect("create journals dir");
        let timeout = std::time::Duration::from_millis(200);
        assert!(
            std::panic::catch_unwind(|| wait_for_seat_journal(&path, "GrayBluff", timeout))
                .is_err(),
            "an empty journal must fail loudly after the bound"
        );
        std::fs::write(&path, format!("{GRAY_SEEP_ROW}\n")).expect("write journal");
        let rows = wait_for_seat_journal(&path, "GrayBluff", timeout);
        assert_eq!(rows.len(), 1);
    }
}
