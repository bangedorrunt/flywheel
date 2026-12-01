//! Data-driven harness manifest and positive MCP Events delivery verifier
//! (`bd-live-events-positive-proof-tppsm`).

use crate::harness_registry::{EventsClient, EventsPlugin, REGISTRY};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HarnessProofSpec {
    pub canonical: &'static str,
    pub aliases: &'static [&'static str],
    pub events_client_mode: &'static str,
    pub plugin_kind: Option<&'static str>,
    pub is_events_door_pin: bool,
    pub has_events_door: bool,
    pub plugin_rel_dir: Option<&'static str>,
    pub positive_record_rel_path: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeliveryReceipt {
    pub plugin: String,
    pub path: String,
    pub pid: Option<u64>,
    pub cursor: Option<String>,
    pub detail: String,
}

const fn plugin_meta(plugin: EventsPlugin) -> (&'static str, Option<&'static str>, &'static str) {
    match plugin {
        EventsPlugin::OpencodeInline => ("opencode_inline", None, "state"),
        EventsPlugin::ClaudePlugin { plugin_rel_dir } => {
            ("claude_plugin", Some(plugin_rel_dir), "state")
        }
        EventsPlugin::AgyBridge => ("agy_bridge", None, "data/status.json"),
        EventsPlugin::PiExtension => ("pi_extension", None, "state"),
    }
}

#[must_use]
pub fn harness_proof_specs() -> Vec<HarnessProofSpec> {
    REGISTRY
        .iter()
        .map(|spec| {
            let (mode, plugin_kind, plugin_rel_dir, record_path) = match spec.events_client {
                EventsClient::None => ("none", None, None, None),
                EventsClient::DaemonPump => ("daemon_pump", None, None, None),
                EventsClient::Plugin(plugin) => {
                    let (kind, rel_dir, record) = plugin_meta(plugin);
                    ("plugin", Some(kind), rel_dir, Some(record))
                }
            };
            HarnessProofSpec {
                canonical: spec.canonical,
                aliases: spec.aliases,
                events_client_mode: mode,
                plugin_kind,
                is_events_door_pin: spec.events_client.is_events_door_pin(),
                has_events_door: spec.events_client.has_events_door(),
                plugin_rel_dir,
                positive_record_rel_path: record_path,
            }
        })
        .collect()
}

pub fn verify_plugin_delivery_record(
    plugin: &str,
    seat_dir: &Path,
    require_cursor: bool,
) -> Result<DeliveryReceipt> {
    match plugin {
        "agy_bridge" => verify_agy_bridge(seat_dir, require_cursor),
        "claude_plugin" => verify_claude_plugin(seat_dir, require_cursor),
        "opencode_inline" => verify_opencode_inline(seat_dir, require_cursor),
        "pi_extension" => verify_pi_extension(seat_dir, require_cursor),
        other => bail!("unknown events plugin kind: {other}"),
    }
}

/// Marker freshness and liveness for one harness. The marker must be at or
/// after the seat dir start; liveness is report-only and never fails the check.
/// Delivery evidence is the proof, not pid liveness.
fn load_marker_info(
    state_dir: &Path,
    plugin: &str,
) -> Result<(u64, String, std::time::SystemTime)> {
    let marker_path = state_dir.join("load-marker.json");
    let marker_meta = fs::metadata(&marker_path)
        .with_context(|| format!("{plugin} load marker: {}", marker_path.display()))?;
    let marker_mtime = marker_meta
        .modified()
        .or_else(|_| marker_meta.created())
        .with_context(|| format!("{plugin} load marker mtime: {}", marker_path.display()))?;
    if let Some(seat_dir) = state_dir.parent() {
        let seat_start = fs::metadata(seat_dir)
            .and_then(|m| m.created().or_else(|_| m.modified()))
            .ok();
        if let Some(seat_start) = seat_start
            && marker_mtime < seat_start
        {
            bail!(
                "{plugin} load marker {} is older than the seat start",
                marker_path.display()
            );
        }
    }
    let marker = read_json_file(&marker_path)
        .with_context(|| format!("{plugin} load marker: {}", marker_path.display()))?;
    let pid = marker
        .get("pid")
        .and_then(Value::as_u64)
        .filter(|&pid| pid > 0)
        .ok_or_else(|| {
            anyhow!(
                "{plugin} load marker {} has no live plugin pid",
                marker_path.display()
            )
        })?;
    let ppid = marker.get("ppid").and_then(Value::as_u64);
    let detail = if crate::daemon::process_alive(pid as u32) {
        format!("pid {pid} alive")
    } else {
        match ppid {
            Some(ppid) if crate::daemon::process_alive(ppid as u32) => {
                format!("pid {pid} exited (ppid {ppid} alive)")
            }
            Some(ppid) => format!("pid {pid} exited (ppid {ppid} dead)"),
            None => format!("pid {pid} exited"),
        }
    };
    Ok((pid, detail, marker_mtime))
}

fn read_json_file(path: &Path) -> Result<Value> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("missing or unreadable plugin record: {}", path.display()))?;
    serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in plugin record: {}", path.display()))
}

