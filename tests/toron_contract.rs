//! Every toron command line flywheel builds must parse on the pinned binary.
//!
//! Each row runs the real command in a TestSandbox under a short wall-clock
//! bound: a usage error exits 2 before any work, a valid command either
//! finishes (exit 0 or a domain error) or keeps running and is killed, which
//! still proves the argv parsed. Nothing touches the live store or :18080.

#[path = "../src/toron_argv.rs"]
mod toron_argv;

// Keep the table in this target's dep-info, so a table edit cannot leave a
// stale contract binary reading green.
const _TABLE_SOURCE: &str = include_str!("../src/toron_argv.rs");

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use flywheel_test_sandbox::TestSandbox;

const PROJECT: &str = "contract";
const PIN: &str = "ContractPin";
const PEER: &str = "ContractPeer";

struct Row {
    name: &'static str,
    argv: Vec<String>,
}

fn rows() -> Vec<Row> {
    let plain = toron_argv::MailOpts::default();
    let tagged = toron_argv::MailOpts {
        importance: Some("urgent"),
        corr: Some("bd-contract"),
        wake: Some("tasked"),
    };
    let row = |name, argv: Vec<OsString>| Row {
        name,
        argv: toron_argv::to_strings(argv),
    };
    vec![
        row(
            "reserve acquire (pre-edit)",
            toron_argv::reserve_acquire(PROJECT, PIN, "src/contract.rs", true, Some("bd-contract")),
        ),
        row(
            "reserve release-by-reason (pre-edit)",
            toron_argv::reserve_release_by_reason(
                PROJECT,
                PIN,
                "pre-edit:ContractPin",
                true,
                false,
            ),
        ),
        row(
            "reserve release-by-reason (land)",
            toron_argv::reserve_release_by_reason(PROJECT, PIN, "bd-contract", false, true),
        ),
        row("reserve list", toron_argv::reserve_list(PROJECT)),
        row(
            "reserve conflicts",
            toron_argv::reserve_conflicts(PROJECT, PIN, "src/contract.rs,src/other.rs"),
        ),
        row(
            "reserve conflicts --epoch",
            toron_argv::reserve_conflicts_with_epoch(PROJECT, PIN, "src/contract.rs", 3),
        ),
        row(
            "reserve release",
            toron_argv::reserve_release(PROJECT, PIN, "src/contract.rs"),
        ),
        row(
            "reserve force-release",
            toron_argv::reserve_force_release(
                PROJECT,
                PIN,
                "src/contract.rs",
                "dead reservation holder",
            ),
        ),
        row(
            "mail send plain",
            toron_argv::mail_send(PROJECT, PIN, PEER, "subject", "body", &plain),
        ),
        row(
            "mail send tagged",
            toron_argv::mail_send(PROJECT, PIN, PEER, "subject", "body", &tagged),
        ),
        row("next peek", toron_argv::next_peek(PROJECT, PIN)),
        row(
            "mail inbox",
            toron_argv::mail_inbox(PIN, PROJECT, "2026-01-01T00:00:00Z"),
        ),
        row("inbox cursor", toron_argv::inbox_cursor(PROJECT, PIN)),
        row("receipt list", toron_argv::receipt_list()),
        row("mail whois", toron_argv::mail_whois(PROJECT, PIN)),
        row(
            "channel read",
            toron_argv::channel_read("contract-room", PROJECT, PIN, 50),
        ),
        row(
            "channel create",
            toron_argv::channel_create("contract-room", "Contract Room", PROJECT, PIN),
        ),
        row(
            "channel join",
            toron_argv::channel_join("contract-room", PROJECT, PIN, true),
        ),
        row(
            "contact request",
            toron_argv::contact_request(PEER, PIN, PROJECT, "introduce"),
        ),
        row("contact captain", toron_argv::contact_captain(PROJECT, PIN)),
        row("daemon status", toron_argv::daemon_status()),
        row("serve mcp http", toron_argv::serve_mcp_http("127.0.0.1:0")),
    ]
}

fn toron_bin() -> PathBuf {
    let path = std::env::var_os("FLYWHEEL_CONTRACT_TORON")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../toron/target/debug/toron")
        });
    assert!(
        path.is_file(),
        "toron contract binary missing at {}; build ../toron or set FLYWHEEL_CONTRACT_TORON",
        path.display()
    );
    path
}

