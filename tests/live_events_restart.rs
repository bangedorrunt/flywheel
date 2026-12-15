//! bd-wx187 (S21): a toron restart with idle seats brings every events
//! watch back.
//!
//! Run only through `FLYWHEEL_LIVE_E2E=1 bash scripts/e2e-live-five.sh`.
//! Every test is `#[ignore]`d AND gated, so a plain `cargo test` never runs it.
//!
//! Two idle opencode seats run against a sandbox toron daemon on a spare
//! port (never :18080, never the live store). Both restarts land with the
//! seats idle — no input to either seat — and every watch in each seat's
//! mcp-events state must reach `active` within 60 s of each restart. One
//! addressed mail per seat is then delivered exactly once by the plugin
//! with no doorbell ring.
//!
//! This scenario bites on mcp-events abef7812 (unref'd retry timers on an
//! idle serve loop) and on the pre-abef7812 manager start path: a refused
//! or dropped connect with no further wake-up left watches retrying
//! forever, which three manual live restarts caught before this test
//! existed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const GATE: &str = "FLYWHEEL_LIVE_E2E";
const SENDER: &str = "CobaltRidge";

fn enabled() -> bool {
    std::env::var(GATE).ok().as_deref() == Some("1")
}

fn live_var(key: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| panic!("{GATE}=1 requires {key}"))
}

fn flywheel() -> String {
    std::env::var("FLYWHEEL_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_flywheel").to_string())
}

fn toron() -> String {
    std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string())
}

