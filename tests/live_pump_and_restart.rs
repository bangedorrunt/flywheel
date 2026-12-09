//! bd-dotnx: gated live S12 (daemon-pump) + S11 (daemon-restart) legs.
//!
//! Run only through `FLYWHEEL_LIVE_E2E=1 bash scripts/e2e-live-five.sh`.
//! Every test is `#[ignore]`d AND gated, so a plain `cargo test` never runs it.
//!
//! - S12: the daemon-pump witness leg. It stays as the pump witness and
//!   skips with a printed reason: no daemon-pump harness is allowed in
//!   tests (pi/opencode only). The five suites share one gate session
//!   and project, so the extra seat joins the live fleet (`spawn --join`)
//!   instead of a fresh spawn once a servable pump harness returns.
//! - S11: a sandbox toron daemon restart keeps one queued wake (exactly-once).
//!   The sandbox owns its HOME, XDG_* homes, data dir and operator key, and
//!   the daemon env carries no TORON_MCP_URL / TORON_OPERATOR_KEY /
//!   TORON_KEY_PASSPHRASE* — the real ~/.config/toron is never opened.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const GATE: &str = "FLYWHEEL_LIVE_E2E";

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

fn run(bin: &str, args: &[&str]) -> std::process::Output {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("{bin} {}: {e}", args.join(" ")))
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn have_cli(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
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

/// First servable daemon-pump harness (bd-dotnx). The pick list is empty by
/// operator rule (2026-12-04: every test seat is pi or opencode, and neither
/// rides the daemon pump). S12 therefore always skips with the plain reason
/// below — the leg stays as the pump witness. To re-enable, put a servable
/// pump harness back in PICK_CANDIDATES.
fn pump_harness() -> Option<&'static str> {
    pick_pump_harness(PICK_CANDIDATES, have_cli)
}

/// Daemon-pump candidates the S12 leg may spawn. Empty by operator rule
/// (2026-12-04: every test seat is pi or opencode, and neither rides the
/// daemon pump). S12 therefore always skips with the plain reason below —
/// the leg stays as the pump witness. To re-enable, put a servable pump
/// harness back in this list.
const PICK_CANDIDATES: &[&str] = &[];

