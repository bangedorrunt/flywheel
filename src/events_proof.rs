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

fn first_cursor_in_dir(state_dir: &Path) -> Result<Option<String>> {
    if !state_dir.is_dir() {
        return Ok(None);
    }
    for path in collect_json_files(state_dir)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".cursors.json") {
            continue;
        }
        let doc = read_json_file(&path)?;
        for (_, cursor) in cursor_pairs(&doc) {
            if !cursor.is_empty() {
                return Ok(Some(cursor));
            }
        }
    }
    Ok(None)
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

fn require_cursor_if_requested(
    cursor: Option<String>,
    require_cursor: bool,
    plugin: &str,
) -> Result<Option<String>> {
    if require_cursor
        && cursor
            .as_deref()
            .is_none_or(|value| value.is_empty() || value == "0")
    {
        bail!("{plugin}: expected a delivery cursor past 0, found {cursor:?}");
    }
    Ok(cursor)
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

fn verify_agy_bridge(seat_dir: &Path, require_cursor: bool) -> Result<DeliveryReceipt> {
    let status_path = seat_dir.join("data/status.json");
    let doc = read_json_file(&status_path)?;

    if doc.get("degraded").and_then(Value::as_bool) == Some(true) {
        bail!("agy_bridge status is degraded: {}", status_path.display());
    }
    let failing = doc.get("failing").and_then(Value::as_u64).ok_or_else(|| {
        anyhow!(
            "agy_bridge missing failing count: {}",
            status_path.display()
        )
    })?;
    if failing > 0 {
        bail!(
            "agy_bridge has failing watches ({failing}): {}",
            status_path.display()
        );
    }
    let pid = doc
        .get("pid")
        .and_then(Value::as_u64)
        .filter(|&p| p > 0)
        .ok_or_else(|| anyhow!("agy_bridge missing live pid: {}", status_path.display()))?;

    let top_watching = doc.get("watching").and_then(Value::as_u64).unwrap_or(0);
    let conv_watching = doc
        .get("conversations")
        .and_then(Value::as_object)
        .is_some_and(|convs| {
            convs
                .values()
                .any(|c| c.get("watching").and_then(Value::as_u64).unwrap_or(0) > 0)
        });
    if top_watching == 0 && !conv_watching {
        bail!(
            "agy_bridge reports zero watching subscriptions: {}",
            status_path.display()
        );
    }

    let cursor = require_cursor_if_requested(
        first_cursor_in_dir(&seat_dir.join("state"))?,
        require_cursor,
        "agy_bridge",
    )?;
    Ok(DeliveryReceipt {
        plugin: "agy_bridge".to_string(),
        path: status_path.display().to_string(),
        pid: Some(pid),
        cursor,
        detail: format!("pid={pid}, watching={top_watching}"),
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

    let watch_path = active_watch_path.ok_or_else(|| {
        anyhow!(
            "claude_plugin has no active watch in {}",
            state_dir.display()
        )
    })?;
    let cursor = require_cursor_if_requested(
        first_cursor_in_dir(&state_dir)?,
        require_cursor,
        "claude_plugin",
    )?;
    Ok(DeliveryReceipt {
        plugin: "claude_plugin".to_string(),
        path: watch_path.display().to_string(),
        pid: None,
        cursor,
        detail: "active claude-mcp-events watch".to_string(),
    })
}

fn verify_opencode_inline(seat_dir: &Path, require_cursor: bool) -> Result<DeliveryReceipt> {
    let state_dir = seat_dir.join("state");
    let files = collect_json_files(&state_dir)?;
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
        let cursor = require_cursor_if_requested(
            non_empty_str(doc.get("cursor")),
            require_cursor,
            "opencode_inline",
        )?;
        let seen_count = doc
            .get("seen")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        return Ok(DeliveryReceipt {
            plugin: "opencode_inline".to_string(),
            path: path.display().to_string(),
            pid: None,
            cursor,
            detail: format!("watch={def_name}, seen={seen_count}"),
        });
    }

    bail!(
        "{}",
        last_error_reason.unwrap_or_else(|| format!(
            "opencode_inline has no active watch state in {}",
            state_dir.display()
        ))
    )
}

fn verify_pi_extension(seat_dir: &Path, require_cursor: bool) -> Result<DeliveryReceipt> {
    let state_dir = seat_dir.join("state");
    let legacy_file = state_dir.join("flywheel-events.json");
    if legacy_file.is_file() {
        let doc = read_json_file(&legacy_file)?;
        let sub_id = non_empty_str(doc.get("subscriptionId")).ok_or_else(|| {
            anyhow!(
                "pi_extension missing subscriptionId: {}",
                legacy_file.display()
            )
        })?;
        let cursor = require_cursor_if_requested(
            non_empty_str(doc.get("cursor")),
            require_cursor,
            "pi_extension",
        )?;
        return Ok(DeliveryReceipt {
            plugin: "pi_extension".to_string(),
            path: legacy_file.display().to_string(),
            pid: None,
            cursor,
            detail: format!("subscriptionId={sub_id}"),
        });
    }

    let cursor = first_cursor_in_dir(&state_dir)?;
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
    if !has_active_watch && !subscribed && cursor.is_none() {
        bail!(
            "pi_extension has neither flywheel-events.json nor active SessionState in {}",
            state_dir.display()
        );
    }
    let cursor = require_cursor_if_requested(cursor, require_cursor, "pi_extension")?;
    Ok(DeliveryReceipt {
        plugin: "pi_extension".to_string(),
        path: state_dir.display().to_string(),
        pid: None,
        cursor,
        detail: "pi SessionState active".to_string(),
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
        assert!(
            verify_plugin_delivery_record("pi_extension", &seat, false).is_ok(),
            "subscribed watches count as connected even at cursor 0"
        );
        assert!(
            verify_plugin_delivery_record("pi_extension", &seat, true).is_err(),
            "a cursor still at 0 is not a positive delivery"
        );
    }

    #[test]
    fn claude_verifier_reads_the_npm_core_watches_file() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("claude");
        write_version_one_cursors(&seat);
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
            "the npm pi core watches file is a real positive record"
        );
        assert!(verify_plugin_delivery_record("claude_plugin", &seat, true).is_err());
    }

    #[test]
    fn agy_verifier_reads_the_real_version_one_cursors_file() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("agy");
        write_version_one_cursors(&seat);
        fs::create_dir_all(seat.join("data")).unwrap();
        fs::write(
            seat.join("data/status.json"),
            json!({"version":1,"pid":9001,"watching":2,"failing":0,"degraded":false,"conversations":{}})
                .to_string(),
        )
        .unwrap();
        assert!(
            verify_plugin_delivery_record("agy_bridge", &seat, false).is_ok(),
            "agy status plus a real cursors file is connected"
        );
        assert!(verify_plugin_delivery_record("agy_bridge", &seat, true).is_err());
    }

    #[test]
    fn agy_verifier_enforces_pid_health_watch_and_optional_cursor() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path();
        fs::create_dir_all(seat.join("data")).unwrap();

        let status = seat.join("data/status.json");
        fs::write(
            &status,
            json!({
                "version": 1, "pid": 111, "watching": 1, "failing": 1, "degraded": false,
                "conversations": {}
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("agy_bridge", seat, false).is_err());

        fs::write(
            &status,
            json!({
                "version": 1, "pid": 111, "watching": 1, "failing": 0, "degraded": true,
                "conversations": {}
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("agy_bridge", seat, false).is_err());

        fs::write(
            &status,
            json!({
                "version": 1, "pid": 0, "watching": 1, "failing": 0, "degraded": false,
                "conversations": {}
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("agy_bridge", seat, false).is_err());

        fs::write(
            &status,
            json!({
                "version": 1, "pid": 9001, "watching": 0, "failing": 0, "degraded": false,
                "conversations": {}
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("agy_bridge", seat, false).is_err());

        fs::write(
            &status,
            json!({
                "version": 1, "pid": 9001, "watching": 1, "failing": 0, "degraded": false,
                "conversations": {}
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_plugin_delivery_record("agy_bridge", seat, false).is_ok());
        assert!(verify_plugin_delivery_record("agy_bridge", seat, true).is_err());

        fs::create_dir_all(seat.join("state")).unwrap();
        fs::write(
            seat.join("state/conv1.cursors.json"),
            json!({ "toron:mail": "cursor-1" }).to_string(),
        )
        .unwrap();
        let ok = verify_plugin_delivery_record("agy_bridge", seat, true).unwrap();
        assert_eq!(ok.pid, Some(9001));
        assert_eq!(ok.cursor.as_deref(), Some("cursor-1"));
    }

    #[test]
    fn claude_opencode_and_pi_verifiers_reject_inactive_and_accept_positive() {
        let dir = TempDir::new().unwrap();

        // claude
        let claude = dir.path().join("claude");
        fs::create_dir_all(claude.join("state")).unwrap();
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
        fs::create_dir_all(oc.join("state")).unwrap();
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
        fs::create_dir_all(seat.join("state")).unwrap();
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
}
