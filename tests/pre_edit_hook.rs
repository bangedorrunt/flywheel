//! bd-lk0kt: hermetic proof of the pre-edit hook. A fake toron on PATH owns
//! the lease board; TestSandbox keeps HOME, XDG dirs and the plane isolated.
//! The hook is the real CLI (`flywheel __hook pre-edit`) driven with a Claude
//! PreToolUse payload on stdin.

use std::process::Stdio;

use flywheel_test_sandbox::TestSandbox;

fn fake_toron(sandbox: &TestSandbox) -> std::path::PathBuf {
    let bin = sandbox.bin_dir();
    let path = bin.join("toron");
    std::fs::write(
        &path,
        r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> "$TORON_ARGV_LOG"
if [ "$1" = reserve ] && [ "$2" = acquire ]; then
  if [ -n "$FAKE_REFUSAL" ]; then
    printf '%s\n' "$FAKE_REFUSAL" >&2
    exit 2
  fi
  if [ -n "$FAKE_UNREACHABLE" ]; then
    printf '%s\n' "$FAKE_UNREACHABLE" >&2
    exit 1
  fi
  if [ -n "$FAKE_HOLDER" ]; then
    printf '{"conflicts":[{"path":"x","holders":["%s"]}]}\n' "$FAKE_HOLDER"
  else
    printf '{"granted":[{"path":"x"}]}\n'
  fi
  exit 0
fi
echo "unexpected toron call: $*" >&2
exit 2
"#,
    )
    .expect("fake toron");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
    }
    path
}

fn seed_seat(sandbox: &TestSandbox, project: &str, pin: &str) {
    let dir = sandbox.root().join("state/flywheel/agents");
    std::fs::create_dir_all(&dir).expect("agents dir");
    // A real launched seat always records its harness session (spawn mints
    // it into the setup; the hook reports it back). Without one the row
    // models a seat that never launched, and setup derivation rightly
    // refuses to invent its project.
    let row = serde_json::json!([{
        "pane_id": "block:test",
        "name": "test-seat",
        "harness": "claude",
        "harness_session": "ses-test-1",
        "mail_identity": pin,
        "skills_injected": false,
        "incarnation": 0
    }]);
    std::fs::write(dir.join(format!("{project}.json")), row.to_string()).expect("seat row");
}

