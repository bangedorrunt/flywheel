//! Data-driven harness manifest and positive MCP Events delivery verifier
//! (`bd-live-events-positive-proof-tppsm`, bd-events-plugins-uniform-05zl7).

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
        EventsPlugin::OpencodeInline => ("opencode_inline", None, "state/load-marker.json"),
        EventsPlugin::ClaudePlugin { plugin_rel_dir } => (
            "claude_plugin",
            Some(plugin_rel_dir),
            "state/load-marker.json",
        ),
        EventsPlugin::AgyBridge => ("agy_bridge", None, "state/load-marker.json"),
        EventsPlugin::PiExtension => ("pi_extension", None, "state/load-marker.json"),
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

/// Unified v1 verifier: reads state/load-marker.json for every harness.
/// Marker and evidence must be at or after the seat dir start; liveness is
/// report-only and never fails the check. Delivery evidence is the proof, not pid liveness.
pub fn verify_plugin_delivery_record(
    plugin: &str,
    seat_dir: &Path,
    require_cursor: bool,
) -> Result<DeliveryReceipt> {
    match plugin {
        "agy_bridge" | "claude_plugin" | "opencode_inline" | "pi_extension" => {
            verify_v1_plugin(plugin, seat_dir, require_cursor)
        }
        other => bail!("unknown events plugin kind: {other}"),
    }
}

fn read_json_file(path: &Path) -> Result<Value> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("missing or unreadable plugin record: {}", path.display()))?;
    serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in plugin record: {}", path.display()))
}

fn mtime(path: &Path) -> Result<std::time::SystemTime> {
    let meta = fs::metadata(path).with_context(|| format!("metadata: {}", path.display()))?;
    meta.modified()
        .or_else(|_| meta.created())
        .with_context(|| format!("mtime: {}", path.display()))
}

fn ensure_not_before_seat_start(
    path: &Path,
    seat_dir: &Path,
    plugin: &str,
    label: &str,
) -> Result<()> {
    let seat_start = fs::metadata(seat_dir)
        .and_then(|m| m.created().or_else(|_| m.modified()))
        .ok();
    let file_time = mtime(path).ok();
    if let (Some(seat_start), Some(file_time)) = (seat_start, file_time)
        && file_time < seat_start
    {
        bail!(
            "{plugin} {label} {} is older than the seat start",
            path.display()
        );
    }
    Ok(())
}

fn load_marker_info(
    state_dir: &Path,
    plugin: &str,
) -> Result<(u64, String, std::time::SystemTime)> {
    let marker_path = state_dir.join("load-marker.json");
    let marker_mtime = mtime(&marker_path)
        .with_context(|| format!("{plugin} load marker: {}", marker_path.display()))?;
    if let Some(seat_dir) = state_dir.parent() {
        ensure_not_before_seat_start(&marker_path, seat_dir, plugin, "load marker")?;
    }
    let marker = read_json_file(&marker_path)
        .with_context(|| format!("{plugin} load marker: {}", marker_path.display()))?;
    if marker.get("v").and_then(Value::as_u64) != Some(1) {
        bail!(
            "{plugin} found legacy load marker at {}; expected v1 marker at {} (run plugin-pins build/install for the unified mcp-events pin)",
            marker_path.display(),
            marker_path.display()
        );
    }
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
    let pid_alive = crate::daemon::process_alive(pid as u32);
    let ppid_alive = ppid.is_some_and(|ppid| crate::daemon::process_alive(ppid as u32));
    let detail = if pid_alive {
        format!("pid {pid} alive")
    } else {
        match ppid {
            Some(ppid) if ppid_alive => {
                format!("pid {pid} exited (ppid {ppid} alive)")
            }
            Some(ppid) => format!("pid {pid} exited (ppid {ppid} dead)"),
            None => format!("pid {pid} exited"),
        }
    };
    // bd-444rr: a marker whose whole host is gone is not a connected client.
    // Failing fast here beats killing a corpse pid and waiting out the ack
    // bound for a fallback that can never ring. A dead pid with a live ppid
    // stays report-only: the launcher may still restart it.
    if !pid_alive && !ppid_alive {
        bail!(
            "{plugin} load marker {} names no live plugin host ({detail})",
            marker_path.display()
        );
    }
    Ok((pid, detail, marker_mtime))
}

