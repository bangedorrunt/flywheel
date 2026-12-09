// governed-by: ADR-0039
//! bd-lk0kt: the pre-edit hook takes the lease. A seat never has to remember
//! to reserve before writing; the first edit acquires, a conflict queues one
//! waiter and names the holder, and a repeat by the holder is a no-op.

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Result, bail};

/// The tool being invoked. PreToolUse fires for EVERY tool; a read carrying a
/// `file_path` must never take a lease (bd-lk0kt rework).
pub fn tool_name_from_payload(payload: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    for key in ["tool_name", "tool", "name"] {
        if let Some(name) = value[key].as_str()
            && !name.is_empty()
        {
            return Some(name.to_string());
        }
    }
    None
}

/// Write tools across the harnesses flywheel installs. Reads, greps and
/// globs are deliberately absent.
pub fn is_write_tool(name: &str) -> bool {
    matches!(
        name,
        "Edit"
            | "Write"
            | "MultiEdit"
            | "NotebookEdit"
            | "apply_patch"
            | "str_replace_editor"
            | "create_file"
            | "write_file"
            | "replace_in_file"
            | "patch"
    )
}

/// Pull the edited path out of a harness hook payload. Claude sends
/// `tool_input.file_path`; other harnesses use `file_path` or `path`.
pub fn path_from_payload(payload: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    for candidate in [
        value["tool_input"]["file_path"].as_str(),
        value["tool_input"]["path"].as_str(),
        value["file_path"].as_str(),
        value["path"].as_str(),
    ] {
        if let Some(path) = candidate
            && !path.trim().is_empty()
        {
            return Some(path.to_string());
        }
    }
    None
}

/// A path outside the primary repo is spelled `../<repo>/<path>` so the lease
/// board keys it exactly as an agent would reserve it by hand.
pub fn lease_path(path: &str, workspace: &str) -> String {
    let p = std::path::Path::new(path);
    if p.is_absolute() {
        let root = std::path::Path::new(workspace);
        if let Ok(rel) = p.strip_prefix(root) {
            return rel.to_string_lossy().to_string();
        }
        if let Some(parent) = root.parent()
            && let Ok(rel) = p.strip_prefix(parent)
        {
            return format!("../{}", rel.to_string_lossy());
        }
        return path.to_string();
    }
    path.to_string()
}

/// The project a pin is seated in, so a commit can free that pin's pre-edit
/// leases on the paths it just committed (bd-lk0kt gap 4). Resolved through
/// the seat's SeatSetup (the spawn-time slug), never the registry stem: a
/// reservation from a hook lands in the same toron project as one made with
/// `toron reserve --project <slug>`. `None` when the seat is unknown or its
/// setup cannot be built — the hook then fails open exactly as it does for
/// an unseated pin today.
pub fn project_for_pin(pin: &str) -> Option<String> {
    let (stem, entry) = crate::state::find_seat_by_pin(pin)?;
    let state_dir = crate::config::state_dir();
    let harness = entry.harness.clone().unwrap_or_default();
    let edge = crate::seat_setup::gather_edge(&harness, &state_dir);
    crate::seat_setup::setup_for_pin(
        &state_dir,
        &crate::state::effective_registry_root(),
        &stem,
        &entry,
        None,
        &edge,
    )
    .ok()
    .map(|setup| setup.project_slug)
}

/// Release only the named paths for this pin — the commit is the moment its
/// edit is done, so those leases must not block the next lane.
pub fn release_paths(project: &str, pin: &str, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let status = Command::new("toron")
        .args([
            "reserve",
            "release",
            "--project",
            project,
            "--as",
            pin,
            "--paths",
            &paths.join(","),
            "--json",
        ])
        .status()?;
    if !status.success() {
        bail!("release pre-edit leases for {pin} failed");
    }
    Ok(())
}

/// `crew done` frees any leases left under the fallback reason.
pub fn release_all_fallback(project: &str, pin: &str) -> Result<()> {
    let status = Command::new("toron")
        .args([
            "reserve",
            "release-by-reason",
            "--project",
            project,
            "--as",
            pin,
            "--no-notify",
            &format!("pre-edit:{pin}"),
        ])
        .status()?;
    if !status.success() {
        bail!("release fallback pre-edit leases for {pin} failed");
    }
    Ok(())
}

/// The seat's live brief bead, or a stable fallback that `crew done` and
/// `ship land release-by-reason` also know how to free (bd-lk0kt rework).
pub fn lease_reason(project: &str, pin: &str) -> String {
    crate::cmd::crew::current_bead_for_pin(project, pin)
        .filter(|bead| !bead.is_empty())
        .unwrap_or_else(|| format!("pre-edit:{pin}"))
}

/// Claude's PreToolUse contract: exit 2 denies the write; 0 lets it proceed.
#[must_use]
pub fn block_exit_code(holder: &str) -> i32 {
    if holder.is_empty() { 0 } else { 2 }
}

pub fn blocked_message(path: &str, holder: &str) -> String {
    format!(
        "blocked: {path} is leased by {holder}; your edit was queued and you will be woken when the file is handed over"
    )
}

