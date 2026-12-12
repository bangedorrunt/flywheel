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
