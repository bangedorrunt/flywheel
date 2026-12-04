//! Observers for the doorbell owner. Parsers turn one captured line or
//! document into a plane-tagged row; the scans read files and nothing else.
//! Plane events become hints: a hint only schedules a snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use doorbell_rt::lease::OwnerLease;
use serde_json::Value;
use toron_core::nostr::identity::validate_agent_pin;
use toron_plane::backend::hc::{Terminal, prefix_id, strip_id_prefix};
use toron_plane::backend::rex_cli::{RexBlock, parse_blocks, parse_sessions};

/// Lease key of the owner itself; never a workspace.
pub const OWNER_LEASE_KEY: &str = "__owner__";

/// Exit status rex returns for a missing target.
const REX_NOT_FOUND_EXIT: i32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Plane {
    Rex,
    Hc,
}

/// What a plane event says changed. `session` is a rex session id; for hc it
/// is the terminal id the event names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hint {
    SessionCreated { session: String },
    SessionDestroyed { session: String },
    BlockChanged { session: String },
    StatusChanged { session: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventLine {
    Hint(Hint),
    Dropped,
    Malformed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionProbe {
    Present,
    NotFound,
    Unreadable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub plane: Plane,
    pub session: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProjectRef {
    pub key: String,
    pub dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unjoined {
    NoRegistryEntry,
    AmbiguousProjects(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Join {
    Joined(ProjectRef),
    Unjoined(Unjoined),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatRow {
    pub plane: Plane,
    pub session: String,
    pub block: String,
    pub pin: String,
    pub ws_key: String,
    pub join: Join,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaneObservation {
    Authoritative {
        plane: Plane,
        sessions: Vec<SessionRow>,
        seats: Vec<SeatRow>,
    },
    Unreadable {
        plane: Plane,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub enum HcFrame {
    Snapshot(Vec<Terminal>),
    Hint(Hint),
    Heartbeat,
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryProject {
    pub project: ProjectRef,
    pub pins: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistryScan {
    pub projects: Vec<RegistryProject>,
    pub unreadable: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseView {
    pub pid: u32,
    pub heartbeat_ms: u64,
    pub process_start_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRow {
    pub ws: String,
    pub project: Option<String>,
    pub lease: Option<LeaseView>,
    pub pid_alive: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeaseScan {
    pub rows: Vec<LeaseRow>,
    pub project_dirs: BTreeMap<String, String>,
}

/// One observation in the shape of the owner's inputs. The mapping into
/// `owner_core::Msg` is one function over this enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObsMsg {
    PlaneHint {
        plane: Plane,
        hint: Hint,
        at_ms: u64,
    },
    StreamOpened {
        plane: Plane,
        at_ms: u64,
    },
    StreamEnded {
        plane: Plane,
        reason: String,
        at_ms: u64,
    },
    PlaneSnapshot {
        observation: PlaneObservation,
        at_ms: u64,
    },
    SessionProbe {
        plane: Plane,
        session: String,
        probe: SessionProbe,
        at_ms: u64,
    },
    RegistrySnapshot {
        scan: RegistryScan,
        at_ms: u64,
    },
    LeaseObserved {
        row: LeaseRow,
        at_ms: u64,
    },
}

pub fn rex_events_args() -> Vec<String> {
    ["events", "--json", "--all"].map(String::from).to_vec()
}

fn text_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn clip(text: &str) -> String {
    text.chars().take(160).collect()
}

/// `rex events --json --all` also reports every client the owner's own rex
/// calls open, so `client_*` events are dropped at any depth. Only session
/// creation and removal, block creation and closing, and program status
/// changes become hints. Installed rex wraps a block's custom events as
/// `block_event` with the name in `payload.name`.
pub fn parse_rex_event_line(line: &str) -> EventLine {
    let line = line.trim();
    if line.is_empty() {
        return EventLine::Dropped;
    }
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return EventLine::Malformed(clip(line));
    };
    let Some(kind) = text_at(&value, "/type") else {
        return EventLine::Malformed(clip(line));
    };
    if kind.starts_with("client_") {
        return EventLine::Dropped;
    }
    let malformed = || EventLine::Malformed(clip(line));
    match kind {
        "session_created" => {
            text_at(&value, "/payload/session/session_id").map_or_else(malformed, |session| {
                EventLine::Hint(Hint::SessionCreated {
                    session: session.into(),
                })
            })
        }
        "session_destroyed" => {
            text_at(&value, "/payload/session_id").map_or_else(malformed, |session| {
                EventLine::Hint(Hint::SessionDestroyed {
                    session: session.into(),
                })
            })
        }
        "session_event" => {
            let (Some(session), Some(inner)) = (
                text_at(&value, "/payload/session_id"),
                text_at(&value, "/payload/event/type"),
            ) else {
                return malformed();
            };
            let name = if inner == "block_event" {
                text_at(&value, "/payload/event/payload/name")
            } else {
                Some(inner)
            };
            let session = session.to_string();
            match name {
                Some("block_created" | "block_closed") => {
                    EventLine::Hint(Hint::BlockChanged { session })
                }
                Some("program_status_changed") => EventLine::Hint(Hint::StatusChanged { session }),
                _ => EventLine::Dropped,
            }
        }
        _ => EventLine::Dropped,
    }
}

/// Only rex's typed "session target ... not found" answer, with its exit
/// status and the probed id, proves a session gone. Any other failure is
/// `Unreadable`.
pub fn classify_rex_session_probe(
    session: &str,
    exit_code: Option<i32>,
    stderr: &str,
) -> SessionProbe {
    match exit_code {
        Some(0) => SessionProbe::Present,
        Some(REX_NOT_FOUND_EXIT) => {
            let missing = format!("Error: session target \"{session}\" not found");
            if stderr.lines().any(|line| line.trim() == missing) {
                SessionProbe::NotFound
            } else {
                SessionProbe::Unreadable(format!("rex exit 3: {}", clip(stderr.trim())))
            }
        }
        other => SessionProbe::Unreadable(format!("rex exit {other:?}: {}", clip(stderr.trim()))),
    }
}

pub fn rex_session_rows(ls: &Value) -> Result<Vec<SessionRow>, String> {
    let sessions = parse_sessions(ls).map_err(|e| format!("{e:?}"))?;
    Ok(sessions
        .into_iter()
        .map(|s| SessionRow {
            plane: Plane::Rex,
            session: s.session_id,
            label: s.label,
        })
        .collect())
}

fn join_pin(pin: &str, index: &BTreeMap<String, Vec<ProjectRef>>) -> Join {
    match index.get(pin).map(Vec::as_slice) {
        None | Some([]) => Join::Unjoined(Unjoined::NoRegistryEntry),
        Some([one]) => Join::Joined(one.clone()),
        Some(many) => Join::Unjoined(Unjoined::AmbiguousProjects(
            many.iter().map(|p| p.key.clone()).collect(),
        )),
    }
}

/// Seats of one rex session. A block label is a pin; labels that are not
/// pins (`shell`) are not seats. The pane id in a registry is an hc id, so
/// the join is by pin only.
pub fn rex_seats(
    session: &str,
    blocks: &[RexBlock],
    index: &BTreeMap<String, Vec<ProjectRef>>,
) -> Vec<SeatRow> {
    blocks
        .iter()
        .filter(|b| validate_agent_pin(&b.label).is_ok())
        .map(|b| SeatRow {
            plane: Plane::Rex,
            session: session.into(),
            block: b.block_id.clone(),
            pin: b.label.clone(),
            ws_key: session.into(),
            join: join_pin(&b.label, index),
        })
        .collect()
}

pub fn parse_rex_blocks(list_blocks: &Value) -> Result<Vec<RexBlock>, String> {
    parse_blocks(list_blocks).map_err(|e| format!("{e:?}"))
}

/// An empty plane list is `Unreadable`: a plane that lists nothing proves no
/// workspace gone.
pub fn rex_observation(sessions: Vec<SessionRow>, seats: Vec<SeatRow>) -> PlaneObservation {
    if sessions.is_empty() {
        return PlaneObservation::Unreadable {
            plane: Plane::Rex,
            reason: "rex listed no sessions".into(),
        };
    }
    PlaneObservation::Authoritative {
        plane: Plane::Rex,
        sessions,
        seats,
    }
}

fn root_of(parents: &BTreeMap<String, String>, known: &BTreeSet<String>, address: &str) -> String {
    let mut current = address.to_string();
    for _ in 0..=known.len() {
        match parents.get(&current) {
            Some(parent) if known.contains(parent) => current = parent.clone(),
            _ => break,
        }
    }
    current
}

/// One hc `terminal.list` snapshot. Terminals group by root ancestor, the
/// workspace key spawn uses. Seat pin, project and workspace label come from
/// the terminal labels `toron_pin`, `toron_project` and
/// `flywheel_workspace`; a terminal with no project label joins by pin.
pub fn hc_observation(
    terminals: &[Terminal],
    index: &BTreeMap<String, Vec<ProjectRef>>,
) -> PlaneObservation {
    if terminals.is_empty() {
        return PlaneObservation::Unreadable {
            plane: Plane::Hc,
            reason: "hc listed no terminals".into(),
        };
    }
    let known: BTreeSet<String> = terminals
        .iter()
        .map(|t| strip_id_prefix(&t.address).to_string())
        .collect();
    let parents: BTreeMap<String, String> = terminals
        .iter()
        .filter_map(|t| {
            t.parent.as_deref().map(|p| {
                (
                    strip_id_prefix(&t.address).to_string(),
                    strip_id_prefix(p).to_string(),
                )
            })
        })
        .collect();
    let label = |t: &Terminal, key: &str| t.labels.get(key).filter(|v| !v.is_empty()).cloned();
    let mut labels: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut seats = Vec::new();
    for t in terminals {
        let root = prefix_id(&root_of(&parents, &known, strip_id_prefix(&t.address)));
        let entry = labels.entry(root.clone()).or_insert(None);
        if entry.is_none() {
            *entry = label(t, "flywheel_workspace");
        }
        let Some(pin) = label(t, "toron_pin") else {
            continue;
        };
        let join = match label(t, "toron_project") {
            Some(key) => Join::Joined(ProjectRef { key, dir: None }),
            None => join_pin(&pin, index),
        };
        seats.push(SeatRow {
            plane: Plane::Hc,
            session: root.clone(),
            block: prefix_id(&t.address),
            pin,
            ws_key: root,
            join,
        });
    }
    let sessions = labels
        .into_iter()
        .map(|(root, label)| SessionRow {
            plane: Plane::Hc,
            label: label.unwrap_or_else(|| root.clone()),
            session: root,
        })
        .collect();
    PlaneObservation::Authoritative {
        plane: Plane::Hc,
        sessions,
        seats,
    }
}

fn terminals_from(value: Option<&Value>) -> Result<Vec<Terminal>, String> {
    serde_json::from_value(value.cloned().unwrap_or_else(|| Value::Array(Vec::new())))
        .map_err(|e| format!("hc terminals: {e}"))
}

/// The `events.subscribe` reply: the snapshot taken at subscribe time.
pub fn parse_hc_subscribe_ack(ack: &Value) -> Result<Vec<Terminal>, String> {
    if let Some(err) = ack.get("error") {
        return Err(format!("hc subscribe refused: {}", clip(&err.to_string())));
    }
    let result = ack
        .get("result")
        .ok_or("hc subscribe reply has no result")?;
    terminals_from(result.get("terminals"))
}

/// One notification after the ack. `missed` carries a fresh snapshot.
pub fn parse_hc_frame(line: &str) -> Result<HcFrame, String> {
    let value: Value =
        serde_json::from_str(line.trim()).map_err(|e| format!("hc frame: {e}: {}", clip(line)))?;
    let Some(method) = text_at(&value, "/method") else {
        return Ok(HcFrame::Ignored);
    };
    match method {
        "missed" => Ok(HcFrame::Snapshot(terminals_from(
            value.pointer("/params/terminals"),
        )?)),
        "heartbeat" => Ok(HcFrame::Heartbeat),
        "event" => {
            let Some(terminal) = text_at(&value, "/params/terminal")
                .or_else(|| text_at(&value, "/params/data/address"))
            else {
                return Ok(HcFrame::Ignored);
            };
            let session = prefix_id(terminal);
            Ok(match text_at(&value, "/params/type") {
                Some("status" | "turn") => HcFrame::Hint(Hint::StatusChanged { session }),
                Some("created" | "restarted" | "removed" | "lost" | "finished" | "labels") => {
                    HcFrame::Hint(Hint::BlockChanged { session })
                }
                _ => HcFrame::Ignored,
            })
        }
        _ => Ok(HcFrame::Ignored),
    }
}

/// Every spawn registry under `<state>/agents`: the pins each project
/// holds. `project_dirs` maps a registry key to the project directory the
/// lease scan found. A registry that does not parse is listed, never
/// treated as empty.
pub fn scan_registries(state_dir: &Path, project_dirs: &BTreeMap<String, String>) -> RegistryScan {
    let mut scan = RegistryScan::default();
    let Ok(entries) = std::fs::read_dir(state_dir.join("agents")) else {
        return scan;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".json") && !n.ends_with(".plan.json"))
        .collect();
    names.sort();
    for name in names {
        let key = name.trim_end_matches(".json").to_string();
        let parsed = std::fs::read_to_string(state_dir.join("agents").join(&name))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let Some(Value::Array(rows)) = parsed else {
            if parsed.is_none() {
                scan.unreadable.push(name);
            }
            continue;
        };
        let pins = rows
            .iter()
            .filter_map(|row| {
                text_at(row, "/mail_identity")
                    .into_iter()
                    .chain(text_at(row, "/name"))
                    .find(|pin| validate_agent_pin(pin).is_ok())
            })
            .map(String::from)
            .collect();
        scan.projects.push(RegistryProject {
            project: ProjectRef {
                dir: project_dirs.get(&key).cloned(),
                key,
            },
            pins,
        });
    }
    scan
}

pub fn registry_index(scan: &RegistryScan) -> BTreeMap<String, Vec<ProjectRef>> {
    let mut index: BTreeMap<String, Vec<ProjectRef>> = BTreeMap::new();
    for project in &scan.projects {
        for pin in &project.pins {
            index
                .entry(pin.clone())
                .or_default()
                .push(project.project.clone());
        }
    }
    index
}

#[derive(Default)]
struct LeaseFiles {
    pid: Option<u32>,
    project: Option<String>,
    lease: Option<OwnerLease>,
    legacy: Option<OwnerLease>,
}

fn is_workspace_lease(ws: &str) -> bool {
    !ws.is_empty() && ws != OWNER_LEASE_KEY && !ws.starts_with("inbox-")
}

/// Reads `<state>/doorbell`: the lease inside each `<ws>.state.json`, the
/// legacy `owner-<ws>.json`, and the `<ws>.project` sidecar. `pid_alive`
/// is injected so the scan runs no process. The owner's own lease and inbox
/// leases are not workspaces.
pub fn scan_leases(state_dir: &Path, root: &Path, pid_alive: impl Fn(u32) -> bool) -> LeaseScan {
    let Ok(entries) = std::fs::read_dir(state_dir.join("doorbell")) else {
        return LeaseScan::default();
    };
    let mut files: BTreeMap<String, LeaseFiles> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(raw) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if let Some(ws) = name.strip_suffix(".state.json") {
            let Ok(state) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let slot = files.entry(ws.into()).or_default();
            slot.pid = state
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|p| u32::try_from(p).ok());
            slot.project = text_at(&state, "/project").map(String::from);
            slot.lease = state
                .get("lease")
                .and_then(|l| serde_json::from_value(l.clone()).ok());
        } else if let Some(ws) = name
            .strip_prefix("owner-")
            .and_then(|n| n.strip_suffix(".json"))
        {
            files.entry(ws.into()).or_default().legacy = serde_json::from_str(&raw).ok();
        } else if let Some(ws) = name.strip_suffix(".project") {
            let project = raw.trim();
            let slot = files.entry(ws.into()).or_default();
            if !project.is_empty() && slot.project.is_none() {
                slot.project = Some(project.into());
            }
        }
    }
    let mut scan = LeaseScan::default();
    for (ws, f) in files.into_iter().filter(|(ws, _)| is_workspace_lease(ws)) {
        let lease = f.lease.or(f.legacy);
        let pid = lease.as_ref().map(|l| l.pid).or(f.pid);
        if let Some(project) = &f.project {
            scan.project_dirs.insert(
                crate::state::spawn_registry_key_with(root, project),
                project.clone(),
            );
        }
        scan.rows.push(LeaseRow {
            ws,
            project: f.project,
            lease: lease.map(|l| LeaseView {
                pid: l.pid,
                heartbeat_ms: l.heartbeat_unix.saturating_mul(1000),
                process_start_unix: l.process_start_unix,
            }),
            pid_alive: pid.is_some_and(&pid_alive),
        });
    }
    scan
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LS_JSON: &str = r#"{"sessions":[{"session_id":"session:01a1c30a-7cd4-734b-bbae-66f85614fd50","label":"elm-effect-rs"},{"session_id":"session:01a1d1e6-0b95-767c-861f-176fd88da6ea","label":"chiebukuro"}]}"#;
    const CLIENT_JOINED: &str = r#"{"type":"client_joined","payload":{"client":{"client_id":"client:01a2428b-83de-7ba8-b1d2-1c6b3e00744c","info":{"kind":"cli","platform":"macos","name":"rex","version":"0.1.0-snapshot.2699"},"connection_state":"connected"}}}"#;
    const CLIENT_LEFT: &str = r#"{"type":"client_left","payload":{"client_id":"client:01a2428b-83de-7ba8-b1d2-1c6b3e00744c"}}"#;
    const WRAPPED_CLIENT_CONNECTED: &str = r#"{"type":"session_event","payload":{"session_id":"session:01a24286-6130-7c4c-a3dc-7112c3b61228","event":{"type":"client_connected","payload":{"client_id":"client:01a2428b-83de-7ba8-b1d2-1c6b3e00744c"}}}}"#;
    const WRAPPED_CLIENT_DISCONNECTED: &str = r#"{"type":"session_event","payload":{"session_id":"session:01a24286-6130-7c4c-a3dc-7112c3b61228","event":{"type":"client_disconnected","payload":{"client_id":"client:01a2428b-83de-7ba8-b1d2-1c6b3e00744c"}}}}"#;
    const STATUS_CHANGED: &str = r#"{"type":"session_event","payload":{"session_id":"session:01a20d25-ef0f-7904-9be1-d05b7050a557","event":{"type":"block_event","payload":{"block_id":"block:01a20fdb-ccc3-7860-b76d-8136b11eac04","creator_name":"com.superlogical.terminal","name":"program_status_changed","payload":{"id":"x2m2w17d5","record":{"state":"working"},"reason":"report"}}}}}"#;
    const STATUS_REMOVED: &str = r#"{"type":"session_event","payload":{"session_id":"session:01a20d25-ef0f-7904-9be1-d05b7050a557","event":{"type":"block_event","payload":{"block_id":"block:01a20fdb-ccc3-7860-b76d-8136b11eac04","name":"program_status_removed","payload":{"ids":["x2m2w17d5"],"reason":"clear"}}}}}"#;
    const SESSION_CREATED: &str = r#"{"type":"session_created","payload":{"session":{"session_id":"session:01a30000-0000-7000-8000-000000000001","label":"proj"}}}"#;
    const SESSION_DESTROYED: &str = r#"{"type":"session_destroyed","payload":{"session_id":"session:01a30000-0000-7000-8000-000000000001"}}"#;
    const BLOCK_CREATED: &str = r#"{"type":"session_event","payload":{"session_id":"session:01a30000-0000-7000-8000-000000000001","event":{"type":"block_created","payload":{"block_id":"block:01a30000-0000-7000-8000-0000000000b1"}}}}"#;
    const BLOCK_CLOSED: &str = r#"{"type":"session_event","payload":{"session_id":"session:01a30000-0000-7000-8000-000000000001","event":{"type":"block_closed","payload":{"block_id":"block:01a30000-0000-7000-8000-0000000000b1"}}}}"#;
    const NOT_FOUND_STDERR: &str =
        "Error: session target \"session:00000000-0000-0000-0000-000000000000\" not found\n";
    const BAD_REQUEST_STDERR: &str = "Error: stream response \"control-1\" failed: netapi: decoding args for \"session.list_blocks\": session_id is required (status=400 code=bad_request)\n";
    const BLOCKS_JSON: &str = r#"{"blocks":[{"block_id":"block:01a1d7f3-87ad-7000-807e-90055d0d19a9","label":"shell","creator_name":"com.superlogical.terminal","flavor":"com.superlogical.terminal.shell","host_id":"36d64a44","placement":"placed","window_id":"window:01a1d7f3-87bc-71c5-8a72-e652be27193a"},{"block_id":"block:01a20d55-a980-70de-9b8b-d36d22965b44","label":"BoldCliff","creator_name":"com.superlogical.terminal","window_id":"window:01a20d55-a991-7cd5-84fa-ee3505b984c1"},{"block_id":"block:01a20d55-a980-70de-9b8b-d36d22965b45","label":"IvoryRidge","creator_name":"com.superlogical.terminal","window_id":"window:01a20d55-a991-7cd5-84fa-ee3505b984c2"},{"block_id":"block:01a20d55-a980-70de-9b8b-d36d22965b46","label":"TealMarlin","creator_name":"com.superlogical.terminal","window_id":"window:01a20d55-a991-7cd5-84fa-ee3505b984c3"}]}"#;

    fn hint(line: &str) -> EventLine {
        parse_rex_event_line(line)
    }

    fn blocks() -> Vec<RexBlock> {
        parse_blocks(&serde_json::from_str(BLOCKS_JSON).unwrap()).unwrap()
    }

    fn project(key: &str) -> ProjectRef {
        ProjectRef {
            key: key.into(),
            dir: None,
        }
    }

    fn index() -> BTreeMap<String, Vec<ProjectRef>> {
        BTreeMap::from([
            ("BoldCliff".to_string(), vec![project("alpha")]),
            (
                "IvoryRidge".to_string(),
                vec![project("alpha"), project("beta")],
            ),
        ])
    }

    fn terminal(value: Value) -> Terminal {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn rex_events_follow_every_server_event() {
        assert_eq!(rex_events_args(), ["events", "--json", "--all"]);
    }

    #[test]
    fn client_events_never_become_hints() {
        for line in [
            CLIENT_JOINED,
            CLIENT_LEFT,
            WRAPPED_CLIENT_CONNECTED,
            WRAPPED_CLIENT_DISCONNECTED,
        ] {
            assert_eq!(hint(line), EventLine::Dropped, "{line}");
        }
    }

    #[test]
    fn the_five_state_events_become_hints() {
        let session = "session:01a30000-0000-7000-8000-000000000001".to_string();
        assert_eq!(
            hint(SESSION_CREATED),
            EventLine::Hint(Hint::SessionCreated {
                session: session.clone()
            })
        );
        assert_eq!(
            hint(SESSION_DESTROYED),
            EventLine::Hint(Hint::SessionDestroyed {
                session: session.clone()
            })
        );
        assert_eq!(
            hint(BLOCK_CREATED),
            EventLine::Hint(Hint::BlockChanged {
                session: session.clone()
            })
        );
        assert_eq!(
            hint(BLOCK_CLOSED),
            EventLine::Hint(Hint::BlockChanged { session })
        );
        assert_eq!(
            hint(STATUS_CHANGED),
            EventLine::Hint(Hint::StatusChanged {
                session: "session:01a20d25-ef0f-7904-9be1-d05b7050a557".into()
            })
        );
    }

    #[test]
    fn a_status_removal_is_not_a_hint() {
        assert_eq!(hint(STATUS_REMOVED), EventLine::Dropped);
    }

    #[test]
    fn unknown_event_types_drop_and_bad_lines_are_malformed() {
        assert_eq!(
            hint(r#"{"type":"server_ready","payload":{}}"#),
            EventLine::Dropped
        );
        assert_eq!(hint("   "), EventLine::Dropped);
        assert!(matches!(hint("not json"), EventLine::Malformed(_)));
        assert!(matches!(hint(r#"{"payload":{}}"#), EventLine::Malformed(_)));
        assert!(matches!(
            hint(r#"{"type":"session_destroyed","payload":{}}"#),
            EventLine::Malformed(_)
        ));
        assert!(matches!(
            hint(r#"{"type":"session_event","payload":{"session_id":"session:a"}}"#),
            EventLine::Malformed(_)
        ));
    }

    #[test]
    fn only_a_missing_session_target_is_not_found() {
        let id = "session:00000000-0000-0000-0000-000000000000";
        assert_eq!(
            classify_rex_session_probe(id, Some(0), ""),
            SessionProbe::Present
        );
        assert_eq!(
            classify_rex_session_probe(id, Some(3), NOT_FOUND_STDERR),
            SessionProbe::NotFound
        );
        for (code, stderr) in [
            (Some(1), NOT_FOUND_STDERR),
            (Some(3), BAD_REQUEST_STDERR),
            (Some(3), ""),
            (None, NOT_FOUND_STDERR),
        ] {
            assert!(
                matches!(
                    classify_rex_session_probe(id, code, stderr),
                    SessionProbe::Unreadable(_)
                ),
                "{code:?} {stderr}"
            );
        }
    }

    #[test]
    fn a_not_found_for_another_target_is_unreadable() {
        assert!(matches!(
            classify_rex_session_probe("session:other", Some(3), NOT_FOUND_STDERR),
            SessionProbe::Unreadable(_)
        ));
    }

    #[test]
    fn rex_ls_rows_carry_the_rex_plane() {
        let rows = rex_session_rows(&serde_json::from_str(LS_JSON).unwrap()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.plane == Plane::Rex));
        assert_eq!(rows[1].label, "chiebukuro");
        assert!(rex_session_rows(&json!({"nope": 1})).is_err());
    }

    #[test]
    fn an_empty_rex_list_is_unreadable() {
        assert!(matches!(
            rex_observation(Vec::new(), Vec::new()),
            PlaneObservation::Unreadable {
                plane: Plane::Rex,
                ..
            }
        ));
        let rows = rex_session_rows(&serde_json::from_str(LS_JSON).unwrap()).unwrap();
        assert!(matches!(
            rex_observation(rows, Vec::new()),
            PlaneObservation::Authoritative {
                plane: Plane::Rex,
                ..
            }
        ));
    }

    #[test]
    fn rex_blocks_join_on_pin_and_skip_plain_labels() {
        let seats = rex_seats("session:s1", &blocks(), &index());
        let pins: Vec<&str> = seats.iter().map(|s| s.pin.as_str()).collect();
        assert_eq!(pins, ["BoldCliff", "IvoryRidge", "TealMarlin"]);
        assert!(seats.iter().all(|s| s.plane == Plane::Rex
            && s.session == "session:s1"
            && s.ws_key == "session:s1"));
        assert_eq!(seats[0].join, Join::Joined(project("alpha")));
        assert_eq!(
            seats[1].join,
            Join::Unjoined(Unjoined::AmbiguousProjects(vec![
                "alpha".into(),
                "beta".into()
            ]))
        );
        assert_eq!(seats[2].join, Join::Unjoined(Unjoined::NoRegistryEntry));
    }

    #[test]
    fn hc_terminals_group_by_root_and_read_their_labels() {
        let terminals = vec![
            terminal(json!({"address":"t1","labels":{"flywheel_workspace":"swarm-a"}})),
            terminal(json!({"address":"t2","parent":"hc:t1","labels":{
                "toron_pin":"BoldCliff","toron_project":"alpha","flywheel_workspace":"swarm-a"}})),
            terminal(json!({"address":"t3","parent":"t1","labels":{"toron_pin":"IvoryRidge"}})),
            terminal(
                json!({"address":"t4","labels":{"toron_pin":"TealMarlin","toron_project":"beta"}}),
            ),
        ];
        let PlaneObservation::Authoritative {
            plane,
            sessions,
            seats,
        } = hc_observation(&terminals, &index())
        else {
            panic!("expected a snapshot");
        };
        assert_eq!(plane, Plane::Hc);
        assert_eq!(
            sessions
                .iter()
                .map(|s| (s.session.as_str(), s.label.as_str()))
                .collect::<Vec<_>>(),
            [("hc:t1", "swarm-a"), ("hc:t4", "hc:t4")]
        );
        assert!(sessions.iter().all(|s| s.plane == Plane::Hc));
        let pins: Vec<(&str, &str, &str)> = seats
            .iter()
            .map(|s| (s.pin.as_str(), s.block.as_str(), s.ws_key.as_str()))
            .collect();
        assert_eq!(
            pins,
            [
                ("BoldCliff", "hc:t2", "hc:t1"),
                ("IvoryRidge", "hc:t3", "hc:t1"),
                ("TealMarlin", "hc:t4", "hc:t4")
            ]
        );
        assert_eq!(seats[0].join, Join::Joined(project("alpha")));
        assert_eq!(
            seats[1].join,
            Join::Unjoined(Unjoined::AmbiguousProjects(vec![
                "alpha".into(),
                "beta".into()
            ]))
        );
        assert_eq!(seats[2].join, Join::Joined(project("beta")));
        assert!(seats.iter().all(|s| s.plane == Plane::Hc));
    }

    #[test]
    fn an_empty_hc_list_is_unreadable() {
        assert!(matches!(
            hc_observation(&[], &index()),
            PlaneObservation::Unreadable {
                plane: Plane::Hc,
                ..
            }
        ));
    }

    #[test]
    fn hc_subscribe_ack_yields_the_snapshot() {
        let ack = json!({"id":"1","result":{"terminals":[{"address":"t1"},{"address":"t2"}]}});
        assert_eq!(parse_hc_subscribe_ack(&ack).unwrap().len(), 2);
        assert!(
            parse_hc_subscribe_ack(&json!({"id":"1","result":{}}))
                .unwrap()
                .is_empty()
        );
        assert!(parse_hc_subscribe_ack(&json!({"id":"1"})).is_err());
        assert!(parse_hc_subscribe_ack(&json!({"id":"1","error":{"message":"no"}})).is_err());
    }

    #[test]
    fn hc_frames_map_to_snapshots_and_hints() {
        let missed = r#"{"method":"missed","params":{"terminals":[{"address":"t1"}]}}"#;
        assert!(matches!(
            parse_hc_frame(missed).unwrap(),
            HcFrame::Snapshot(rows) if rows.len() == 1
        ));
        let status = r#"{"method":"event","params":{"type":"status","terminal":"t7","data":{}}}"#;
        assert!(matches!(
            parse_hc_frame(status).unwrap(),
            HcFrame::Hint(Hint::StatusChanged { session }) if session == "hc:t7"
        ));
        for kind in [
            "created",
            "restarted",
            "removed",
            "lost",
            "finished",
            "labels",
        ] {
            let line =
                format!(r#"{{"method":"event","params":{{"type":"{kind}","terminal":"t7"}}}}"#);
            assert!(
                matches!(
                    parse_hc_frame(&line).unwrap(),
                    HcFrame::Hint(Hint::BlockChanged { ref session }) if session == "hc:t7"
                ),
                "{kind}"
            );
        }
        assert!(matches!(
            parse_hc_frame(r#"{"method":"heartbeat","params":{}}"#).unwrap(),
            HcFrame::Heartbeat
        ));
        assert!(matches!(
            parse_hc_frame(r#"{"method":"event","params":{"type":"size","terminal":"t7"}}"#)
                .unwrap(),
            HcFrame::Ignored
        ));
        assert!(matches!(
            parse_hc_frame(r#"{"method":"event","params":{"type":"status"}}"#).unwrap(),
            HcFrame::Ignored
        ));
        assert!(parse_hc_frame("garbage").is_err());
    }

    fn write_registry(dir: &Path, name: &str, body: &str) {
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join(name), body).unwrap();
    }

    #[test]
    fn the_registry_scan_reads_pins_of_every_project() {
        let tmp = tempfile::tempdir().unwrap();
        write_registry(
            tmp.path(),
            "alpha.json",
            r#"[{"pane_id":"hc:t2","name":"BoldCliff","mail_identity":"BoldCliff"},
                {"pane_id":"hc:t3","name":"shell"},
                {"pane_id":"hc:t4","name":"IvoryRidge"}]"#,
        );
        write_registry(tmp.path(), "alpha.plan.json", r#"{"id":"p1"}"#);
        write_registry(
            tmp.path(),
            "beta.json",
            r#"[{"pane_id":"hc:t9","name":"IvoryRidge"}]"#,
        );
        write_registry(tmp.path(), "broken.json", "[{");
        std::fs::create_dir_all(tmp.path().join("agents/resumable")).unwrap();
        let dirs = BTreeMap::from([("alpha".to_string(), "/work/alpha".to_string())]);
        let scan = scan_registries(tmp.path(), &dirs);
        assert_eq!(scan.unreadable, ["broken.json"]);
        assert_eq!(scan.projects.len(), 2);
        assert_eq!(
            scan.projects[0].project,
            ProjectRef {
                key: "alpha".into(),
                dir: Some("/work/alpha".into())
            }
        );
        assert_eq!(
            scan.projects[0].pins,
            BTreeSet::from(["BoldCliff".to_string(), "IvoryRidge".to_string()])
        );
        let index = registry_index(&scan);
        assert_eq!(index["IvoryRidge"].len(), 2);
        assert_eq!(index["BoldCliff"].len(), 1);
    }

    #[test]
    fn a_missing_registry_dir_scans_empty() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            scan_registries(tmp.path(), &BTreeMap::new()),
            RegistryScan::default()
        );
    }

    fn lease_json(pid: u32, heartbeat: u64) -> Value {
        json!({"pid":pid,"boot_id":"b","host":"h","started_unix":1,
               "heartbeat_unix":heartbeat,"process_start_unix":50})
    }

    #[test]
    fn the_lease_scan_reads_unified_and_legacy_files() {
        let tmp = tempfile::tempdir().unwrap();
        let doorbell = tmp.path().join("doorbell");
        std::fs::create_dir_all(&doorbell).unwrap();
        let put = |name: &str, body: Value| {
            std::fs::write(doorbell.join(name), body.to_string()).unwrap();
        };
        put(
            "session:a.state.json",
            json!({"pid":11,"project":"/tmp/x/proj-a","lease":lease_json(11, 100)}),
        );
        put("owner-session:b.json", lease_json(22, 200));
        put(
            "session:c.state.json",
            json!({"pid":33,"project":"relproj"}),
        );
        std::fs::write(doorbell.join("session:d.project"), "dproj").unwrap();
        put(
            "__owner__.state.json",
            json!({"pid":1,"lease":lease_json(1, 1)}),
        );
        put(
            "inbox-session:a.state.json",
            json!({"pid":5,"lease":lease_json(5, 1)}),
        );
        put("session:a.audit.jsonl", json!({}));
        let scan = scan_leases(tmp.path(), Path::new("/nonexistent-root"), |pid| pid == 11);
        let by_ws: BTreeMap<&str, &LeaseRow> =
            scan.rows.iter().map(|r| (r.ws.as_str(), r)).collect();
        assert_eq!(
            by_ws.keys().copied().collect::<Vec<_>>(),
            ["session:a", "session:b", "session:c", "session:d"]
        );
        let a = by_ws["session:a"];
        assert_eq!(a.project.as_deref(), Some("/tmp/x/proj-a"));
        assert_eq!(
            a.lease,
            Some(LeaseView {
                pid: 11,
                heartbeat_ms: 100_000,
                process_start_unix: 50
            })
        );
        assert!(a.pid_alive);
        let b = by_ws["session:b"];
        assert_eq!(b.lease.as_ref().map(|l| l.pid), Some(22));
        assert!(!b.pid_alive);
        let c = by_ws["session:c"];
        assert_eq!(c.lease, None);
        assert_eq!(c.project.as_deref(), Some("relproj"));
        assert!(!c.pid_alive);
        assert_eq!(by_ws["session:d"].project.as_deref(), Some("dproj"));
        assert_eq!(
            scan.project_dirs[&doorbell_core::registry_key("/tmp/x/proj-a")],
            "/tmp/x/proj-a"
        );
    }
}