fn collect_json_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        bail!("missing plugin state directory: {}", dir.display());
    }
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("read plugin state directory: {}", dir.display()))?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();
    Ok(paths)
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Cursor rows written by the pi core and by agy's SessionState: either the
/// version-1 shape `{version:1,cursors:[[key,cursor],...]}` or the older
/// `{key: cursor}` object map. Both are delivery records, not dedup sets.
fn cursor_pairs(doc: &Value) -> Vec<(String, String)> {
    if let Some(rows) = doc.get("cursors").and_then(Value::as_array) {
        return rows
            .iter()
            .filter_map(Value::as_array)
            .filter_map(|pair| {
                let key = pair.first().and_then(Value::as_str)?;
                let cursor = pair.get(1).and_then(Value::as_str)?;
                Some((key.to_string(), cursor.to_string()))
            })
            .collect();
    }
    doc.as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(key, val)| {
                    let cursor = non_empty_str(Some(val))?;
                    Some((key.clone(), cursor))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A version-1 cursors file exists once the harness subscribed its watches,
/// even when every cursor is still "0".
fn has_cursor_subscriptions(state_dir: &Path) -> Result<bool> {
    if !state_dir.is_dir() {
        return Ok(false);
    }
    for path in collect_json_files(state_dir)? {
        let is_cursors = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".cursors.json"));
        if is_cursors && !cursor_pairs(&read_json_file(&path)?).is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn cursor_past_zero(cursor: Option<&str>) -> bool {
    cursor.is_some_and(|value| !value.is_empty() && value != "0")
}

/// Delivery cursors from every `.cursors.json` row in a state dir, not just
/// the first file in directory order.
fn all_cursors_in_dir(state_dir: &Path) -> Result<Vec<(PathBuf, String, String)>> {
    if !state_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for path in collect_json_files(state_dir)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".cursors.json") {
            continue;
        }
        let doc = read_json_file(&path)?;
        for (key, cursor) in cursor_pairs(&doc) {
            rows.push((path.clone(), key, cursor));
        }
    }
    Ok(rows)
}

fn select_cursor(
    plugin: &str,
    rows: &[(PathBuf, String, String)],
    require_cursor: bool,
) -> Result<Option<String>> {
    if let Some((_, _, cursor)) = rows
        .iter()
        .find(|(_, _, cursor)| cursor_past_zero(Some(cursor)))
    {
        return Ok(Some(cursor.clone()));
    }
    if rows.is_empty() {
        bail!("{plugin}: no delivery evidence");
    }
    if !require_cursor {
        return Ok(rows.first().map(|(_, _, cursor)| cursor.clone()));
    }
    let named = rows
        .iter()
        .map(|(_, key, cursor)| format!("{key}={cursor}"))
        .collect::<Vec<_>>()
        .join(", ");
    bail!("{plugin}: no delivery cursor past 0 among [{named}]")
}

/// At-least-once delivery after an events client restart. `pre_kill` are the
/// mail ids delivered before the client died, in order; `expected` is every
/// mail that must reach the seat. Only the last pre-kill batch was in flight at
/// the kill, so only its last mail may arrive once more. A repeat of an earlier
/// mail is a replay from cursor 0, and a missing mail is a loss.
pub fn check_delivery_replay(
    pre_kill: &[String],
    expected: &[String],
    delivered: &[String],
) -> Result<usize> {
    let in_flight = pre_kill.last().map(String::as_str);
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for id in delivered {
        *counts.entry(id.as_str()).or_insert(0) += 1;
    }
    let mut repeats = 0;
    for mail in expected {
        let n = counts.get(mail.as_str()).copied().unwrap_or(0);
        if n == 0 {
            bail!("missing delivered mail: {mail}");
        }
        if n > 1 && Some(mail.as_str()) != in_flight {
            bail!("replay of a checkpointed mail: {mail}");
        }
        if n > 2 {
            bail!("mail replayed more than once: {mail} (count={n})");
        }
        repeats += n - 1;
    }
    Ok(repeats)
}