/// First installed daemon-pump candidate. The pick list is
/// empty (no servable pump harness may run in tests), so this always
/// returns None; the mechanism stays tested for the day one returns.
fn pick_pump_harness<'a>(
    candidates: &[&'a str],
    installed: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    candidates.iter().copied().find(|h| installed(h))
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

#[test]
#[ignore = "gated live S12: FLYWHEEL_LIVE_E2E=1, run only via scripts/e2e-live-five.sh"]
fn daemon_pump_seat_receives_mail_without_double_ring() {
    let model = live_model();
    if !enabled() {
        eprintln!("{GATE} unset — S12 pump witness skipped");
        return;
    }
    let Some(harness) = pump_harness() else {
        // Operator rule (2026-12-04): no daemon-pump harness may run in
        // tests. S12 stays as the pump witness and skips here.
        eprintln!("S12 skipped: no daemon-pump harness allowed in tests (pi/opencode only)");
        return;
    };
    let project = live_var("FLYWHEEL_LIVE_PROJECT");
    let bin = flywheel();
    let tb = toron();

    // The five suites share one gate session and project: add one seat to the
    // live fleet (spawn --join only attaches and adds nothing).
    let added = run(
        &bin,
        &[
            "add",
            &project,
            "--kind",
            &format!("{harness}=1"),
            "--model",
            &model,
        ],
    );
    assert!(added.status.success(), "add {harness}: {}", text(&added));

    let status = run(&bin, &["swarm", "status", &project, "--json"]);
    assert!(status.status.success(), "status: {}", text(&status));
    let doc: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    let pin = doc["seats"]
        .as_array()
        .and_then(|rows| rows.iter().find(|s| s["harness"] == harness))
        .and_then(|s| s["pin"].as_str())
        .unwrap_or_else(|| panic!("no spawned {harness} seat: {doc}"))
        .to_string();

    struct Retire<'a> {
        bin: &'a str,
        project: &'a str,
        pin: String,
    }
    impl Drop for Retire<'_> {
        fn drop(&mut self) {
            let _ = Command::new(self.bin)
                .args([
                    "retire",
                    &self.pin,
                    "--project",
                    self.project,
                    "--force-working",
                ])
                .stdin(Stdio::null())
                .output();
        }
    }
    let _retire = Retire {
        bin: &bin,
        project: &project,
        pin: pin.clone(),
    };

    let sender = "CobaltRidge";
    let boot = run(
        &tb,
        &["agent", "bootstrap", "--project", &project, "--as", sender],
    );
    assert!(boot.status.success(), "bootstrap sender: {}", text(&boot));

    let marker = format!("pump-{harness}-{}", std::process::id());
    let sent = run(
        &bin,
        &[
            "mail",
            "send",
            "--project",
            &project,
            "--as",
            sender,
            "--to",
            &pin,
            "--subject",
            &marker,
            "--body",
            &marker,
        ],
    );
    assert!(sent.status.success(), "mail send: {}", text(&sent));

    let got = poll_secs(90, || {
        let inbox = run(
            &tb,
            &[
                "mail",
                "inbox",
                "--project",
                &project,
                "--as",
                &pin,
                "--json",
            ],
        );
        inbox.status.success() && text(&inbox).contains(&marker)
    });
    assert!(got, "{harness} seat {pin} never received {marker}");

    // No doorbell double ring: at most one Prompt row for the pin in the ack window.
    if let Ok(state) = std::env::var("FLYWHEEL_LIVE_STATE_DIR") {
        let ws = run(&bin, &["--robot-status"]);
        if ws.status.success()
            && let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&ws.stdout)
        {
            let journals: Vec<PathBuf> = doc
                .get("agents")
                .and_then(serde_json::Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|a| a.get("workspace_id").and_then(serde_json::Value::as_str))
                        .map(|w| {
                            PathBuf::from(&state)
                                .join("journals")
                                .join(format!("{w}.jsonl"))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let rings: usize = journals
                .iter()
                .filter_map(|p| std::fs::read_to_string(p).ok())
                .flat_map(|s| s.lines().map(str::to_string).collect::<Vec<_>>())
                .filter(|l| l.contains(&pin) && l.contains("Prompt"))
                .count();
            assert!(rings <= 1, "doorbell rang {rings}x for {marker}, want <=1");
        }
    }
}

/// A fully-isolated sandbox toron home: temp HOME, XDG_* homes and data dir,
/// plus a freshly generated sandbox operator key. The daemon env built from
/// this carries no TORON_MCP_URL / TORON_OPERATOR_KEY / TORON_KEY_PASSPHRASE*,
/// so the real ~/.config/toron is never opened. The operator key and every
/// agent key are encrypted with the dev default (no passphrase vars set), and
/// no real key material is ever read, printed or rewritten here.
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

        // The REAL config home the sandbox must never touch. Read only the
        // directory path here — never key contents.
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

    /// Base env for the sandbox daemon: isolated homes + data dir, secrets
    /// unset. The daemon serves MCP itself; it must NOT see TORON_MCP_URL.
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

    /// Env for sandbox client calls: same isolation, plus the daemon's URL.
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

    /// Fail if any daemon log touched the real config home.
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

/// Last lines of a daemon log, for failure messages. The sandbox temp dir is
/// dropped with the test, so a bare path would leave the next gate run blind.
fn log_tail(path: &Path) -> String {
    let body = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = body.lines().collect();
    let start = lines.len().saturating_sub(30);
    lines[start..].join("\n")
}

fn inbox_hits(out: &std::process::Output, marker: &str) -> usize {
    let body = text(out);
    // `mail inbox --json` answers either a bare array or {"messages": [...]}.
    let rows: Vec<serde_json::Value> = match serde_json::from_str::<serde_json::Value>(body.trim())
    {
        Ok(serde_json::Value::Array(rows)) => rows,
        Ok(doc) => doc
            .get("messages")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_else(|| panic!("unexpected inbox shape: {body}")),
        Err(_) => panic!("inbox is not JSON: {body}"),
    };
    rows.iter()
        .filter(|r| {
            r.get("subject")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.contains(marker))
        })
        .count()
}

