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
