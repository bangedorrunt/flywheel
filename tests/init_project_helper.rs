include!("seat_wait_helper.rs");

/// Poll robot-status until `want` seats of the spawn's workspace list.
/// `swarm status` is the crew view: it deliberately excludes the
/// captain seat (bd-f7w3q), and a fresh project's first seat becomes
/// captain, so a 1-seat spawn lists 0 crew rows forever. Robot-status
/// lists every agent, captain included. Workspace parsed from the
/// spawn receipt (`workspace session:... created`).
/// Send one addressed mail to `pin` (live_events_delivery shape):
/// bootstrap the sender once per call, then `flywheel mail send`.
/// Never `flywheel send`, which types a prompt into the pane.
/// Returns the send stdout for event-id extraction.
#[allow(dead_code)]
fn send_addressed_mail(
    sandbox: &flywheel_test_sandbox::TestSandbox,
    bin: &str,
    project: &str,
    pin: &str,
    marker: &str,
) -> String {
    let toron = std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string());
    let boot = live_spawn_cmd(sandbox, &toron)
        .args([
            "agent",
            "bootstrap",
            "--project",
            project,
            "--as",
            "CobaltRidge",
        ])
        .output()
        .expect("toron agent bootstrap sender");
    assert!(
        boot.status.success(),
        "bootstrap CobaltRidge failed: {} {}",
        String::from_utf8_lossy(&boot.stdout),
        String::from_utf8_lossy(&boot.stderr)
    );
    let sent = live_spawn_cmd(sandbox, bin)
        .args([
            "mail",
            "send",
            "--project",
            project,
            "--as",
            "CobaltRidge",
            "--to",
            pin,
            "--subject",
            marker,
            "--body",
            marker,
        ])
        .output()
        .expect("flywheel mail send");
    assert!(
        sent.status.success(),
        "mail send failed: {} {}",
        String::from_utf8_lossy(&sent.stdout),
        String::from_utf8_lossy(&sent.stderr)
    );
    String::from_utf8_lossy(&sent.stdout).to_string()
}