#[test]
#[ignore = "gated live S11: FLYWHEEL_LIVE_E2E=1, run only via scripts/e2e-live-five.sh"]
fn sandbox_daemon_restart_keeps_one_queued_wake() {
    if !enabled() {
        eprintln!("{GATE} unset — S11 restart witness skipped");
        return;
    }
    let tb = toron();
    let sb = Sandbox::setup(&tb);

    // Spare port only: never the live daemon port or the live store.
    let port: u16 = 17300 + (std::process::id() % 500) as u16;
    assert_ne!(port, 18080, "never use the live daemon port");
    let addr = format!("127.0.0.1:{port}");
    let url = format!("http://{addr}/mcp");
    let log1 = sb.state.join("daemon1.log");
    let log2 = sb.state.join("daemon2.log");

    let daemon = sb
        .daemon_cmd(&tb, &addr, &log1)
        .spawn()
        .expect("sandbox toron serve");
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
        }
    }
    let mut guard = Kill(daemon);

    let project = format!("e2e-restart-{}", std::process::id());
    let pin = "RestartProbe";
    // The daemon is up once it ANSWERS, even with "no local key": inbox
    // refuses an unregistered pin, so bootstrap the seat (and the sender)
    // only after the daemon responds.
    let up = poll_secs(20, || {
        let probe = sb.client_cmd(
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
        probe.status.success() || text(&probe).contains("no local key")
    });
    assert!(
        up,
        "sandbox daemon never came up on {addr}:\n{}",
        log_tail(&log1)
    );
    for who in [pin, "CobaltRidge"] {
        let boot = sb.client_cmd(
            &tb,
            &["agent", "bootstrap", "--project", &project, "--as", who],
            &url,
        );
        assert!(
            boot.status.success(),
            "bootstrap {who}:\n{}\n--- daemon log ---\n{}",
            text(&boot),
            log_tail(&log1)
        );
    }

    let marker = format!("restart-{}", std::process::id());
    let sent = sb.client_cmd(
        &tb,
        &[
            "mail",
            "send",
            "--project",
            &project,
            "--as",
            "CobaltRidge",
            "--to",
            pin,
            "--subject",
            &marker,
            "--body",
            &marker,
        ],
        &url,
    );
    assert!(
        sent.status.success(),
        "send:\n{}\n--- daemon log ---\n{}",
        text(&sent),
        log_tail(&log1)
    );

    // Restart the daemon with the wake queued.
    let _ = guard.0.kill();
    let _ = guard.0.wait();
    guard.0 = sb
        .daemon_cmd(&tb, &addr, &log2)
        .spawn()
        .expect("sandbox toron restart");

    let back = poll_secs(20, || {
        sb.client_cmd(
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
        )
        .status
        .success()
    });
    assert!(
        back,
        "sandbox daemon did not restart on {addr}:\n{}",
        log_tail(&log2)
    );

    // Exactly-once: one inbox message carries the marker.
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
    let hits = inbox_hits(&inbox, &marker);
    assert_eq!(
        hits,
        1,
        "queued wake must survive restart exactly once: {}",
        text(&inbox)
    );

    // The sandbox must never have opened the operator's real config home.
    sb.assert_no_real_config_use(&[&log1, &log2]);
    assert!(
        sb.key_path.is_file(),
        "sandbox key must exist (the daemon ran on it, not the real key)"
    );
}

#[cfg(test)]
mod pump_pick_tests {
    use super::pick_pump_harness;

    fn installed(names: &[&str]) -> impl Fn(&str) -> bool {
        let owned: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        move |h: &str| owned.iter().any(|n| n == h)
    }

    #[test]
    fn first_installed_candidate_wins() {
        assert_eq!(
            pick_pump_harness(&["alpha", "beta"], installed(&["alpha", "beta"])),
            Some("alpha")
        );
        assert_eq!(
            pick_pump_harness(&["alpha", "beta"], installed(&["beta"])),
            Some("beta")
        );
    }

    #[test]
    fn empty_pick_list_selects_nothing() {
        assert!(
            super::PICK_CANDIDATES.is_empty(),
            "no daemon-pump harness may run in tests"
        );
        assert_eq!(
            pick_pump_harness(super::PICK_CANDIDATES, installed(&["alpha", "beta"])),
            None,
            "no daemon-pump harness may run in tests"
        );
        assert_eq!(pick_pump_harness(&[] as &[&str], installed(&[])), None);
    }

    #[test]
    fn nothing_installed_selects_nothing() {
        assert_eq!(pick_pump_harness(&["alpha", "beta"], installed(&[])), None);
    }
}
