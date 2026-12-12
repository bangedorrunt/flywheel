//! bd-z7c1q (S26): board numbers stay the same after the stream is
//! compacted.
//!
//! Run only through `FLYWHEEL_LIVE_E2E=1 bash scripts/e2e-live-five.sh`.
//! Every test is `#[ignore]`d AND gated, so a plain `cargo test` never runs it.
//!
//! A sandbox toron daemon on a spare port (never :18080 or the live store)
//! serves one board channel. Three posts take #1..#3. The daemon stops and
//! the stream's real compaction (`InboxStore::compact_stream`) drops every
//! row below #3; the daemon restarts. #3 still points at the same item, and
//! the next post — a reply by number, `#3 reply: ...` — takes #4: a shown
//! number is never reissued (`bd-board-number-max-bvx4t`) and reads by
//! number (`since_seq`) reach the right items. On the pre-fix COUNT(*)
//! numbering the post after compaction failed with SeqGap or reused #2.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const GATE: &str = "FLYWHEEL_LIVE_E2E";
const AUTHOR_A: &str = "CobaltRidge";
const AUTHOR_B: &str = "AmberFalcon";

fn enabled() -> bool {
    std::env::var(GATE).ok().as_deref() == Some("1")
}

fn toron() -> String {
    std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string())
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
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

/// Fully-isolated sandbox toron home (mirrors the S21/S25 live tests): temp
/// HOME/XDG/data dir plus a freshly generated sandbox operator key. Client
/// and daemon envs carry no ambient operator key, so the real
/// ~/.config/toron is never opened.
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

    fn db_path(&self) -> PathBuf {
        self.data_dir().join("index.sqlite")
    }

    fn daemon_cmd(&self, tb: &str, addr: &str, log: &Path) -> Command {
        let file = std::fs::File::create(log).expect("daemon log file");
        let mut cmd = Command::new(tb);
        cmd.args(["serve", "--mcp-http", addr])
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
    child: Option<std::process::Child>,
}

