//! Every toron command line flywheel builds, in one table.
//!
//! `tests/toron_contract.rs` runs each builder against the pinned toron binary
//! with `--help`, so a removed or misspelled flag fails there instead of
//! surfacing as a runtime error days later.

use std::ffi::OsString;

fn argv(parts: &[&str]) -> Vec<OsString> {
    parts.iter().map(OsString::from).collect()
}

/// For callers that still carry `Vec<String>` (mail dispatch envelopes).
/// Every value built here is UTF-8.
pub fn to_strings(argv: Vec<OsString>) -> Vec<String> {
    argv.into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect()
}

/// Optional `mail send` tags. `Default` sends a plain message.
#[derive(Default, Clone, Copy)]
pub struct MailOpts<'a> {
    pub importance: Option<&'a str>,
    pub corr: Option<&'a str>,
    pub wake: Option<&'a str>,
}

pub fn reserve_acquire(
    project: &str,
    pin: &str,
    paths: &str,
    exclusive: bool,
    reason: Option<&str>,
) -> Vec<OsString> {
    let mut out = argv(&["reserve", "acquire", "--project", project, "--as", pin]);
    out.push("--paths".into());
    out.push(paths.into());
    if exclusive {
        out.push("--exclusive".into());
    }
    if let Some(reason) = reason.filter(|r| !r.is_empty()) {
        out.push("--reason".into());
        out.push(reason.into());
    }
    out
}

pub fn reserve_release_by_reason(
    project: &str,
    pin: &str,
    reason: &str,
    no_notify: bool,
    json: bool,
) -> Vec<OsString> {
    let mut out = argv(&[
        "reserve",
        "release-by-reason",
        "--project",
        project,
        "--as",
        pin,
    ]);
    if no_notify {
        out.push("--no-notify".into());
    }
    out.push(reason.into());
    if json {
        out.push("--json".into());
    }
    out
}

pub fn reserve_list(project: &str) -> Vec<OsString> {
    argv(&["reserve", "list", "--project", project, "--json"])
}

pub fn reserve_conflicts(project: &str, pin: &str, paths: &str) -> Vec<OsString> {
    argv(&[
        "reserve",
        "conflicts",
        "--project",
        project,
        "--as",
        pin,
        "--paths",
        paths,
        "--json",
    ])
}

pub fn reserve_conflicts_with_epoch(
    project: &str,
    pin: &str,
    paths: &str,
    epoch: u64,
) -> Vec<OsString> {
    let mut out = reserve_conflicts(project, pin, paths);
    out.push("--epoch".into());
    out.push(epoch.to_string().into());
    out
}

pub fn reserve_release(project: &str, pin: &str, paths: &str) -> Vec<OsString> {
    argv(&[
        "reserve",
        "release",
        "--project",
        project,
        "--as",
        pin,
        "--paths",
        paths,
        "--json",
    ])
}

pub fn reserve_force_release(project: &str, pin: &str, path: &str, note: &str) -> Vec<OsString> {
    argv(&[
        "reserve",
        "force-release",
        "--project",
        project,
        "--as",
        pin,
        "--path",
        path,
        "--note",
        note,
    ])
}

pub fn mail_send(
    project: &str,
    from: &str,
    to: &str,
    subject: &str,
    body: &str,
    opts: &MailOpts,
) -> Vec<OsString> {
    let mut out = argv(&[
        "mail",
        "send",
        "--project",
        project,
        "--as",
        from,
        "--to",
        to,
        "--subject",
        subject,
        "--body",
        body,
    ]);
    for (flag, value) in [
        ("--importance", opts.importance),
        ("--corr", opts.corr),
        ("--wake", opts.wake),
    ] {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            out.push(flag.into());
            out.push(value.into());
        }
    }
    out
}

pub fn next_peek(project: &str, pin: &str) -> Vec<OsString> {
    argv(&[
        "next",
        "--project",
        project,
        "--as",
        pin,
        "--peek",
        "--json",
    ])
}

pub fn mail_inbox(pin: &str, project: &str, since: &str) -> Vec<OsString> {
    argv(&[
        "mail",
        "inbox",
        "--as",
        pin,
        "--project",
        project,
        "--since",
        since,
        "--limit",
        "50",
    ])
}

pub fn inbox_cursor(project: &str, pin: &str) -> Vec<OsString> {
    argv(&[
        "inbox",
        "cursor",
        "--project",
        project,
        "--as",
        pin,
        "--json",
    ])
}

pub fn receipt_list() -> Vec<OsString> {
    argv(&["receipt", "list", "--json"])
}

pub fn mail_whois(project: &str, pin: &str) -> Vec<OsString> {
    argv(&["mail", "whois", project, pin, "--json"])
}

pub fn channel_read(room: &str, project: &str, pin: &str, limit: u32) -> Vec<OsString> {
    argv(&[
        "channel",
        "read",
        room,
        "--project",
        project,
        "--as",
        pin,
        "--json",
        "--limit",
        &limit.to_string(),
    ])
}

pub fn channel_create(slug: &str, name: &str, project: &str, pin: &str) -> Vec<OsString> {
    argv(&[
        "channel",
        "create",
        "--name",
        name,
        "--project",
        project,
        "--as",
        pin,
        slug,
    ])
}

pub fn channel_join(slug: &str, project: &str, pin: &str, if_missing: bool) -> Vec<OsString> {
    let mut out = argv(&["channel", "join", slug, "--project", project, "--as", pin]);
    if if_missing {
        out.push("--if-missing".into());
    }
    out
}

pub fn contact_request(to: &str, from: &str, project: &str, reason: &str) -> Vec<OsString> {
    argv(&[
        "contact",
        "request",
        "--to",
        to,
        "--as",
        from,
        "--project",
        project,
        "--reason",
        reason,
    ])
}

pub fn contact_captain(project: &str, pin: &str) -> Vec<OsString> {
    argv(&["contact", "captain", "--project", project, "--pin", pin])
}

pub fn daemon_status() -> Vec<OsString> {
    argv(&["daemon", "status", "--json"])
}

pub fn serve_mcp_http(bind: &str) -> Vec<OsString> {
    argv(&["serve", "--mcp-http", bind, "--no-color"])
}