fn cursor_past_zero(cursor: Option<&str>) -> bool {
    cursor.is_some_and(|value| !value.is_empty() && value != "0")
}

fn cursor_value(value: &Value) -> Option<String> {
    if let Some(c) = value.as_str() {
        return Some(c.to_string());
    }
    // v1 cursor shape: {"cursor": "4873", "seq": 13}.
    value
        .get("cursor")
        .and_then(Value::as_str)
        .map(str::to_string)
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

fn cursor_pairs(doc: &Value) -> Vec<(String, String)> {
    if let Some(obj) = doc.get("cursors").and_then(Value::as_object) {
        return obj
            .iter()
            .filter_map(|(k, v)| cursor_value(v).map(|c| (k.clone(), c)))
            .collect();
    }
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
                .filter_map(|(key, val)| cursor_value(val).map(|c| (key.clone(), c)))
                .collect()
        })
        .unwrap_or_default()
}

fn all_v1_cursors(state_dir: &Path) -> Result<Vec<(PathBuf, String, String)>> {
    if !state_dir.is_dir() {
        bail!("missing plugin state directory: {}", state_dir.display());
    }
    // The seat is state_dir's parent by construction (verify_v1_plugin joins
    // "state" onto it); containment is checked against that, never a guess.
    let seat_dir = state_dir.parent().unwrap_or(state_dir);
    let mut rows = Vec::new();
    for dir in store_dirs(seat_dir, state_dir)? {
        rows.extend(cursors_in(&dir)?);
    }
    Ok(rows)
}

fn cursors_in(dir: &Path) -> Result<Vec<(PathBuf, String, String)>> {
    let path = dir.join("cursors.json");
    if !path.is_file() {
        // fallback: any *.cursors.json for compat
        let mut rows = Vec::new();
        for p in collect_json_files(dir)? {
            let is_cursors = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".cursors.json"));
            if is_cursors {
                let doc = read_json_file(&p)?;
                for (k, c) in cursor_pairs(&doc) {
                    rows.push((p.clone(), k, c));
                }
            }
        }
        return Ok(rows);
    }
    let doc = read_json_file(&path)?;
    Ok(cursor_pairs(&doc)
        .into_iter()
        .map(|(k, c)| (path.clone(), k, c))
        .collect())
}

/// A dir is a v1 store dir when it holds v1 store files. The seat state dir
/// itself qualifies (unified layout); anything else must carry the files.
fn is_store_dir(dir: &Path) -> bool {
    dir.join("layout.json").is_file()
        || dir.join("cursors.json").is_file()
        || dir.join("watches.json").is_file()
}

/// The store dir a v1 load marker names through stateDir. None when the
/// marker is missing or unreadable — the seat marker check stays loud on its
/// own, and a markerless store dir still counts by the files it holds.
fn marker_state_dir(marker: &Path) -> Option<PathBuf> {
    let doc = read_json_file(marker).ok()?;
    if doc.get("v").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    doc.get("stateDir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
}

/// The store a marker names must live at or under the seat. A stateDir that
/// resolves outside the seat is corrupt or hostile: loud error, never
/// silently followed and never silently ignored.
fn contained_store_dir(seat_dir: &Path, marker: &Path, named: &Path) -> Result<PathBuf> {
    let seat = fs::canonicalize(seat_dir)
        .with_context(|| format!("unreadable seat dir: {}", seat_dir.display()))?;
    let target = fs::canonicalize(named).with_context(|| {
        format!(
            "store dir {} from {} does not exist",
            named.display(),
            marker.display()
        )
    })?;
    if target == seat || target.starts_with(&seat) {
        Ok(target)
    } else {
        bail!(
            "store marker {} points outside the seat ({}): {}",
            marker.display(),
            seat_dir.display(),
            named.display()
        );
    }
}

/// Every dir under the seat state that actually holds a v1 store, found
/// through load markers, never through hard-coded subpaths. Markers are
/// collected at the state dir itself and up to two levels down (flat stores,
/// state/<hash>/, state/<hash>/state/ alike); each marker's stateDir is
/// followed when it names an existing dir inside the seat, and a marker that
/// points outside is a loud error. Markerless dirs still count when they hold
/// store files, so transitioning seats keep verifying.
fn store_dirs(seat_dir: &Path, state_dir: &Path) -> Result<Vec<PathBuf>> {
    fn walk(seat_dir: &Path, dir: &Path, depth: u8, out: &mut Vec<PathBuf>) -> Result<()> {
        let marker = dir.join("load-marker.json");
        // A marker naming an existing dir wins; anything else falls back to
        // file presence so markerless stores still count.
        if marker.is_file()
            && let Some(named) = marker_state_dir(&marker)
            && named.is_dir()
        {
            let store = contained_store_dir(seat_dir, &marker, &named)?;
            if !out.contains(&store) {
                out.push(store);
            }
        } else if is_store_dir(dir) && !out.contains(&dir.to_path_buf()) {
            out.push(dir.to_path_buf());
        }
        if depth < 2
            && let Ok(entries) = fs::read_dir(dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(seat_dir, &path, depth + 1, out)?;
                }
            }
        }
        Ok(())
    }

    let mut dirs = Vec::new();
    if state_dir.is_dir() {
        walk(seat_dir, state_dir, 0, &mut dirs)?;
    }
    dirs.sort();
    Ok(dirs)
}