fn pre_edit_with_env(
    sandbox: &TestSandbox,
    toron: &std::path::Path,
    pin: &str,
    payload: &str,
    extra: &[(&str, &str)],
) -> std::process::Output {
    let argv_log = sandbox.root().join("toron-argv.log");
    let mut cmd = sandbox.command(env!("CARGO_BIN_EXE_flywheel"));
    cmd.env("PATH", sandbox.path_env())
        .env("TORON_BIN", toron)
        .env("TORON_ARGV_LOG", &argv_log)
        .env("AGENT_NAME", pin)
        .env("FLYWHEEL_PANE", "1")
        .args(["__hook", "pre-edit", "--agent", "claude"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().expect("spawn hook");
    use std::io::Write as _;
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(payload.as_bytes())
        .expect("write payload");
    child.wait_with_output().expect("hook output")
}

fn pre_edit(
    sandbox: &TestSandbox,
    toron: &std::path::Path,
    pin: &str,
    payload: &str,
    holder: Option<&str>,
) -> std::process::Output {
    let envs: Vec<(&str, &str)> = holder
        .map(|holder| vec![("FAKE_HOLDER", holder)])
        .unwrap_or_default();
    pre_edit_with_env(sandbox, toron, pin, payload, &envs)
}

fn argv_log(sandbox: &TestSandbox) -> String {
    std::fs::read_to_string(sandbox.root().join("toron-argv.log")).unwrap_or_default()
}

fn payload(path: &str) -> String {
    serde_json::json!({"tool_name":"Edit","tool_input":{"file_path":path}}).to_string()
}

#[test]
fn a_free_path_gets_the_lease() {
    let sandbox = TestSandbox::new();
    let toron = fake_toron(&sandbox);
    seed_seat(&sandbox, "joinproj", "Alpha");
    let out = pre_edit(&sandbox, &toron, "Alpha", &payload("src/main.rs"), None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let argv = argv_log(&sandbox);
    assert!(
        argv.contains(
            "reserve acquire --project joinproj --as Alpha --paths src/main.rs --exclusive"
        ),
        "acquire argv: {argv}"
    );
    assert!(
        !argv.contains("--queue"),
        "the removed flag is gone: {argv}"
    );
}

/// B1: toron refused the acquire for a reason that is not reachability (a
/// usage error, `removed:`). The edit must fail closed and show toron's
/// stderr, so a flag drift can never silently disable leases.
#[test]
fn a_refused_acquire_fails_closed_with_toron_stderr() {
    let sandbox = TestSandbox::new();
    let toron = fake_toron(&sandbox);
    seed_seat(&sandbox, "joinproj", "Alpha");
    let out = pre_edit_with_env(
        &sandbox,
        &toron,
        "Alpha",
        &payload("src/main.rs"),
        &[("FAKE_REFUSAL", "removed: mail the holder")],
    );
    assert_eq!(out.status.code(), Some(2), "a refusal must deny the edit");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("removed: mail the holder"),
        "the refusal carries toron's stderr: {err}"
    );
    assert!(
        !err.contains("failing open"),
        "a refusal never fails open: {err}"
    );
}

/// B1: only unreachability fails open. A daemon-down error is a known
/// unreachable shape and keeps the old behaviour, with the reason logged.
#[test]
fn an_unreachable_toron_fails_open_with_the_reason() {
    let sandbox = TestSandbox::new();
    let toron = fake_toron(&sandbox);
    seed_seat(&sandbox, "joinproj", "Alpha");
    let out = pre_edit_with_env(
        &sandbox,
        &toron,
        "Alpha",
        &payload("src/main.rs"),
        &[(
            "FAKE_UNREACHABLE",
            "daemon unreachable at http://127.0.0.1:18080/mcp (connection refused)",
        )],
    );
    assert!(
        out.status.success(),
        "an unreachable toron fails open: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("connection refused") && err.contains("failing open"),
        "the fail-open reason is logged: {err}"
    );
}

#[test]
fn a_held_path_names_the_holder_and_the_request_release_command() {
    let sandbox = TestSandbox::new();
    let toron = fake_toron(&sandbox);
    seed_seat(&sandbox, "joinproj", "Beta");
    let out = pre_edit(
        &sandbox,
        &toron,
        "Beta",
        &payload("src/main.rs"),
        Some("Alpha"),
    );
    assert_eq!(out.status.code(), Some(2), "holder must deny the edit");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("src/main.rs is leased by Alpha"),
        "blocked message names the holder: {err}"
    );
    assert!(
        err.contains("flywheel peer request-release Alpha")
            && err.contains("--path src/main.rs")
            && err.contains("--project joinproj"),
        "blocked message names the real request-release call: {err}"
    );
    assert!(!err.contains("queued"), "the waitlist is gone: {err}");
    let argv = argv_log(&sandbox);
    assert_eq!(
        argv.lines()
            .filter(|l| l.contains("reserve acquire"))
            .count(),
        1,
        "exactly one acquire: {argv}"
    );
    assert!(
        !argv.contains("--queue"),
        "the removed flag is gone: {argv}"
    );
}

#[test]
fn a_repeat_pre_edit_by_the_holder_adds_no_second_lease() {
    let sandbox = TestSandbox::new();
    let toron = fake_toron(&sandbox);
    seed_seat(&sandbox, "joinproj", "Alpha");
    let p = payload("src/main.rs");
    let first = pre_edit(&sandbox, &toron, "Alpha", &p, None);
    let second = pre_edit(&sandbox, &toron, "Alpha", &p, None);
    assert!(first.status.success() && second.status.success());
    // toron owns idempotence: a repeat acquire resolves to the same single
    // lease, so the hook must not mint a second event or change the outcome.
    let argv = argv_log(&sandbox);
    assert_eq!(
        argv.lines()
            .filter(|l| l.contains("reserve acquire"))
            .count(),
        2,
        "the hook asks each time: {argv}"
    );
    assert!(
        String::from_utf8_lossy(&second.stderr).is_empty(),
        "a held path must stay silent on repeat: {}",
        String::from_utf8_lossy(&second.stderr)
    );
}

#[test]
fn a_sibling_path_is_leased_with_the_repo_prefix() {
    let sandbox = TestSandbox::new();
    let toron = fake_toron(&sandbox);
    seed_seat(&sandbox, "joinproj", "Alpha");
    let out = pre_edit(
        &sandbox,
        &toron,
        "Alpha",
        &payload("../toron/src/lib.rs"),
        None,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        argv_log(&sandbox).contains("--paths ../toron/src/lib.rs"),
        "sibling path must keep its repo prefix: {}",
        argv_log(&sandbox)
    );
}

#[test]
fn integration_status_names_harnesses_with_a_pre_edit_hook() {
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/integration.rs"),
    )
    .unwrap();
    assert!(
        src.contains("pub const CLAUDE_EVENTS") && src.contains("\"PreToolUse\""),
        "claude must advertise the pre-edit hook event"
    );
    assert!(
        src.contains("pub const CODEX_EVENTS"),
        "codex must advertise its hook events too"
    );
}