#[allow(dead_code)]
fn wait_for_seats(
    sandbox: &flywheel_test_sandbox::TestSandbox,
    bin: &str,
    project: &str,
    want: usize,
    spawn_stdout: &str,
) -> Vec<serde_json::Value> {
    let words: Vec<&str> = spawn_stdout.split_whitespace().collect();
    let workspace = words
        .windows(2)
        .find_map(|w| {
            (w[0] == "workspace" && w[1].starts_with("session:")).then(|| w[1].to_string())
        })
        .unwrap_or_else(|| panic!("spawn output named no workspace for {project}: {spawn_stdout}"));
    let found = std::cell::RefCell::new(Vec::new());
    let mut source = || {
        let out = live_spawn_cmd(sandbox, bin)
            .arg("--robot-status")
            .output()
            .ok()?;
        if !out.status.success() {
            return Some("idle".to_string());
        }
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        let rows: Vec<serde_json::Value> = doc["agents"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|agent| {
                        agent["workspace_id"].as_str() == Some(workspace.as_str())
                            && agent["name"].as_str() != Some("shell")
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if rows.len() >= want {
            *found.borrow_mut() = rows;
            Some("ready".to_string())
        } else {
            Some("idle".to_string())
        }
    };
    let ready = wait_for_seat_act(
        &mut source,
        std::time::Duration::from_secs(90),
        std::time::Duration::from_millis(500),
    );
    assert!(
        ready.is_ok(),
        "robot-status never listed {want} seat(s) in {workspace} for {project}: {ready:?}"
    );
    found.into_inner()
}

// bd-ith5e gate wiring: init a throwaway project inside a TestSandbox.
// `flywheel init` creates the project dir, then fails on its `br` step
// (the sandbox PATH has no br) — the dir existing is the contract, not
// exit 0 (live_events_delivery::init_events_project rule). Included by
// the live witnesses that spawn their own seats.
/// A sandbox command that still reaches the gate's rex plane: the
/// sandbox clears the environment, so without this spawn falls back
/// to hc on a socket path past SUN_LEN. Mirrors the env the
/// inheriting live suites (live_events_delivery) run under.
#[allow(dead_code)]
fn live_spawn_cmd(
    sandbox: &flywheel_test_sandbox::TestSandbox,
    bin: &str,
) -> std::process::Command {
    let mut cmd = sandbox.command(bin);
    cmd.env(
        "FLYWHEEL_BACKEND",
        std::env::var("FLYWHEEL_BACKEND").unwrap_or_else(|_| "rex".to_string()),
    );
    for key in ["REX_SERVER", "REX_BIN_DIR"] {
        if let Ok(value) = std::env::var(key) {
            cmd.env(key, value);
        }
    }
    cmd
}

#[allow(dead_code)]
fn init_throwaway_project(
    sandbox: &flywheel_test_sandbox::TestSandbox,
    bin: &str,
    project: &str,
) -> std::path::PathBuf {
    let out = live_spawn_cmd(sandbox, bin)
        .args(["init", project])
        .output()
        .expect("flywheel init");
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Some(created) = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("created "))
        .map(std::path::PathBuf::from)
        .find(|path| path.file_name().and_then(|n| n.to_str()) == Some(project))
    {
        return created;
    }
    let fallback = sandbox.root().join("home").join("workspace").join(project);
    assert!(
        fallback.is_dir(),
        "init created no project dir for {project} (stdout: {stdout}, stderr: {})",
        String::from_utf8_lossy(&out.stderr)
    );
    fallback
}

// --- Live-env variants (gate #14): the passing suites spawn with the
// inherited gate env (real HOME: operator key, daemon, plugin install),
// not a TestSandbox command. A sandbox HOME can never mint an events
// token, so its seats' plugins never connect. ---

#[allow(dead_code)]
fn live_env_cmd(bin: &str) -> std::process::Command {
    std::process::Command::new(bin)
}

#[allow(dead_code)]
fn live_state_dir() -> std::path::PathBuf {
    if let Some(v) = std::env::var_os("FLYWHEEL_LIVE_STATE_DIR") {
        return std::path::PathBuf::from(v);
    }
    if let Some(v) = std::env::var_os("XDG_STATE_HOME") {
        return std::path::PathBuf::from(v).join("flywheel");
    }
    std::path::PathBuf::from(std::env::var("HOME").expect("HOME set in the gate env"))
        .join(".local/state/flywheel")
}

/// init_events_project rule for the live env: parse the created dir
/// from stdout, fall back to FLYWHEEL_ROOT/<project> or ~/workspace.
#[allow(dead_code)]
fn init_live_project(bin: &str, project: &str) -> std::path::PathBuf {
    let out = live_env_cmd(bin)
        .args(["init", project])
        .output()
        .expect("flywheel init");
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Some(created) = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("created "))
        .map(std::path::PathBuf::from)
        .find(|path| path.file_name().and_then(|n| n.to_str()) == Some(project))
    {
        return created;
    }
    let fallback = std::env::var_os("FLYWHEEL_ROOT")
        .map(std::path::PathBuf::from)
        .map(|r| r.join(project))
        .filter(|p| p.is_dir())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| std::path::PathBuf::from(h).join("workspace").join(project))
        })
        .expect("init created no project dir");
    assert!(
        fallback.is_dir(),
        "init created no project dir for {project} (stdout: {stdout}, stderr: {})",
        String::from_utf8_lossy(&out.stderr)
    );
    fallback
}

#[allow(dead_code)]
fn send_addressed_mail_live(bin: &str, project: &str, pin: &str, marker: &str) -> String {
    let toron = std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string());
    let boot = live_env_cmd(&toron)
        .args([
            "agent",
            "bootstrap",
            "--project",
            project,
            "--as",
            "CobaltRidge",
        ])
        .output()
        .expect("toron agent bootstrap sender");
    assert!(
        boot.status.success(),
        "bootstrap CobaltRidge failed: {} {}",
        String::from_utf8_lossy(&boot.stdout),
        String::from_utf8_lossy(&boot.stderr)
    );
    let sent = live_env_cmd(bin)
        .args([
            "mail",
            "send",
            "--project",
            project,
            "--as",
            "CobaltRidge",
            "--to",
            pin,
            "--subject",
            marker,
            "--body",
            marker,
        ])
        .output()
        .expect("flywheel mail send");
    assert!(
        sent.status.success(),
        "mail send failed: {} {}",
        String::from_utf8_lossy(&sent.stdout),
        String::from_utf8_lossy(&sent.stderr)
    );
    String::from_utf8_lossy(&sent.stdout).to_string()
}