impl DaemonGuard {
    /// True while the daemon child runs. A bind failure or crash exits it
    /// within milliseconds, before any probe could pass against a foreign
    /// listener left on the same port by an earlier suite.
    fn alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => child.try_wait().is_ok_and(|status| status.is_none()),
            None => false,
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn start(&mut self, sb: &Sandbox, tb: &str, addr: &str, log: &Path) {
        self.stop();
        self.child = Some(
            sb.daemon_cmd(tb, addr, log)
                .spawn()
                .expect("sandbox toron serve (restart)"),
        );
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn json_of(out: &std::process::Output, label: &str) -> serde_json::Value {
    let body = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(body.trim())
        .unwrap_or_else(|e| panic!("{label}: not JSON ({e}):\n{}", text(out)))
}

fn board_post(
    sb: &Sandbox,
    tb: &str,
    url: &str,
    project: &str,
    author: &str,
    body: &str,
    mentions: &[&str],
) -> serde_json::Value {
    let mut args: Vec<&str> = vec![
        "board",
        "post",
        "--project",
        project,
        "--channel",
        "main",
        "--as",
        author,
    ];
    for mention in mentions {
        args.push("--mention");
        args.push(mention);
    }
    args.push(body);
    let out = sb.client_cmd(tb, &args, url);
    assert!(out.status.success(), "board post {body:?}: {}", text(&out));
    json_of(&out, "board post")
}

fn board_read(
    sb: &Sandbox,
    tb: &str,
    url: &str,
    project: &str,
    since_seq: u64,
) -> serde_json::Value {
    let since = since_seq.to_string();
    let out = sb.client_cmd(
        tb,
        &[
            "board",
            "read",
            "--project",
            project,
            "--channel",
            "main",
            "--since-seq",
            &since,
            "--limit",
            "50",
        ],
        url,
    );
    assert!(
        out.status.success(),
        "board read since {since_seq}: {}",
        text(&out)
    );
    json_of(&out, "board read")
}

fn messages(doc: &serde_json::Value) -> Vec<serde_json::Value> {
    doc.get("messages")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn seqs(doc: &serde_json::Value) -> Vec<u64> {
    messages(doc)
        .iter()
        .filter_map(|m| m.get("seq").and_then(serde_json::Value::as_u64))
        .collect()
}

#[test]
#[ignore = "gated live S26: FLYWHEEL_LIVE_E2E=1, run only via scripts/e2e-live-five.sh"]
fn board_numbers_survive_compaction_and_reply_by_number() {
    if !enabled() {
        eprintln!("{GATE} unset — S26 board compaction skipped");
        return;
    }
    let tb = toron();
    let sb = Sandbox::setup(&tb);

    // Bind port 0 and take the assigned port: a derived port can collide
    // with a lingering sandbox daemon from an earlier suite, and the
    // probe then passes against that foreign listener (gate #10).
    let port: u16 = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .unwrap_or_else(|_| 17300 + (std::process::id() % 400) as u16);
    assert_ne!(port, 18080, "never use the live daemon port");
    let addr = format!("127.0.0.1:{port}");
    let url = format!("http://{addr}/mcp");
    let log1 = sb.state.join("daemon1.log");
    let log2 = sb.state.join("daemon2.log");
    let mut daemon = DaemonGuard {
        child: Some(
            sb.daemon_cmd(&tb, &addr, &log1)
                .spawn()
                .expect("sandbox toron serve"),
        ),
    };

    let project = format!("s26-board-{}", std::process::id() % 100_000);
    fn daemon_up(
        daemon: &mut DaemonGuard,
        sb: &Sandbox,
        tb: &str,
        url: &str,
        project: &str,
    ) -> bool {
        poll_secs(20, || {
            if !daemon.alive() {
                return false;
            }
            let probe = sb.client_cmd(
                tb,
                &[
                    "board",
                    "read",
                    "--project",
                    project,
                    "--channel",
                    "main",
                    "--since-seq",
                    "0",
                    "--limit",
                    "1",
                ],
                url,
            );
            probe.status.success()
        })
    }
    assert!(
        daemon_up(&mut daemon, &sb, &tb, &url, &project),
        "sandbox daemon never came up on {addr}:\n{}",
        log_tail(&log1)
    );

    for author in [AUTHOR_A, AUTHOR_B] {
        let mut boot_text = String::new();
        let booted = poll_secs(10, || {
            let boot = sb.client_cmd(
                &tb,
                &["agent", "bootstrap", "--project", &project, "--as", author],
                &url,
            );
            boot_text = text(&boot);
            boot.status.success()
        });
        assert!(
            booted,
            "bootstrap {author}: {boot_text}\ndaemon log:\n{}",
            log_tail(&log1)
        );
    }

    let first = board_post(&sb, &tb, &url, &project, AUTHOR_A, "first-alpha", &[]);
    let second = board_post(&sb, &tb, &url, &project, AUTHOR_B, "second-beta", &[]);
    let third = board_post(&sb, &tb, &url, &project, AUTHOR_A, "third-gamma", &[]);
    let issued: Vec<u64> = [&first, &second, &third]
        .iter()
        .filter_map(|m| m.get("seq").and_then(serde_json::Value::as_u64))
        .collect();
    assert_eq!(
        issued,
        vec![1, 2, 3],
        "first posts take #1..#3: {first} {second} {third}"
    );
    let canonical = first
        .get("project")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&project)
        .to_string();
    let third_event = third
        .get("event_id")
        .and_then(serde_json::Value::as_str)
        .expect("third event_id")
        .to_string();

    let before = board_read(&sb, &tb, &url, &project, 0);
    assert_eq!(
        before.get("head_seq").and_then(serde_json::Value::as_u64),
        Some(3)
    );
    assert_eq!(seqs(&before), vec![1, 2, 3]);
    assert_eq!(
        messages(&before)[2]
            .get("event_id")
            .and_then(serde_json::Value::as_str),
        Some(third_event.as_str()),
        "#3 must point at third-gamma before compaction"
    );

    // Compact the stream with the store's own compaction while the daemon
    // is stopped: drop every row below #3, exactly as a reader holding a
    // snapshot covering #1..#2 would.
    daemon.stop();
    let db_path = sb.db_path();
    assert!(
        db_path.is_file(),
        "sandbox index missing at {}",
        db_path.display()
    );
    let stream = format!("board:{canonical}/main");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for compaction");
    let dropped = runtime.block_on(async {
        let pool = toron_core::index::schema::connect(db_path.to_str().expect("db path"))
            .await
            .expect("connect sandbox index");
        let store = toron_core::inbox::InboxStore::new(pool);
        let rows = store
            .read_stream(&stream, None)
            .await
            .expect("read board stream");
        assert_eq!(rows.len(), 3, "board stream rows before compaction");
        let kept: Vec<u64> = rows
            .iter()
            .filter_map(|(_, payload)| {
                serde_json::from_str::<serde_json::Value>(payload)
                    .ok()
                    .and_then(|m| m.get("seq").and_then(serde_json::Value::as_u64))
            })
            .collect();
        assert_eq!(kept, vec![1, 2, 3], "stored numbers before compaction");
        let dropped = store
            .compact_stream(&stream, rows[2].0)
            .await
            .expect("compact board stream");
        let remaining = store
            .read_stream(&stream, None)
            .await
            .expect("read compacted stream");
        assert_eq!(remaining.len(), 1, "compaction keeps only #3");
        let kept_msg: serde_json::Value =
            serde_json::from_str(&remaining[0].1).expect("kept payload");
        assert_eq!(
            kept_msg.get("seq").and_then(serde_json::Value::as_u64),
            Some(3)
        );
        assert_eq!(
            kept_msg.get("event_id").and_then(serde_json::Value::as_str),
            Some(third_event.as_str()),
            "#3 must still point at the same item after compaction"
        );
        store.pool().close().await;
        dropped
    });
    assert_eq!(dropped, 2, "compaction dropped #1 and #2");

    daemon.start(&sb, &tb, &addr, &log2);
    assert!(
        daemon_up(&mut daemon, &sb, &tb, &url, &project),
        "sandbox daemon did not restart on {addr}:\n{}",
        log_tail(&log2)
    );

    let after = board_read(&sb, &tb, &url, &project, 0);
    assert_eq!(
        after.get("head_seq").and_then(serde_json::Value::as_u64),
        Some(3)
    );
    assert_eq!(
        seqs(&after),
        vec![3],
        "compacted rows #1..#2 are gone, #3 remains"
    );
    assert_eq!(
        messages(&after)[0]
            .get("event_id")
            .and_then(serde_json::Value::as_str),
        Some(third_event.as_str())
    );
    assert_eq!(
        messages(&after)[0]
            .get("body")
            .and_then(serde_json::Value::as_str),
        Some("third-gamma")
    );

    // A reply by number: the next post names #3, takes the next number
    // above every shown number, and reads by number reach the right items.
    let reply = board_post(
        &sb,
        &tb,
        &url,
        &project,
        AUTHOR_B,
        "#3 reply: numbers did not move",
        &[AUTHOR_A],
    );
    let reply_seq = reply
        .get("seq")
        .and_then(serde_json::Value::as_u64)
        .expect("reply seq");
    assert_eq!(reply_seq, 4, "compaction must not reissue a shown number");
    assert!(
        !issued.contains(&reply_seq),
        "reply reissued shown number {reply_seq}"
    );
    assert_eq!(
        reply
            .get("mentions")
            .and_then(serde_json::Value::as_array)
            .map(|a| a.len()),
        Some(1)
    );

    let since2 = board_read(&sb, &tb, &url, &project, 2);
    assert_eq!(
        seqs(&since2),
        vec![3, 4],
        "since #2 reaches #3 then the reply"
    );
    assert_eq!(
        messages(&since2)[0]
            .get("event_id")
            .and_then(serde_json::Value::as_str),
        Some(third_event.as_str()),
        "the item at #3 is unchanged"
    );
    assert_eq!(
        messages(&since2)[1]
            .get("body")
            .and_then(serde_json::Value::as_str),
        Some("#3 reply: numbers did not move")
    );
    let since3 = board_read(&sb, &tb, &url, &project, 3);
    assert_eq!(seqs(&since3), vec![4], "since #3 reaches only the reply");
    let since4 = board_read(&sb, &tb, &url, &project, 4);
    assert!(messages(&since4).is_empty(), "since #4 is empty");
    assert_eq!(
        since4.get("head_seq").and_then(serde_json::Value::as_u64),
        Some(4)
    );

    sb.assert_no_real_config_use(&[&log1, &log2]);
    assert!(
        sb.key_path.is_file(),
        "sandbox key must exist (the daemon ran on it, not the real key)"
    );
}
