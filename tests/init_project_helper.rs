// bd-ith5e gate wiring: init a throwaway project inside a TestSandbox.
// `flywheel init` creates the project dir, then fails on its `br` step
// (the sandbox PATH has no br) — the dir existing is the contract, not
// exit 0 (live_events_delivery::init_events_project rule). Included by
// the live witnesses that spawn their own seats.
#[allow(dead_code)]
fn init_throwaway_project(
    sandbox: &flywheel_test_sandbox::TestSandbox,
    bin: &str,
    project: &str,
) -> std::path::PathBuf {
    let out = sandbox
        .command(bin)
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