/// RetireProject cleanup (live_events_delivery shape): kill the
/// project, boot out its doorbell owner, remove its unit + dir.
#[allow(dead_code)]
fn retire_live_project(bin: &str, project: &str, dir: &std::path::Path) {
    let _ = live_env_cmd(bin)
        .args([
            "kill",
            project,
            "--force",
            "--force-working",
            "--reap-crews",
        ])
        .output();
    let label = ["dev", "flywheel", "doorbell", project].join(".");
    if cfg!(target_os = "macos") {
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .unwrap_or_default();
        let _ = std::process::Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{label}")])
            .output();
        if let Ok(home) = std::env::var("HOME") {
            let _ = std::fs::remove_file(format!("{home}/Library/LaunchAgents/{label}.plist"));
        }
    } else {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "disable", "--now", &format!("{label}.service")])
            .output();
        if let Ok(home) = std::env::var("HOME") {
            let _ = std::fs::remove_file(format!("{home}/.config/systemd/user/{label}.service"));
        }
    }
    if dir.file_name().and_then(|n| n.to_str()) == Some(project) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Resolve a sent mail's toron id from the recipient inbox by subject
/// (the S21 way, gate #16): the send receipt carries no mail id, and
/// its event_id is a bus id, not the delivery log's mail_id.
#[allow(dead_code)]
fn resolve_mail_id(project: &str, pin: &str, marker: &str) -> String {
    let toron = std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string());
    let found = std::cell::RefCell::new(None::<String>);
    let mut source = || {
        let inbox = live_env_cmd(&toron)
            .args(["mail", "inbox", "--project", project, "--as", pin, "--json"])
            .output()
            .ok()?;
        if !inbox.status.success() {
            return Some("idle".to_string());
        }
        let doc: serde_json::Value = serde_json::from_slice(&inbox.stdout).ok()?;
        let rows = doc["messages"].as_array().cloned().unwrap_or_default();
        let id = rows.iter().find_map(|row| {
            let subject = row["subject"].as_str()?;
            subject
                .contains(marker)
                .then(|| row["id"].as_str().map(str::to_string))
                .flatten()
        });
        if id.is_some() {
            *found.borrow_mut() = id;
            Some("ready".to_string())
        } else {
            Some("idle".to_string())
        }
    };
    let ready = wait_for_seat_act(
        &mut source,
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(500),
    );
    assert!(
        ready.is_ok(),
        "mail {marker} never landed in {pin} inbox: {ready:?}"
    );
    found.into_inner().expect("resolved above")
}

/// The toron mail id from a `flywheel mail send` receipt (`msg_id`).
#[allow(dead_code)]
fn mail_id_from_send_stdout(stdout: &str) -> String {
    let hex = |s: &str| -> Option<String> {
        let word: String = s
            .chars()
            .skip_while(|c| !c.is_ascii_hexdigit())
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        (word.len() == 64).then_some(word)
    };
    stdout
        .split("msg_id")
        .nth(1)
        .and_then(hex)
        .unwrap_or_else(|| panic!("send receipt named no msg_id: {stdout}"))
}

/// The `mail_id` field of every row in a seat delivery log (rows carry
/// ids, never subject text — match on mail_id, gate #15).
#[allow(dead_code)]
fn delivery_log_mail_ids(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|row| row["mail_id"].as_str().map(str::to_string))
        })
        .collect()
}

#[allow(dead_code)]
fn wait_for_seats_live(
    bin: &str,
    project: &str,
    want: usize,
    spawn_stdout: &str,
) -> Vec<serde_json::Value> {
    let words: Vec<&str> = spawn_stdout.split_whitespace().collect();
    let workspace = words
        .windows(2)
        .find_map(|w| {
            (w[0] == "workspace" && w[1].starts_with("session:")).then(|| w[1].to_string())
        })
        .unwrap_or_else(|| panic!("spawn output named no workspace for {project}: {spawn_stdout}"));
    let found = std::cell::RefCell::new(Vec::new());
    let mut source = || {
        let out = live_env_cmd(bin).arg("--robot-status").output().ok()?;
        if !out.status.success() {
            return Some("idle".to_string());
        }
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        let rows: Vec<serde_json::Value> = doc["agents"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|agent| {
                        agent["workspace_id"].as_str() == Some(workspace.as_str())
                            && agent["name"].as_str() != Some("shell")
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if rows.len() >= want {
            *found.borrow_mut() = rows;
            Some("ready".to_string())
        } else {
            Some("idle".to_string())
        }
    };
    let ready = wait_for_seat_act(
        &mut source,
        std::time::Duration::from_secs(90),
        std::time::Duration::from_millis(500),
    );
    assert!(
        ready.is_ok(),
        "robot-status never listed {want} seat(s) in {workspace} for {project}: {ready:?}"
    );
    found.into_inner()
}
