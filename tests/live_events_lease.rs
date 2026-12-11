//! bd-f9rks (S25): a seat's lease renews while it runs and frees on
//! commit or death.
//!
//! Run only through `FLYWHEEL_LIVE_E2E=1 bash scripts/e2e-live-five.sh`.
//! Every test is `#[ignore]`d AND gated, so a plain `cargo test` never runs it.
//!
//! Sandbox toron daemon on a spare port (never :18080 or the live store),
//! daemon cwd inside the sandbox so its closed-bead ledger is the sandbox
//! one. Two idle opencode seats:
//!
//! 1. Seat A reserves a path with a short TTL and edits it. Seat-side
//!    renewals (the seat client's own heartbeat, as the pre-edit hook
//!    issues) keep the lease past its original expiry; the expiry moves.
//!    Seat B's conflict check stays denied even though seat A's reason
//!    names a bead closed in the REAL flywheel ledger — the ambient
//!    ledger is never read. `flywheel commit` of the edited path frees
//!    the lease; seat B then acquires it freely.
//! 2. Seat B reserves a second path (short TTL), edits it, stops
//!    renewing, and its pane is killed. Past expiry the lease reads
//!    held-dirty (seat A still blocked, holder not live), not free.
//!    Marking seat B's reason bead closed in the SANDBOX ledger then
//!    drops it at the conflict check — the wired port, and only it.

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
    ready()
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
/// HOME/XDG/data dir plus a freshly generated sandbox operator key.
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
            // The daemon's cwd is the sandbox state dir: its wired
            // closed-bead ledger reads .beads/issues.jsonl from here and
            // ancestors — never the gate repo's ambient ledger.
            .current_dir(&self.state)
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

    fn client_in(&self, tb: &str, dir: &Path, args: &[&str], url: &str) -> std::process::Output {
        let mut cmd = Command::new(tb);
        cmd.args(args)
            .current_dir(dir)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_STATE_HOME", &self.state)
            .env("TORON_DATA_DIR", self.data_dir())
            .env("TORON_MCP_URL", url)
            .env_remove("TORON_OPERATOR_KEY")
            .env_remove("TORON_KEY_PASSPHRASE")
            .env_remove("TORON_KEY_PASSPHRASE_FILE")
            .stdin(Stdio::null());
        cmd.output()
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
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn reserve_json(out: &std::process::Output) -> serde_json::Value {
    let body = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str(body.trim()).unwrap_or(serde_json::Value::Null)
}

fn lease_row<'a>(doc: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    doc.get("reservations")?
        .as_array()?
        .iter()
        .find(|r| r.get("path").and_then(serde_json::Value::as_str) == Some(path))
}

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

fn workspace_for_pane(doc: &serde_json::Value, pane_id: &str) -> Option<String> {
    doc.get("agents")?
        .as_array()?
        .iter()
        .find(|agent| agent.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane_id))?
        .get("workspace_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// A bead id closed in the REAL flywheel ledger (test-process cwd anchor),
/// used as a lease reason that must NOT reconcile against the sandbox
/// daemon. Falls back to a never-closed id if the ledger is unavailable.
fn ambient_closed_bead() -> String {
    let ledger = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".beads/issues.jsonl");
    if let Ok(body) = std::fs::read_to_string(&ledger) {
        for line in body.lines() {
            let Ok(doc) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let status = doc
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let closed = status == "closed" || status == "tombstone";
            if closed
                && let Some(id) = doc.get("id").and_then(serde_json::Value::as_str)
                && id.starts_with("bd-")
            {
                return id.to_string();
            }
        }
    }
    "bd-s25-ambient-never-matches".to_string()
}