fn seed(sandbox: &TestSandbox, bin: &Path) -> PathBuf {
    let repo = sandbox.root().join("repo");
    std::fs::create_dir_all(repo.join("src")).expect("seed repo dir");
    std::fs::write(repo.join("src/contract.rs"), "").expect("seed contract path");
    std::fs::write(repo.join("src/other.rs"), "").expect("seed other path");
    seed_cmd(sandbox, &repo, host_git(), &["init", "-q"]);
    for pin in [PIN, PEER] {
        seed_cmd(
            sandbox,
            &repo,
            bin,
            &["agent", "bootstrap", "--project", PROJECT, "--as", pin],
        );
    }
    repo
}

fn host_git() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git on the host PATH")
}

fn seed_cmd(sandbox: &TestSandbox, cwd: &Path, program: impl AsRef<OsStr>, args: &[&str]) {
    let out = sandbox
        .command(program)
        .current_dir(cwd)
        .env("PATH", sandbox.path_env())
        // project ensure cannot find the operator key while TORON_MCP_DATA_DIR
        // is set; TORON_DATA_DIR selects the same store.
        .env_remove("TORON_MCP_DATA_DIR")
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("seed {args:?}: {e}"));
    assert!(
        out.status.success(),
        "seed {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
}

#[test]
fn every_builder_parses_on_the_pinned_toron() {
    let sandbox = TestSandbox::new();
    // `toron daemon status` probes launchd; the deny-shim answers it, so no
    // live supervisor runs and the shim log is expected.
    sandbox.allow_supervisor_calls();
    let bin = toron_bin();
    let repo = seed(&sandbox, &bin);
    let mut failures = Vec::new();
    for row in rows() {
        let mut cmd = sandbox.command(&bin);
        cmd.current_dir(&repo).args(&row.argv);
        match toron_core::proc::run_bounded(&mut cmd, std::time::Duration::from_secs(2)) {
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let lowered = stderr.to_ascii_lowercase();
                // Exit 2 is not usage-only on this toron (unknown agent also
                // exits 2), so require a usage-shaped stderr as well.
                let usage = lowered.contains("usage: toron")
                    || [
                        "unexpected argument",
                        "unrecognized",
                        "removed:",
                        "invalid value",
                    ]
                    .iter()
                    .any(|needle| lowered.contains(needle));
                if usage {
                    failures.push(format!(
                        "{}: status {:?}, stderr: {}",
                        row.name,
                        out.status.code(),
                        stderr.trim()
                    ));
                }
            }
            Err(toron_core::proc::ProcError::Timeout { .. }) => {}
            Err(error) => failures.push(format!("{}: spawn failed: {error:?}", row.name)),
        }
    }
    assert!(
        failures.is_empty(),
        "toron argv contract failures:\n{}",
        failures.join("\n")
    );
}

/// `Command::new` naming toron must take its argv from the table. A literal
/// array, `.arg("...")` chain, or `vec![...]` here is a new site that skipped
/// the contract test. Bare variable argv (a generic runner) and `.join("toron")`
/// (a fake binary path in a test) are not command shapes.
///
/// shortcut: a mail binary held in a differently named field can still slip;
/// the table's call sites are the review point until that field is typed.
#[test]
fn no_src_file_builds_a_toron_argv_outside_the_table() {
    let mut offenders = Vec::new();
    scan_dir(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut offenders,
    );
    assert!(
        offenders.is_empty(),
        "toron argv built outside src/toron_argv.rs:\n{}",
        offenders.join("\n")
    );
}

fn scan_dir(dir: &Path, offenders: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_dir(&path, offenders);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            scan_file(&path, offenders);
        }
    }
}

fn scan_file(path: &Path, offenders: &mut Vec<String>) {
    if path.ends_with("toron_argv.rs") {
        return;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let lines: Vec<&str> = text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        if !line.contains("Command::new(") || !line.to_ascii_lowercase().contains("toron") {
            continue;
        }
        if line.contains(".join(") {
            continue;
        }
        let window = lines[i..(i + 6).min(lines.len())].join("\n");
        if window.contains("toron_argv::") {
            continue;
        }
        if [".args([", ".args(&[", ".arg(\"", "vec!["]
            .iter()
            .any(|shape| window.contains(shape))
        {
            offenders.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
        }
    }
}
