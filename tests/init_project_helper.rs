/// Poll `swarm status` until `want` seat rows list. Spawn can exit 0
/// before its registry rows are visible (gate #12: 0-1 of 2 seats on the
/// first read), so one-shot reads race. Uses the shared seat-wait helper;
/// include seat_wait_helper.rs BEFORE this file.
#[allow(dead_code)]
fn wait_for_seats(
    sandbox: &flywheel_test_sandbox::TestSandbox,
    bin: &str,
    project: &str,
    want: usize,
) -> Vec<serde_json::Value> {
    let found = std::cell::RefCell::new(Vec::new());
    let mut source = || {
        let out = live_spawn_cmd(sandbox, bin)
            .args(["swarm", "status", project, "--json"])
            .output()
            .ok()?;
        if !out.status.success() {
            return Some("idle".to_string());
        }
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        let rows: Vec<serde_json::Value> = doc["seats"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|s| s.get("pin").is_some())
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
        "swarm status never listed {want} seat(s) for {project}: {ready:?}"
    );
    found.into_inner()
}

include!("seat_wait_helper.rs");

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