#[test]
#[ignore = "gated live S25: FLYWHEEL_LIVE_E2E=1, run only via scripts/e2e-live-five.sh"]
fn lease_renews_frees_on_commit_and_holds_dirty_on_death() {
    if !enabled() {
        eprintln!("{GATE} unset — S25 lease lifecycle skipped");
        return;
    }
    let model = live_model();
    let tb = toron();
    let bin = flywheel();
    let sb = Sandbox::setup(&tb);
    let state = state_dir();

    let port: u16 = 17300 + (std::process::id() % 400) as u16;
    assert_ne!(port, 18080, "never use the live daemon port");
    let addr = format!("127.0.0.1:{port}");
    let url = format!("http://{addr}/mcp");
    let log_path = sb.state.join("daemon.log");
    let daemon = DaemonGuard {
        child: sb
            .daemon_cmd(&tb, &addr, &log_path)
            .spawn()
            .expect("sandbox toron serve"),
    };

    let base = live_var("FLYWHEEL_LIVE_PROJECT");
    let project = format!("{base}-lease{}", std::process::id() % 100_000);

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

    let daemon_up = poll_secs(20, || {
        let probe = sb.client_cmd(
            &tb,
            &[
                "mail",
                "inbox",
                "--project",
                &project,
                "--as",
                SENDER,
                "--json",
            ],
            &url,
        );
        probe.status.success() || text(&probe).contains("no local key")
    });
    assert!(
        daemon_up,
        "sandbox daemon never came up on {addr}:\n{}",
        log_tail(&log_path)
    );

    let init_out = run_ok(
        Command::new(&bin).arg("init").arg(&project),
        "flywheel init S25 project",
    );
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
    let project_dir = cleanup
        .dir
        .clone()
        .unwrap_or_else(|| panic!("S25 project dir unresolved from init output"));

    // The seat workspace is its own git repo: commit frees leases and the
    // dirty check reads this tree.
    run_ok(
        Command::new("git")
            .current_dir(&project_dir)
            .args(["init", "-q"]),
        "git init S25 project",
    );
    for (key, value) in [("user.email", "s25@invalid"), ("user.name", "S25 Probe")] {
        run_ok(
            Command::new("git")
                .current_dir(&project_dir)
                .args(["config", key, value]),
            "git config S25",
        );
    }
    run_ok(
        Command::new("git").current_dir(&project_dir).args([
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "s25 root",
        ]),
        "git root commit S25",
    );

    let boot = sb.client_cmd(
        &tb,
        &["agent", "bootstrap", "--project", &project, "--as", SENDER],
        &url,
    );
    assert!(boot.status.success(), "bootstrap sender:\n{}", text(&boot));

    let mut spawn_cmd = Command::new(&bin);
    spawn_cmd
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
    run_ok(&mut spawn_cmd, "spawn two idle opencode seats (S25)");

    let status_raw = run_ok(
        Command::new(&bin).args(["swarm", "status", &project, "--json"]),
        "swarm status (S25)",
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
    let (seat_a, seat_b) = (pins[0].clone(), pins[1].clone());
    let seat_dirs: Vec<PathBuf> = pins
        .iter()
        .map(|pin| state.join("mcp-events").join(seg(&project)).join(seg(pin)))
        .collect();
    let active = poll_secs(90, || seat_dirs.iter().all(|d| watches_all_active(d)));
    assert!(active, "S25 seats never reached all-active watches");

    let reserve = |args: &[&str]| sb.client_in(&tb, &project_dir, args, &url);
    let list_path = |path: &str| -> Option<(i64, bool)> {
        let out = reserve(&[
            "reserve",
            "list",
            "--project",
            &project,
            "--path",
            path,
            "--json",
        ]);
        if !out.status.success() {
            return None;
        }
        let doc = reserve_json(&out);
        lease_row(&doc, path).map(|r| {
            (
                r.get("expires_ts_us")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                r.get("holder_live")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            )
        })
    };
    let acquire = |pin: &str, path: &str, ttl: &str, reason: &str| {
        reserve(&[
            "reserve",
            "acquire",
            "--project",
            &project,
            "--as",
            pin,
            "--exclusive",
            "--ttl-secs",
            ttl,
            "--reason",
            reason,
            "--paths",
            path,
        ])
    };
    let granted_count = |out: &std::process::Output| -> usize {
        reserve_json(out)
            .get("granted")
            .and_then(serde_json::Value::as_array)
            .map(|rows| rows.len())
            .unwrap_or(0)
    };

    // Leg 1: renew while running, ambient ledger never read, commit frees.
    let path_a = "src/lease-a.rs";
    std::fs::create_dir_all(project_dir.join("src")).expect("src dir");
    std::fs::write(project_dir.join(path_a), "// s25 leg 1\n").expect("write pathA");
    let ambient_bead = ambient_closed_bead();
    let out = acquire(&seat_a, path_a, "9", &ambient_bead);
    assert_eq!(granted_count(&out), 1, "seat A acquire: {}", text(&out));
    let first_expiry = list_path(path_a).expect("lease A listed").0;
    // Seat-side heartbeat renewals every iteration of the poll: the lease
    // must survive past its original 9s expiry with the expiry moved.
    let survived = poll_secs(20, || {
        let r = reserve(&[
            "reserve",
            "renew",
            "--project",
            &project,
            "--as",
            &seat_a,
            "--paths",
            path_a,
            "--extend-secs",
            "9",
        ]);
        assert!(r.status.success(), "renew: {}", text(&r));
        let now_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as i64)
            .unwrap_or(0);
        match list_path(path_a) {
            Some((exp, _)) => exp > first_expiry && exp > now_us,
            None => false,
        }
    });
    assert!(survived, "lease A never renewed past its original expiry");
    let (later_expiry, _) = list_path(path_a).expect("lease A still listed");
    assert!(
        later_expiry > first_expiry,
        "lease A expiry did not move: {first_expiry} -> {later_expiry}"
    );

    // Seat B is blocked the whole time even though A's reason bead is
    // closed in the REAL ledger: the sandbox daemon reads only its own.
    let denied = acquire(&seat_b, path_a, "9", "s25-probe");
    assert_eq!(
        granted_count(&denied),
        0,
        "seat B must stay blocked by A's ambient-bead lease: {}",
        text(&denied)
    );

    let mut commit_cmd = Command::new(&bin);
    commit_cmd
        .current_dir(&project_dir)
        .env("AGENT_NAME", &seat_a)
        .env("TORON_MCP_URL", &url)
        .env("TORON_DATA_DIR", sb.data_dir())
        .env_remove("TORON_OPERATOR_KEY")
        .env_remove("TORON_KEY_PASSPHRASE")
        .env_remove("TORON_KEY_PASSPHRASE_FILE")
        .args(["commit", path_a, "-m", "s25: seat A edit"]);
    run_ok(&mut commit_cmd, "flywheel commit frees lease A");

    let freed = poll_secs(20, || list_path(path_a).is_none());
    assert!(freed, "commit did not free lease A");
    let out = acquire(&seat_b, path_a, "60", "s25-after-commit");
    assert_eq!(
        granted_count(&out),
        1,
        "seat B acquires freed path A: {}",
        text(&out)
    );
    let rel = reserve(&[
        "reserve",
        "release",
        "--project",
        &project,
        "--as",
        &seat_b,
        "--paths",
        path_a,
    ]);
    assert!(rel.status.success(), "release path A: {}", text(&rel));

    // Leg 2: edit, die uncommitted -> held-dirty; sandbox ledger drops it.
    let path_b = "src/lease-b.rs";
    std::fs::write(project_dir.join(path_b), "// s25 leg 2\n").expect("write pathB");
    let out = acquire(&seat_b, path_b, "6", "bd-s25-closed");
    assert_eq!(granted_count(&out), 1, "seat B acquire B: {}", text(&out));

    // Kill seat B's pane process tree without retire/release: close its rex
    // block. The lease then expires dirty; no renewal follows.
    let status_raw = run_ok(
        Command::new(&bin).arg("--robot-status"),
        "robot status (S25 kill)",
    );
    let status_doc: serde_json::Value =
        serde_json::from_slice(&status_raw).expect("robot status JSON");
    let pane_b = status_doc["agents"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|a| a["name"].as_str() == Some(seat_b.as_str()))
                .and_then(|a| a["pane_id"].as_str().map(str::to_string))
        })
        .unwrap_or_else(|| panic!("no pane for seat B {seat_b}"));
    let workspace_b = workspace_for_pane(&status_doc, &pane_b)
        .unwrap_or_else(|| panic!("no workspace for pane {pane_b}"));
    let closed = run_ok(
        Command::new("rex").args(["block", "close", "-s", &workspace_b, "-b", &pane_b]),
        "rex block close seat B",
    );
    let _ = closed;

    // Past expiry with dirty edits and a dead holder: seat A stays blocked
    // (held-dirty joins the hard-conflict tier), holder not live.
    let held_dirty = poll_secs(60, || match list_path(path_b) {
        Some((exp, live)) => {
            let now_us = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros() as i64)
                .unwrap_or(0);
            if exp > now_us || live {
                return false;
            }
            let probe = acquire(&seat_a, path_b, "9", "s25-probe-b");
            granted_count(&probe) == 0
        }
        None => false,
    });
    assert!(
        held_dirty,
        "seat B lease never read held-dirty (expired, dead holder, still blocking A)"
    );

    // Sandbox ledger marks B's reason closed: the wired reconcile drops
    // the held-dirty lease at the next conflict check and A acquires.
    let beads_dir = sb.state.join(".beads");
    std::fs::create_dir_all(&beads_dir).expect("sandbox beads dir");
    std::fs::write(
        beads_dir.join("issues.jsonl"),
        "{\"id\":\"bd-s25-closed\",\"status\":\"closed\"}\n",
    )
    .expect("write sandbox ledger");
    let dropped = poll_secs(60, || {
        let probe = acquire(&seat_a, path_b, "60", "s25-after-drop");
        granted_count(&probe) == 1
    });
    assert!(
        dropped,
        "sandbox-ledger closed bead did not drop seat B's held-dirty lease"
    );

    sb.assert_no_real_config_use(&[&log_path]);
    assert!(
        sb.key_path.is_file(),
        "sandbox key must exist (the daemon ran on it, not the real key)"
    );
    let _ = &daemon;
}