/// Invoke toron's queued acquire. The CLI owns the waitlist and the single
/// request-release per holder; this module only translates the outcome.
pub fn acquire(project: &str, pin: &str, path: &str, reason: Option<&str>) -> Result<String> {
    let mut cmd = Command::new("toron");
    cmd.args([
        "reserve",
        "acquire",
        "--project",
        project,
        "--as",
        pin,
        "--paths",
        path,
        "--exclusive",
        "--queue",
    ]);
    if let Some(reason) = reason.filter(|r| !r.is_empty()) {
        cmd.args(["--reason", reason]);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        bail!(
            "pre-edit lease failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().find(|line| line.trim_start().starts_with('{'));
    let value: serde_json::Value = serde_json::from_str(first.unwrap_or("{}"))?;
    let holder = value["conflicts"]
        .as_array()
        .and_then(|rows| rows.first())
        .and_then(|row| row["holders"].as_array())
        .and_then(|names| names.first())
        .and_then(|name| name.as_str())
        .unwrap_or_default();
    Ok(holder.to_string())
}

pub fn workspace_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_payload_yields_the_edited_path() {
        assert_eq!(
            path_from_payload(r#"{"tool_input":{"file_path":"src/main.rs"}}"#),
            Some("src/main.rs".into())
        );
        assert_eq!(
            path_from_payload(r#"{"file_path":"../toron/src/lib.rs"}"#),
            Some("../toron/src/lib.rs".into())
        );
        assert_eq!(path_from_payload("not json"), None);
    }

    #[test]
    fn sibling_paths_are_leased_with_the_repo_prefix() {
        let ws = "/Users/x/workspace/flywheel";
        assert_eq!(
            lease_path("/Users/x/workspace/flywheel/src/main.rs", ws),
            "src/main.rs"
        );
        assert_eq!(
            lease_path("/Users/x/workspace/toron/src/lib.rs", ws),
            "../toron/src/lib.rs"
        );
        assert_eq!(lease_path("../toron/src/lib.rs", ws), "../toron/src/lib.rs");
    }

    #[test]
    fn only_write_tools_are_leased() {
        let read = r#"{"tool_name":"Read","tool_input":{"file_path":"src/main.rs"}}"#;
        assert_eq!(tool_name_from_payload(read).as_deref(), Some("Read"));
        assert!(!is_write_tool("Read"));
        assert!(!is_write_tool("Grep"));
        assert!(!is_write_tool("Glob"));
        let write = r#"{"tool_name":"Edit","tool_input":{"file_path":"src/main.rs"}}"#;
        assert_eq!(tool_name_from_payload(write).as_deref(), Some("Edit"));
        assert!(is_write_tool("Edit"));
        assert!(is_write_tool("Write"));
    }

    #[test]
    fn lease_reason_falls_back_to_a_releasable_name() {
        let reason = lease_reason("no-such-project-for-pre-edit", "Alpha");
        assert_eq!(reason, "pre-edit:Alpha");
    }

    #[test]
    fn the_hook_filters_write_tools_at_the_door() {
        let main = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs"),
        )
        .unwrap();
        assert!(
            main.contains("if !crate::pre_edit::is_write_tool(&tool)"),
            "PreToolUse must ignore reads before taking any lease"
        );
    }

    #[test]
    fn a_held_path_denies_the_edit() {
        assert_eq!(block_exit_code("TealCove"), 2);
        assert_eq!(block_exit_code(""), 0);
    }

    #[test]
    fn a_blocked_edit_names_the_holder() {
        let msg = blocked_message("src/main.rs", "TealCove");
        assert!(msg.contains("src/main.rs") && msg.contains("TealCove"));
        assert!(msg.contains("queued"));
    }

    /// bd-0jaqn needle (RED on main): the hook trampoline resolves a pin's
    /// project for its toron reservation. The registry lookup returns the
    /// file STEM — but the reservation must land in the spawn-time SLUG's
    /// project, the same one `toron reserve --project <slug>` names.
    /// Fails today because the stem is spent as the project.
    #[test]
    fn hook_reservation_names_the_spawn_slug_not_the_registry_stem() {
        let _g = crate::config::lock_env();
        let root = std::env::temp_dir().join(format!(
            "flywheel-hookslug-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(root.join("seatproj")).expect("ws dir");
        std::fs::create_dir_all(root.join("home")).expect("home dir");
        let _override = crate::state::set_registry_root_override(root.clone());
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", root.join("home")) };
        unsafe { std::env::set_var("XDG_DATA_HOME", root.join("data")) };
        unsafe {
            std::env::set_var("TORON_MCP_URL", "http://127.0.0.1:18080/mcp");
        }

        let mut row = crate::state::SpawnEntry::profiled(
            "block:old-b",
            "flywheel-seatproj-oc2",
            "coder",
            "opencode",
            Some("PinB".to_string()),
        );
        row.harness_session = Some("ses-b-1".to_string());
        crate::state::save_spawn_registry("seatproj", &[row]).expect("seed registry");

        // The lookup the trampoline uses: the returned project is the STEM.
        let (stem, _) = crate::state::find_seat_by_pin("PinB").expect("PinB row");
        assert_ne!(
            stem, "seatproj",
            "fixture must reproduce the stem/slug split"
        );
        assert_eq!(
            project_for_pin("PinB").as_deref(),
            Some("seatproj"),
            "the hook reservation lands in the spawn-time project"
        );
        assert_eq!(project_for_pin("NoSuchPin"), None, "no seat stays None");
        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