/// Mail ids from a caller-supplied delivery log (one JSON row per delivery
/// carrying `mid`). Plugin `seen` arrays are dedup sets, not delivery records.
pub fn collect_delivery_ids(path: &Path) -> Result<Vec<String>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("missing or unreadable delivery log: {}", path.display()))?;
    let mut ids = Vec::new();
    for (i, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let doc: Value = serde_json::from_str(line)
            .with_context(|| format!("invalid delivery log row {} in {}", i + 1, path.display()))?;
        let id = doc
            .get("mid")
            .or_else(|| doc.get("event_id"))
            .and_then(|value| non_empty_str(Some(value)));
        if let Some(id) = id {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn ensure_not_before_seat_start(
    path: &Path,
    state_dir: &Path,
    plugin: &str,
    label: &str,
) -> Result<()> {
    let Some(seat_dir) = state_dir.parent() else {
        return Ok(());
    };
    let seat_start = fs::metadata(seat_dir)
        .and_then(|m| m.created().or_else(|_| m.modified()))
        .ok();
    let mtime = fs::metadata(path)
        .and_then(|m| m.modified().or_else(|_| m.created()))
        .ok();
    if let (Some(seat_start), Some(mtime)) = (seat_start, mtime)
        && mtime < seat_start
    {
        bail!(
            "{plugin} {label} {} is older than the seat start",
            path.display()
        );
    }
    Ok(())
}

fn verify_agy_bridge(seat_dir: &Path, require_cursor: bool) -> Result<DeliveryReceipt> {
    let state_dir = seat_dir.join("state");
    let marker_path = state_dir.join("load-marker.json");
    let (pid, liveness, _marker_mtime) = load_marker_info(&state_dir, "agy_bridge")?;
    if !has_cursor_subscriptions(&state_dir)? {
        bail!(
            "agy_bridge has no subscribed watches in {}",
            state_dir.display()
        );
    }
    let rows = all_cursors_in_dir(&state_dir)?;
    let cursor = select_cursor("agy_bridge", &rows, require_cursor)?;
    if let Some((path, _, _)) = rows.iter().find(|(_, _, c)| cursor_past_zero(Some(c))) {
        ensure_not_before_seat_start(path, &state_dir, "agy_bridge", "cursor file")?;
    }
    Ok(DeliveryReceipt {
        plugin: "agy_bridge".to_string(),
        path: marker_path.display().to_string(),
        pid: Some(pid),
        cursor,
        detail: format!("{liveness}, subscriptions={}", rows.len()),
    })
}

fn watch_entry_is_active(entry: &Value) -> bool {
    let phase_or_status = entry
        .get("phase")
        .or_else(|| entry.get("status"))
        .and_then(Value::as_str);
    !matches!(phase_or_status, Some("failed" | "stopped" | "error"))
        && phase_or_status == Some("active")
        && entry.get("stopped").and_then(Value::as_bool) != Some(true)
}

fn verify_claude_plugin(seat_dir: &Path, require_cursor: bool) -> Result<DeliveryReceipt> {
    let state_dir = seat_dir.join("state");
    let files = collect_json_files(&state_dir)?;
    let mut active_watch_path: Option<PathBuf> = None;

    for path in &files {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".watches.json") {
            continue;
        }
        let doc = read_json_file(path)?;
        // The npm pi core writes {version:1,watches:[...],overrides:{}};
        // older fixtures use a bare array or a map of watch entries.
        let entries: Vec<&Value> = match &doc {
            Value::Array(arr) => arr.iter().collect(),
            Value::Object(map) => map
                .get("watches")
                .and_then(Value::as_array)
                .map(|rows| rows.iter().collect())
                .unwrap_or_else(|| map.values().collect()),
            _ => Vec::new(),
        };
        if entries.iter().any(|entry| watch_entry_is_active(entry)) {
            active_watch_path = Some(path.clone());
            break;
        }
    }

    let cursor_rows = all_cursors_in_dir(&state_dir)?;
    let cursors_path = if has_cursor_subscriptions(&state_dir)? {
        files
            .iter()
            .find(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".cursors.json"))
            })
            .cloned()
    } else {
        None
    };
    let record_path = active_watch_path.or(cursors_path).ok_or_else(|| {
        anyhow!(
            "claude_plugin has no active watch in {}",
            state_dir.display()
        )
    })?;
    let cursor = select_cursor("claude_plugin", &cursor_rows, require_cursor)?;
    ensure_not_before_seat_start(&record_path, &state_dir, "claude_plugin", "delivery record")?;
    let (pid, liveness, _marker_mtime) = load_marker_info(&state_dir, "claude_plugin")?;
    Ok(DeliveryReceipt {
        plugin: "claude_plugin".to_string(),
        path: record_path.display().to_string(),
        pid: Some(pid),
        cursor,
        detail: format!("active claude-mcp-events watch, {liveness}"),
    })
}