/// Gate 45: the model every live spawn uses.
fn live_model() -> String {
    std::env::var("FLYWHEEL_LIVE_MODEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "harness-default".to_string())
}

fn state_dir() -> PathBuf {
    if let Ok(v) = std::env::var("FLYWHEEL_LIVE_STATE_DIR")
        && !v.trim().is_empty()
    {
        return PathBuf::from(v);
    }
    if let Ok(v) = std::env::var("XDG_STATE_HOME")
        && !v.trim().is_empty()
    {
        return PathBuf::from(v).join("flywheel");
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/flywheel")
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn run_ok(cmd: &mut Command, label: &str) -> Vec<u8> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("{label}: failed to execute: {e}"));
    assert!(
        out.status.success(),
        "{label}: exited {}:\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn poll_secs(secs: u64, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

fn seg(raw: &str) -> String {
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

/// Fully-isolated sandbox toron home (mirrors live_pump_and_restart): temp
/// HOME/XDG/data dir plus a freshly generated sandbox operator key. The
/// daemon env carries no TORON_MCP_URL / TORON_OPERATOR_KEY /
/// TORON_KEY_PASSPHRASE*, so the real ~/.config/toron is never opened.
struct Sandbox {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    key_path: PathBuf,
    real_config_toron: String,
}

impl Sandbox {
    fn setup(tb: &str) -> Self {
        let tmp = tempfile::tempdir().expect("temp dir");
        let home = tmp.path().join("home");
        let config = tmp.path().join("config");
        let data = tmp.path().join("data");
        let state = tmp.path().join("state");
        for d in [&home, &config, &data, &state] {
            std::fs::create_dir_all(d).expect("sandbox dir");
        }
        let key_path = config.join("toron").join("operator_nsec");
        std::fs::create_dir_all(key_path.parent().unwrap()).expect("sandbox key dir");
        let real_home = std::env::var("HOME").unwrap_or_default();
        let real_config_toron = format!("{real_home}/.config/toron");
        for var in ["TORON_MCP_URL", "TORON_OPERATOR_KEY"] {
            assert!(
                std::env::var(var).is_err()
                    || !std::env::var(var)
                        .unwrap_or_default()
                        .contains(&real_config_toron),
                "gate env {var} must not pin the sandbox at the real config home"
            );
        }
        let keygen = Command::new(tb)
            .args(["key", "generate", "--role", "operator", "--out"])
            .arg(&key_path)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_STATE_HOME", &state)
            .env("TORON_DATA_DIR", data.join("toron"))
            .env_remove("TORON_MCP_URL")
            .env_remove("TORON_OPERATOR_KEY")
            .env_remove("TORON_KEY_PASSPHRASE")
            .env_remove("TORON_KEY_PASSPHRASE_FILE")
            .stdin(Stdio::null())
            .output()
            .expect("sandbox key generate");
        assert!(
            keygen.status.success(),
            "sandbox key generate failed: {}",
            text(&keygen)
        );
        assert!(key_path.is_file(), "sandbox operator key missing");
        Self {
            _tmp: tmp,
            home,
            config,
            data,
            state,
            key_path,
            real_config_toron,
        }
    }

    fn data_dir(&self) -> PathBuf {
        self.data.join("toron")
    }

    fn daemon_cmd(&self, tb: &str, addr: &str, log: &Path) -> Command {
        let file = std::fs::File::create(log).expect("daemon log file");
        let mut cmd = Command::new(tb);
        cmd.args(["serve", "--mcp-http", addr])
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_STATE_HOME", &self.state)
            .env("TORON_DATA_DIR", self.data_dir())
            .env_remove("TORON_MCP_URL")
            .env_remove("TORON_OPERATOR_KEY")
            .env_remove("TORON_KEY_PASSPHRASE")
            .env_remove("TORON_KEY_PASSPHRASE_FILE")
            .stdin(Stdio::null())
            .stdout(file.try_clone().expect("clone log handle"))
            .stderr(file);
        cmd
    }

    fn client_cmd(&self, tb: &str, args: &[&str], url: &str) -> std::process::Output {
        Command::new(tb)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_STATE_HOME", &self.state)
            .env("TORON_DATA_DIR", self.data_dir())
            .env("TORON_MCP_URL", url)
            .env_remove("TORON_OPERATOR_KEY")
            .env_remove("TORON_KEY_PASSPHRASE")
            .env_remove("TORON_KEY_PASSPHRASE_FILE")
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|e| panic!("sandbox client {}: {e}", args.join(" ")))
    }

    fn assert_no_real_config_use(&self, logs: &[&Path]) {
        for log in logs {
            let body = std::fs::read_to_string(log).unwrap_or_default();
            assert!(
                !body.contains(&self.real_config_toron),
                "sandbox leak: daemon log {} mentions the real {}",
                log.display(),
                self.real_config_toron
            );
            assert!(
                !body.contains("nostr key failure"),
                "sandbox daemon failed to unlock its key: {}",
                body.lines().last().unwrap_or_default()
            );
        }
    }
}

fn log_tail(path: &Path) -> String {
    let body = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = body.lines().collect();
    let start = lines.len().saturating_sub(30);
    lines[start..].join("\n")
}

struct DaemonGuard {
    child: std::process::Child,
    round: u64,
}

impl DaemonGuard {
    fn restart(&mut self, sb: &Sandbox, tb: &str, addr: &str) -> PathBuf {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.round += 1;
        let log = sb.state.join(format!("daemon{}.log", self.round + 1));
        self.child = sb
            .daemon_cmd(tb, addr, &log)
            .spawn()
            .expect("sandbox toron restart");
        log
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn journal_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn seat_journal_path(state: &Path, workspace: &str) -> PathBuf {
    doorbell_rt::FileStore::new(state).journal_file(workspace)
}

fn workspace_for_pane(doc: &serde_json::Value, pane_id: &str) -> Option<String> {
    doc.get("agents")?
        .as_array()?
        .iter()
        .find(|agent| agent.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane_id))?
        .get("workspace_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn slice_rings_for_pin(lines: &[String], start_idx: usize, pin: &str) -> Vec<String> {
    lines
        .iter()
        .skip(start_idx)
        .filter_map(|line| {
            let doc = serde_json::from_str::<serde_json::Value>(line).ok()?;
            let actions = doc.get("actions")?.as_array()?;
            let effect = doc.pointer("/executed/effect");
            let gated_out = effect.is_some_and(|e| {
                e.get("allowed").and_then(serde_json::Value::as_u64) == Some(0)
                    && e.get("gated")
                        .and_then(serde_json::Value::as_u64)
                        .is_some_and(|g| g > 0)
            });
            let rang = !gated_out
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

fn read_event_ids(path: &Path) -> Vec<String> {
    journal_lines(path)
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|doc| {
            // Rows carry mail_id (the toron mail id this test resolves
            // from the inbox); older rows without it fall back to event_id.
            doc.get("mail_id")
                .and_then(serde_json::Value::as_str)
                .or_else(|| doc.get("event_id").and_then(serde_json::Value::as_str))
                .map(str::to_string)
        })
        .collect()
}

/// bd-uiyf7: the dispatcher child for this project must run against the
/// sandbox store, or the no-ring assert below can never fail. Spawn writes
/// the owner hint from its own env (which the test points at the sandbox);
/// assert the newest hint for the project carries both sandbox vars.
fn assert_sandbox_hint(state: &Path, project: &str, url: &str, data_dir: &Path) {
    let dir = state.join("owner-hints");
    let mut newest: Option<(std::time::SystemTime, serde_json::Value)> = None;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let Ok(body) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(doc) = serde_json::from_str::<serde_json::Value>(&body) else {
                continue;
            };
            if doc.get("project").and_then(serde_json::Value::as_str) != Some(project) {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if newest.as_ref().is_none_or(|(at, _)| modified >= *at) {
                newest = Some((modified, doc));
            }
        }
    }
    let hint = newest
        .map(|(_, doc)| doc)
        .unwrap_or_else(|| panic!("no owner hint for {project} under {}", dir.display()));
    let env = hint.get("env").cloned().unwrap_or(serde_json::Value::Null);
    assert_eq!(
        env.get("TORON_MCP_URL").and_then(serde_json::Value::as_str),
        Some(url),
        "owner hint env must carry the sandbox TORON_MCP_URL: {env}"
    );
    assert_eq!(
        env.get("TORON_DATA_DIR")
            .and_then(serde_json::Value::as_str),
        Some(&*data_dir.to_string_lossy()),
        "owner hint env must carry the sandbox TORON_DATA_DIR: {env}"
    );
}

/// Every watch in the seat's mcp-events state is `active` (and there is at
/// least one). Status comes from the seat's own state file, never pane text.
fn watches_all_active(seat_dir: &Path) -> bool {
    let path = seat_dir.join("state").join("watches.json");
    let Ok(body) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&body) else {
        return false;
    };
    let Some(watches) = doc.get("watches").and_then(serde_json::Value::as_array) else {
        return false;
    };
    !watches.is_empty()
        && watches
            .iter()
            .all(|w| w.get("status").and_then(serde_json::Value::as_str) == Some("active"))
}

fn wait_all_active(seat_dirs: &[PathBuf], secs: u64, label: &str) {
    let ok = poll_secs(secs, || seat_dirs.iter().all(|d| watches_all_active(d)));
    assert!(
        ok,
        "{label}: not every watch reached active within {secs}s: {:?}",
        seat_dirs
            .iter()
            .map(|d| {
                let body = std::fs::read_to_string(d.join("state").join("watches.json"))
                    .unwrap_or_default();
                (
                    d.display().to_string(),
                    body.chars().take(300).collect::<String>(),
                )
            })
            .collect::<Vec<_>>()
    );
}

#[test]
#[ignore = "gated live S21: FLYWHEEL_LIVE_E2E=1, run only via scripts/e2e-live-five.sh"]
fn toron_restart_with_idle_seats_brings_every_watch_back() {
    if !enabled() {
        eprintln!("{GATE} unset — S21 restart witness skipped");
        return;
    }
    let model = live_model();
    let tb = toron();
    let bin = flywheel();
    let sb = Sandbox::setup(&tb);

    let port: u16 = 17300 + (std::process::id() % 400) as u16;
    assert_ne!(port, 18080, "never use the live daemon port");
    let addr = format!("127.0.0.1:{port}");
    let url = format!("http://{addr}/mcp");
    // Every flywheel call talks to this sandbox toron, never the operator's
    // TORON_MCP_URL or the :18080 default (AGENTS.md: tests never touch it).
    let fw = || {
        let mut c = Command::new(&bin);
        c.env("TORON_MCP_URL", &url)
            .env("TORON_DATA_DIR", sb.data_dir())
            .env_remove("TORON_OPERATOR_KEY")
            .env_remove("TORON_KEY_PASSPHRASE")
            .env_remove("TORON_KEY_PASSPHRASE_FILE");
        c
    };
    let log1 = sb.state.join("daemon1.log");
    let mut daemon = DaemonGuard {
        child: sb
            .daemon_cmd(&tb, &addr, &log1)
            .spawn()
            .expect("sandbox toron serve"),
        round: 0,
    };

    let base = live_var("FLYWHEEL_LIVE_PROJECT");
    let project = format!("{base}-eventsrestart{}", std::process::id() % 100_000);
    let state = state_dir();

    struct Cleanup {
        bin: String,
        project: String,
        pins: Vec<String>,
        dir: Option<PathBuf>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for pin in &self.pins {
                let _ = Command::new(&self.bin)
                    .args(["retire", pin, "--project", &self.project, "--force-working"])
                    .stdin(Stdio::null())
                    .output();
            }
            let _ = Command::new(&self.bin)
                .args([
                    "kill",
                    &self.project,
                    "--force",
                    "--force-working",
                    "--reap-crews",
                ])
                .stdin(Stdio::null())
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
                    .stdin(Stdio::null())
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
                    .stdin(Stdio::null())
                    .output();
                let _ = std::fs::remove_file(format!(
                    "{}/.config/systemd/user/{}.service",
                    std::env::var("HOME").unwrap_or_default(),
                    self.project
                ));
            }
            if let Some(dir) = &self.dir
                && dir.file_name().and_then(|n| n.to_str()) == Some(self.project.as_str())
            {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
    let mut cleanup = Cleanup {
        bin: bin.clone(),
        project: project.clone(),
        pins: Vec::new(),
        dir: None,
    };

    let daemon_up = |sb: &Sandbox, tb: &str, url: &str, project: &str| {
        poll_secs(20, || {
            let probe = sb.client_cmd(
                tb,
                &[
                    "mail",
                    "inbox",
                    "--project",
                    project,
                    "--as",
                    SENDER,
                    "--json",
                ],
                url,
            );
            probe.status.success() || text(&probe).contains("no local key")
        })
    };
    assert!(
        daemon_up(&sb, &tb, &url, &project),
        "sandbox daemon never came up on {addr}:\n{}",
        log_tail(&log1)
    );

    // Project dir for spawn (init only creates the workspace dir).
    let init_out = run_ok(fw().arg("init").arg(&project), "flywheel init S21 project");
    cleanup.dir = String::from_utf8_lossy(&init_out)
        .lines()
        .filter_map(|line| line.strip_prefix("created "))
        .map(PathBuf::from)
        .find(|path| path.file_name().and_then(|n| n.to_str()) == Some(project.as_str()))
        .or_else(|| {
            std::env::var("FLYWHEEL_ROOT")
                .ok()
                .map(|root| PathBuf::from(root).join(&project))
        });

    let boot = sb.client_cmd(
        &tb,
        &["agent", "bootstrap", "--project", &project, "--as", SENDER],
        &url,
    );
    assert!(boot.status.success(), "bootstrap sender:\n{}", text(&boot));

    let delivery_dir = state.join("delivery-logs");
    std::fs::create_dir_all(&delivery_dir).expect("delivery log dir");
    let mut spawn_cmd = fw();
    spawn_cmd
        .env("FLYWHEEL_TEST_DELIVERY_LOG_DIR", &delivery_dir)
        .env("TORON_MCP_URL", &url)
        .env("TORON_DATA_DIR", sb.data_dir())
        .env_remove("TORON_OPERATOR_KEY")
        .env_remove("TORON_KEY_PASSPHRASE")
        .env_remove("TORON_KEY_PASSPHRASE_FILE")
        .args([
            "spawn",
            &project,
            "--kind",
            "opencode=2",
            "--model",
            &model,
            "--escape",
            "--yes",
        ]);
    run_ok(&mut spawn_cmd, "spawn two idle opencode seats (S21)");

    let status_raw = run_ok(
        fw().args(["swarm", "status", &project, "--json"]),
        "swarm status (S21)",
    );
    let status_doc: serde_json::Value = serde_json::from_slice(&status_raw).expect("status JSON");
    let mut pins: Vec<String> = status_doc["seats"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter(|s| s["harness"] == "opencode")
                .filter_map(|s| s["pin"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    pins.sort();
    pins.truncate(2);
    assert_eq!(pins.len(), 2, "want two opencode seats: {status_doc}");
    cleanup.pins = pins.clone();

    let seat_dirs: Vec<PathBuf> = pins
        .iter()
        .map(|pin| state.join("mcp-events").join(seg(&project)).join(seg(pin)))
        .collect();
    let delivery_logs: Vec<PathBuf> = pins
        .iter()
        .map(|pin| delivery_dir.join(format!("{}-{}.jsonl", seg(&project), seg(pin))))
        .collect();

    // Both seats idle and fully active before any restart.
    wait_all_active(&seat_dirs, 90, "initial connect");
    assert_sandbox_hint(&state, &project, &url, &sb.data_dir());

    // Plane status sanity (never pane text): both panes read idle|done.
    let status_raw = run_ok(fw().arg("--robot-status"), "robot status (S21 initial)");
    let status_doc: serde_json::Value =
        serde_json::from_slice(&status_raw).expect("robot status JSON");
    for pin in &pins {
        let pane_id = status_doc["agents"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|a| a["name"].as_str() == Some(pin.as_str()))
                    .and_then(|a| a["pane_id"].as_str().map(str::to_string))
            })
            .unwrap_or_else(|| panic!("no pane for {pin} in robot status"));
        let status = status_doc["agents"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|a| a["pane_id"].as_str() == Some(pane_id.as_str()))
                    .and_then(|a| a["status"].as_str().map(str::to_string))
            })
            .unwrap_or_default();
        assert!(
            status == "idle" || status == "done" || status == "unknown",
            "seat {pin} pane status before restart: {status:?}"
        );
    }

    // Restart 1: idle seats, no input. Every watch back within 60 s.
    let log2 = daemon.restart(&sb, &tb, &addr);
    assert!(
        daemon_up(&sb, &tb, &url, &project),
        "sandbox daemon did not restart (1) on {addr}:\n{}",
        log_tail(&log2)
    );
    wait_all_active(&seat_dirs, 60, "after restart 1");

    // Restart 2 immediately (within a minute of the first recovery).
    let log3 = daemon.restart(&sb, &tb, &addr);
    assert!(
        daemon_up(&sb, &tb, &url, &project),
        "sandbox daemon did not restart (2) on {addr}:\n{}",
        log_tail(&log3)
    );
    wait_all_active(&seat_dirs, 60, "after restart 2");

    // One addressed mail per seat: plugin delivery exactly once, no ring.
    // The sandbox hint assert above proves the dispatcher child runs
    // against this sandbox store; the journal-mid poll below proves the
    // host actually saw each mail before its silence counts as no-ring.
    let status_raw = run_ok(fw().arg("--robot-status"), "robot status (S21 journals)");
    let status_doc: serde_json::Value =
        serde_json::from_slice(&status_raw).expect("robot status JSON");
    let mut journal_starts: Vec<(String, PathBuf, usize)> = Vec::new();
    for pin in &pins {
        let pane_id = status_doc["agents"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|a| a["name"].as_str() == Some(pin.as_str()))
                    .and_then(|a| a["pane_id"].as_str().map(str::to_string))
            })
            .unwrap_or_else(|| panic!("no pane for {pin}"));
        let workspace = workspace_for_pane(&status_doc, &pane_id)
            .unwrap_or_else(|| panic!("no workspace for pane {pane_id}"));
        let journal = seat_journal_path(&state, &workspace);
        let lines = journal_lines(&journal);
        assert!(
            lines.iter().any(|l| l.contains(pin)),
            "doorbell journal {} never recorded {pin}; no-ring check would be vacuous",
            journal.display()
        );
        // Precondition (gate #11 flake): the host must demonstrably be
        // ticking AND watching this pin after the restarts before any
        // mail goes out — a fresh journal row naming the pin past the
        // snapshot above, bounded. Gate #11's journal stopped entirely
        // after seq20 while the child lived until retire; without this
        // wait the mid poll below cannot tell a sleeping host from a
        // blind one.
        let baseline = lines.len();
        let watching = poll_secs(90, || {
            let now = journal_lines(&journal);
            now.len() > baseline && now.iter().skip(baseline).any(|l| l.contains(pin))
        });
        assert!(
            watching,
            "doorbell journal {} stopped ticking for {pin} after the restarts; tail: {}",
            journal.display(),
            journal_lines(&journal)
                .iter()
                .rev()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        journal_starts.push((pin.clone(), journal, lines.len()));
    }

    let ack_window = Duration::from_micros(doorbell_core::EVENTS_ACK_BOUND_US);
    for (i, pin) in pins.iter().enumerate() {
        let marker = format!("s21-{}-{}", std::process::id(), i);
        let sent = sb.client_cmd(
            &tb,
            &[
                "mail",
                "send",
                "--project",
                &project,
                "--as",
                SENDER,
                "--to",
                pin,
                "--subject",
                &marker,
                "--body",
                &marker,
            ],
            &url,
        );
        assert!(sent.status.success(), "send to {pin}:\n{}", text(&sent));

        // Resolve this mail's id from the sandbox inbox, then wait for the
        // seat's own delivery log to record it exactly once.
        let mut mail_id: Option<String> = None;
        let found = poll_secs(30, || {
            let inbox = sb.client_cmd(
                &tb,
                &[
                    "mail",
                    "inbox",
                    "--project",
                    &project,
                    "--as",
                    pin,
                    "--json",
                ],
                &url,
            );
            if !inbox.status.success() {
                return false;
            }
            let body = String::from_utf8_lossy(&inbox.stdout).to_string();
            let rows: Vec<serde_json::Value> = serde_json::from_str::<serde_json::Value>(&body)
                .map(|doc| {
                    doc.get("messages")
                        .and_then(serde_json::Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            mail_id = rows.iter().find_map(|row| {
                let subject = row.get("subject").and_then(serde_json::Value::as_str)?;
                if subject.contains(&marker) {
                    row.get("id")?.as_str().map(str::to_string)
                } else {
                    None
                }
            });
            mail_id.is_some()
        });
        assert!(found, "mail {marker} never landed in {pin} sandbox inbox");
        let mail_id = mail_id.expect("resolved above");
        let log_path = &delivery_logs[i];
        let delivered = poll_secs(90, || {
            read_event_ids(log_path)
                .iter()
                .filter(|id| **id == mail_id)
                .count()
                >= 1
        });
        assert!(
            delivered,
            "plugin never delivered {marker} ({mail_id}) to {pin} within 90s; log={log_path:?}"
        );
        std::thread::sleep(Duration::from_secs(2));
        let hits = read_event_ids(log_path)
            .iter()
            .filter(|id| **id == mail_id)
            .count();
        assert_eq!(
            hits, 1,
            "plugin delivered {marker} to {pin} {hits}x, want exactly once"
        );

        // The doorbell host must have SEEN this mail (its id in a journal
        // row past the slice start) before silence counts as no-ring. A
        // blind host never writes the id, so this fails loud instead of
        // passing vacuously.
        let (_, journal, start_idx) = &journal_starts[i];
        let saw_mail = poll_secs(ack_window.as_secs() + 90, || {
            journal_lines(journal)
                .iter()
                .skip(*start_idx)
                .any(|line| line.contains(&mail_id))
        });
        assert!(
            saw_mail,
            "doorbell journal {} never recorded mail {mail_id} for {pin}; no-ring check would be vacuous; tail: {}",
            journal.display(),
            journal_lines(journal)
                .iter()
                .skip(*start_idx)
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    // Past the ack bound with plugin delivery done, the doorbell must not
    // have rung either seat.
    std::thread::sleep(ack_window + Duration::from_secs(5));
    for (pin, journal, start_idx) in &journal_starts {
        let rings = slice_rings_for_pin(&journal_lines(journal), *start_idx, pin);
        assert!(
            rings.is_empty(),
            "doorbell rang {pin} for plugin-delivered mail: {rings:?}"
        );
    }

    sb.assert_no_real_config_use(&[&log1, &log2, &log3]);
    assert!(
        sb.key_path.is_file(),
        "sandbox key must exist (the daemon ran on it, not the real key)"
    );
}