fn has_v1_watches(state_dir: &Path) -> Result<bool> {
    if !state_dir.is_dir() {
        bail!("missing plugin state directory: {}", state_dir.display());
    }
    let seat_dir = state_dir.parent().unwrap_or(state_dir);
    for dir in store_dirs(seat_dir, state_dir)? {
        if watches_in(&dir)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn watches_in(dir: &Path) -> Result<bool> {
    let path = dir.join("watches.json");
    if path.is_file() {
        let doc = read_json_file(&path)?;
        let watches = doc
            .get("watches")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| doc.as_array().cloned())
            .unwrap_or_default();
        return Ok(watches.iter().any(watch_entry_is_active));
    }
    // compat: *.watches.json
    if dir.is_dir() {
        for p in collect_json_files(dir)? {
            let is_watches = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".watches.json"));
            if !is_watches {
                continue;
            }
            let doc = read_json_file(&p)?;
            let watches = doc
                .get("watches")
                .and_then(Value::as_array)
                .cloned()
                .or_else(|| doc.as_array().cloned())
                .or_else(|| doc.as_object().map(|m| m.values().cloned().collect()));
            if watches
                .unwrap_or_default()
                .iter()
                .any(watch_entry_is_active)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn watch_entry_is_active(entry: &Value) -> bool {
    let phase_or_status = entry
        .get("phase")
        .or_else(|| entry.get("status"))
        .and_then(Value::as_str);
    entry.get("stopped").and_then(Value::as_bool) != Some(true)
        && !matches!(phase_or_status, Some("failed" | "stopped" | "error"))
        && matches!(phase_or_status, Some("active") | None)
}

fn verify_v1_plugin(
    plugin: &str,
    seat_dir: &Path,
    require_cursor: bool,
) -> Result<DeliveryReceipt> {
    let state_dir = seat_dir.join("state");
    let (pid, liveness, _marker_mtime) = load_marker_info(&state_dir, plugin)?;

    // The seat marker must not name a store outside the seat either.
    let seat_marker = read_json_file(&state_dir.join("load-marker.json"))?;
    if let Some(named) = seat_marker
        .get("stateDir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        && named.is_dir()
    {
        contained_store_dir(seat_dir, &state_dir.join("load-marker.json"), &named)?;
    }
    // bd-444rr: an orphan server from a previous run keeps a reused seat dir
    // warm (fresh mtimes, live pid) while predating the seat — the gate
    // killed the orphan and waited out a fallback that could never ring. A
    // marker that started before its seat is a stranger from a previous run,
    // never this seat's client. Markers without a startedAt (legacy) and
    // seats on filesystems without birthtime stay on the old mtime check.
    if let Some(started) = seat_marker.get("startedAt").and_then(Value::as_str)
        && let Ok(started) = chrono::DateTime::parse_from_rfc3339(started)
        && let Ok(meta) = fs::metadata(seat_dir)
        && let Ok(birth) = meta.created()
        && let Ok(birth_dur) = birth.duration_since(std::time::UNIX_EPOCH)
        && started.timestamp() < birth_dur.as_secs() as i64
    {
        bail!(
            "{plugin} load marker started {} predates the seat start — a stale host from a previous run, not this seat's live client",
            started.to_rfc3339()
        );
    }

    let cursor_rows = all_v1_cursors(&state_dir)?;
    let has_watches = has_v1_watches(&state_dir)?;
    let has_subscriptions = !cursor_rows.is_empty() || has_watches;
    if !has_subscriptions {
        bail!(
            "{plugin} has no active watch/subscription in {}",
            state_dir.display()
        );
    }

    let cursor = if let Some((_, _, c)) = cursor_rows
        .iter()
        .find(|(_, _, c)| cursor_past_zero(Some(c)))
    {
        Some(c.clone())
    } else if require_cursor {
        if cursor_rows.is_empty() {
            bail!(
                "{plugin}: no delivery cursor past 0 in {}",
                state_dir.display()
            );
        }
        let named = cursor_rows
            .iter()
            .map(|(_, k, c)| format!("{k}={c}"))
            .collect::<Vec<_>>()
            .join(", ");
        bail!("{plugin}: no delivery cursor past 0 among [{named}]");
    } else {
        cursor_rows.first().map(|(_, _, c)| c.clone())
    };

    let record_path = state_dir.join("load-marker.json");
    if let Some((path, _, _)) = cursor_rows
        .iter()
        .find(|(_, _, c)| cursor_past_zero(Some(c)))
    {
        ensure_not_before_seat_start(path, seat_dir, plugin, "cursor file")?;
    }
    ensure_not_before_seat_start(&record_path, seat_dir, plugin, "load marker")?;

    Ok(DeliveryReceipt {
        plugin: plugin.to_string(),
        path: record_path.display().to_string(),
        pid: Some(pid),
        cursor,
        detail: format!(
            "v1 state, {liveness}, subscriptions={}",
            cursor_rows.len().max(usize::from(has_watches))
        ),
    })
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
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(id) = id {
            ids.push(id);
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn write_v1_marker(seat: &Path, pid: u32) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("load-marker.json"),
            json!({
                "v": 1, "package": "mcp-events", "version": "0.0.0", "rev": "0006069",
                "pid": pid, "ppid": std::process::id()
            })
            .to_string(),
        )
        .unwrap();
    }

    fn write_v1_cursors(seat: &Path, cursors: serde_json::Value) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("cursors.json"),
            json!({"v": 1, "cursors": cursors}).to_string(),
        )
        .unwrap();
    }

    fn write_v1_watches(seat: &Path, watches: serde_json::Value) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("watches.json"),
            json!({"v": 1, "watches": watches}).to_string(),
        )
        .unwrap();
    }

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
        for name in ["opencode", "pi", "claude", "antigravity"] {
            assert_eq!(
                find(name).positive_record_rel_path,
                Some("state/load-marker.json")
            );
        }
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
        );
    }

    #[test]
    fn v1_verifier_reads_load_marker_and_cursors_for_all_harnesses() {
        for plugin in [
            "agy_bridge",
            "claude_plugin",
            "opencode_inline",
            "pi_extension",
        ] {
            let dir = TempDir::new().unwrap();
            let seat = dir.path().join(plugin);
            write_v1_marker(&seat, std::process::id());
            write_v1_cursors(&seat, json!({"wk1": "0"}));
            write_v1_watches(&seat, json!([{"id":"w1","phase":"active"}]));
            let connected = verify_plugin_delivery_record(plugin, &seat, false).unwrap();
            assert_eq!(connected.plugin, plugin);
            assert_eq!(connected.pid, Some(u64::from(std::process::id())));
            assert!(connected.path.ends_with("load-marker.json"));
            assert!(
                verify_plugin_delivery_record(plugin, &seat, true).is_err(),
                "{plugin}"
            );

            write_v1_cursors(&seat, json!({"wk1": "142"}));
            let delivered = verify_plugin_delivery_record(plugin, &seat, true).unwrap();
            assert_eq!(delivered.cursor.as_deref(), Some("142"));
        }
    }

    #[test]
    fn v1_verifier_liveness_report_only_and_marker_required() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("seat");
        write_v1_marker(&seat, 9_999_999);
        write_v1_cursors(&seat, json!({"wk1": "42"}));
        let receipt = verify_plugin_delivery_record("pi_extension", &seat, true).unwrap();
        assert_eq!(receipt.pid, Some(9_999_999));
        assert!(receipt.detail.contains("exited"), "{}", receipt.detail);

        fs::remove_file(seat.join("state/load-marker.json")).unwrap();
        let err = verify_plugin_delivery_record("pi_extension", &seat, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("load marker"), "{err}");
    }

    #[test]
    fn v1_verifier_rejects_missing_subscriptions() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("seat");
        write_v1_marker(&seat, std::process::id());
        let err = verify_plugin_delivery_record("claude_plugin", &seat, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no active watch/subscription"), "{err}");
    }

    #[test]
    fn v1_verifier_requires_cursor_past_zero() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("seat");
        write_v1_marker(&seat, std::process::id());
        write_v1_cursors(&seat, json!({"urgent": "0", "normal": "0"}));
        let err = verify_plugin_delivery_record("agy_bridge", &seat, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("urgent") && err.contains("normal"), "{err}");
        assert!(verify_plugin_delivery_record("agy_bridge", &seat, false).is_ok());
    }

    #[test]
    fn v1_marker_older_than_seat_start_fails() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("seat");
        write_v1_marker(&seat, std::process::id());
        write_v1_cursors(&seat, json!({"wk1": "1"}));
        let marker = seat.join("state/load-marker.json");
        let status = std::process::Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(&marker)
            .status()
            .unwrap();
        assert!(status.success());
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
    fn legacy_load_marker_fails_with_clear_v1_path() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("seat");
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        // Old per-plugin marker shape (no v:1).
        fs::write(
            state.join("load-marker.json"),
            json!({"package":"opencode-mcp-events","version":"0.1.0","rev":"abc1234","pid":std::process::id(),"ppid":std::process::id()}).to_string(),
        ).unwrap();
        let err = verify_plugin_delivery_record("opencode_inline", &seat, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("legacy load marker"), "{err}");
        assert!(err.contains("expected v1 marker at"), "{err}");
        assert!(err.contains("state/load-marker.json"), "{err}");
    }

    fn write_v1_marker_full(seat: &Path, pid: u64, ppid: u64, started_at: &str) {
        let state = seat.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("load-marker.json"),
            json!({
                "v": 1, "package": "mcp-events", "version": "0.0.0", "rev": "0006069",
                "pid": pid, "ppid": ppid, "startedAt": started_at,
            })
            .to_string(),
        )
        .unwrap();
    }

    fn fresh_started_at() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    /// bd-444rr: the gate killed an 11h-old orphan server while the seat
    /// under test had no live plugin — the marker named a dead host, yet
    /// verification passed and the kill leg proceeded to a fallback that
    /// could never ring. A marker with no live host must fail fast.
    #[test]
    fn v1_verifier_rejects_marker_with_no_live_host() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("seat");
        // Dead pid + dead ppid, fresh mtime, cursors past 0, active watches:
        // every current check passes, but no live host exists.
        write_v1_marker_full(&seat, 9_999_999, 9_999_998, &fresh_started_at());
        write_v1_cursors(&seat, json!({"wk1": "42"}));
        write_v1_watches(&seat, json!([{"id":"w1","phase":"active"}]));
        let err = verify_plugin_delivery_record("opencode_inline", &seat, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no live plugin host"), "{err}");
    }

    /// bd-444rr: an orphan server from a previous run keeps a reused seat
    /// dir warm (fresh mtimes, live pid) while predating the seat — killing
    /// it removes a stranger, not the seat's client. The marker must belong
    /// to this seat life.
    #[test]
    fn v1_verifier_rejects_marker_predating_the_seat() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("seat");
        // Live pid (this test process) but started long before the seat dir
        // was born: an orphan squatting a reused seat path.
        write_v1_marker_full(
            &seat,
            u64::from(std::process::id()),
            u64::from(std::process::id()),
            "2020-01-01T00:00:00.000Z",
        );
        write_v1_cursors(&seat, json!({"wk1": "42"}));
        write_v1_watches(&seat, json!([{"id":"w1","phase":"active"}]));
        let err = verify_plugin_delivery_record("opencode_inline", &seat, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("predates the seat start"), "{err}");
    }

    #[test]
    fn delivery_replay_rules_hold() {
        let pre = vec!["a".to_string(), "b".to_string()];
        let expected = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let delivered = vec![
            "a".to_string(),
            "b".to_string(),
            "b".to_string(),
            "c".to_string(),
        ];
        assert_eq!(
            check_delivery_replay(&pre, &expected, &delivered).unwrap(),
            1
        );
        let bad = vec![
            "a".to_string(),
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
        ];
        assert!(check_delivery_replay(&pre, &expected, &bad).is_err());
    }
}