fn verify_opencode_inline(seat_dir: &Path, _require_cursor: bool) -> Result<DeliveryReceipt> {
    let state_dir = seat_dir.join("state");
    let files = collect_json_files(&state_dir)?;
    let mut active: Vec<(PathBuf, String, String, Option<String>, usize)> = Vec::new();
    let mut last_error_reason = None;

    for path in &files {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".cursors.json")
            || name.ends_with(".watches.json")
            || name == "secrets.json"
        {
            continue;
        }
        let doc = read_json_file(path)?;
        let Some(def_name) = doc.pointer("/definition/name").and_then(Value::as_str) else {
            continue;
        };
        let def_id = doc
            .pointer("/definition/id")
            .and_then(Value::as_str)
            .unwrap_or(def_name);
        if doc.get("stopped").and_then(Value::as_bool) == Some(true) {
            last_error_reason = Some(format!("{}: watch stopped", path.display()));
            continue;
        }
        if non_empty_str(doc.get("lastError")).is_some() {
            last_error_reason = Some(format!("{}: watch reported lastError", path.display()));
            continue;
        }
        let status = doc.get("status").and_then(Value::as_str);
        if status != Some("active") {
            last_error_reason = Some(format!(
                "{}: status is {:?}, expected active",
                path.display(),
                status
            ));
            continue;
        }
        let cursor = non_empty_str(doc.get("cursor"));
        let seen_count = doc
            .get("seen")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        active.push((
            path.clone(),
            def_name.to_string(),
            def_id.to_string(),
            cursor,
            seen_count,
        ));
    }

    if active.is_empty() {
        bail!(
            "{}",
            last_error_reason.unwrap_or_else(|| format!(
                "opencode_inline has no active watch state in {}",
                state_dir.display()
            ))
        )
    }

    let chosen = active
        .iter()
        .find(|(_, _, _, cursor, seen_count)| {
            cursor_past_zero(cursor.as_deref()) || *seen_count > 0
        })
        .or_else(|| {
            if _require_cursor {
                None
            } else {
                active.first()
            }
        })
        .ok_or_else(|| {
            let named = active
                .iter()
                .map(|(path, name, id, cursor, seen_count)| {
                    format!(
                        "{} (watch={}, id={}, cursor={}, seen={})",
                        path.display(),
                        name,
                        id,
                        cursor.as_deref().unwrap_or("none"),
                        seen_count
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            anyhow!("opencode_inline: no delivery evidence: {named}")
        })?;
    let (path, def_name, def_id, cursor, seen_count) = chosen;
    ensure_not_before_seat_start(path, &state_dir, "opencode_inline", "delivery record")?;
    let (pid, liveness, _marker_mtime) = load_marker_info(&state_dir, "opencode_inline")?;
    let detail = format!("watch={def_name}, id={def_id}, seen={seen_count}, {liveness}");
    Ok(DeliveryReceipt {
        plugin: "opencode_inline".to_string(),
        path: path.display().to_string(),
        pid: Some(pid),
        cursor: cursor.clone(),
        detail,
    })
}

fn verify_pi_extension(seat_dir: &Path, require_cursor: bool) -> Result<DeliveryReceipt> {
    let state_dir = seat_dir.join("state");
    let (pid, liveness, _marker_mtime) = load_marker_info(&state_dir, "pi_extension")?;
    let legacy_file = state_dir.join("flywheel-events.json");
    if legacy_file.is_file() {
        let doc = read_json_file(&legacy_file)?;
        let sub_id = non_empty_str(doc.get("subscriptionId")).ok_or_else(|| {
            anyhow!(
                "pi_extension missing subscriptionId: {}",
                legacy_file.display()
            )
        })?;
        let cursor = non_empty_str(doc.get("cursor"));
        if require_cursor && !cursor_past_zero(cursor.as_deref()) {
            bail!(
                "pi_extension: no delivery evidence in {}",
                legacy_file.display()
            );
        }
        ensure_not_before_seat_start(&legacy_file, &state_dir, "pi_extension", "delivery record")?;
        return Ok(DeliveryReceipt {
            plugin: "pi_extension".to_string(),
            path: legacy_file.display().to_string(),
            pid: Some(pid),
            cursor,
            detail: format!("subscriptionId={sub_id}, {liveness}"),
        });
    }

    let cursor_rows = all_cursors_in_dir(&state_dir)?;
    let subscribed = has_cursor_subscriptions(&state_dir)?;
    let files = collect_json_files(&state_dir)?;
    let has_active_watch = files.iter().any(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".watches.json"))
            && read_json_file(p).ok().is_some_and(|doc| match &doc {
                Value::Array(arr) => arr.iter().any(watch_entry_is_active),
                Value::Object(map) => map.values().any(watch_entry_is_active),
                _ => false,
            })
    });
    if !has_active_watch && !subscribed {
        bail!(
            "pi_extension has neither flywheel-events.json nor active SessionState in {}",
            state_dir.display()
        );
    }
    let cursor = select_cursor("pi_extension", &cursor_rows, require_cursor)?;
    if let Some((path, _, _)) = cursor_rows
        .iter()
        .find(|(_, _, c)| cursor_past_zero(Some(c)))
    {
        ensure_not_before_seat_start(path, &state_dir, "pi_extension", "cursor file")?;
    }
    Ok(DeliveryReceipt {
        plugin: "pi_extension".to_string(),
        path: state_dir.display().to_string(),
        pid: Some(pid),
        cursor,
        detail: format!("pi SessionState active, {liveness}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn manifest_lists_target_harnesses_with_exact_plugin_metadata() {
        let specs = harness_proof_specs();
        let find = |canonical: &str| {
            specs
                .iter()
                .find(|s| s.canonical == canonical)
                .unwrap_or_else(|| panic!("missing spec for {canonical}"))
                .clone()
        };

        assert_eq!(find("opencode").plugin_kind, Some("opencode_inline"));
        assert_eq!(find("pi").plugin_kind, Some("pi_extension"));
        assert!(find("claude").plugin_rel_dir.is_some());
        assert!(find("antigravity").is_events_door_pin);
    }

    #[test]
    fn delivery_log_reads_plugin_event_ids_not_a_doorbell_journal() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("deliveries.jsonl");
        fs::write(
            &log,
            "{\"ts\":\"now\",\"watch\":\"w1\",\"name\":\"mail.addressed\",\"event_id\":\"evt-1\",\"cursor\":\"7\"}\n",
        )
        .unwrap();
        assert_eq!(
            collect_delivery_ids(&log).unwrap(),
            vec!["evt-1".to_string()],
            "the named delivery log is the count source"
        );
    }

    fn write_version_one_cursors(seat: &std::path::Path) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("session.json.cursors.json"),
            json!({
                "version": 1,
                "cursors": [
                    ["[\"mail-addressed-urgent\",\"toron\",{\"project\":\"p\",\"importance\":\"urgent\"},\"push\"]", "0"],
                    ["[\"mail-addressed-normal\",\"toron\",{\"project\":\"p\",\"importance_not\":\"urgent\"},\"push\"]", "0"]
                ]
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn pi_verifier_reads_the_real_version_one_cursors_file() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("pi");
        write_version_one_cursors(&seat);
        write_pi_load_marker(&seat, std::process::id());
        let receipt = verify_plugin_delivery_record("pi_extension", &seat, false).unwrap();
        assert_eq!(receipt.pid, Some(u64::from(std::process::id())));
        assert!(verify_plugin_delivery_record("pi_extension", &seat, true).is_err());
    }

    fn write_claude_cursors(seat: &std::path::Path, cursor: &str) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("340552a2558f11b972a4fd58a2537b02d8680fba2338dd68b118ea5def9c0d57.json.cursors.json"),
            json!({
                "version": 1,
                "cursors": [
                    ["[\"mail-addressed-urgent\",\"toron\",\"7dccb06b\",\"push\",\"mail.addressed\",{\"importance\":\"urgent\",\"project\":\"e2e-live-five-events\"},null]", cursor],
                    ["[\"mail-addressed-normal\",\"toron\",\"7dccb06b\",\"push\",\"mail.addressed\",{\"importance_not\":\"urgent\",\"project\":\"e2e-live-five-events\"},null]", cursor]
                ]
            })
            .to_string(),
        )
        .unwrap();
    }

    fn write_claude_load_marker(seat: &std::path::Path, pid: u32) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("load-marker.json"),
            json!({
                "package": "claude-mcp-events", "version": "0.1.0", "rev": "ce9b1549",
                "pid": pid, "ppid": std::process::id()
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn claude_verifier_accepts_the_real_cursors_layout() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("claude");
        write_claude_cursors(&seat, "0");
        write_claude_load_marker(&seat, std::process::id());
        let connected = verify_plugin_delivery_record("claude_plugin", &seat, false).unwrap();
        assert!(
            connected.path.ends_with(".cursors.json"),
            "the cursors file is the positive record: {}",
            connected.path
        );
        assert_eq!(connected.pid, Some(u64::from(std::process::id())));
        assert!(
            verify_plugin_delivery_record("claude_plugin", &seat, true).is_err(),
            "cursor 0 is not a delivery"
        );

        write_claude_cursors(&seat, "142");
        let delivered = verify_plugin_delivery_record("claude_plugin", &seat, true).unwrap();
        assert_eq!(delivered.cursor.as_deref(), Some("142"));

        fs::remove_file(
            seat.join("state/340552a2558f11b972a4fd58a2537b02d8680fba2338dd68b118ea5def9c0d57.json.cursors.json"),
        )
        .unwrap();
        let err = verify_plugin_delivery_record("claude_plugin", &seat, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no active watch"), "{err}");
    }

    #[test]
    fn claude_receipt_carries_the_live_bridge_pid_and_fails_dead() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("claude-pid");
        write_claude_cursors(&seat, "142");
        write_claude_load_marker(&seat, std::process::id());
        let receipt = verify_plugin_delivery_record("claude_plugin", &seat, true).unwrap();
        assert_eq!(receipt.pid, Some(u64::from(std::process::id())));
        assert!(receipt.detail.contains("pid") && receipt.detail.contains("alive"));

        write_claude_load_marker(&seat, 9_999_999);
        let receipt = verify_plugin_delivery_record("claude_plugin", &seat, true).unwrap();
        assert_eq!(receipt.pid, Some(9_999_999));
        assert!(receipt.detail.contains("exited"), "{}", receipt.detail);

        fs::remove_file(seat.join("state/load-marker.json")).unwrap();
        let err = verify_plugin_delivery_record("claude_plugin", &seat, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("load marker"), "{err}");
    }

    #[test]
    fn claude_verifier_reads_the_npm_core_watches_file() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("claude");
        write_version_one_cursors(&seat);
        write_claude_load_marker(&seat, std::process::id());
        fs::write(
            seat.join("state/session.json.watches.json"),
            json!({
                "version": 1,
                "watches": [{
                    "id": "mail-addressed-urgent", "server": "toron", "name": "mail.addressed",
                    "arguments": {"project": "p"}, "mode": "push", "phase": "active"
                }],
                "overrides": {}
            })
            .to_string(),
        )
        .unwrap();
        assert!(
            verify_plugin_delivery_record("claude_plugin", &seat, false).is_ok(),
            "subscribed watches count as connected even at cursor 0"
        );
        assert!(verify_plugin_delivery_record("claude_plugin", &seat, true).is_err());
    }

    #[test]
    fn agy_verifier_reads_the_real_version_one_cursors_file() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("agy");
        write_agy_layout(&seat, std::process::id(), "0");
        let receipt = verify_plugin_delivery_record("agy_bridge", &seat, false).unwrap();
        assert_eq!(receipt.pid, Some(u64::from(std::process::id())));
        assert!(verify_plugin_delivery_record("agy_bridge", &seat, true).is_err());
    }

    #[test]
    fn agy_verifier_enforces_pid_health_watch_and_optional_cursor() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path();

        // Liveness is report-only: dead pid with delivery evidence passes.
        write_agy_layout(seat, 9_999_999, "cursor-1");
        let ok = verify_plugin_delivery_record("agy_bridge", seat, false).unwrap();
        assert_eq!(ok.pid, Some(9_999_999));
        assert!(ok.detail.contains("exited"), "{}", ok.detail);

        write_agy_layout(seat, std::process::id(), "cursor-1");
        let ok = verify_plugin_delivery_record("agy_bridge", seat, true).unwrap();
        assert_eq!(ok.pid, Some(u64::from(std::process::id())));
        assert_eq!(ok.cursor.as_deref(), Some("cursor-1"));
    }

    #[test]
    fn claude_opencode_and_pi_verifiers_reject_inactive_and_accept_positive() {
        let dir = TempDir::new().unwrap();

        // claude
        let claude = dir.path().join("claude");
        write_claude_load_marker(&claude, std::process::id());
        fs::write(
            claude.join("state/s1.watches.json"),
            json!([{ "id": "w1", "status": "stopped" }]).to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("claude_plugin", &claude, false).is_err());
        fs::write(
            claude.join("state/s1.watches.json"),
            json!([{ "id": "w1", "phase": "active" }]).to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("claude_plugin", &claude, true).is_err());
        fs::write(
            claude.join("state/s1.cursors.json"),
            json!({ "toron:mail": "42" }).to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("claude_plugin", &claude, true).is_ok());

        // opencode
        let oc = dir.path().join("oc");
        write_load_marker(&oc, std::process::id());
        fs::write(
            oc.join("state/w1.json"),
            json!({
                "definition": { "name": "mail.addressed" },
                "stopped": false,
                "status": "active",
                "lastError": "boom",
                "cursor": "8"
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("opencode_inline", &oc, false).is_err());
        fs::write(
            oc.join("state/w1.json"),
            json!({
                "definition": { "name": "mail.addressed" },
                "stopped": false,
                "status": "active",
                "cursor": "8",
                "seen": ["e1"]
            })
            .to_string(),
        )
        .unwrap();
        let oc_ok = verify_plugin_delivery_record("opencode_inline", &oc, true).unwrap();
        assert_eq!(oc_ok.cursor.as_deref(), Some("8"));

        // pi
        let pi = dir.path().join("pi");
        fs::create_dir_all(pi.join("state")).unwrap();
        write_pi_load_marker(&pi, std::process::id());
        fs::write(
            pi.join("state/flywheel-events.json"),
            json!({ "subscriptionId": "", "cursor": "1" }).to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("pi_extension", &pi, false).is_err());
        fs::write(
            pi.join("state/flywheel-events.json"),
            json!({ "subscriptionId": "sub-9", "cursor": "" }).to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("pi_extension", &pi, true).is_err());
        fs::write(
            pi.join("state/flywheel-events.json"),
            json!({ "subscriptionId": "sub-9", "cursor": "9" }).to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("pi_extension", &pi, true).is_ok());
        assert!(verify_plugin_delivery_record("nonexistent", &pi, false).is_err());
    }

    #[test]
    fn opencode_verifier_accepts_the_plugin_state_dir_snapshot() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("seat");
        write_load_marker(&seat, std::process::id());
        fs::write(
            seat.join("state/7c1b.json"),
            json!({
                "version": 1,
                "directory": "/tmp/seat",
                "definition": {
                    "id": "mail-addressed-urgent",
                    "server": "toron",
                    "name": "mail.addressed",
                    "arguments": { "project": "e2e" },
                    "mode": "push",
                    "autoMode": false,
                    "configured": true,
                    "modeConfigured": true,
                    "sessionDelivery": "steer",
                    "payload": "full",
                    "maxEvents": 50
                },
                "cursor": null,
                "pending": [],
                "seen": [],
                "stopped": false,
                "status": "active"
            })
            .to_string(),
        )
        .unwrap();
        let receipt = verify_plugin_delivery_record("opencode_inline", &seat, false).unwrap();
        assert_eq!(receipt.plugin, "opencode_inline");
        assert!(receipt.detail.contains("watch=mail.addressed"));
        assert!(verify_plugin_delivery_record("opencode_inline", &seat, true).is_err());
    }

    fn write_load_marker(seat: &Path, pid: u32) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("load-marker.json"),
            json!({
                "package": "opencode-mcp-events", "version": "0.1.0", "rev": "abc1234",
                "pid": pid, "ppid": std::process::id()
            })
            .to_string(),
        )
        .unwrap();
    }

    fn write_oc_watch(seat: &Path, file: &str, watch_id: &str, cursor: &str) {
        write_load_marker(seat, std::process::id());
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join(file),
            json!({
                "version": 1,
                "directory": "/tmp/seat",
                "definition": {
                    "id": watch_id, "server": "toron", "name": "mail.addressed",
                    "arguments": {"project": "e2e"}, "mode": "push", "autoMode": false,
                    "configured": true, "modeConfigured": true,
                    "sessionDelivery": "steer", "payload": "full", "maxEvents": 50
                },
                "cursor": cursor, "pending": [], "seen": if cursor == "0" { json!([]) } else { json!(["e1"]) },
                "stopped": false, "status": "active"
            })
            .to_string(),
        )
        .unwrap();
    }

    fn write_cursors(seat: &Path, file: &str, key: &str, cursor: &str) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join(file),
            json!({"version": 1, "cursors": [[key, cursor]]}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn opencode_verifier_checks_every_active_watch_in_both_file_orders() {
        let dir = TempDir::new().unwrap();
        for (urgent_file, normal_file) in [
            ("a-urgent.json", "z-normal.json"),
            ("a-normal.json", "z-urgent.json"),
        ] {
            let seat = dir.path().join(format!("oc-{urgent_file}"));
            write_oc_watch(&seat, urgent_file, "mail-addressed-urgent", "0");
            write_oc_watch(&seat, normal_file, "mail-addressed-normal", "142");
            let receipt = verify_plugin_delivery_record("opencode_inline", &seat, true).unwrap();
            assert_eq!(receipt.cursor.as_deref(), Some("142"));
            assert!(
                receipt.detail.contains("id=mail-addressed-normal"),
                "{}",
                receipt.detail
            );
        }

        let seat = dir.path().join("oc-both-zero");
        write_oc_watch(&seat, "a-urgent.json", "mail-addressed-urgent", "0");
        write_oc_watch(&seat, "z-normal.json", "mail-addressed-normal", "0");
        let err = verify_plugin_delivery_record("opencode_inline", &seat, true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("mail-addressed-urgent") && err.contains("mail-addressed-normal"),
            "{err}"
        );
        assert!(
            verify_plugin_delivery_record("opencode_inline", &seat, false).is_ok(),
            "without --require-cursor an active watch at cursor 0 is still ready"
        );
    }

    #[test]
    fn cursor_verifiers_check_every_cursor_file_in_both_orders() {
        let dir = TempDir::new().unwrap();
        for plugin in ["claude_plugin", "pi_extension", "agy_bridge"] {
            for order in [0, 1] {
                let seat = dir.path().join(format!("{plugin}-{order}"));
                if plugin == "claude_plugin" {
                    write_claude_load_marker(&seat, std::process::id());
                    fs::write(
                        seat.join("state/session.json.watches.json"),
                        json!({"version":1,"watches":[{"id":"w1","phase":"active"}],"overrides":{}})
                            .to_string(),
                    )
                    .unwrap();
                }
                if plugin == "agy_bridge" {
                    fs::create_dir_all(seat.join("data")).unwrap();
                    fs::write(
                        seat.join("data/status.json"),
                        json!({"version":1,"pid":9001,"watching":2,"failing":0,"degraded":false,"conversations":{}})
                            .to_string(),
                    )
                    .unwrap();
                }
                if plugin == "agy_bridge" {
                    fs::create_dir_all(seat.join("state")).unwrap();
                    fs::write(
                        seat.join("state/load-marker.json"),
                        json!({"package":"agy-mcp-events","pid":std::process::id(),"ppid":std::process::id()})
                            .to_string(),
                    )
                    .unwrap();
                }
                if plugin == "pi_extension" {
                    fs::create_dir_all(seat.join("state")).unwrap();
                    fs::write(
                        seat.join("state/load-marker.json"),
                        json!({"package":"pi-mcp-events","version":"0.2.0","rev":"abc1234","pid":std::process::id(),"ppid":std::process::id()})
                            .to_string(),
                    )
                    .unwrap();
                }
                if order == 0 {
                    write_cursors(&seat, "a-zero.cursors.json", "urgent", "0");
                    write_cursors(&seat, "z-delivered.cursors.json", "normal", "142");
                } else {
                    write_cursors(&seat, "a-delivered.cursors.json", "normal", "142");
                    write_cursors(&seat, "z-zero.cursors.json", "urgent", "0");
                }
                let receipt = verify_plugin_delivery_record(plugin, &seat, true).unwrap();
                assert_eq!(
                    receipt.cursor.as_deref(),
                    Some("142"),
                    "{plugin} order {order}"
                );
            }

            let seat = dir.path().join(format!("{plugin}-both-zero"));
            if plugin == "agy_bridge" {
                fs::create_dir_all(seat.join("state")).unwrap();
                fs::write(
                    seat.join("state/load-marker.json"),
                    json!({"package":"agy-mcp-events","pid":std::process::id(),"ppid":std::process::id()})
                        .to_string(),
                )
                .unwrap();
            }
            if plugin == "pi_extension" {
                fs::create_dir_all(seat.join("state")).unwrap();
                fs::write(
                    seat.join("state/load-marker.json"),
                    json!({"package":"pi-mcp-events","version":"0.2.0","rev":"abc1234","pid":std::process::id(),"ppid":std::process::id()})
                        .to_string(),
                )
                .unwrap();
            }
            if plugin == "claude_plugin" {
                fs::create_dir_all(seat.join("state")).unwrap();
                fs::write(
                    seat.join("state/session.json.watches.json"),
                    json!({"version":1,"watches":[{"id":"w1","phase":"active"}],"overrides":{}})
                        .to_string(),
                )
                .unwrap();
            }
            if plugin == "agy_bridge" {
                fs::create_dir_all(seat.join("data")).unwrap();
                fs::write(
                    seat.join("data/status.json"),
                    json!({"version":1,"pid":9001,"watching":2,"failing":0,"degraded":false,"conversations":{}})
                        .to_string(),
                )
                .unwrap();
            }
            if plugin == "pi_extension" {
                write_pi_load_marker(&seat, std::process::id());
            }
            write_cursors(&seat, "a-zero.cursors.json", "urgent", "0");
            write_cursors(&seat, "z-zero.cursors.json", "normal", "0");
            let err = verify_plugin_delivery_record(plugin, &seat, true)
                .unwrap_err()
                .to_string();
            assert!(err.contains("urgent") && err.contains("normal"), "{err}");
        }
    }

    fn write_agy_layout(seat: &Path, pid: u32, cursor: &str) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("bbf30d5d.json.cursors.json"),
            json!({"version":1,"cursors":[["[\"watch\",\"toron\",{},\"push\"]", cursor]]})
                .to_string(),
        )
        .unwrap();
        fs::write(
            state.join("load-marker.json"),
            json!({"package":"agy-mcp-events","pid":pid,"ppid":std::process::id()}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn agy_verifier_reads_the_real_cursor_and_pid_layout() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("agy");
        write_agy_layout(&seat, std::process::id(), "0");
        let receipt = verify_plugin_delivery_record("agy_bridge", &seat, false).unwrap();
        assert_eq!(receipt.pid, Some(u64::from(std::process::id())));
        assert!(verify_plugin_delivery_record("agy_bridge", &seat, true).is_err());

        write_agy_layout(&seat, std::process::id(), "142");
        let receipt = verify_plugin_delivery_record("agy_bridge", &seat, true).unwrap();
        assert_eq!(receipt.cursor.as_deref(), Some("142"));

        write_agy_layout(&seat, 9_999_999, "142");
        let receipt = verify_plugin_delivery_record("agy_bridge", &seat, true).unwrap();
        assert_eq!(receipt.pid, Some(9_999_999));
        assert!(receipt.detail.contains("exited"), "{}", receipt.detail);

        write_agy_layout(&seat, std::process::id(), "142");
        fs::remove_file(seat.join("state/bbf30d5d.json.cursors.json")).unwrap();
        let err = verify_plugin_delivery_record("agy_bridge", &seat, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no subscribed"), "{err}");

        write_agy_layout(&seat, std::process::id(), "142");
        fs::remove_file(seat.join("state/load-marker.json")).unwrap();
        let err = verify_plugin_delivery_record("agy_bridge", &seat, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("load marker"), "{err}");
    }

    fn write_pi_load_marker(seat: &Path, pid: u32) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("load-marker.json"),
            json!({
                "package": "pi-mcp-events", "version": "0.2.0", "rev": "abc1234",
                "pid": pid, "ppid": std::process::id()
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn pi_receipt_carries_the_live_load_marker_pid() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("pi");
        write_pi_load_marker(&seat, std::process::id());
        fs::write(
            seat.join("state/flywheel-events.json"),
            json!({ "subscriptionId": "sub-pi", "cursor": "1" }).to_string(),
        )
        .unwrap();
        let receipt = verify_plugin_delivery_record("pi_extension", &seat, false).unwrap();
        assert_eq!(receipt.pid, Some(u64::from(std::process::id())));

        write_pi_load_marker(&seat, 9_999_999);
        let receipt = verify_plugin_delivery_record("pi_extension", &seat, false).unwrap();
        assert_eq!(receipt.pid, Some(9_999_999));
        assert!(receipt.detail.contains("exited"), "{}", receipt.detail);

        fs::write(
            seat.join("state/load-marker.json"),
            json!({ "package": "pi-mcp-events", "rev": "abc1234" }).to_string(),
        )
        .unwrap();
        let err = verify_plugin_delivery_record("pi_extension", &seat, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no live plugin pid"), "{err}");
    }

    #[test]
    fn opencode_receipt_carries_the_live_load_marker_pid() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("oc");
        write_oc_watch(&seat, "a-urgent.json", "mail-addressed-urgent", "0");
        write_oc_watch(&seat, "z-normal.json", "mail-addressed-normal", "142");
        let receipt = verify_plugin_delivery_record("opencode_inline", &seat, true).unwrap();
        assert_eq!(receipt.pid, Some(u64::from(std::process::id())));

        write_load_marker(&seat, 9_999_999);
        let receipt = verify_plugin_delivery_record("opencode_inline", &seat, true).unwrap();
        assert_eq!(receipt.pid, Some(9_999_999));
        assert!(receipt.detail.contains("exited"), "{}", receipt.detail);

        fs::write(
            seat.join("state/load-marker.json"),
            json!({"package": "opencode-mcp-events", "rev": "abc1234"}).to_string(),
        )
        .unwrap();
        let err = verify_plugin_delivery_record("opencode_inline", &seat, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no live plugin pid"), "{err}");
    }

    #[test]
    fn restamp_on_persist_layout_marker_newest_pid_dead_passes() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("pi-restamp");
        write_version_one_cursors(&seat);
        let state = seat.join("state");
        fs::write(
            state.join("session.json.cursors.json"),
            json!({
                "version": 1,
                "cursors": [["[\"mail-addressed-normal\",\"toron\",{\"project\":\"p\",\"importance_not\":\"urgent\"},\"push\"]", "42"]]
            })
            .to_string(),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // Restamp: marker rewritten after cursor write, so marker is newest; pid dead.
        write_pi_load_marker(&seat, 9_999_999);
        let receipt = verify_plugin_delivery_record("pi_extension", &seat, true).unwrap();
        assert_eq!(receipt.pid, Some(9_999_999));
        assert!(receipt.detail.contains("exited"), "{}", receipt.detail);
        assert_eq!(receipt.cursor.as_deref(), Some("42"));
    }

    #[test]
    fn marker_older_than_seat_start_fails() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("pi-old-marker");
        write_version_one_cursors(&seat);
        write_pi_load_marker(&seat, std::process::id());
        let marker = seat.join("state/load-marker.json");
        let status = std::process::Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(&marker)
            .status()
            .unwrap();
        assert!(status.success());
        // Make seat dir clearly newer than marker.
        let status = std::process::Command::new("touch")
            .arg(&seat)
            .status()
            .unwrap();
        assert!(status.success());
        let err = verify_plugin_delivery_record("pi_extension", &seat, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("older than the seat start"), "{err}");
    }

    #[test]
    fn readiness_all_cursors_zero_passes_without_require_cursor() {
        let dir = TempDir::new().unwrap();
        let pi = dir.path().join("pi-ready");
        write_version_one_cursors(&pi);
        write_pi_load_marker(&pi, std::process::id());
        let receipt = verify_plugin_delivery_record("pi_extension", &pi, false).unwrap();
        assert_eq!(receipt.pid, Some(u64::from(std::process::id())));

        let claude = dir.path().join("claude-ready");
        write_claude_cursors(&claude, "0");
        write_claude_load_marker(&claude, std::process::id());
        let receipt = verify_plugin_delivery_record("claude_plugin", &claude, false).unwrap();
        assert_eq!(receipt.pid, Some(u64::from(std::process::id())));
    }

    #[test]
    fn readiness_all_cursors_zero_fails_with_require_cursor() {
        let dir = TempDir::new().unwrap();
        let pi = dir.path().join("pi-req");
        write_version_one_cursors(&pi);
        write_pi_load_marker(&pi, std::process::id());
        assert!(verify_plugin_delivery_record("pi_extension", &pi, true).is_err());

        let claude = dir.path().join("claude-req");
        write_claude_cursors(&claude, "0");
        write_claude_load_marker(&claude, std::process::id());
        assert!(verify_plugin_delivery_record("claude_plugin", &claude, true).is_err());
    }
}
