//! Every toron command line flywheel builds must parse on the pinned binary.
//!
//! Each row runs the real command in a TestSandbox under a short wall-clock
//! bound: a usage error exits 2 before any work, a valid command either
//! finishes (exit 0 or a domain error) or keeps running and is killed, which
//! still proves the argv parsed. Nothing touches the live store or :18080.

#[path = "../src/toron_argv.rs"]
mod toron_argv;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use flywheel_test_sandbox::TestSandbox;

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
            "reserve acquire",
            toron_argv::reserve_acquire(
                "contract",
                "ContractPin",
                "src/contract.rs",
                true,
                Some("bd-contract"),
            ),
        ),
        row(
            "reserve release-by-reason (pre-edit)",
            toron_argv::reserve_release_by_reason(
                "contract",
                "ContractPin",
                "pre-edit:ContractPin",
                true,
                false,
            ),
        ),
        row(
            "reserve release-by-reason (land)",
            toron_argv::reserve_release_by_reason(
                "contract",
                "ContractPin",
                "bd-contract",
                false,
                true,
            ),
        ),
        row("reserve list", toron_argv::reserve_list("contract")),
        row(
            "reserve conflicts",
            toron_argv::reserve_conflicts(
                "contract",
                "ContractPin",
                "src/contract.rs,src/other.rs",
            ),
        ),
        row(
            "reserve release",
            toron_argv::reserve_release("contract", "ContractPin", "src/contract.rs"),
        ),
        row(
            "reserve force-release",
            toron_argv::reserve_force_release(
                "contract",
                "ContractPin",
                "src/contract.rs",
                "dead reservation holder",
            ),
        ),
        row(
            "mail send plain",
            toron_argv::mail_send(
                "contract",
                "ContractPin",
                "ContractPeer",
                "subject",
                "body",
                &plain,
            ),
        ),
        row(
            "mail send tagged",
            toron_argv::mail_send(
                "contract",
                "ContractPin",
                "ContractPeer",
                "subject",
                "body",
                &tagged,
            ),
        ),
        row(
            "next peek",
            toron_argv::next_peek("contract", "ContractPin"),
        ),
        row(
            "mail inbox",
            toron_argv::mail_inbox("ContractPin", "contract", "2026-01-01T00:00:00Z"),
        ),
        row(
            "inbox cursor",
            toron_argv::inbox_cursor("contract", "ContractPin"),
        ),
        row("receipt list", toron_argv::receipt_list()),
        row(
            "mail whois",
            toron_argv::mail_whois("contract", "ContractPin"),
        ),
        row(
            "channel read",
            toron_argv::channel_read("contract-room", "contract", "ContractPin", 50),
        ),
        row(
            "channel create",
            toron_argv::channel_create("contract-room", "Contract Room", "contract", "ContractPin"),
        ),
        row(
            "channel join",
            toron_argv::channel_join("contract-room", "contract", "ContractPin", true),
        ),
        row(
            "contact request",
            toron_argv::contact_request("ContractPeer", "ContractPin", "contract", "introduce"),
        ),
        row(
            "contact captain",
            toron_argv::contact_captain("contract", "ContractPin"),
        ),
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

#[test]
fn every_builder_parses_on_the_pinned_toron() {
    let sandbox = TestSandbox::new();
    // `toron daemon status` probes launchd; the deny-shim answers it, so no
    // live supervisor runs and the shim log is expected.
    sandbox.allow_supervisor_calls();
    let bin = toron_bin();
    let mut failures = Vec::new();
    for row in rows() {
        let mut cmd = sandbox.command(&bin);
        cmd.args(&row.argv);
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
