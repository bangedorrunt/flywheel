// governed-by: ADR-0025
// governed-by: ADR-0005
// governed-by: ADR-0011
//! Workspace doorbell (ADR-0005 D1): ring rules, queue coalesce, inject
//! gate. The live dispatcher process is spawn-owned; this module is the
//! functional core the e2e gate tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

#[cfg(any(test, feature = "serve"))]
pub use doorbell_core::PinBudget;
#[cfg(test)]
pub use doorbell_core::{
    DoorbellQueue, EventClass, RingInput, UNANSWERED_SECS, classify, doorbell_line,
    inbox_high_water, is_drain_transition, parse_inbox_item, parse_rfc3339_micros,
    parse_watch_ndjson, should_inject, watch_pubkey, watch_targets,
};
pub use doorbell_core::{SelfIndex, WakeState, note_wake, parse_status_pair};

/// The ONE inbox-lease key for a doorbell host (rv23 S1/S2).
///
/// A doorbell host is spawned as `__doorbell --workspace <label>` and keys
/// every file and lease by that hc workspace LABEL, never by the hc
/// workspace id (`w1`). The inbox host leases this key and the sender looks
/// up this key, so the two cannot drift: when the sender looked up
/// `inbox-<workspace id>` it never found the host's `inbox-<label>` lease and
/// rang the pane itself, a second unbudgeted wake per send (22 sends + 5 deaf
/// rings gave 53 pane writes).
pub(crate) fn inbox_owner_key(label: &str) -> String {
    doorbell_rt::lease::inbox_lease_key(label)
}

/// Pid file: `~/.local/state/flywheel/doorbell/<workspace>.pid`.
pub fn pid_file(state_dir: &Path, workspace: &str) -> PathBuf {
    state_dir.join("doorbell").join(format!("{workspace}.pid"))
}

/// ADR-0005 D1.4 first line: `dispatcher: up|down …`
pub fn dispatcher_status_line(state_dir: &Path, workspace: &str) -> String {
    match read_state(state_dir, workspace).and_then(|state| state.pid) {
        Some(pid) if pid_alive(pid) => format!("dispatcher: up pid={pid}"),
        Some(pid) => format!("dispatcher: down stale={pid}"),
        None => "dispatcher: down".into(),
    }
}

/// Helm/snapshot token: `absent` (never started) vs `down` (dead) vs `up`.
/// Snapshot must not treat lowercase `down` as absent.
pub fn dispatcher_token(state_dir: &Path, workspace: &str) -> &'static str {
    if let Some(state) = read_state(state_dir, workspace)
        && (state.pid.is_some() || state.project.is_some() || state.generation.is_some())
    {
        return if state.pid.is_some_and(pid_alive) {
            "up"
        } else {
            "down"
        };
    }
    "absent"
}

/// Workspace keys a doorbell might own. Always includes `swarm_label` so
/// arrive-started dispatchers stay visible with an empty spawn registry.
pub fn candidate_workspaces(
    swarm_label: &str,
    spawn_meta: Option<&str>,
    registry_labels: &[String],
) -> Vec<String> {
    let mut keys = std::collections::BTreeSet::new();
    if !swarm_label.is_empty() {
        keys.insert(swarm_label.to_string());
    }
    if let Some(meta) = spawn_meta.filter(|s| !s.is_empty()) {
        keys.insert(meta.to_string());
    }
    for label in registry_labels {
        if !label.is_empty() {
            keys.insert(label.clone());
        }
    }
    keys.into_iter().collect()
}

/// Helm/snapshot workspace: live dispatcher first, then any started
/// lock, then swarm_label. Stale spawn-meta (e.g. `adrx28`) must not hide
/// the arrive-started child.
pub fn preferred_workspace(
    swarm_label: &str,
    spawn_meta: Option<&str>,
    token: impl Fn(&str) -> &'static str,
) -> String {
    let keys = candidate_workspaces(swarm_label, spawn_meta, &[]);
    for label in &keys {
        if token(label) == "up" {
            return label.clone();
        }
    }
    for label in &keys {
        if token(label) != "absent" {
            return label.clone();
        }
    }
    swarm_label.to_string()
}

/// One-line identity prime. Injected even with `--no-peer-aware` (D1 item 1).
pub fn identity_prime(name: &str, mail_identity: &str, project: &str) -> String {
    format!(
        "MODE crew. You are {name}; your mail pin is {mail_identity} (project {project}). Use the pin, never the pane name, for every toron and flywheel command: --project {project} --as {mail_identity}. First action now: run toron presence publish --project {project} --as {mail_identity} --state idle, then reply ready and wait. Do not run flywheel briefing (you are crew, not captain). Guard blocks unattributed or unreserved commits."
    )
}

pub fn read_pid(path: &Path) -> Option<u32> {
    let raw = fs::read_to_string(path).ok()?;
    raw.trim().parse().ok()
}

#[cfg(test)]
pub fn write_pid(path: &Path, pid: u32) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    fs::write(path, format!("{pid}\n")).with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
pub fn clear_pid(path: &Path) {
    let _ = fs::remove_file(path);
}

pub fn pid_alive(pid: u32) -> bool {
    crate::state::pid_alive(pid)
}

fn kill_pid(pid: u32) {
    signal_pid(pid, false);
}

/// Send TERM, or KILL when `kill` is set. Pids 0 and 1 are never signalled.
pub(crate) fn signal_pid(pid: u32, kill: bool) {
    if pid > 1 {
        let _ = Command::new("kill")
            .arg(if kill { "-KILL" } else { "-TERM" })
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Watcher generation record (bd-stale-doorbell-wake-0fic). A dispatcher
/// writes this next to its pid file at start; a watcher whose recorded
/// binary identity no longer matches the on-disk binary predates the
/// current wake logic and must not inject wakes.
///
/// Sanctioned restart (operator/agent): rebuild, then re-run the workspace
/// spawn command (`flywheel spawn …`). The next spawn supersedes any live
/// watcher whose generation does not match the new binary; an already
/// running current-binary watcher also self-retires on its 1s tick.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WatcherGen {
    pub started_unix: u64,
    pub binary_mtime_unix: u64,
    pub binary_len: u64,
    /// sha1 of first 8k of the binary (gap 10 fix: same-second rebuild with same len
    /// still supersedes). Empty for pre-hash gens (back-compat).
    #[serde(default)]
    pub binary_hash: String,
}

impl WatcherGen {
    /// Identity snapshot of `exe` right now, stamped with `started_unix`.
    pub fn capture(exe: &Path, started_unix: u64) -> Option<Self> {
        let (binary_mtime_unix, binary_len) = binary_identity(exe)?;
        let binary_hash = binary_hash(exe).unwrap_or_default();
        Some(Self {
            started_unix,
            binary_mtime_unix,
            binary_len,
            binary_hash,
        })
    }

    fn matches(&self, mtime: u64, len: u64) -> bool {
        self.binary_mtime_unix == mtime && self.binary_len == len
    }

    fn hash_matches(&self, hash: &str) -> bool {
        !self.binary_hash.is_empty() && self.binary_hash == hash
    }

    /// True when the on-disk binary differs from what this watcher was
    /// started with — or cannot be read (fail closed): refuse wakes.
    pub fn stale(&self, exe: &Path) -> bool {
        match binary_identity(exe) {
            Some((mtime, len)) => {
                if !self.binary_hash.is_empty() {
                    match binary_hash(exe) {
                        Some(h) => !self.hash_matches(&h),
                        None => true,
                    }
                } else {
                    !self.matches(mtime, len)
                }
            }
            None => true,
        }
    }

    /// Banner suffix so agents can tell stale-watcher noise from a live
    /// peer need: compare against `flywheel __doorbell --report`, which
    /// prints the same fields for the pid-file owner.
    pub fn stamp(&self) -> String {
        if self.binary_hash.is_empty() {
            format!(
                "[doorbell watcher up={up} bin_mtime={mtime}]",
                up = self.started_unix,
                mtime = self.binary_mtime_unix
            )
        } else {
            format!(
                "[doorbell watcher up={up} bin_mtime={mtime} hash={hash:.8}]",
                up = self.started_unix,
                mtime = self.binary_mtime_unix,
                hash = self.binary_hash
            )
        }
    }
}

/// One authoritative static-state record for a workspace: pid, project and
/// watcher generation. The old pid/gen/project sidecars remain readable for
/// one migration window, but every new write lands here first.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DoorbellState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<WatcherGen>,
}

/// Canonical dispatcher key for `ws`: the live session id when `ws` names
/// this workspace by its label, else `ws` itself. One workspace, one key,
/// one door (bd-g9hqu) — the label and its id are the same host.
pub fn canonical_workspace<'a>(ws: &'a str, live_label: &str, live_id: &'a str) -> &'a str {
    if !live_id.is_empty() && (live_label.is_empty() || live_label == ws) {
        live_id
    } else {
        ws
    }
}

/// Every dispatcher record for one project: (workspace, pid). bd-bj9xk:
/// `doorbell status` listed one row per canonical workspace, so duplicate
/// doors — including the dead sessions — were invisible.
pub fn project_dispatchers(state_dir: &Path, project: &str) -> Vec<(String, Option<u32>)> {
    let dir = state_dir.join("doorbell");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(ws) = name.strip_suffix(".state.json") else {
            continue;
        };
        let Some(state) = read_state(state_dir, ws) else {
            continue;
        };
        if state
            .project
            .as_deref()
            .is_none_or(|stored| project_key(stored) != project_key(project))
        {
            continue;
        }
        out.push((ws.to_string(), state.pid));
    }
    out.sort();
    out
}

/// Canonical project key: a filesystem path names the same project as its
/// directory slug (`…/workspace/chiebukuro` == `chiebukuro`), so a
/// path-valued `--project` never starts a second dispatcher for one project
/// (bd-1mi26). A bare slug is already canonical. An existing directory whose
/// slug another directory has claimed gets a hash-suffixed key, so two
/// projects with one folder name never share state.
pub fn canonical_project(project: &str) -> String {
    canonical_project_in(&crate::config::state_dir(), project)
}

/// Lease key of the machine-wide doorbell owner. Its lease lives in the same
/// state file shape as a workspace lease.
pub const OWNER_LEASE_WORKSPACE: &str = "__owner__";

/// True while an owner holds a fresh lease: the owner then decides workspace
/// death and a child must not probe the plane itself. No lease file, an
/// unreadable one and a stale one all read false.
pub fn owner_lease_live(state_dir: &Path, now_unix: u64) -> bool {
    doorbell_rt::lease::read_lease(state_dir, OWNER_LEASE_WORKSPACE)
        .is_some_and(|lease| !doorbell_rt::lease::lease_stale(&lease, now_unix))
}

/// Marker `doorbell own --uninstall` leaves so the cron watchdog does not
/// reinstall the owner; `doorbell own --install` removes it.
pub fn owner_disabled_marker(state_dir: &Path) -> PathBuf {
    state_dir.join("doorbell-owner.disabled")
}

/// The owner runs the loops unless `FLYWHEEL_DOORBELL_OWNER=0` or the
/// disabled marker says the per-project path is back in force.
pub fn owner_enabled_with(env: Option<&str>, marker_present: bool) -> bool {
    env != Some("0") && !marker_present
}

pub fn owner_enabled(state_dir: &Path) -> bool {
    owner_enabled_with(
        std::env::var("FLYWHEEL_DOORBELL_OWNER").ok().as_deref(),
        owner_disabled_marker(state_dir).exists(),
    )
}

/// What spawn tells the owner about one registry file: the project name the
/// child must get and the directory it runs in. The registry key hashes the
/// project path, so neither can be read back from the key.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerHint {
    pub project: String,
    pub dir: String,
    /// The identity and routing variables the old path's child inherited.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
}

/// Whether the doorbell child reads variable `name` from its spawner:
/// flywheel, toron, doorbell, rex and hc settings, the acting pin and the XDG
/// state roots. Anything that names a secret never qualifies; the child reads
/// those from their files.
pub fn owner_env_allowed(name: &str) -> bool {
    const SECRET_MARKS: [&str; 6] = [
        "PASSPHRASE",
        "NSEC",
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PRIVATE",
    ];
    const PREFIXES: [&str; 6] = ["FLYWHEEL_", "TORON_", "DOORBELL_", "REX_", "HC_", "HERDR_"];
    if SECRET_MARKS.iter().any(|mark| name.contains(mark)) {
        return false;
    }
    name == "AGENT_NAME"
        || name.starts_with("XDG_")
        || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

pub fn owner_child_env(
    vars: impl IntoIterator<Item = (String, String)>,
) -> std::collections::BTreeMap<String, String> {
    vars.into_iter()
        .filter(|(name, _)| owner_env_allowed(name))
        .collect()
}

pub fn owner_hint_file(state_dir: &Path, registry_key: &str) -> PathBuf {
    state_dir
        .join("owner-hints")
        .join(format!("{registry_key}.json"))
}

pub fn write_owner_hint(
    state_dir: &Path,
    registry_key: &str,
    project: &str,
    dir: &Path,
    env: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let path = owner_hint_file(state_dir, registry_key);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("hint dir {}", parent.display()))?;
    }
    let hint = OwnerHint {
        project: project.to_string(),
        dir: dir.to_string_lossy().into_owned(),
        env: env.clone(),
    };
    fs::write(&path, serde_json::to_vec(&hint)?)
        .with_context(|| format!("write owner hint {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// The newest hint that names `project`: the one spawn wrote last.
pub fn read_owner_hint_for_project(state_dir: &Path, project: &str) -> Option<OwnerHint> {
    fs::read_dir(state_dir.join("owner-hints"))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            let hint: OwnerHint =
                serde_json::from_str(&fs::read_to_string(entry.path()).ok()?).ok()?;
            (hint.project == project).then_some((modified, hint))
        })
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, hint)| hint)
}

pub fn read_owner_hint(state_dir: &Path, registry_key: &str) -> Option<OwnerHint> {
    let raw = fs::read_to_string(owner_hint_file(state_dir, registry_key)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// File a caller drops to ask the owner for a fresh look. The owner removes
/// it when it reads it.
pub fn owner_nudge_file(state_dir: &Path) -> PathBuf {
    state_dir.join("doorbell-owner.nudge")
}

pub fn write_owner_nudge(state_dir: &Path) -> Result<()> {
    let path = owner_nudge_file(state_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("nudge dir {}", parent.display()))?;
    }
    fs::write(&path, b"").with_context(|| format!("write nudge {}", path.display()))
}

/// True once, when a nudge was waiting; the file is gone afterwards.
pub fn take_owner_nudge(state_dir: &Path) -> bool {
    fs::remove_file(owner_nudge_file(state_dir)).is_ok()
}

fn project_dir_claim_file(state_dir: &Path, key: &str) -> PathBuf {
    state_dir
        .join("doorbell")
        .join(format!("{key}.project-dir"))
}

/// The directory first registered for project key `key`.
pub fn claimed_project_dir(state_dir: &Path, key: &str) -> Option<PathBuf> {
    let raw = fs::read_to_string(project_dir_claim_file(state_dir, key)).ok()?;
    let dir = raw.trim();
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// Register `dir` as the home of project `key`. The first claim stays.
pub fn claim_project_dir(state_dir: &Path, key: &str, dir: &Path) -> Result<()> {
    let path = project_dir_claim_file(state_dir, key);
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("project dir claim dir {}", parent.display()))?;
    }
    fs::write(&path, dir.to_string_lossy().as_bytes())
        .with_context(|| format!("write project dir claim {}", path.display()))
}

/// The key a project dir gets when `claimed` already holds the plain slug
/// for a different dir: the slug plus eight hex digits of the dir's hash.
pub fn disambiguated_project(slug: &str, dir: &Path, claimed: Option<&Path>) -> String {
    use sha2::{Digest, Sha256};
    match claimed {
        Some(owner) if owner != dir => {
            let digest = Sha256::digest(dir.to_string_lossy().as_bytes());
            let tag: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
            format!("{slug}-{tag}")
        }
        _ => slug.to_string(),
    }
}

/// [`canonical_project`] against an explicit state dir.
pub fn canonical_project_in(state_dir: &Path, project: &str) -> String {
    let trimmed = project.trim();
    if !trimmed.contains(std::path::MAIN_SEPARATOR) && !trimmed.contains('/') {
        return trimmed.to_string();
    }
    let slug = std::path::Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .filter(|slug| !slug.is_empty())
        .unwrap_or_else(|| trimmed.to_string());
    let Ok(dir) = Path::new(trimmed).canonicalize() else {
        return slug;
    };
    disambiguated_project(
        &slug,
        &dir,
        claimed_project_dir(state_dir, &slug).as_deref(),
    )
}

/// One project key for a path, a bare slug or a `flywheel-<slug>` label.
/// Dispatcher state stores the slug while CLI callers pass the project path;
/// both must name the same retired marker and the same set of doors.
pub fn project_key(project: &str) -> String {
    let canonical = canonical_project(project);
    canonical
        .strip_prefix("flywheel-")
        .unwrap_or(&canonical)
        .to_string()
}

/// bd-r07zr: durable "no seats left" intent. Every lazy heal checks this
/// before arming a dispatcher, so a retired project stays retired.
pub fn retired_project_file(state_dir: &Path, project: &str) -> PathBuf {
    state_dir
        .join("doorbell")
        .join(format!("{}.retired.json", project_key(project)))
}

pub fn project_retired(state_dir: &Path, project: &str) -> bool {
    retired_project_file(state_dir, project).is_file()
}

pub fn mark_project_retired(state_dir: &Path, project: &str) -> anyhow::Result<()> {
    let path = retired_project_file(state_dir, project);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("retired marker dir {}", parent.display()))?;
    }
    crate::project_state::write_atomic(&path, b"{}")
        .with_context(|| format!("retired marker {}", path.display()))
}

pub fn clear_project_retired(state_dir: &Path, project: &str) -> anyhow::Result<()> {
    let path = retired_project_file(state_dir, project);
    if path.exists() {
        fs::remove_file(&path)
            .with_context(|| format!("clear retired marker {}", path.display()))?;
    }
    Ok(())
}

/// Stop every dispatcher this project still owns, then mark it retired. A
/// kill used to stop only the label's door, leaving session doors behind.
pub fn retire_project_dispatchers(state_dir: &Path, project: &str) -> anyhow::Result<usize> {
    mark_project_retired(state_dir, project)?;
    let doors = project_dispatchers(state_dir, project);
    for (ws, _) in &doors {
        stop_and_wait(state_dir, ws)?;
    }
    Ok(doors.len())
}

/// `workspaces` collapsed to their canonical dispatcher keys, order kept,
/// first occurrence wins. Every register/start/stop/heal/report path folds
/// through this so a label and its session id never act as two workspaces.
pub fn canonical_workspaces(workspaces: &[String], live_label: &str, live_id: &str) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for ws in workspaces {
        let key = canonical_workspace(ws, live_label, live_id).to_string();
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// `<workspace>.state.json`, beside the legacy pid/gen/project sidecars.
pub fn state_file(state_dir: &Path, workspace: &str) -> PathBuf {
    doorbell_rt::lease::state_file(state_dir, workspace)
}

pub fn read_state(state_dir: &Path, workspace: &str) -> Option<DoorbellState> {
    let raw = fs::read_to_string(state_file(state_dir, workspace)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Live dispatcher pid from the unified state record.
pub fn dispatcher_pid(state_dir: &Path, workspace: &str) -> Option<u32> {
    read_state(state_dir, workspace).and_then(|state| state.pid)
}

/// Project recorded by the unified state record.
pub fn dispatcher_project(state_dir: &Path, workspace: &str) -> Option<String> {
    read_state(state_dir, workspace).and_then(|state| state.project)
}

/// Watcher generation recorded by the unified state record.
pub fn dispatcher_generation(state_dir: &Path, workspace: &str) -> Option<WatcherGen> {
    read_state(state_dir, workspace).and_then(|state| state.generation)
}

fn inspect_state_generation(
    state: Option<&DoorbellState>,
    current_identity: Option<(u64, u64)>,
    current_hash: Option<String>,
    alive: impl Fn(u32) -> bool,
) -> LockAction {
    let Some(state) = state else {
        return LockAction::Start;
    };
    let Some(pid) = state.pid else {
        return LockAction::Start;
    };
    if !alive(pid) {
        return LockAction::Reloaded { stale: pid };
    }
    let (Some(record), Some((mtime, len))) = (state.generation.as_ref(), current_identity) else {
        return LockAction::Superseded { pid };
    };
    let mtime_ok = record.matches(mtime, len);
    let hash_ok = if record.binary_hash.is_empty() {
        true
    } else {
        current_hash
            .as_deref()
            .is_some_and(|hash| record.binary_hash == hash)
    };
    if mtime_ok && hash_ok {
        LockAction::Attach { pid }
    } else {
        LockAction::Superseded { pid }
    }
}

/// Atomic replace under the shared state lock: write a sibling temp file,
/// then rename it into place. The lock prevents a lease heartbeat and a
/// dispatcher write from losing each other's fields; the rename prevents a
/// reader from observing a half-written record.
pub fn write_state(path: &Path, state: &DoorbellState) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("state path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    let _lock = lock_state(path)?;
    let mut value = fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    let object = value
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("state record is not an object: {}", path.display()))?;
    if let Ok(serde_json::Value::Object(fields)) = serde_json::to_value(state) {
        object.extend(fields);
    }
    for (key, present) in [
        ("pid", state.pid.is_some()),
        ("project", state.project.is_some()),
        ("generation", state.generation.is_some()),
    ] {
        if !present {
            object.remove(key);
        }
    }
    let tmp = path.with_extension("state.tmp");
    fs::write(&tmp, serde_json::to_vec(&value)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))?;
    Ok(())
}

/// Exclusive advisory lock shared with `doorbell-rt`'s lease writer. The
/// critical section is tiny, so a bounded wait is enough to survive a
/// competing heartbeat without parking a dispatcher forever.
fn lock_state(path: &Path) -> Result<fs::File> {
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    const POLL: std::time::Duration = std::time::Duration::from_millis(5);
    let lock_path = path.with_extension("state.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open state lock {}", lock_path.display()))?;
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(POLL);
            }
            Err(fs::TryLockError::WouldBlock) => {
                anyhow::bail!("timed out locking state {}", lock_path.display());
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("lock state {}", lock_path.display()));
            }
        }
    }
}

/// `<workspace>.gen`, sibling of [`pid_file`].
pub fn gen_file(state_dir: &Path, workspace: &str) -> PathBuf {
    state_dir.join("doorbell").join(format!("{workspace}.gen"))
}

/// On-disk identity of a binary: `(mtime unix secs, length bytes)`. Cheap
/// and monotone under rebuilds; answers "did the file under me change"
/// without hashing tens of MB every tick.
pub fn binary_identity(exe: &Path) -> Option<(u64, u64)> {
    let md = fs::metadata(exe).ok()?;
    let mtime = md
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((mtime, md.len()))
}

/// sha1 of first 8k of the binary (gap 10 hash fix).
pub fn binary_hash(exe: &Path) -> Option<String> {
    use sha1::{Digest, Sha1};
    use std::io::Read;
    let mut f = fs::File::open(exe).ok()?;
    let mut buf = [0u8; 8192];
    let n = f.read(&mut buf).ok()?;
    let mut hasher = Sha1::new();
    hasher.update(&buf[..n]);
    Some(hex::encode(hasher.finalize()))
}

/// Inject-gate for the tick loop: stale watchers refuse all wakes.
pub fn inject_allowed(record: &WatcherGen, exe: &Path) -> bool {
    !record.stale(exe)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
pub fn write_gen(path: &Path, record: &WatcherGen) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    fs::write(path, serde_json::to_vec(record)?)
        .with_context(|| format!("write {}", path.display()))
}

pub fn read_gen(path: &Path) -> Option<WatcherGen> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Append the watcher generation to an injected line so agents can tell a
/// stale-watcher banner from a live one (compare with `__doorbell --report`).
#[cfg(test)]
pub fn stamp_line(msg: &str, record: &WatcherGen) -> String {
    format!("{msg} {}", record.stamp())
}

/// What spawn should do with the workspace lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockAction {
    Start,
    Attach {
        pid: u32,
    },
    Reloaded {
        stale: u32,
    },
    /// Live pid whose generation is missing or predates the current
    /// binary: it runs pre-fix wake code and must be replaced (a pre-fix
    /// watcher can never retire itself — the retire logic does not exist
    /// in its binary).
    Superseded {
        pid: u32,
    },
}

#[cfg(test)]
pub fn inspect_lock_with(path: &Path, alive: impl Fn(u32) -> bool) -> LockAction {
    match read_pid(path) {
        None => LockAction::Start,
        Some(pid) if alive(pid) => LockAction::Attach { pid },
        Some(pid) => LockAction::Reloaded { stale: pid },
    }
}

/// Generation-aware lock decision (bd-stale-doorbell-wake-0fic). Attach
/// requires BOTH a live pid and a recorded generation matching
/// `current_identity`; anything alive otherwise is
/// [`LockAction::Superseded`]. Hash-aware: when the recorded gen carries a
/// hash, the on-disk binary hash must match too (same-second rebuild guard).
#[cfg_attr(not(test), allow(dead_code))]
pub fn inspect_lock_generation(
    path: &Path,
    gen_path: &Path,
    current_identity: Option<(u64, u64)>,
    alive: impl Fn(u32) -> bool,
) -> LockAction {
    match read_pid(path) {
        None => LockAction::Start,
        Some(pid) if !alive(pid) => LockAction::Reloaded { stale: pid },
        Some(pid) => match (read_gen(gen_path), current_identity) {
            (Some(record), Some((mtime, len))) => {
                let mtime_ok = record.matches(mtime, len);
                // No hash input on this path (cf. `inspect_lock_generation_with_hash`):
                // an empty hash means nothing to check, a carried-but-unverifiable
                // hash never attaches (fail-closed, same as `with_hash` with no
                // current hash). Empty-hash callers (pre-hash watchers) are unaffected.
                let hash_ok = record.binary_hash.is_empty();
                if mtime_ok && hash_ok {
                    LockAction::Attach { pid }
                } else {
                    LockAction::Superseded { pid }
                }
            }
            _ => LockAction::Superseded { pid },
        },
    }
}

/// Drop a workspace's dispatcher state files without signalling a process.
fn drop_state_files(state_dir: &Path, workspace: &str) {
    let _ = fs::remove_file(unanswered_file(state_dir, workspace));
    let state_path = state_file(state_dir, workspace);
    if state_path.exists() {
        let _lock = lock_state(&state_path);
        let _ = fs::remove_file(&state_path);
    }
    // Remove sidecars left by a pre-unification dispatcher. They are never
    // written or consulted by this build.
    let _ = fs::remove_file(pid_file(state_dir, workspace));
    let _ = fs::remove_file(gen_file(state_dir, workspace));
    let _ = fs::remove_file(project_sidecar(state_dir, workspace));
}

fn journal_stale_pid(state_dir: &Path, workspace: &str, pid: u32) {
    audit_append(
        state_dir,
        workspace,
        serde_json::json!({
            "kind": "stop_stale_pid",
            "workspace": workspace,
            "pid": pid,
            "why": "the recorded pid is no longer this workspace's __doorbell",
        }),
    );
}

/// Does `pid` still name this workspace's dispatcher? A recycled pid must
/// never be signalled, especially with SIGKILL.
fn argv_workspace(cmd: &str) -> Option<&str> {
    let mut parts = cmd.split_whitespace();
    while let Some(part) = parts.next() {
        if let Some(value) = part.strip_prefix("--workspace=") {
            return Some(value);
        }
        if part == "--workspace" {
            return parts.next();
        }
    }
    None
}

/// A label-keyed stop still names a session-keyed dispatcher: the label
/// folds to the live id, which is how the dispatcher keys its state. Two
/// different session ids never fold into each other.
fn dispatcher_workspace_matches(requested: &str, argv_ws: &str) -> bool {
    if requested == argv_ws {
        return true;
    }
    let (label, id) = if requested.starts_with("session:") && !argv_ws.starts_with("session:") {
        (argv_ws, requested)
    } else if argv_ws.starts_with("session:") && !requested.starts_with("session:") {
        (requested, argv_ws)
    } else {
        return false;
    };
    canonical_workspace(label, label, id) == id
}

fn pid_is_our_dispatcher(pid: u32, workspace: &str) -> bool {
    if pid <= 1 || pid == std::process::id() {
        return false;
    }
    let out = Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .map(|o| o.stdout)
        .unwrap_or_default();
    let cmd = String::from_utf8_lossy(&out);
    cmd.contains("__doorbell")
        && argv_workspace(&cmd).is_some_and(|ws| dispatcher_workspace_matches(workspace, ws))
}

/// Kill the dispatcher and drop the pid + generation files (ADR-0005 D1).
pub fn stop(state_dir: &Path, workspace: &str) {
    if let Some(pid) = dispatcher_pid(state_dir, workspace) {
        if pid_is_our_dispatcher(pid, workspace) {
            kill_pid(pid);
        } else {
            journal_stale_pid(state_dir, workspace, pid);
        }
    }
    drop_state_files(state_dir, workspace);
}

/// Send TERM first, poll for a graceful exit, and only then escalate to
/// KILL — and only while the pid still names this workspace's dispatcher.
fn terminate_pid(
    state_dir: &Path,
    workspace: &str,
    pid: u32,
    timeout: std::time::Duration,
) -> anyhow::Result<()> {
    kill_pid(pid);
    let deadline = std::time::Instant::now() + timeout;
    while pid_alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    if pid_alive(pid) {
        if !pid_is_our_dispatcher(pid, workspace) {
            journal_stale_pid(state_dir, workspace, pid);
            return Ok(());
        }
        let _ = Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        std::thread::sleep(std::time::Duration::from_millis(50));
        if pid_alive(pid) {
            anyhow::bail!("doorbell pid {pid} is still alive after TERM and KILL");
        }
    }
    Ok(())
}

/// Stop a dispatcher and WAIT for the process to exit before dropping its
/// state. A stale state file with a live pid was the old failure mode.
pub fn stop_and_wait_with_timeout(
    state_dir: &Path,
    workspace: &str,
    timeout: std::time::Duration,
) -> anyhow::Result<()> {
    let result = match dispatcher_pid(state_dir, workspace) {
        Some(pid) if !pid_is_our_dispatcher(pid, workspace) => {
            journal_stale_pid(state_dir, workspace, pid);
            Ok(())
        }
        Some(pid) => terminate_pid(state_dir, workspace, pid, timeout)
            .with_context(|| format!("stop {workspace}")),
        None => Ok(()),
    };
    drop_state_files(state_dir, workspace);
    result
}

pub fn stop_and_wait(state_dir: &Path, workspace: &str) -> anyhow::Result<()> {
    stop_and_wait_with_timeout(state_dir, workspace, std::time::Duration::from_secs(5))
}

/// Drop a retired host's state record so `doorbell start`/`supervise` stop
/// re-arming it. `doorbell_project_workspaces` arms exactly the workspaces
/// that still carry a state file, so a host that confirmed `workspace-gone`
/// would otherwise be respawned every minute for the rest of the supervisor's
/// life. Only the record written by `pid` is removed: a replacement host that
/// already rewrote the record is never clobbered.
pub fn retire_workspace(state_dir: &Path, workspace: &str, pid: u32) {
    if read_state(state_dir, workspace).and_then(|s| s.pid) != Some(pid) {
        return;
    }
    let path = state_file(state_dir, workspace);
    let _lock = lock_state(&path);
    let _ = fs::remove_file(&path);
}

/// One-shot upgrade sweep for the pre-unification pid/gen/project sidecars.
///
/// A sidecar family is removed only when it cannot still belong to a live
/// legacy dispatcher: no pid, a dead pid, or no pid at all. A live pid or an
/// unreadable pid file is preserved (fail closed) so an upgrade never orphans
/// a process that is still running. Returns the number of files removed.
pub fn cleanup_legacy_sidecars(state_dir: &Path) -> usize {
    const SUFFIXES: [&str; 3] = [".pid", ".gen", ".project"];
    let dir = state_dir.join("doorbell");
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut workspaces = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        for suffix in SUFFIXES {
            if let Some(workspace) = name.strip_suffix(suffix)
                && !workspace.is_empty()
            {
                workspaces.insert(workspace.to_string());
            }
        }
    }

    let mut removed = 0usize;
    for workspace in workspaces {
        match fs::read_to_string(pid_file(state_dir, &workspace)) {
            Ok(raw) => match raw.trim().parse::<u32>() {
                Ok(pid) if pid_alive(pid) => continue,
                Ok(_) => {}
                Err(_) => continue,
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        for suffix in SUFFIXES {
            let path = dir.join(format!("{workspace}{suffix}"));
            if fs::remove_file(path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// What the SELECTED plane says about the workspace a host watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspacePresence {
    Present,
    Gone,
    /// The plane could not be read. NEVER an exit: unknown is not absent, the
    /// same rule the captain's stall probe applies to a degraded fleet. A
    /// plane mid-restart must not kill a live host.
    Unreadable,
}

/// Consecutive `Gone` probes needed before a host retires. One miss is a plane
/// mid-restart; three in a row (90s at the 30s probe cadence) is a workspace
/// that no longer exists. bd-gefp.
pub const WORKSPACE_GONE_STREAK: u32 = 3;

/// The exit decision, pure: `seen` is the running `Gone` count. `Present` and
/// `Unreadable` RESET it, so a transient plane hiccup can never retire a live
/// host.
pub fn host_exit_reason(seen: &mut u32, presence: WorkspacePresence) -> Option<&'static str> {
    match presence {
        WorkspacePresence::Gone => {
            *seen += 1;
            (*seen >= WORKSPACE_GONE_STREAK).then_some("workspace-gone")
        }
        WorkspacePresence::Present | WorkspacePresence::Unreadable => {
            *seen = 0;
            None
        }
    }
}

/// Journal ONE host-exit reason row. The audit channel, not the tick journal:
/// an exit is not a tick, and the audit log is the evidence channel for
/// lifecycle facts (`FileStore::append_audit` is its single writer).
pub fn journal_host_exit(state_dir: &Path, workspace: &str, reason: &str, streak: u32) {
    let store = doorbell_rt::FileStore::new(state_dir.to_path_buf());
    let entry = serde_json::json!({
        "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "workspace": workspace,
        "kind": "host_exit",
        "reason": reason,
        "streak": streak,
    });
    let _ = store.append_audit(workspace, entry);
}

/// One liveness evaluation: decide, and journal WHY when the host retires.
/// The liveness poll and the witness test both call THIS, so neither the
/// decision nor the journal write can be deleted and stay green.
pub fn host_exit_check(
    state_dir: &Path,
    workspace: &str,
    seen: &mut u32,
    presence: WorkspacePresence,
) -> Option<&'static str> {
    let reason = host_exit_reason(seen, presence)?;
    journal_host_exit(state_dir, workspace, reason, *seen);
    Some(reason)
}

/// Pure classification of a workspace listing: an empty listing proves
/// nothing (plane mid-restart), so it is `Unreadable`, never `Gone`.
/// `Gone` needs a non-empty listing that lacks the workspace.
pub fn classify_list_presence(list_empty: bool, found: bool) -> WorkspacePresence {
    if found {
        WorkspacePresence::Present
    } else if list_empty {
        WorkspacePresence::Unreadable
    } else {
        WorkspacePresence::Gone
    }
}

/// Ask the selected plane whether this host's workspace still resolves.
/// A read error is `Unreadable`, never `Gone`.
pub fn probe_workspace_presence(
    cfg: &crate::config::Config,
    project: &str,
    workspace: &str,
) -> WorkspacePresence {
    let Ok(backend) = crate::backend::multiplexer_backend(cfg) else {
        return WorkspacePresence::Unreadable;
    };
    let Ok(list) = backend.workspace_list() else {
        return WorkspacePresence::Unreadable;
    };
    let mut labels =
        crate::workspace_label_aliases(project, crate::state::load_spawn_meta(project).as_deref());
    if !labels.iter().any(|l| l == workspace) {
        labels.push(workspace.to_string());
    }
    let listed: Vec<(&str, &str)> = list
        .iter()
        .map(|ws| (ws.workspace_id.as_str(), ws.label.as_str()))
        .collect();
    classify_list_presence(
        list.is_empty(),
        workspace_listed(&listed, &labels, workspace),
    )
}

/// A host keyed by session ID must match the ID, not only a label: a renamed
/// session keeps its ID while its label changes.
pub fn workspace_listed(listed: &[(&str, &str)], labels: &[String], workspace: &str) -> bool {
    let id = workspace.strip_prefix("session:").unwrap_or(workspace);
    listed.iter().any(|(ws_id, label)| {
        labels.iter().any(|l| l == label) || ws_id.strip_prefix("session:").unwrap_or(ws_id) == id
    })
}

/// Cutover registration (bd-asr2.13, Phase 3): spawn records one
/// subscription row per pinned crew member (hc sink, own workspace —
/// local-actor allowed, D6). Best-effort: a store failure warns loudly and
/// never fails the spawn. The daemon auto-hosts these rows (bd-2o1v) — it
/// needs the project, so spawn names it. `kill` drops the spawn's own rows
/// (lifecycle symmetry, bd-2o1v); operator/cli rows outlive swarms.
pub fn register_workspace_subscriptions(
    state_dir: &Path,
    project: &str,
    workspace: &str,
    pins: &[String],
) {
    use doorbell_rt::subscribe::{
        Actor, Budget, Filter, Identity, Scope, SinkKind, Subscription, SubscriptionStore,
    };
    let mut store = SubscriptionStore::open(state_dir);
    for pin in pins {
        let sub = Subscription {
            id: format!("spawn-{workspace}-{pin}"),
            identity: Identity::Pin(pin.clone()),
            scope: Scope::One(workspace.to_string()),
            filter: Filter::default(),
            sink: SinkKind::Hc,
            budget: Budget::default_530(),
            project: Some(project.to_string()),
            endpoint: None,
        };
        if let Err(e) = store.subscribe(Actor::local_process(), sub, workspace) {
            eprintln!("flywheel: cannot record wake subscription for {pin}: {e:?}");
        }
    }
}

/// The arrival subscription scope: the project's hosting label, never the
/// arriving pane's own session. The one dispatcher for the project hosts this
/// row and the plane resolves the bound block across sessions; a row scoped to
/// a session no dispatcher hosts is silently deaf (bd-cf5kb).
pub fn arrival_scope(hosting_label: &str) -> String {
    hosting_label.to_string()
}

/// A dispatcher for the PROJECT, regardless of which workspace key its state
/// record uses. The live host may key its record by a session id while callers
/// read by label; a project match is the honest liveness answer.
pub fn dispatcher_token_for_project(state_dir: &Path, project: &str) -> &'static str {
    let dir = state_dir.join("doorbell");
    let Ok(entries) = fs::read_dir(&dir) else {
        return "absent";
    };
    let mut down = false;
    for entry in entries.flatten() {
        let Ok(raw) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(state) = serde_json::from_str::<DoorbellState>(&raw) else {
            continue;
        };
        if state
            .project
            .as_deref()
            .is_none_or(|stored| project_key(stored) != project_key(project))
        {
            continue;
        }
        if state.pid.is_some_and(pid_alive) {
            return "up";
        }
        if state.pid.is_some() {
            down = true;
        }
    }
    if down { "down" } else { "absent" }
}

/// Arrival registration (bd-kj2z): `arrive` records one operator row for
/// the arriving pin so zero-fleet sessions get woken with no babysitting —
/// the daemon auto-hosts the named pair within 60s. Idempotent per
/// (workspace, pin) — re-arriving refreshes the same row. Best-effort and
/// never fatal to the session door. Stale pins age out via the daemon
/// reaper; `kill` never touches cli rows (no panes to tie them to).
pub fn register_arrival_subscription(state_dir: &Path, project: &str, workspace: &str, pin: &str) {
    use doorbell_rt::subscribe::{
        Actor, Budget, Filter, Identity, Scope, SinkKind, Subscription, SubscriptionStore,
    };
    let mut store = SubscriptionStore::open(state_dir);
    let sub = Subscription {
        id: format!("cli-{workspace}-{pin}"),
        identity: Identity::Pin(pin.to_string()),
        scope: Scope::One(workspace.to_string()),
        filter: Filter::default(),
        sink: SinkKind::Hc,
        budget: Budget::default_530(),
        project: Some(project.to_string()),
        endpoint: None,
    };
    if let Err(e) = store.subscribe(Actor::local_process(), sub, workspace) {
        eprintln!("flywheel: cannot record arrival wake subscription for {pin}: {e:?}");
    }
}

/// bd-cf5kb: the arrival row is scoped to the project's hosting label, never
/// the arriving pane's own session. The one dispatcher hosts it and the plane
/// resolves the bound block across sessions.
#[test]
fn arrival_scope_is_the_hosting_label() {
    assert_eq!(arrival_scope("flywheel-flywheel"), "flywheel-flywheel");
    assert_ne!(
        arrival_scope("flywheel-flywheel"),
        "adr-21-22-review",
        "a session-scoped row is hosted by nobody"
    );
}

/// bd-cf5kb: a dispatcher record keyed by any workspace/session still answers
/// for its project, so arrive does not report absent while one runs.
#[test]
fn dispatcher_token_for_project_scans_session_keyed_records() {
    let dir = std::env::temp_dir().join(format!("dbll-proj-token-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("doorbell")).unwrap();
    write_state(
        &state_file(&dir, "session:01a1d257"),
        &DoorbellState {
            pid: Some(std::process::id()),
            project: Some("flywheel".to_string()),
            generation: None,
        },
    )
    .unwrap();
    assert_eq!(
        dispatcher_token_for_project(&dir, "flywheel"),
        "up",
        "a session-keyed record for the project is a live dispatcher"
    );
    assert_eq!(dispatcher_token_for_project(&dir, "other"), "absent");
    let _ = std::fs::remove_dir_all(&dir);
}

/// bd-kj2z: arrival rows are idempotent per (workspace, pin) and carry
/// the project for auto-host; re-arriving refreshes the same row,
/// never a second one.
#[test]
fn arrival_subscription_is_idempotent_and_names_project() {
    use doorbell_rt::subscribe::*;
    let dir = std::env::temp_dir().join(format!("dbll-arrive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    register_arrival_subscription(&dir, "proj", "wA", "P");
    register_arrival_subscription(&dir, "proj", "wA", "P");
    let store = SubscriptionStore::open(&dir);
    let rows = store.list();
    assert_eq!(rows.len(), 1, "re-arrive refreshes, never duplicates");
    assert_eq!(rows[0].id, "cli-wA-P");
    assert_eq!(rows[0].project.as_deref(), Some("proj"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Cron doorbell sink (bd-asr2.16, D7, flag-gated): on tick completion,
/// journal a Fact row and queue a pending wake. Digest-visible with zero
/// swarm (the embedded Brain ticks drains on sweep); the emit/deliver
/// binding for direct human push lands in bd-asr2.17. Testable core
/// ([`cron_tick_wake_in`]) takes explicit dirs.
pub fn cron_tick_wake(project: &str, cron: &str, tick: &str, outcome: &str) {
    if !crate::config::Config::load()
        .ok()
        .map(|c| c.doorbell_cron_sink())
        .unwrap_or(false)
    {
        return;
    }
    let summary = format!("cron {cron} tick {tick} {outcome}");
    cron_tick_wake_in(&crate::config::state_dir(), project, &summary);
}

pub fn cron_tick_wake_in(state_dir: &Path, project: &str, summary: &str) {
    let msg = crate::workspace::Msg::Fact {
        summary: summary.to_string(),
    };
    journal_append_workspace(
        state_dir,
        project,
        &msg,
        &[],
        serde_json::json!({ "stage": "cron_tick", "summary": summary, "workspace": project, "corr": None::<String> }),
        None,
    );
    if let Err(e) = crate::append_pending_fact(state_dir, project, summary) {
        eprintln!("flywheel: cron doorbell sink: pending queue failed: {e:#}");
    }
}

/// Tokened service emit (bd-asr2.17, D7): pure authorize step for
/// POST /api/v1/emit. Token compared as hex sha256 (constant-length
/// compare); `to` must match the service channel scope (`*` = any).
/// Revocation = deleting the service entry (then UnknownService).
#[derive(Debug, PartialEq, Eq)]
pub enum EmitDeny {
    UnknownService,
    BadToken,
    ScopeDenied,
}

pub fn authorize_emit(
    services: &std::collections::HashMap<String, crate::config::ServiceEmit>,
    service: &str,
    token: &str,
    to: &str,
) -> Result<u32, EmitDeny> {
    use sha2::{Digest, Sha256};
    let svc = services.get(service).ok_or(EmitDeny::UnknownService)?;
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    let hex = format!("{:x}", h.finalize());
    if hex.len() != svc.token_sha256.len()
        || !hex
            .bytes()
            .zip(svc.token_sha256.bytes())
            .fold(0u8, |a, (x, y)| a | (x ^ y))
            .eq(&0)
    {
        return Err(EmitDeny::BadToken);
    }
    if !svc.channels.iter().any(|c| c == "*" || c == to) {
        return Err(EmitDeny::ScopeDenied);
    }
    Ok(svc.rate_per_min.max(1))
}

/// Journal + queue the admitted emit as a Fact row (stage `emit`).
pub fn service_emit_wake_in(state_dir: &Path, project: &str, service: &str, to: &str) {
    let summary = format!("emit {service} -> {to}");
    let msg = crate::workspace::Msg::Fact {
        summary: summary.clone(),
    };
    journal_append_workspace(
        state_dir,
        project,
        &msg,
        &[],
        serde_json::json!({ "stage": "emit", "service": service, "to": to, "workspace": project, "corr": None::<String> }),
        None,
    );
    if let Err(e) = crate::append_pending_fact(state_dir, project, &summary) {
        eprintln!("flywheel: service emit: pending queue failed: {e:#}");
    }
}

/// Operator console inject (D8, bd-woha): journal a Fact row (stage
/// `inject`) into the named workspace scope plus queue one pending wake —
/// digest-visible with zero swarm. Same-second ratchet (identical pin+line
/// within one unix second refuses) and a persisted per-pin 5/30/3 rolling
/// budget (the CLI is one-shot; RAM cannot hold the window). The console
/// IS the operator (local loopback invocation), so no separate token.
#[derive(Debug, PartialEq, Eq)]
pub enum InjectDeny {
    Ratchet,
    Budget,
}

fn inject_budget_path(state_dir: &Path, project: &str) -> PathBuf {
    state_dir.join(format!(
        "inject-budget-{}.json",
        crate::state::state_key(project)
    ))
}

/// The recipient's toron pull cursor, as answered by `toron inbox cursor --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullCursor {
    pub cursor_us: i64,
    pub cursor_ids: Vec<String>,
}

/// The mail a deferred wake refers to. `created_us` is the send-time clock
/// reading (at or after the rumor's own time); `id` is the rumor id reported by
/// `toron mail send --json` as `deliveries[].payload.event_id`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeferredMailRef {
    pub created_us: Option<i64>,
    pub id: String,
}

impl DeferredMailRef {
    pub fn from_row(row: &serde_json::Value) -> Self {
        Self {
            created_us: row
                .get("created_us")
                .and_then(serde_json::Value::as_i64)
                .or_else(|| {
                    row.get("wm")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|w| i64::try_from(w).ok())
                }),
            id: row
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "created_us": self.created_us, "id": self.id })
    }
}

/// bd-doorbell-deferred-highwater-1yzgl: a deferred mail is consumed only when
/// the recipient's PULL cursor passed it. The doorbell's own fetch high-water
/// is not a read. An unanswered cursor, no reference, or an empty id in the
/// cursor's own second all fail toward delivery.
pub fn deferred_mail_consumed(cursor: Option<&PullCursor>, mail: &DeferredMailRef) -> bool {
    let (Some(cursor), Some(created_us)) = (cursor, mail.created_us) else {
        return false;
    };
    created_us < cursor.cursor_us
        || (created_us == cursor.cursor_us
            && !mail.id.is_empty()
            && cursor.cursor_ids.iter().any(|id| id == &mail.id))
}

/// A refused wake waiting for a live dispatcher. Keyed by PROJECT: the CLI
/// cannot know the dispatcher's plane session id, and a workspace key is what
/// made the deferral invisible to the host. The host that owns the pin takes
/// it; every other dispatcher leaves it alone.
fn deferred_wakes_path(state_dir: &Path, project: &str) -> PathBuf {
    state_dir.join(format!(
        "doorbell-deferred-{}.jsonl",
        crate::state::state_key(project)
    ))
}

/// The line the dispatcher types for a deferred crew wake. It must be a mail
/// wake, never routine chatter: the fold drops a non-urgent, non-mail prompt
/// line (bd-346jl), so any other text would be silently swallowed at the
/// drain.
pub fn deferred_wake_line_for(project: &str, pin: &str) -> String {
    doorbell_core::doorbell_line_for(
        doorbell_core::EventClass::PlanePMail,
        "toron next",
        project,
        pin,
    )
}

#[cfg(test)]
pub fn deferred_wake_line() -> String {
    deferred_wake_line_for("", "")
}

/// Hand one refused wake to the live dispatcher. The host folds it as
/// `PromptRefused`: a working pin queues it, and the next at-prompt status
/// rings it. Written under the journal's cross-process lock, and the file is
/// opened INSIDE the lock, so an append can never land between a drain's read
/// and its rewrite.
#[cfg(test)]
pub fn append_deferred_wake(
    state_dir: &Path,
    project: &str,
    pin: &str,
    line: &str,
) -> std::io::Result<()> {
    append_deferred_wake_with_wm(state_dir, project, pin, line, None, None)
}

/// Legacy scalar-watermark handoff, kept for tests of the old shape.
#[cfg(test)]
pub fn append_deferred_wake_with_wm(
    state_dir: &Path,
    project: &str,
    pin: &str,
    line: &str,
    wm: Option<u64>,
    verb: Option<&str>,
) -> std::io::Result<()> {
    let path = deferred_wakes_path(state_dir, project);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut row =
        serde_json::json!({ "pin": pin, "line": line, "wm": wm, "verb": verb }).to_string();
    row.push('\n');
    let store = doorbell_rt::FileStore::new(state_dir);
    store.with_file_lock(&path, |_| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        f.write_all(row.as_bytes())?;
        f.flush()
    })?
}

/// bd-doorbell-deferred-highwater-1yzgl: the mail reference goes into the
/// handoff at send time and survives every round trip. No clock is read here.
pub fn append_deferred_wake_with_mail(
    state_dir: &Path,
    project: &str,
    pin: &str,
    line: &str,
    mail: &DeferredMailRef,
    verb: Option<&str>,
) -> std::io::Result<()> {
    let path = deferred_wakes_path(state_dir, project);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut row = serde_json::json!({
        "pin": pin,
        "line": line,
        "created_us": mail.created_us,
        "id": mail.id,
        "verb": verb,
    })
    .to_string();
    row.push('\n');
    let store = doorbell_rt::FileStore::new(state_dir);
    store.with_file_lock(&path, |_| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        f.write_all(row.as_bytes())?;
        f.flush()
    })?
}

/// Journaled handoff rows that never rang: the dispatcher took (and journaled)
/// a wake, but no later row drained or prompted that pin. The per-pin queue is
/// memory-only, so a restart between the take and the idle status loses it
/// unless boot re-derives it here. One query for the host's boot refold and
/// the captain watch (bd-pbng7).
pub fn unrung_deferrals(
    state_dir: &Path,
    workspaces: impl IntoIterator<Item = String>,
) -> Vec<(String, String)> {
    unrung_deferrals_after(state_dir, workspaces, &|_pin| None)
        .into_iter()
        .map(|(pin, line, _mail)| (pin, line))
        .collect()
}

/// bd-doorbell-deferred-highwater-1yzgl: boot refold and the captain watch
/// drop a journaled handoff only when the recipient's PULL cursor passed the
/// mail it names. An unanswered cursor fails toward delivery.
pub fn unrung_deferrals_after(
    state_dir: &Path,
    workspaces: impl IntoIterator<Item = String>,
    cursor: &dyn Fn(&str) -> Option<PullCursor>,
) -> Vec<(String, String, DeferredMailRef)> {
    let wanted: std::collections::BTreeSet<String> = workspaces.into_iter().collect();
    let mut pending: std::collections::BTreeMap<String, (String, DeferredMailRef)> =
        std::collections::BTreeMap::new();
    for (ws, row) in journal_read_workspaces(state_dir, &wanted) {
        let executed = row.get("executed");
        let handoff = executed
            .and_then(|e| e.get("stage"))
            .and_then(|s| s.as_str())
            == Some("handoff");
        if handoff
            && let Some(m) = row.get("msg").and_then(|m| m.get("PromptRefused"))
            && let (Some(pin), Some(line)) = (
                m.get("pin").and_then(|p| p.as_str()),
                m.get("line").and_then(|l| l.as_str()),
            )
        {
            let mail = executed.map(DeferredMailRef::from_row).unwrap_or_default();
            let answer = cursor(pin);
            if deferred_mail_consumed(answer.as_ref(), &mail) {
                journal_already_pulled(state_dir, &ws, pin);
                pending.remove(pin);
                continue;
            }
            pending.insert(pin.to_string(), (line.to_string(), mail));
        }
        for action in row
            .get("actions")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(audit) = action.get("Audit")
                && audit.get("kind").and_then(|k| k.as_str()) == Some("drained")
                && let Some(pin) = audit.get("pin").and_then(|p| p.as_str())
            {
                pending.remove(pin);
            }
            if let Some(pin) = action
                .get("Prompt")
                .and_then(|p| p.get("pin"))
                .and_then(|p| p.as_str())
            {
                pending.remove(pin);
            }
        }
    }
    pending
        .into_iter()
        .map(|(pin, (line, mail))| (pin, line, mail))
        .collect()
}

/// Pending deferrals still in the handoff file, without taking them: the wakes
/// the dispatcher has not journaled yet. [`unrung_deferrals`] covers the taken
/// ones, so a watch that wants "holding a wake that never rang" reads both.
pub fn pending_deferred_wakes(state_dir: &Path, project: &str) -> Vec<(String, String)> {
    let path = deferred_wakes_path(state_dir, project);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|row| serde_json::from_str::<serde_json::Value>(row.trim()).ok())
        .filter_map(|v| {
            Some((
                v.get("pin")?.as_str()?.to_string(),
                v.get("line")?.as_str()?.to_string(),
            ))
        })
        .collect()
}

/// Take the wakes this host hosts, leaving the rest for the dispatcher that
/// owns those pins (a project can run one dispatcher per plane session, and a
/// host that takes a foreign pin's wake queues it for a pane it never
/// prompts). The taken set moves to `<handoff>.draining` and is removed only
/// by [`commit_deferred_wakes`], after the host has journaled it: a crash in
/// between re-takes the same wakes instead of dropping them.
#[cfg(test)]
pub fn take_deferred_wakes(
    state_dir: &Path,
    project: &str,
    hosted: &std::collections::BTreeSet<String>,
) -> Vec<(String, String, Option<String>)> {
    take_deferred_wakes_after(state_dir, project, hosted, &|_pin| None)
        .into_iter()
        .map(|(pin, line, event_id, _mail, _verb)| (pin, line, event_id))
        .collect()
}

/// A dropped ring leaves a durable audit row so a reader can tell "already
/// pulled" from "never queued" (bd-fwt8r).
fn journal_already_pulled(state_dir: &Path, project: &str, pin: &str) {
    let path = state_dir.join(format!(
        "doorbell-already-pulled-{}.jsonl",
        crate::state::state_key(project)
    ));
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut row = serde_json::json!({
        "kind": "already-pulled",
        "project": project,
        "pin": pin,
        "at_unix": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    })
    .to_string();
    row.push('\n');
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(row.as_bytes());
    }
}

/// One taken handoff: the pin, the wake line, its event id and the mail
/// reference that must survive the draining rewrite and the journal.
type TakenWake = (
    String,
    String,
    Option<String>,
    DeferredMailRef,
    Option<String>,
);

/// bd-doorbell-deferred-highwater-1yzgl: at ring time, drop a deferral only
/// when the recipient's PULL cursor passed the mail it names. The mail
/// reference travels with the row through `<handoff>.draining`.
pub fn take_deferred_wakes_after(
    state_dir: &Path,
    project: &str,
    hosted: &std::collections::BTreeSet<String>,
    cursor: &dyn Fn(&str) -> Option<PullCursor>,
) -> Vec<TakenWake> {
    let path = deferred_wakes_path(state_dir, project);
    let draining = path.with_extension("draining");
    let store = doorbell_rt::FileStore::new(state_dir);
    let taken = store.with_file_lock(&path, |_| -> std::io::Result<Vec<TakenWake>> {
        let mut all: Vec<TakenWake> = Vec::new();
        for source in [&draining, &path] {
            let Ok(raw) = fs::read_to_string(source) else {
                continue;
            };
            for row in raw.lines() {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(row.trim()) else {
                    continue;
                };
                if let (Some(pin), Some(line)) = (
                    v.get("pin").and_then(|p| p.as_str()),
                    v.get("line").and_then(|l| l.as_str()),
                ) {
                    let mail = DeferredMailRef::from_row(&v);
                    // bd-gkuf1: the handoff row carries the mail id as `id`
                    // (append writes no `event_id`); without this fallback every
                    // deferral loses its identity and the expiry dedupe can
                    // never match it. One crew done, one ring.
                    let event_id = v
                        .get("event_id")
                        .and_then(|e| e.as_str())
                        .or_else(|| {
                            v.get("id")
                                .and_then(|e| e.as_str())
                                .filter(|id| !id.is_empty())
                        })
                        .map(str::to_string);
                    let verb = v.get("verb").and_then(|e| e.as_str()).map(str::to_string);
                    let answer = cursor(pin);
                    if deferred_mail_consumed(answer.as_ref(), &mail) {
                        journal_already_pulled(state_dir, project, pin);
                        continue;
                    }
                    all.push((pin.to_string(), line.to_string(), event_id, mail, verb));
                }
            }
            let _ = fs::remove_file(source);
        }
        let (mine, rest): (Vec<_>, Vec<_>) = all
            .into_iter()
            .partition(|(pin, _, _, _, _)| hosted.contains(pin));
        let encode = |w: &TakenWake| {
            let (pin, line, event_id, mail, verb) = w;
            let mut row = mail.to_json();
            let obj = row.as_object_mut().expect("mail ref is an object");
            obj.insert("pin".into(), serde_json::json!(pin));
            obj.insert("line".into(), serde_json::json!(line));
            obj.insert("event_id".into(), serde_json::json!(event_id));
            obj.insert("verb".into(), serde_json::json!(verb));
            row.to_string()
        };
        if !rest.is_empty() {
            let mut body = String::new();
            for w in &rest {
                body.push_str(&encode(w));
                body.push('\n');
            }
            fs::write(&path, body)?;
        }
        if mine.is_empty() {
            return Ok(Vec::new());
        }
        let mut body = String::new();
        for w in &mine {
            body.push_str(&encode(w));
            body.push('\n');
        }
        fs::write(&draining, body)?;
        Ok(mine)
    });
    match taken {
        Ok(Ok(entries)) => entries,
        Ok(Err(e)) | Err(e) => {
            eprintln!("flywheel: deferred wake handoff not drained (retried next sweep): {e}");
            Vec::new()
        }
    }
}

/// Journal one taken wake with the actions its fold produced, BEFORE
/// [`commit_deferred_wakes`] removes it: the row is the durable record, and
/// replaying it reproduces the same audit the live run recorded.
#[cfg(test)]
pub fn journal_deferred_wake(
    state_dir: &Path,
    workspace: &str,
    pin: &str,
    line: &str,
    cmds: &[crate::workspace::Cmd],
) -> std::io::Result<()> {
    journal_deferred_wake_with_wm(state_dir, workspace, pin, line, cmds, None)
}

/// Legacy scalar-watermark journal shape, kept for tests of the old shape.
#[cfg(test)]
pub fn journal_deferred_wake_with_wm(
    state_dir: &Path,
    workspace: &str,
    pin: &str,
    line: &str,
    cmds: &[crate::workspace::Cmd],
    wm: Option<u64>,
) -> std::io::Result<()> {
    let event_id = cmds.iter().find_map(|c| match c {
        crate::workspace::Cmd::Prompt { event_id, .. } => event_id.clone(),
        _ => None,
    });
    let msg = crate::workspace::Msg::PromptRefused {
        pin: pin.to_string(),
        line: line.to_string(),
        event_id: event_id.clone(),
    };
    doorbell_rt::FileStore::new(state_dir)
        .append_journal(
            workspace,
            &serde_json::to_value(&msg).unwrap_or(serde_json::Value::Null),
            &serde_json::to_value(cmds).unwrap_or(serde_json::Value::Null),
            serde_json::json!({ "stage": "handoff", "pin": pin, "wm": wm, "event_id": event_id }),
            std::slice::from_ref(&pin.to_string()),
        )
        .map_err(|e| std::io::Error::other(format!("journal the deferred wake: {e}")))
}

/// bd-doorbell-deferred-highwater-1yzgl: journal the mail reference exactly as
/// it arrived in the handoff. No clock is read at take time.
pub fn journal_deferred_wake_mail(
    state_dir: &Path,
    workspace: &str,
    pin: &str,
    line: &str,
    cmds: &[crate::workspace::Cmd],
    mail: &DeferredMailRef,
) -> std::io::Result<()> {
    let event_id = cmds.iter().find_map(|c| match c {
        crate::workspace::Cmd::Prompt { event_id, .. } => event_id.clone(),
        _ => None,
    });
    let msg = crate::workspace::Msg::PromptRefused {
        pin: pin.to_string(),
        line: line.to_string(),
        event_id: event_id.clone(),
    };
    let mut executed = mail.to_json();
    let obj = executed.as_object_mut().expect("mail ref is an object");
    obj.insert("stage".into(), serde_json::json!("handoff"));
    obj.insert("pin".into(), serde_json::json!(pin));
    obj.insert("event_id".into(), serde_json::json!(event_id));
    doorbell_rt::FileStore::new(state_dir)
        .append_journal(
            workspace,
            &serde_json::to_value(&msg).unwrap_or(serde_json::Value::Null),
            &serde_json::to_value(cmds).unwrap_or(serde_json::Value::Null),
            executed,
            std::slice::from_ref(&pin.to_string()),
        )
        .map_err(|e| std::io::Error::other(format!("journal the deferred wake: {e}")))
}

/// Drop the taken set once every row is journaled.
pub fn commit_deferred_wakes(state_dir: &Path, project: &str) {
    let draining = deferred_wakes_path(state_dir, project).with_extension("draining");
    let store = doorbell_rt::FileStore::new(state_dir);
    let _ = store.with_file_lock(&draining, |_| {
        let _ = fs::remove_file(&draining);
    });
}

const HOST_LOG_CAP_BYTES: u64 = 8 * 1024 * 1024;

fn rotate_host_log(log: &Path, cap_bytes: u64) {
    if std::fs::metadata(log).is_ok_and(|m| m.len() > cap_bytes) {
        let mut old = log.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(log, old);
    }
}

pub fn inject_wake_in(
    state_dir: &Path,
    project: &str,
    workspace: &str,
    pin: &str,
    line: &str,
    now_unix: u64,
) -> Result<String, InjectDeny> {
    let journal_path = doorbell_rt::FileStore::new(state_dir).journal_file(workspace);
    let journal_tail =
        crate::state::read_tail_lines(&journal_path, 32, 256 * 1024).unwrap_or_default();
    {
        for row in journal_tail.iter().rev().take(32) {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(row) else {
                break;
            };
            let msg = v.get("msg");
            let summary = msg
                .and_then(|m| {
                    m.get("summary")
                        .or_else(|| m.get("Fact").and_then(|f| f.get("summary")))
                })
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let same_pin = summary.contains(pin) && summary.contains(line);
            let same_sec = v
                .get("executed")
                .and_then(|e| e.get("inject_ts"))
                .and_then(|t| t.as_u64())
                .is_some_and(|t| t == now_unix);
            if same_pin && same_sec {
                return Err(InjectDeny::Ratchet);
            }
        }
    }
    let budget_path = inject_budget_path(state_dir, project);
    let summary = format!("inject {pin}: {line}");
    let msg = crate::workspace::Msg::Fact {
        summary: summary.clone(),
    };
    let mut denied = false;
    crate::state::update_locked(
        &budget_path,
        |budgets: &mut std::collections::BTreeMap<String, Vec<u64>>| {
            let stamps = budgets.entry(pin.to_string()).or_default();
            stamps.retain(|t| now_unix.saturating_sub(*t) < 1800);
            if stamps.len() >= 3 {
                denied = true;
                return;
            }
            journal_append_workspace(
                state_dir,
                workspace,
                &msg,
                &[],
                serde_json::json!({
                    "stage": "inject",
                    "pin": pin,
                    "workspace": workspace,
                    "project": project,
                    "inject_ts": now_unix,
                }),
                Some(&[pin.to_string()]),
            );
            stamps.push(now_unix);
        },
    )
    .map_err(|_| InjectDeny::Budget)?;
    if denied {
        return Err(InjectDeny::Budget);
    }
    let _ = crate::append_pending_fact(state_dir, project, &summary);
    Ok(summary)
}

/// Wait on a detached child so the OS can reap it. Dropping a `Child` does not
/// reap it on Unix; a long-lived supervisor would otherwise keep one
/// `<defunct>` entry per respawned host until the supervisor itself exits.
fn reap_detached(workspace: &str, mut child: std::process::Child) {
    let _ = std::thread::Builder::new()
        .name(format!("doorbell-reap-{workspace}"))
        .spawn(move || {
            let _ = child.wait();
        });
}

pub(crate) fn spawn_child_in(
    exe: &Path,
    state_dir: &Path,
    project: &str,
    workspace: &str,
    cwd: &Path,
) -> Result<()> {
    let child = spawn_child_handle(
        exe,
        state_dir,
        project,
        workspace,
        cwd,
        &std::collections::BTreeMap::new(),
    )?;
    reap_detached(workspace, child);
    Ok(())
}

/// Start the detached `__doorbell` child in `cwd` and record its state. The
/// caller owns the `Child` and must wait on it.
pub(crate) fn spawn_child_handle(
    exe: &Path,
    state_dir: &Path,
    project: &str,
    workspace: &str,
    cwd: &Path,
    env: &std::collections::BTreeMap<String, String>,
) -> Result<std::process::Child> {
    let state_path = state_file(state_dir, workspace);
    let project = canonical_project(project);
    let mut cmd = Command::new(exe);
    if !env.is_empty() {
        for (name, _) in std::env::vars() {
            if owner_env_allowed(&name) && !env.contains_key(&name) {
                cmd.env_remove(name);
            }
        }
        cmd.envs(env);
    }
    cmd.args([
        "__doorbell",
        "--project",
        &project,
        "--workspace",
        workspace,
    ]);
    cmd.current_dir(cwd);
    cmd.stdin(Stdio::null());
    // Keep the host's own diagnostics. `Stdio::null()` made a wedged or
    // crash-looping host invisible (the reason had to be reconstructed from
    // journals). One append log per workspace, beside the state record.
    let log_dir = state_path.parent().map(std::path::Path::to_path_buf);
    let mut attached = false;
    if let Some(dir) = &log_dir {
        rotate_host_log(
            &dir.join(format!("{workspace}.out.log")),
            HOST_LOG_CAP_BYTES,
        );
        rotate_host_log(
            &dir.join(format!("{workspace}.err.log")),
            HOST_LOG_CAP_BYTES,
        );
    }
    if let Some(dir) = log_dir
        && std::fs::create_dir_all(&dir).is_ok()
        && let (Ok(out), Ok(err)) = (
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(format!("{workspace}.out.log"))),
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(format!("{workspace}.err.log"))),
        )
    {
        cmd.stdout(Stdio::from(out));
        cmd.stderr(Stdio::from(err));
        attached = true;
    }
    if !attached {
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("spawn doorbell for {workspace}"))?;
    let pid = child.id();
    let generation = WatcherGen::capture(exe, unix_now());
    write_state(
        &state_path,
        &DoorbellState {
            pid: Some(pid),
            project: Some(project.to_string()),
            generation,
        },
    )?;
    Ok(child)
}

/// One dispatcher per project: starting one for `workspace` retires every
/// other workspace's dispatcher recorded for the same project (a respawn
/// moves a project to a new session, and the old dispatcher would keep
/// typing into, or failing against, the dead one). Returns the workspaces
/// retired. Called by spawn only: other callers ensure the live workspace.
pub(crate) fn retire_other_workspaces(
    state_dir: &Path,
    project: &str,
    workspace: &str,
) -> Vec<String> {
    let mut retired = Vec::new();
    let Ok(entries) = fs::read_dir(state_dir.join("doorbell")) else {
        return retired;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(other) = name.strip_suffix(".state.json") else {
            continue;
        };
        if other == workspace {
            continue;
        }
        let Some(state) = read_state(state_dir, other) else {
            continue;
        };
        if state.project.as_deref() != Some(project) {
            continue;
        }
        if let Some(pid) = state.pid
            && pid_is_our_dispatcher(pid, other)
        {
            kill_pid(pid);
        }
        let path = state_file(state_dir, other);
        if let Ok(_lock) = lock_state(&path) {
            let _ = fs::remove_file(&path);
        }
        retired.push(other.to_string());
    }
    retired
}

/// Start or attach the detached `__doorbell` child. Never forks a second
/// live process for the same workspace lock — and never attaches to a
/// watcher whose generation predates `exe` (bd-stale-doorbell-wake-0fic):
/// a live pre-fix watcher is killed and replaced by a fresh child.
pub fn ensure_running(
    exe: &Path,
    state_dir: &Path,
    workspace: &str,
    project: &str,
) -> Result<LockAction> {
    let project_dir = Path::new(project.trim())
        .canonicalize()
        .ok()
        .filter(|dir| dir.is_dir() && project.contains('/'));
    let registry_key = crate::state::spawn_registry_key(project);
    let project = &canonical_project_in(state_dir, project);
    if let Some(dir) = &project_dir {
        let _ = claim_project_dir(state_dir, project, dir);
    }
    let child_cwd = project_dir
        .or_else(|| claimed_project_dir(state_dir, project))
        .filter(|dir| dir.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    if project_retired(state_dir, project) {
        return Err(anyhow::anyhow!(
            "doorbell: project {project} is retired — no dispatcher will be started"
        ));
    }
    if owner_enabled(state_dir) {
        write_owner_hint(
            state_dir,
            &registry_key,
            project,
            &child_cwd,
            &owner_child_env(std::env::vars()),
        )?;
        if owner_lease_live(state_dir, unix_now()) {
            write_owner_nudge(state_dir)?;
            return Ok(LockAction::Attach { pid: 0 });
        }
    }
    let _ = cleanup_legacy_sidecars(state_dir);
    let loaded = crate::config::Config::load().ok();
    let comms_on = match &loaded {
        Some(c) => crate::comms_send::enabled(c),
        None => toron_core::inbox::try_enabled_with(None).unwrap_or(true),
    };
    if comms_on {
        eprintln!(
            "flywheel doorbell: comms flag on — the local loop hosts the inbox wake (no deference to a daemon)"
        );
    }
    let cfg_url = loaded.and_then(|c| c.doorbell_url());
    if !comms_on
        && cfg_url.is_some()
        && let crate::daemon::DoorbellEnsure::Degraded { hint } =
            crate::daemon::ensure_doorbell_spawn()
    {
        eprintln!("flywheel doorbell: {hint}");
    }
    if !comms_on
        && matches!(
            resolve_host(
                state_dir,
                cfg_url,
                Some((project, workspace)),
                doorbell_rt::lease::unix_now(),
            ),
            DoorbellHost::Proxy { .. }
        )
    {
        eprintln!(
            "flywheel doorbell: daemon host alive — attached, local loop suppressed (deference)"
        );
        return Ok(LockAction::Attach { pid: 0 });
    }
    let state = read_state(state_dir, workspace);
    let action = inspect_state_generation(
        state.as_ref(),
        binary_identity(exe),
        binary_hash(exe),
        pid_alive,
    );
    match action {
        LockAction::Attach { .. } => Ok(action),
        LockAction::Superseded { pid } => {
            kill_pid(pid);
            let path = state_file(state_dir, workspace);
            if let Ok(_lock) = lock_state(&path) {
                let _ = fs::remove_file(&path);
            }
            spawn_child_in(exe, state_dir, project, workspace, &child_cwd)?;
            Ok(action)
        }
        LockAction::Start | LockAction::Reloaded { .. } => {
            if matches!(action, LockAction::Reloaded { .. }) {
                let path = state_file(state_dir, workspace);
                if let Ok(_lock) = lock_state(&path) {
                    let _ = fs::remove_file(&path);
                }
            }
            spawn_child_in(exe, state_dir, project, workspace, &child_cwd)?;
            Ok(action)
        }
    }
}

/// Host resolution (ADR-0012 D1/D9): explicit `[doorbell] url` whose
/// `/health` answers selects the daemon; otherwise a 200ms loopback probe
/// defers to a running daemon, else embedded in-process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoorbellHost {
    Embedded,
    Proxy { url: String },
}

/// `target` is `Some((project, workspace))` whenever the caller has one.
/// It is load-bearing, not decoration: deference SUPPRESSES the local loop,
/// so deferring on "a daemon answered" alone left any workspace the daemon
/// does not host with no writer and no rings — silently deaf. The probe is
/// now qualified by (a) the daemon actually hosting this workspace and
/// (b) this workspace's OWN lease, never a stranger's on another one.
/// `None` asserts neither and is for generic lifecycle verbs (status/stop)
/// that address the daemon itself rather than a workspace.
/// Which host runs the loop for `flywheel __doorbell`. With the comms flag on
/// the pane writer is the inbox host inside THIS process; a daemon host types
/// nothing, so "a healthy daemon hosts this workspace" must not defer the
/// loop to it (it left the workspace with no ringer: flywheel#22 gap S3).
/// Flag off: the resolver decides, as before.
/// Daemon `start` is the whole start only while that daemon still types.
/// Comms on, it types nothing, so the local loop (inbox writer and the
/// timer sweep) still arms beside it.
pub fn local_loop_after_proxy(proxied: bool, comms_on: bool) -> bool {
    !proxied || comms_on
}

pub fn host_for(comms_on: bool, resolve: impl FnOnce() -> DoorbellHost) -> DoorbellHost {
    if comms_on {
        DoorbellHost::Embedded
    } else {
        resolve()
    }
}

pub fn resolve_host(
    state_dir: &Path,
    cfg_url: Option<String>,
    target: Option<(&str, &str)>,
    now: u64,
) -> DoorbellHost {
    use doorbell_rt::lease::{deference_decision, live_leases};
    let probe = target.and_then(|(_, ws)| {
        live_leases(state_dir, now)
            .into_iter()
            .find(|(w, _)| w == ws)
            .map(|(_, lease)| lease)
    });
    let resolve_at = |url: &str, configured: bool| -> DoorbellHost {
        let (health, health_err) = match daemon_health_probe(url) {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e)),
        };
        let hosts_target = match (&health, target) {
            (Some(v), Some((p, w))) => daemon_hosts(v, p, w),
            (Some(_), None) => true,
            (None, _) => false,
        };
        if let (Some(v), Some((p, w))) = (&health, target)
            && !daemon_hosts(v, p, w)
        {
            let mode = v.get("mode").and_then(|m| m.as_str()).unwrap_or("unknown");
            eprintln!(
                "flywheel doorbell: daemon {url} is alive (mode={mode}) but does not host {p}/{w} — not deferring; running the local loop (arm it: doorbell start --host {p}/{w})"
            );
        }
        match deference_decision(probe.as_ref(), hosts_target, now) {
            doorbell_rt::lease::Deference::DeferToDaemon => DoorbellHost::Proxy {
                url: url.to_string(),
            },
            doorbell_rt::lease::Deference::TakeLease => {
                if configured && health.is_none() {
                    let cause = health_err.map_or("unknown", |e| e.reason());
                    let remediation = match health_err {
                        Some(HealthProbeFailure::NotListening) | None => {
                            "remediation: doorbell start | doorbell install | flywheel daemon start"
                        }
                        Some(_) => "no restart needed; re-probe, or check the daemon's version",
                    };
                    eprintln!(
                        "flywheel doorbell: WARNING configured daemon {url} health probe failed: \
                         {cause} — {remediation} — embedded degraded mode"
                    );
                }
                DoorbellHost::Embedded
            }
            doorbell_rt::lease::Deference::RefuseDoubleRun => {
                eprintln!(
                    "flywheel doorbell: live lease held by another writer — refusing second loop (see doorbell/owner-*.json)"
                );
                DoorbellHost::Embedded
            }
        }
    };
    if let Some(url) = cfg_url {
        return resolve_at(&url, true);
    }
    // No configured daemon to probe: the standalone :18980 doorbell is
    // retired and toron :18080 serves mail, not doorbell health, so there is
    // no default daemon host. Decide from the live lease alone, exactly as a
    // failed probe does.
    match deference_decision(probe.as_ref(), false, now) {
        // Unreachable: no daemon was probed, so nothing is healthy.
        doorbell_rt::lease::Deference::DeferToDaemon | doorbell_rt::lease::Deference::TakeLease => {
            DoorbellHost::Embedded
        }
        doorbell_rt::lease::Deference::RefuseDoubleRun => {
            eprintln!(
                "flywheel doorbell: live lease held by another writer — refusing second loop (see doorbell/owner-*.json)"
            );
            DoorbellHost::Embedded
        }
    }
}

/// Is the daemon at `url` hosting `project/workspace`? `hosted` is the
/// `/health` list of `project/workspace` pairs the daemon writes for.
fn daemon_hosts(v: &serde_json::Value, project: &str, workspace: &str) -> bool {
    let target = format!("{project}/{workspace}");
    v.get("hosted")
        .and_then(|h| h.as_array())
        .is_some_and(|a| a.iter().any(|e| e.as_str() == Some(target.as_str())))
}

/// 200ms loopback probe: `/health` answers with our protocol.
pub fn daemon_healthy(url: &str) -> bool {
    daemon_health_json(url).is_some()
}

/// The parsed `/health` body, or `None` when nothing doorbell-shaped
/// answers. Parsed (not substring-matched) so callers can ask WHAT the
/// daemon hosts — "answers" and "does our work" are different questions.
/// bd-2zqk: why the health probe came back empty. Every arm used to collapse
/// into a single `None`, which the caller reported as "unreachable" — so a
/// healthy daemon under load, a drifted payload, and a protocol bump were all
/// reported as "the daemon is not there", with a remediation that says to start
/// a daemon which is already running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthProbeFailure {
    /// The URL had no host:port we could dial.
    UnparseableUrl,
    /// Nothing accepted the connection.
    NotListening,
    /// Accepted, then went quiet past the read budget.
    ReadTimedOut,
    /// Answered, but not with the JSON we asked for.
    BadPayload,
    /// Answered with valid JSON that is not doorbell.v1.
    ProtocolMismatch,
}

impl HealthProbeFailure {
    /// The operator-facing reason. Never say "unreachable" for a daemon that
    /// answered — that sends them to start a second daemon.
    pub fn reason(self) -> &'static str {
        match self {
            Self::UnparseableUrl => "the configured url has no dialable host:port",
            Self::NotListening => "nothing is listening on that address",
            Self::ReadTimedOut => {
                "the daemon accepted the connection but did not answer /health within the budget \
                 (it is busy; this is NOT a dead daemon — re-probe, do not start a second one)"
            }
            Self::BadPayload => "the daemon answered /health with a non-JSON body",
            Self::ProtocolMismatch => {
                "the daemon answered but is not doorbell.v1 — a version mismatch, not an \
                 unreachable daemon"
            }
        }
    }
}

/// bd-2zqk: probe budgets.
///
/// The old 200ms connect / 500ms read looked generous and was not. MEASURED on
/// the live daemon at `doorbell serve --port 18980`: /health returns a ~1.4KB
/// JSON body with latency min 0.4ms, median 1.0ms, and a **506ms tail** — the
/// tail sits right on the old 500ms read budget. Over 12 probes the old budgets
/// reported **4 of 12 healthy daemons as "unreachable"** (a 33% false-negative
/// rate, which also pushed the session into `embedded degraded mode` and printed
/// a remediation to start a daemon that was already running). At 1s/2s the same
/// 12 probes were 12/12 clean. The daemon is busy sweeping, so the tail is real
/// and the budget has to clear it.
const HEALTH_CONNECT_TIMEOUT_MS: u64 = 1_000;
const HEALTH_READ_TIMEOUT_MS: u64 = 2_000;

/// Probe the daemon's `/health`, distinguishing every failure mode.
pub fn daemon_health_probe(url: &str) -> Result<serde_json::Value, HealthProbeFailure> {
    let health_url = format!("{url}/health");
    let addr = health_url
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
        .to_string();
    let sock = addr
        .parse::<std::net::SocketAddr>()
        .or_else(|_| format!("{addr}:80").parse::<std::net::SocketAddr>())
        .map_err(|_| HealthProbeFailure::UnparseableUrl)?;
    let mut stream = std::net::TcpStream::connect_timeout(
        &sock,
        std::time::Duration::from_millis(HEALTH_CONNECT_TIMEOUT_MS),
    )
    .map_err(|_| HealthProbeFailure::NotListening)?;
    use std::io::{Read, Write};
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(
        HEALTH_READ_TIMEOUT_MS,
    )));
    write!(
        stream,
        "GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
    )
    .map_err(|_| HealthProbeFailure::NotListening)?;
    let mut raw = String::new();
    stream
        .read_to_string(&mut raw)
        .map_err(|_| HealthProbeFailure::ReadTimedOut)?;
    let payload = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or(&raw);
    let v: serde_json::Value =
        serde_json::from_str(payload).map_err(|_| HealthProbeFailure::BadPayload)?;
    if v.get("protocol").and_then(|p| p.as_str()) != Some("doorbell.v1") {
        return Err(HealthProbeFailure::ProtocolMismatch);
    }
    Ok(v)
}

fn daemon_health_json(url: &str) -> Option<serde_json::Value> {
    daemon_health_probe(url).ok()
}
/// Fan-out: given classified rings and pane status, produce (pin, line)
/// pairs that should be prompted now. Working pins are skipped (queued
/// by the caller). Plane-P reference implementation — the live path is the
/// doorbell-rt Brain's `deliver_prompts`; this stays as the tested statement
/// of the ring/status rule.
#[cfg(test)]
pub fn fanout_now(
    rings: &[(String, EventClass, String)],
    status_by_pin: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (pin, class, hint) in rings {
        let status = status_by_pin.get(pin).map(String::as_str).unwrap_or("idle");
        if !should_inject(status) {
            continue;
        }
        out.push((pin.clone(), doorbell_line(*class, hint)));
    }
    out
}

#[cfg(test)]
pub use doorbell_rt::HearTracker;

pub fn unanswered_file(state_dir: &Path, workspace: &str) -> PathBuf {
    state_dir
        .join("doorbell")
        .join(format!("{workspace}.unanswered"))
}

pub fn read_unanswered(path: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Wake-state file for a workspace. Single owner; `seat_setup` is the
/// derivation; this delegates so the path cannot drift per call site.
pub fn wake_state_file(state_dir: &Path, workspace: &str) -> PathBuf {
    crate::seat_setup::wake_state_file(state_dir, workspace)
}

/// Missing or corrupt file → DEFAULT (never a crash): at-least-once
/// degrades to re-delivery, which the `[doorbell]` line makes idempotent.
pub fn now_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

pub fn load_wake_state(path: &Path) -> WakeState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save_wake_state(path: &Path, st: &WakeState) -> Result<()> {
    let json = serde_json::to_string(st)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, json)?;
    Ok(())
}

/// Sidecar: which project owns a workspace dispatcher (written by
/// `spawn_child`; the pid/gen files alone don't carry it).
pub fn project_sidecar(state_dir: &Path, workspace: &str) -> PathBuf {
    state_dir
        .join("doorbell")
        .join(format!("{workspace}.project"))
}

pub fn read_project_sidecar(state_dir: &Path, workspace: &str) -> Option<String> {
    dispatcher_project(state_dir, workspace)
}

/// The owner watchdog: while the owner lease is live nothing happens; a stale
/// or missing lease calls `revive`, which restarts the owner unit. The
/// watchdog starts no dispatcher itself.
pub fn owner_watchdog(
    state_dir: &Path,
    now_unix: u64,
    revive: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<Vec<String>> {
    if owner_lease_live(state_dir, now_unix) {
        return Ok(Vec::new());
    }
    Ok(vec![revive()?])
}

/// Every dispatcher workspace whose pid is missing or dead: (label, project).
/// Workspaces without a project sidecar are skipped.
pub fn dead_dispatchers(state_dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let Ok(entries) = fs::read_dir(state_dir.join("doorbell")) else {
        return out;
    };
    for e in entries.flatten() {
        let path = e.path();
        let name = path
            .file_name()
            .and_then(|x| x.to_str())
            .unwrap_or_default();
        let Some(label) = name.strip_suffix(".state.json").map(str::to_string) else {
            continue;
        };
        if label.is_empty() || !seen.insert(label.clone()) {
            continue;
        }
        let state = read_state(state_dir, &label);
        let alive = state.as_ref().and_then(|s| s.pid).is_some_and(pid_alive);
        if !alive && let Some(project) = state.and_then(|s| s.project) {
            out.push((label, project));
        }
    }
    out
}

/// The per-project heal the cron runs when the owner is switched off: restart
/// every dead dispatcher.
pub fn legacy_heal(state_dir: &Path) -> anyhow::Result<Vec<String>> {
    let exe = crate::self_exe()?;
    let mut healed = Vec::new();
    for (label, project) in dead_dispatchers(state_dir) {
        if project_retired(state_dir, &project) {
            continue;
        }
        if let Err(e) = ensure_running(&exe, state_dir, &label, &project) {
            return Err(anyhow::anyhow!("supervisor heal {label}: {e:#}"));
        }
        healed.push(label.clone());
    }
    Ok(healed)
}

/// The cron body: the owner watchdog, or the per-project heal while the owner
/// is switched off.
pub async fn heal_tick_body() -> anyhow::Result<Vec<String>> {
    let state_dir = crate::config::state_dir();
    if !owner_enabled(&state_dir) {
        return legacy_heal(&state_dir);
    }
    owner_watchdog(&state_dir, unix_now(), || {
        crate::daemon::revive_doorbell_owner(&state_dir)
    })
}

/// The cron the ElmCron host fires on: every minute (bd-flywheel-cron-elm-cn7p:
/// folded from the server-side supervisor registration, which is gone).
pub const SUPERVISOR_CRON: &str = "* * * * *";
pub const SUPERVISOR_NAME: &str = "doorbell-supervisor";

pub fn report_text(state_dir: &Path, workspace: &str) -> String {
    let head = dispatcher_status_line(state_dir, workspace);
    let gen_tail = match dispatcher_generation(state_dir, workspace) {
        Some(record) => format!(" {}", record.stamp()),
        None => String::new(),
    };
    let pins = read_unanswered(&unanswered_file(state_dir, workspace));
    let head = format!("{head}{gen_tail}");
    if pins.is_empty() {
        format!("{head}\ndoorbell: ok")
    } else {
        format!("{head}\ndoorbell: unanswered pin={}", pins.join(","))
    }
}

/// Gap 20: audit JSONL per decision — why each wake fired.
pub fn audit_file(state_dir: &Path, workspace: &str) -> PathBuf {
    state_dir
        .join("doorbell")
        .join(format!("{workspace}.audit.jsonl"))
}

/// bd-6qae0: only the once-per-episode blocked notice goes to the captain as
/// a fact; ordinary audit rows stay in the journal.
pub fn should_notify_captain(kind: &str) -> bool {
    kind == "blocked_notice"
}

/// bd-6qae0: the captain's copy of a blocked-seat notice. The detail is the
/// plain-language text from agent_text; prefix names the class for the reader.
pub fn captain_fact_for_blocked(detail: &str) -> String {
    format!("[blocked seat] {detail}")
}

pub fn audit_append(state_dir: &Path, workspace: &str, entry: serde_json::Value) {
    use std::io::Write;
    let path = audit_file(state_dir, workspace);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let mut line = serde_json::to_string(&entry).unwrap_or_default();
        line.push('\n');
        let _ = f.write_all(line.as_bytes());
    }
    doorbell_rt::file_host::rotate_audit_if_oversized(&path);
}

/// Idle horizon for [`dead_audit_files`] when no explicit one is given.
pub const AUDIT_PRUNE_DAYS: u64 = 30;

/// One audit file `doorbell gc` would delete, and why it counts as dead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadAuditFile {
    pub workspace: String,
    pub path: PathBuf,
    pub bytes: u64,
    /// `project-gone` or `idle`; never a guess.
    pub reason: &'static str,
}

/// Audit logs owned by workspaces no dispatcher will serve again.
///
/// Rotation bounds a LIVE file, but nothing here is ever removed: one
/// `.audit.jsonl` per workspace that ever ran a dispatcher, including the
/// throwaway temp roots of finished gate runs. This finds those, and only
/// those. A workspace is dead when no live dispatcher holds its pid AND
///
/// - its unified state record names an absolute project path that no longer
///   exists (a temp root from a finished gate run), or
/// - the file has not been written for `horizon_days`.
///
/// A bare project name (`flywheel`), which is how `doorbell start` records a
/// human project, cannot be tested for existence, so it only ever prunes on
/// age. Deleting a live diagnostic is worse than keeping a few MB.
pub fn dead_audit_files(
    state_dir: &Path,
    horizon_days: u64,
    now: std::time::SystemTime,
    alive: impl Fn(u32) -> bool,
) -> Vec<DeadAuditFile> {
    let dir = state_dir.join("doorbell");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(workspace) = name.strip_suffix(".audit.jsonl") else {
            continue;
        };
        let path = entry.path();
        if dispatcher_pid(state_dir, workspace).is_some_and(&alive) {
            continue;
        }
        let Ok(md) = entry.metadata() else {
            continue;
        };
        let Some(mtime) = md
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
        else {
            continue;
        };
        let now_secs = now
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let project_gone = dispatcher_project(state_dir, workspace)
            .is_some_and(|p| Path::new(&p).is_absolute() && !Path::new(&p).exists());
        let Some(abandon) = doorbell_rt::store::audit_abandon_reason(
            workspace,
            mtime,
            project_gone,
            &std::collections::BTreeSet::new(),
            horizon_days.saturating_mul(86_400),
            now_secs,
        ) else {
            continue;
        };
        out.push(DeadAuditFile {
            workspace: workspace.to_string(),
            path,
            bytes: md.len(),
            reason: match abandon {
                doorbell_rt::store::AuditAbandon::ProjectGone => "project-gone",
                doorbell_rt::store::AuditAbandon::Idle => "idle",
            },
        });
    }
    out.sort_by(|a, b| a.workspace.cmp(&b.workspace));
    out
}

/// Tests below port the same scenarios to `workspace::tick` (see `sc_d1_*`).
/// hc-mock: stdin watch lines + pin statuses → JSON injects via tick (no second reducer).
pub fn once_json(stdin: &str, status_by_pin: &BTreeMap<String, String>) -> String {
    let index = SelfIndex::from_pins(status_by_pin.keys().cloned());
    let mut model = crate::workspace::WorkspaceModel::default();
    model.doorbell.index = index;
    for (pin, status) in status_by_pin {
        let (next, _) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::PlaneStatus {
                pin: pin.clone(),
                status: status.clone(),
                now_us: crate::doorbell::now_micros(),
            },
        );
        model = next;
    }
    let mut rows = Vec::new();
    for line in stdin.lines() {
        let msg = crate::workspace::Msg::WatchNdjson {
            line: line.to_string(),
        };
        let (next, cmds) = crate::workspace::tick(&model, &msg);
        model = next;
        for a in cmds {
            if let crate::workspace::Cmd::Prompt { pin, line, .. } = a {
                rows.push(serde_json::json!({"pin": pin, "line": line}));
            }
        }
    }
    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".into())
}

/// Workspace-tick journal entry writer. `pins` is the inject-relevant pin set
/// (bd-z54w honesty contract): the fold restores the SelfIndex from it so
/// classification reproduces deterministically. `None` (or entries predating
/// the field) fold with Unknown-presence semantics — the fold never invents
/// idle. Serde-side the field is plain JSON (`null` when absent); readers use
/// `entry.get("pins")` with missing/null meaning unknown.
/// Append via the doorbell-rt store (bd-asr2.4): rotation, seq-capable
/// envelope, one implementation. Legacy writer (no seq): the fold
/// tolerates seq-less rows without a contiguity check.
pub fn journal_append_workspace(
    state_dir: &Path,
    workspace: &str,
    msg: &crate::workspace::Msg,
    cmds: &[crate::workspace::Cmd],
    executed: serde_json::Value,
    pins: Option<&[String]>,
) {
    let store = doorbell_rt::FileStore::new(state_dir);
    let msg_v = serde_json::to_value(msg).unwrap_or(serde_json::Value::Null);
    let actions_v = serde_json::to_value(cmds).unwrap_or(serde_json::Value::Null);
    let _ = store.append_journal(workspace, &msg_v, &actions_v, executed, pins.unwrap_or(&[]));
}

/// Journal envelope version (ADR-0012 D4.1, Phase 0). Writers stamp `"v": 1`;
/// readers treat a missing `v` as 1 (pre-v1 lines replay unchanged) and
/// refuse entries whose `v` they do not understand — loudly, never fold-past.
pub fn journal_entry_version(entry: &serde_json::Value) -> u64 {
    entry.get("v").and_then(|v| v.as_u64()).unwrap_or(1)
}

/// Envelope versions this binary folds (bd-asr2.9): v1 (legacy, no seq)
/// and v2 (subscriber scoping + budget rows). Anything else refuses
/// loudly — never fold-past into a mis-render.
pub fn journal_version_accepted(entry: &serde_json::Value) -> bool {
    journal_entry_version(entry) <= 2
}

/// All journal entries across every workspace, oldest first — active plus
/// retained generations (bd-asr2.4). Corrupt lines stop that workspace's
/// fold loudly (see [`journal_fold_status`]); this compat reader skips
/// past the tear so existing callers keep working, and strips the `.N`
/// generation suffix back to the workspace name.
pub fn journal_read_all(state_dir: &Path) -> Vec<(String, serde_json::Value)> {
    let mut workspaces = std::collections::BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(state_dir.join("journals")) else {
        return Vec::new();
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name
            .strip_prefix("doorbell-journal-")
            .and_then(|n| n.strip_suffix(".jsonl"))
            && !rest.is_empty()
        {
            workspaces.insert(rest.split('.').next().unwrap_or(rest).to_string());
        }
    }
    journal_read_workspaces(state_dir, &workspaces)
}

pub fn journal_read_workspaces(
    state_dir: &Path,
    workspaces: &std::collections::BTreeSet<String>,
) -> Vec<(String, serde_json::Value)> {
    let store = doorbell_rt::FileStore::new(state_dir);
    let mut out = Vec::new();
    for ws in workspaces {
        for row in store.fold_workspace(ws).rows {
            out.push((ws.clone(), row));
        }
    }
    out
}

/// Loud fold status for `why` and `/health` (bd-asr2.4 D4.4): torn tail
/// (file, line, size, range, rows withheld) and the first foldable seq for
/// retention-honest queries. `None` torn + `None` first_seq = empty journal,
/// not an error.
///
/// bd-swad: the tear renders through `TornTail::describe`, so the SIZE travels
/// with the report instead of living only inside the reason sentence.
pub fn journal_fold_status(state_dir: &Path, workspace: &str) -> (Option<String>, Option<u64>) {
    let store = doorbell_rt::FileStore::new(state_dir);
    let fold = store.fold_workspace(workspace);
    let torn = fold.torn.map(|t| t.describe());
    (torn, fold.first_seq)
}

/// Workspaces with journal files (active only; generations fold with
/// their workspace). Used for zero-row survivors of fully torn folds.
pub fn journal_workspaces_list(state_dir: &Path) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    if let Ok(dir) = std::fs::read_dir(state_dir.join("journals")) {
        for entry in dir.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(rest) = name
                .strip_prefix("doorbell-journal-")
                .and_then(|n| n.strip_suffix(".jsonl"))
                && !rest.is_empty()
                && !rest.contains('.')
            {
                out.insert(rest.to_string());
            }
        }
    }
    out.into_iter().collect()
}

/// The workspace labels one project's doorbell state lives under.
///
/// Two labels mean the same project: the project-scoped one
/// (`flywheel-{project}`, which is also what the unanswered file is named),
/// and any dispatcher whose `.project` sidecar names the project under a
/// label of its own (`adrx2728` for `bd-…`). Both are honoured because a
/// digest asked about one project must never answer with another's wakes
/// (`elm-effect-rs-doorbell-digest-project-scope-x3s2`), and picking only the
/// canonical spelling would go silent on exactly the dispatchers the sidecar
/// exists to record.
///
/// A workspace that has an unanswered file but no journal yet is claimed by
/// the canonical label: that file is created before the first wake, and it is
/// the one piece of state the digest escalates.
pub fn project_workspaces(state_dir: &Path, project: &str) -> std::collections::BTreeSet<String> {
    let canonical = format!("flywheel-{project}");
    let mut out: std::collections::BTreeSet<String> = journal_workspaces_list(state_dir)
        .into_iter()
        .filter(|ws| {
            ws == &canonical || read_project_sidecar(state_dir, ws).as_deref() == Some(project)
        })
        .collect();
    if unanswered_file(state_dir, &canonical).exists() {
        out.insert(canonical);
    }
    out
}

/// Scope-bound roster row (bd-asr2.14, D5/E2): who is around to be woken.
/// Pure: the digest commands assemble inputs (registry, binds, presence,
/// bead map) and render headers from rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterRow {
    pub pin: String,
    pub harness: String,
    pub role: String,
    pub state: String,
    pub recency_secs: Option<u64>,
    pub bead: String,
}

/// Build scope-bound roster rows: registry pins joined with role binds,
/// presence states, and current-bead map. Unknowns stay blank (never
/// invent-green); recency is `now - ts` for fresh rows only.
pub fn build_roster(
    pins: &[(String, String)],
    roles: &std::collections::BTreeMap<String, String>,
    presence: &[(String, String, u64)],
    beads: &std::collections::BTreeMap<String, String>,
    now_unix: u64,
) -> Vec<RosterRow> {
    let mut rows = Vec::new();
    for (pin, harness) in pins {
        let (state, recency_secs) = presence
            .iter()
            .find(|(p, _, _)| p == pin)
            .map(|(_, s, ts)| (s.clone(), Some(now_unix.saturating_sub(*ts))))
            .unwrap_or_else(|| ("unknown".to_string(), None));
        rows.push(RosterRow {
            pin: pin.clone(),
            harness: harness.clone(),
            role: roles.get(pin).cloned().unwrap_or_default(),
            state,
            recency_secs,
            bead: beads.get(pin).cloned().unwrap_or_default(),
        });
    }
    rows
}

/// Render roster header lines for digest output (scope-bound, one row per
/// line; a digest for P carries Q's row — E2 discovery without introduction).
pub fn render_roster(rows: &[RosterRow]) -> Vec<String> {
    let mut out = vec!["ROSTER (scope-bound):".to_string()];
    for r in rows {
        let recency = r
            .recency_secs
            .map(|s| format!("{s}s ago"))
            .unwrap_or_else(|| "never".to_string());
        let role = if r.role.is_empty() {
            "-".to_string()
        } else {
            r.role.clone()
        };
        let bead = if r.bead.is_empty() {
            "-".to_string()
        } else {
            r.bead.clone()
        };
        out.push(format!(
            "  {} [{}] role={} state={} {} bead={}",
            r.pin, r.harness, role, r.state, recency, bead
        ));
    }
    out
}

/// Nearby discovery row (bd-gpj0.2): hc terminals ∪ registry pins ∪
/// reservation holders. Empty pin means an unbound pane — the thing four
/// manual queries used to hunt for.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NearbyRow {
    pub pin: String,
    pub pane: String,
    pub name: String,
    pub state: String,
    pub held: String,
}

/// Pure join: registry `(pin, pane, name)`, hc `(pane, name, status)`,
/// leases `(holder, path)`. Unbound panes stay in the list.
pub fn join_nearby(
    registry: &[(String, String, String)],
    hc: &[(String, String, String)],
    leases: &[(String, String)],
) -> Vec<NearbyRow> {
    let mut status_by_pane: std::collections::BTreeMap<String, (String, String)> =
        std::collections::BTreeMap::new();
    for (pane, name, status) in hc {
        status_by_pane.insert(pane.clone(), (name.clone(), status.clone()));
    }
    let mut seen_panes = std::collections::BTreeSet::new();
    let mut rows = Vec::new();
    for (pin, pane, name) in registry {
        seen_panes.insert(pane.clone());
        let (hname, status) = status_by_pane
            .get(pane)
            .cloned()
            .unwrap_or_else(|| (name.clone(), "missing".to_string()));
        rows.push(NearbyRow {
            pin: pin.clone(),
            pane: pane.clone(),
            name: if hname.is_empty() {
                name.clone()
            } else {
                hname
            },
            state: status,
            held: lease_paths(leases, pin),
        });
    }
    for (pane, (name, status)) in &status_by_pane {
        if seen_panes.contains(pane) {
            continue;
        }
        rows.push(NearbyRow {
            pin: String::new(),
            pane: pane.clone(),
            name: name.clone(),
            state: status.clone(),
            held: lease_paths(leases, name),
        });
    }
    rows.sort_by(|a, b| a.pane.cmp(&b.pane).then(a.pin.cmp(&b.pin)));
    rows
}

fn lease_paths(leases: &[(String, String)], holder: &str) -> String {
    let mut paths: Vec<&str> = leases
        .iter()
        .filter(|(h, _)| h == holder)
        .map(|(_, p)| p.as_str())
        .collect();
    paths.sort_unstable();
    paths.join(",")
}

/// Human lines for `doorbell roster`. Empty pin/held render as `-`.
pub fn render_nearby(rows: &[NearbyRow]) -> Vec<String> {
    let mut out = vec!["NEARBY:".to_string()];
    for r in rows {
        let pin = if r.pin.is_empty() {
            "-"
        } else {
            r.pin.as_str()
        };
        let pane = if r.pane.is_empty() {
            "-"
        } else {
            r.pane.as_str()
        };
        let held = if r.held.is_empty() {
            "-"
        } else {
            r.held.as_str()
        };
        out.push(format!(
            "  pin={pin} pane={pane} name={} state={} held={held}",
            r.name, r.state
        ));
    }
    out
}

/// One introduce step (bd-gpj0.3): contact request, channel create, or
/// doorbell subscribe. Pure so the sequence is testable without I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntroduceStep {
    pub verb: &'static str,
    pub argv: Vec<String>,
}

/// Default channel id for introducing `pin`.
pub fn introduce_channel_id(pin: &str) -> String {
    format!("intro-{}", pin.to_ascii_lowercase())
}

/// Ordered introduce plan: contact request → channel create (creator
/// joins) → subscribe the peer pin. Caller supplies resolved slugs.
pub fn introduce_steps(
    project: &str,
    pin: &str,
    as_pin: &str,
    channel: &str,
    workspace: &str,
) -> Vec<IntroduceStep> {
    vec![
        IntroduceStep {
            verb: "contact",
            argv: crate::toron_argv::to_strings(crate::toron_argv::contact_request(
                pin,
                as_pin,
                project,
                "introduce",
            )),
        },
        IntroduceStep {
            verb: "channel",
            argv: crate::toron_argv::to_strings(crate::toron_argv::channel_create(
                channel,
                &format!("intro {pin}"),
                project,
                as_pin,
            )),
        },
        IntroduceStep {
            verb: "subscribe",
            argv: vec![
                "--workspace".into(),
                workspace.into(),
                "--pin".into(),
                pin.into(),
                "--project".into(),
                project.into(),
            ],
        },
    ]
}

/// True only for a prior successful introduce, never a missing resource.
/// `"does not exist"` must not count (ce-review finding on bd-gpj0.3).
pub fn introduce_idempotent(msg: &str) -> bool {
    let s = msg.to_ascii_lowercase();
    s.contains("already") || s.contains("idempotent")
}

/// Cross-workspace scopes (bd-asr2.18, D5, flag-gated): widen one pin's
/// Scope stays explicit (Scope::Many, deduped) — never an implicit
/// all-workspace watch. Flag off or non-operator actor refuses.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub enum CrossScopeDeny {
    FlagOff,
    NoSubscription,
    NeedsOperator,
    Store(doorbell_rt::subscribe::Refusal),
}

#[cfg(test)]
pub fn journal_append(
    state_dir: &Path,
    workspace: &str,
    msg: &crate::doorbell_tick::DoorbellMsg,
    actions: &[crate::doorbell_tick::DoorbellAction],
    executed: serde_json::Value,
) {
    let path = journal_file(state_dir, workspace);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let entry = serde_json::json!({
        "v": 1,
        "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "workspace": workspace,
        "msg": msg,
        "actions": actions,
        "executed": executed,
    });
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{entry}");
    }
}

/// One journaled tick: the Msg in, the Actions out, what the effect layer
/// actually did. `doorbell why <pin>` replays this — never log tailing.
#[cfg(test)]
pub fn journal_file(state_dir: &Path, workspace: &str) -> PathBuf {
    state_dir
        .join("journals")
        .join(format!("doorbell-journal-{workspace}.jsonl"))
}

#[cfg(test)]
pub fn subscribe_extra_workspace_in(
    state_dir: &Path,
    workspace: &str,
    pin: &str,
    extra: &str,
    operator: bool,
    cross_on: bool,
) -> Result<Vec<String>, CrossScopeDeny> {
    use doorbell_rt::subscribe::{Actor, Scope, SubscriptionStore};
    if !cross_on {
        return Err(CrossScopeDeny::FlagOff);
    }
    if !operator {
        return Err(CrossScopeDeny::NeedsOperator);
    }
    let mut store = SubscriptionStore::open(state_dir);
    let id = format!("spawn-{workspace}-{pin}");
    let mut sub = store.get(&id).ok_or(CrossScopeDeny::NoSubscription)?;
    let mut ws = sub.scope.workspaces();
    if !ws.contains(&extra.to_string()) {
        ws.push(extra.to_string());
    }
    sub.scope = Scope::Many(ws.clone());
    store
        .subscribe(Actor::operator(), sub, workspace)
        .map_err(CrossScopeDeny::Store)?;
    Ok(ws)
}

/// Drop injects that exceed the pin's 5/30/3 budget (rolling).
#[cfg(test)]
pub fn take_allowed(
    injects: Vec<(String, String)>,
    budgets: &mut BTreeMap<String, PinBudget>,
    now_unix: u64,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (pin, msg) in injects {
        let b = budgets
            .entry(pin.clone())
            .or_insert_with(|| PinBudget::adr_default(now_unix));
        if b.allows(now_unix) {
            b.record_at(now_unix);
            out.push((pin, msg));
        }
    }
    out
}

#[cfg(test)]
pub fn write_unanswered(path: &Path, pins: &[String]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    let body = if pins.is_empty() {
        String::new()
    } else {
        let mut pins = pins.to_vec();
        pins.sort();
        format!("{}\n", pins.join("\n"))
    };
    fs::write(path, body).with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn blocked_notice_becomes_a_captain_fact() {
        let detail = "AmberProbe is waiting on a permission prompt. The mail is held; clear the prompt, then run toron next.";
        let fact = super::captain_fact_for_blocked(detail);
        assert!(fact.contains("AmberProbe") && fact.contains("permission prompt"));
        assert!(fact.starts_with("[blocked seat]"));
        assert!(super::should_notify_captain("blocked_notice"));
        assert!(!super::should_notify_captain("queued"));
    }

    /// bd-0gup: the inject budget must be charged under ONE lock.
    ///
    /// The old code did an unlocked load -> check -> `std::fs::write`
    /// (truncating in place): every concurrent injector could read the same
    /// budget, all pass `len >= 3`, and the file could be left truncated (a
    /// crash mid-write reset the budget to empty). The charge now happens
    /// under the shared state lock with an atomic write, so the budget holds
    /// under concurrency.
    #[test]
    fn inject_budget_lock_serializes_the_charge() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = std::env::temp_dir().join(format!("fw-inject-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ok = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for i in 0..8 {
            let dir = dir.clone();
            let ok = ok.clone();
            handles.push(std::thread::spawn(move || {
                if super::inject_wake_in(
                    &dir,
                    "proj",
                    "ws",
                    "AmberOwl",
                    &format!("line-{i}"),
                    1_000_000,
                )
                .is_ok()
                {
                    ok.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for h in handles {
            h.join().expect("thread");
        }
        let landed = ok.load(Ordering::SeqCst);
        assert!(
            landed <= 3,
            "the budget of 3 injects per window must hold under concurrency: {landed}"
        );
        assert!(landed >= 1, "at least one inject must land: {landed}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Follow-up (a): a daemon host that hosts the workspace but types nothing
    /// (comms flag) must not take the loop from `flywheel __doorbell`.
    #[test]
    fn under_the_comms_flag_a_daemon_that_hosts_the_workspace_does_not_take_the_loop() {
        use super::{DoorbellHost, host_for};
        let daemon = || DoorbellHost::Proxy {
            url: "http://127.0.0.1:18981".into(),
        };
        assert!(matches!(host_for(true, daemon), DoorbellHost::Embedded));
        assert!(
            matches!(host_for(false, daemon), DoorbellHost::Proxy { .. }),
            "flag off: deference to a healthy daemon host, unchanged"
        );
        let mut asked = false;
        let _ = host_for(true, || {
            asked = true;
            DoorbellHost::Embedded
        });
        assert!(!asked);
        let cmd = include_str!("cmd/doorbell.rs");
        assert!(cmd.contains("crate::doorbell::host_for(comms_on"));
    }

    /// A proxied daemon start must still arm the local loop when comms is on.
    /// Flag off, the proxy is the whole start.
    #[test]
    fn a_proxied_start_still_arms_the_local_loop_when_comms_is_on() {
        use super::local_loop_after_proxy;
        assert!(!local_loop_after_proxy(true, false));
        assert!(local_loop_after_proxy(true, true));
        assert!(local_loop_after_proxy(false, false));
        assert!(local_loop_after_proxy(false, true));
        let cmd = include_str!("cmd/doorbell.rs");
        let start = cmd.find("pub(crate) fn cmd_doorbell_start(").unwrap();
        let body = &cmd[start..start + 1800];
        assert!(
            body.contains("local_loop_after_proxy(proxied"),
            "start must use the gate"
        );
    }

    /// bd-doorbell-daemon-sink-wake-only-yfqz: under the comms flag the local
    /// loop hosts the inbox wake, so it must not defer to a daemon host.
    #[test]
    fn the_comms_flag_disables_deference_to_a_daemon() {
        let src = include_str!("doorbell.rs");
        let a = src.find("let comms_on =").unwrap();
        let tail = &src[a..a + 1800];
        assert!(tail.contains("if !comms_on\n        && cfg_url.is_some()"));
        assert!(tail.contains("if !comms_on\n        && matches!(\n            resolve_host("));
    }

    /// bd-doorbell-unread-head-g1pua: the ring decision reads toron's unread
    /// head, so no doorbell path may move the reader cursor with --since last.
    #[test]
    fn no_doorbell_path_reads_mail_since_last() {
        for (name, src) in [
            ("doorbell.rs", include_str!("doorbell.rs")),
            ("doorbell_host.rs", include_str!("doorbell_host.rs")),
        ] {
            let compact = src.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                !compact.contains("\"--since\", \"last\""),
                "{name} still runs toron mail inbox --since last"
            );
        }
    }

    use super::*;

    fn base() -> RingInput {
        RingInput {
            kind: 9,
            addressed_to_self: false,
            toron_kind_request_release: false,
            toron_kind_mail_delivered: false,
            toron_kind_ack_sla: false,
            importance_high_or_urgent: false,
            reservation_conflicts_self: false,
            is_presence: false,
            is_ack_only: false,
        }
    }

    #[test]
    fn sc_d1_kind9_at_self_rings_channel() {
        let mut ev = base();
        ev.addressed_to_self = true;
        assert_eq!(classify(&ev), Some(EventClass::Channel));
    }

    #[test]
    fn room_chatter_without_mention_does_not_ring() {
        assert_eq!(classify(&base()), None);
    }

    #[test]
    fn presence_never_rings() {
        let mut ev = base();
        ev.kind = 20001;
        ev.is_presence = true;
        ev.addressed_to_self = true;
        assert_eq!(classify(&ev), None);
    }

    /// The snapshot, digest and deferral scan each want a few workspaces, so
    /// they read only those journals instead of parsing every workspace's.
    #[test]
    fn journal_read_workspaces_reads_only_the_wanted_journals() {
        let dir = std::env::temp_dir().join(format!("journal-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        inject_wake_in(&dir, "proj", "ws-a", "CrimsonHeron", "probe-a", 1_000).expect("inject a");
        inject_wake_in(&dir, "proj-b", "ws-b", "SlateHarbor", "probe-b", 1_000).expect("inject b");

        let wanted: std::collections::BTreeSet<String> = ["ws-a".to_string()].into();
        let scoped = journal_read_workspaces(&dir, &wanted);
        let expected: Vec<_> = journal_read_all(&dir)
            .into_iter()
            .filter(|(ws, _)| ws == "ws-a")
            .collect();
        assert!(!scoped.is_empty(), "the wanted journal is read");
        assert!(
            journal_read_all(&dir).iter().any(|(ws, _)| ws == "ws-b"),
            "the other journal exists"
        );
        assert_eq!(
            scoped, expected,
            "same rows as reading everything and filtering"
        );
        assert!(
            !scoped
                .iter()
                .any(|(_, row)| row.to_string().contains("probe-b")),
            "no other workspace is read"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash-looping host appended to one err.log until it reached 471 MB;
    /// spawn moves an over-size log aside so each workspace keeps two at most.
    #[test]
    fn host_log_rotates_when_over_cap_and_keeps_one_old_copy() {
        let dir = std::env::temp_dir().join(format!("host-log-rotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("ws.err.log");
        let old = dir.join("ws.err.log.1");

        std::fs::write(&log, vec![b'a'; 10]).unwrap();
        rotate_host_log(&log, 10);
        assert!(log.exists() && !old.exists(), "at the cap the log stays");

        std::fs::write(&log, vec![b'b'; 11]).unwrap();
        rotate_host_log(&log, 10);
        assert!(!log.exists(), "over the cap the log moves aside");
        assert_eq!(std::fs::read(&old).unwrap(), vec![b'b'; 11]);

        std::fs::write(&log, vec![b'c'; 12]).unwrap();
        rotate_host_log(&log, 10);
        assert_eq!(
            std::fs::read(&old).unwrap(),
            vec![b'c'; 12],
            "only one old copy"
        );

        rotate_host_log(&dir.join("missing.err.log"), 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host keyed by session ID retired itself as `workspace-gone` after the
    /// agent renamed its session: the probe compared labels only.
    #[test]
    fn renamed_session_is_still_present_for_an_id_keyed_host() {
        let ws = "session:01a20d25-ef0f-7904-9be1-d05b7050a557";
        let labels = vec![ws.to_string()];
        let listed = [
            (
                "session:01a20d25-ef0f-7904-9be1-d05b7050a557",
                "stack-debate-review",
            ),
            ("session:01a1d1e6-0b95-767c-861f-176fd88da6ea", "chiebukuro"),
        ];
        assert!(workspace_listed(&listed, &labels, ws));
        let bare = [(
            "01a20d25-ef0f-7904-9be1-d05b7050a557",
            "stack-debate-review",
        )];
        assert!(
            workspace_listed(&bare, &labels, ws),
            "an ID without the prefix still matches"
        );
        let others = [("session:01a1d1e6-0b95-767c-861f-176fd88da6ea", "chiebukuro")];
        assert!(
            !workspace_listed(&others, &labels, ws),
            "a missing session is still gone"
        );
        let by_label = [(
            "session:01a1d1e6-0b95-767c-861f-176fd88da6ea",
            "flywheel-flywheel",
        )];
        assert!(workspace_listed(
            &by_label,
            &["flywheel-flywheel".to_string()],
            "flywheel-flywheel"
        ));
    }

    /// An injected row must be attributable to its pin, or
    /// `doorbell why <pin>` cannot explain the operator console door.
    /// The pin lives in the envelope `pins` field because a `Fact` msg
    /// carries no pin of its own.
    #[test]
    fn injected_row_is_attributable_to_its_pin() {
        let dir = std::env::temp_dir().join(format!("inject-attr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let summary = inject_wake_in(&dir, "proj", "ws", "CrimsonHeron", "probe", 1_000)
            .expect("first inject is allowed");
        assert!(summary.contains("CrimsonHeron"));

        let entries = journal_read_all(&dir);
        let entry = entries
            .iter()
            .find(|(_, v)| {
                v.get("msg")
                    .and_then(|m| m.get("Fact"))
                    .and_then(|f| f.get("summary"))
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| s.contains("probe"))
            })
            .map(|(_, v)| v)
            .expect("the injected row is journaled");
        let pins: Vec<&str> = entry
            .get("pins")
            .and_then(|p| p.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert!(
            pins.contains(&"CrimsonHeron"),
            "the injected row must carry its pin in the envelope attribution: {entry}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sc_d2_request_release_rings_holder() {
        let mut ev = base();
        ev.kind = 14;
        ev.toron_kind_request_release = true;
        ev.addressed_to_self = true;
        assert_eq!(classify(&ev), Some(EventClass::RequestRelease));
    }

    #[test]
    fn job_for_self_rings() {
        let mut ev = base();
        ev.kind = 43001;
        ev.addressed_to_self = true;
        assert_eq!(classify(&ev), Some(EventClass::Job));
    }

    #[test]
    fn reservation_conflict_rings() {
        let mut ev = base();
        ev.kind = 30031;
        ev.reservation_conflicts_self = true;
        assert_eq!(classify(&ev), Some(EventClass::ReservationConflict));
    }

    #[test]
    fn sc_d3_queue_coalesces_per_class() {
        let mut q = DoorbellQueue::default();
        q.push(EventClass::Channel, doorbell_line(EventClass::Channel, "a"));
        q.push(EventClass::Channel, doorbell_line(EventClass::Channel, "a"));
        q.push(EventClass::Job, doorbell_line(EventClass::Job, "j"));
        assert_eq!(q.len(), 2);
        let drained = q.drain();
        assert_eq!(drained.len(), 2);
        assert!(q.is_empty());
        assert!(
            drained[0].1.contains("[wake]"),
            "line is a doorbell, got {}",
            drained[0].1
        );
        let mut q2 = DoorbellQueue::default();
        q2.push(
            EventClass::Channel,
            doorbell_line(EventClass::Channel, "h=alpha"),
        );
        q2.push(
            EventClass::Channel,
            doorbell_line(EventClass::Channel, "h=beta"),
        );
        assert_eq!(q2.len(), 2, "different hints must not coalesce");
    }

    #[test]
    fn sc_d3_inject_only_when_idle_or_done() {
        assert!(!should_inject("working"));
        assert!(should_inject("idle"));
        assert!(should_inject("done"));
        assert!(!should_inject("blocked"));
        assert!(is_drain_transition("working", "idle"));
        assert!(is_drain_transition("working", "done"));
        assert!(!is_drain_transition("working", "blocked"));
        assert!(!is_drain_transition("idle", "working"));
        assert!(!is_drain_transition("blocked", "working"));
    }

    #[test]
    fn pid_stale_lock_reloads() {
        let dir = std::env::temp_dir().join(format!("fw-doorbell-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = pid_file(&dir, "w81");
        write_pid(&path, 999_999).expect("write");
        assert_eq!(
            inspect_lock_with(&path, |_| false),
            LockAction::Reloaded { stale: 999_999 }
        );
        assert_eq!(
            inspect_lock_with(&path, |_| true),
            LockAction::Attach { pid: 999_999 }
        );
        clear_pid(&path);
        assert_eq!(inspect_lock_with(&path, |_| true), LockAction::Start);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fanout_skips_working_pins() {
        let rings = vec![
            ("BlueRidge".into(), EventClass::Channel, "ch".into()),
            ("LilacChapel".into(), EventClass::Job, "job".into()),
        ];
        let mut status = BTreeMap::new();
        status.insert("BlueRidge".into(), "working".into());
        status.insert("LilacChapel".into(), "idle".into());
        let out = fanout_now(&rings, &status);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "LilacChapel");
        assert!(out[0].1.contains("[wake]"));
    }

    /// The handoff is keyed by PROJECT (the CLI knows no dispatcher session),
    /// and a host takes only the pins it hosts: with one dispatcher per plane
    /// session, a foreign pin's wake must survive for the host that can ring
    /// it. The journal row is written before the file is rewritten, so a
    /// crash re-drains instead of dropping.
    /// A restart empties the per-pin queue, so boot asks the journal: a
    /// handoff row with no later drained/Prompt row for that pin is still
    /// owed a ring; one that drained is never re-rung. Foreign workspaces are
    /// not this host's business.
    #[test]
    fn deferred_wake_line_for_includes_project_and_pin() {
        let line = deferred_wake_line_for("flywheel", "AmberFalcon");
        assert!(
            line.contains("--project flywheel --as AmberFalcon"),
            "expected flags in deferred wake line: {line}"
        );
    }

    #[test]
    fn unrung_deferrals_reads_the_journal_not_the_memory() {
        let dir = std::env::temp_dir().join(format!("fw-unrung-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let line = deferred_wake_line();
        let refused = |pin: &str| crate::workspace::Msg::PromptRefused {
            pin: pin.to_string(),
            line: line.clone(),
            event_id: None,
        };
        journal_append_workspace(
            &dir,
            "session:a",
            &refused("BlueRidge"),
            &[],
            serde_json::json!({ "stage": "handoff", "pin": "BlueRidge" }),
            Some(&["BlueRidge".to_string()]),
        );
        journal_append_workspace(
            &dir,
            "session:b",
            &refused("LilacChapel"),
            &[],
            serde_json::json!({ "stage": "handoff", "pin": "LilacChapel" }),
            Some(&["LilacChapel".to_string()]),
        );
        assert_eq!(
            unrung_deferrals(&dir, ["session:a".to_string()]),
            vec![("BlueRidge".to_string(), line.clone())],
            "the journaled wake is still owed a ring, and only this workspace's"
        );
        let drained = crate::workspace::Cmd::Audit {
            kind: "drained".into(),
            pin: "BlueRidge".into(),
            detail: "1 deferred wake(s) at prompt".into(),
        };
        journal_append_workspace(
            &dir,
            "session:a",
            &crate::workspace::Msg::PlaneStatus {
                pin: "BlueRidge".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
            &[drained],
            serde_json::json!({ "stage": "drain" }),
            Some(&["BlueRidge".to_string()]),
        );
        assert!(
            unrung_deferrals(&dir, ["session:a".to_string()]).is_empty(),
            "a drained wake is never re-rung"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deferred_mail_is_consumed_only_by_the_pull_cursor() {
        let mail = super::DeferredMailRef {
            created_us: Some(10),
            id: "rumor-a".into(),
        };
        let cursor = |us, ids: &[&str]| super::PullCursor {
            cursor_us: us,
            cursor_ids: ids.iter().map(|id| (*id).to_string()).collect(),
        };
        assert!(
            super::deferred_mail_consumed(Some(&cursor(11, &[])), &mail),
            "an earlier second is consumed"
        );
        assert!(
            super::deferred_mail_consumed(Some(&cursor(10, &["rumor-a"])), &mail),
            "own second and id in the set is consumed"
        );
        assert!(
            !super::deferred_mail_consumed(Some(&cursor(10, &["rumor-b"])), &mail),
            "another id in the same second stays unread"
        );
        assert!(
            !super::deferred_mail_consumed(None, &mail),
            "an unanswered cursor fails toward delivery"
        );
        let no_id = super::DeferredMailRef {
            created_us: Some(10),
            id: String::new(),
        };
        assert!(
            !super::deferred_mail_consumed(Some(&cursor(10, &["rumor-a"])), &no_id),
            "a missing id never drops a same-second mail"
        );
        let no_stamp = super::DeferredMailRef {
            created_us: None,
            id: "rumor-a".into(),
        };
        assert!(!super::deferred_mail_consumed(
            Some(&cursor(11, &[])),
            &no_stamp
        ));
    }

    #[test]
    fn a_pulled_deferral_is_dropped_and_journaled() {
        let dir = std::env::temp_dir().join(format!("fw-pulled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hosted: std::collections::BTreeSet<String> =
            ["BlueRidge".to_string()].into_iter().collect();
        super::append_deferred_wake_with_mail(
            &dir,
            "flywheel",
            "BlueRidge",
            &deferred_wake_line(),
            &super::DeferredMailRef {
                created_us: Some(10),
                id: "rumor-a".into(),
            },
            None,
        )
        .expect("record");
        let taken = super::take_deferred_wakes_after(&dir, "flywheel", &hosted, &|_pin| {
            Some(super::PullCursor {
                cursor_us: 11,
                cursor_ids: Vec::new(),
            })
        });
        assert!(taken.is_empty(), "a pulled ring must not fire");
        let audit = dir.join(format!(
            "doorbell-already-pulled-{}.jsonl",
            crate::state::state_key("flywheel")
        ));
        let raw = std::fs::read_to_string(audit).expect("already-pulled journal");
        assert!(
            raw.contains("already-pulled") && raw.contains("BlueRidge"),
            "{raw}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FW-1: the doorbell's own fetch high-water (the legacy `wm` field) must
    /// not drop a wake whose mail the recipient has not pulled.
    #[test]
    fn a_fetch_highwater_never_drops_an_unpulled_deferral() {
        let dir = std::env::temp_dir().join(format!("fw-fetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hosted: std::collections::BTreeSet<String> =
            ["BlueRidge".to_string()].into_iter().collect();
        let path = super::deferred_wakes_path(&dir, "flywheel");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::json!({
                "pin": "BlueRidge",
                "line": deferred_wake_line(),
                "created_us": 10,
                "id": "rumor-a",
                "wm": 99,
            })
            .to_string()
                + "\n",
        )
        .unwrap();
        let taken = super::take_deferred_wakes_after(&dir, "flywheel", &hosted, &|_pin| {
            Some(super::PullCursor {
                cursor_us: 0,
                cursor_ids: Vec::new(),
            })
        });
        assert_eq!(taken.len(), 1, "no pull, so the wake still rings");
        assert_eq!(
            taken[0].3.id, "rumor-a",
            "the mail id survives the round trip"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-gkuf1: the handoff row carries the mail id as `id`, but the take
    /// only reads `event_id` — so every crew-done deferral loses its identity
    /// and the expiry dedupe can never match it. One crew done, one ring.
    #[test]
    fn take_maps_the_handoff_mail_id_to_the_wake_event_id() {
        let dir = std::env::temp_dir().join(format!("fw-take-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hosted: std::collections::BTreeSet<String> =
            ["BlueRidge".to_string()].into_iter().collect();
        super::append_deferred_wake_with_mail(
            &dir,
            "flywheel",
            "BlueRidge",
            &deferred_wake_line(),
            &super::DeferredMailRef {
                created_us: Some(10),
                id: "rumor-a".into(),
            },
            None,
        )
        .expect("record");
        let taken = super::take_deferred_wakes_after(&dir, "flywheel", &hosted, &|_pin| None);
        assert_eq!(taken.len(), 1, "the wake must be taken");
        assert_eq!(
            taken[0].2.as_deref(),
            Some("rumor-a"),
            "the take must carry the mail id as the wake event id: {taken:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-doorbell-deferred-highwater-1yzgl: the rumor id travels through the
    /// production handoff write and the draining round trip.
    #[test]
    fn the_handoff_row_keeps_the_rumor_id() {
        let dir = std::env::temp_dir().join(format!("fw-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hosted: std::collections::BTreeSet<String> =
            ["BlueRidge".to_string()].into_iter().collect();
        super::append_deferred_wake_with_mail(
            &dir,
            "flywheel",
            "BlueRidge",
            &deferred_wake_line(),
            &super::DeferredMailRef {
                created_us: Some(10),
                id: "rumor-a".into(),
            },
            None,
        )
        .expect("record");
        let taken = super::take_deferred_wakes_after(&dir, "flywheel", &hosted, &|_pin| None);
        assert_eq!(taken.len(), 1);
        assert_eq!(
            taken[0].3.id, "rumor-a",
            "the id survives the file round trip"
        );
        assert_eq!(taken[0].3.created_us, Some(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-doorbell-deferred-highwater-1yzgl: boot refold keeps an unpulled
    /// deferral and its mail reference from a real journal row.
    #[test]
    fn boot_refold_keeps_an_unpulled_deferral_with_its_mail_ref() {
        let dir = std::env::temp_dir().join(format!("fw-refold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mail = super::DeferredMailRef {
            created_us: Some(10),
            id: "rumor-a".into(),
        };
        super::journal_deferred_wake_mail(
            &dir,
            "session:a",
            "BlueRidge",
            &deferred_wake_line(),
            &[],
            &mail,
        )
        .expect("journal");
        let rows =
            super::journal_read_workspaces(&dir, &["session:a".to_string()].into_iter().collect());
        let executed = &rows[0].1["executed"];
        assert_eq!(executed["created_us"], 10, "send-time stamp survives");
        assert_eq!(executed["id"], "rumor-a", "rumor id survives");
        let other = super::PullCursor {
            cursor_us: 10,
            cursor_ids: vec!["rumor-b".into()],
        };
        assert!(
            super::unrung_deferrals_after(&dir, ["session:a".into()], &|_pin| Some(other.clone()))
                .len()
                == 1,
            "a same-second foreign id is not a pull of this mail"
        );
        let own = super::PullCursor {
            cursor_us: 10,
            cursor_ids: vec!["rumor-a".into()],
        };
        assert!(
            super::unrung_deferrals_after(&dir, ["session:a".into()], &|_pin| Some(own.clone()))
                .is_empty(),
            "the real pull drops it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-5b8ak: the verb must be a field, not a substring of the wake text.
    #[test]
    fn a_deferred_request_release_carries_its_verb() {
        let dir = std::env::temp_dir().join(format!("fw-deferred-verb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        super::append_deferred_wake_with_wm(
            &dir,
            "flywheel",
            "IvoryHarbor",
            &deferred_wake_line(),
            Some(11),
            Some("request-release"),
        )
        .expect("record");
        let rows = std::fs::read_to_string(super::deferred_wakes_path(&dir, "flywheel"))
            .expect("deferred file");
        let row: serde_json::Value = serde_json::from_str(rows.lines().next().unwrap()).unwrap();
        assert_eq!(row["verb"], "request-release");
        assert_eq!(row["pin"], "IvoryHarbor");
        assert!(row["line"].as_str().is_some_and(|line| !line.is_empty()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_deferred_wake_goes_to_the_host_that_owns_the_pin() {
        let dir = std::env::temp_dir().join(format!("fw-defer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let line = deferred_wake_line();
        append_deferred_wake(&dir, "flywheel", "BlueRidge", &line).expect("record");
        append_deferred_wake(&dir, "flywheel", "LilacChapel", &line).expect("record");
        let hosted: std::collections::BTreeSet<String> =
            ["BlueRidge".to_string()].into_iter().collect();

        assert!(
            take_deferred_wakes(&dir, "other-project", &hosted).is_empty(),
            "another project never drains this project's wakes"
        );
        let mine = take_deferred_wakes(&dir, "flywheel", &hosted);
        assert_eq!(
            mine,
            vec![("BlueRidge".to_string(), line.clone(), None)],
            "the host takes its own pin's wake"
        );
        let cmds = vec![crate::workspace::Cmd::Audit {
            kind: "deferred".into(),
            pin: "BlueRidge".into(),
            detail: line.clone(),
        }];
        journal_deferred_wake(&dir, "session:a", "BlueRidge", &line, &cmds).expect("journal");
        commit_deferred_wakes(&dir, "flywheel");
        assert!(
            take_deferred_wakes(&dir, "flywheel", &hosted).is_empty(),
            "a committed wake is not re-rung"
        );
        let left = take_deferred_wakes(
            &dir,
            "flywheel",
            &["LilacChapel".to_string()].into_iter().collect(),
        );
        assert_eq!(
            left,
            vec![("LilacChapel".to_string(), line.clone(), None)],
            "the foreign pin's wake survived for the host that owns it"
        );
        assert!(
            doorbell_core::is_mail_wake(&line),
            "the deferred line survives the routine-chatter drop: {line}"
        );
        let journal = std::fs::read_to_string(
            dir.join("journals")
                .join("doorbell-journal-session:a.jsonl"),
        )
        .expect("the taken wake is journaled before the file is rewritten");
        assert!(
            journal.contains("\"PromptRefused\"") && journal.contains("BlueRidge"),
            "journal row before removal: {journal}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Appends and the drain share one cross-process lock, and the appender
    /// opens the file INSIDE it: a writer that opened before a drain's rewrite
    /// would append into a moved inode and be read by nobody. Every line must
    /// end up either taken (journaled) or still pending.
    #[test]
    fn concurrent_appends_survive_a_drain() {
        let dir = std::env::temp_dir().join(format!("fw-defer-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let line = deferred_wake_line();
        let total = 160usize;
        let hosted: std::collections::BTreeSet<String> =
            ["BlueRidge".to_string()].into_iter().collect();
        let mut taken = 0usize;
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let dir = dir.clone();
                let line = line.clone();
                scope.spawn(move || {
                    for _ in 0..total / 8 {
                        append_deferred_wake(&dir, "flywheel", "BlueRidge", &line).expect("append");
                    }
                });
            }
            scope.spawn(|| {
                for _ in 0..40 {
                    taken += take_deferred_wakes(&dir, "flywheel", &hosted).len();
                    commit_deferred_wakes(&dir, "flywheel");
                }
            });
        });
        let left = take_deferred_wakes(&dir, "flywheel", &hosted).len();
        assert_eq!(
            taken + left,
            total,
            "no append may be lost between a read and a rewrite (taken {taken}, left {left})"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_watch_kind9_mention() {
        let line =
            r#"{"kind":9,"id":"ab","tags":[["p","BlueRidge"],["h","steer-x"]],"content":"hi"}"#;
        let (class, _) =
            parse_watch_ndjson(line, &SelfIndex::from_pins(["BlueRidge"])).expect("ring");
        assert_eq!(class, EventClass::Channel);
        assert!(parse_watch_ndjson(line, &SelfIndex::from_pins(["LilacChapel"])).is_none());
    }

    fn kind9_at_blueridge() -> &'static str {
        r#"{"kind":9,"id":"ab","tags":[["p","BlueRidge"],["h","steer-x"]],"content":"@BlueRidge hi"}"#
    }

    #[test]
    fn sc_d1_kind9_at_pin_is_routine_without_prompt_when_idle() {
        let mut model = crate::workspace::WorkspaceModel::default();
        model
            .doorbell
            .statuses
            .insert("BlueRidge".into(), "idle".into());
        model
            .doorbell
            .statuses
            .insert("LilacChapel".into(), "idle".into());
        model.doorbell.index = SelfIndex::from_pins(["BlueRidge", "LilacChapel"]);
        model.presence.insert(
            "BlueRidge".into(),
            crate::workspace::Presence::from_str("idle"),
        );
        model.presence.insert(
            "LilacChapel".into(),
            crate::workspace::Presence::from_str("idle"),
        );
        let (next, cmds) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::WatchNdjson {
                line: kind9_at_blueridge().to_string(),
            },
        );
        let prompts: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                crate::workspace::Cmd::Prompt { pin, line, .. } => {
                    Some((pin.clone(), line.clone()))
                }
                _ => None,
            })
            .collect();
        assert!(
            prompts.is_empty(),
            "bd-l72k: routine kind-9 spends zero prompts, got {prompts:?}"
        );
        assert!(next.doorbell.queues.is_empty(), "idle pin must not queue");
        assert_eq!(
            next.wake_counters.get("routine"),
            Some(&1),
            "routine tick counted: {:?}",
            next.wake_counters
        );
        assert!(
            next.wake.digests.is_empty(),
            "routine never enters the digest"
        );
    }

    #[test]
    fn sc_d1_kind9_skips_unmentioned_pin() {
        let mut status = BTreeMap::new();
        status.insert("BlueRidge".into(), "idle".into());
        status.insert("LilacChapel".into(), "idle".into());
        let json = once_json(kind9_at_blueridge(), &status);
        assert_eq!(
            json, "[]",
            "hc-only idle must not inject without presence authority: {json}"
        );
    }

    #[test]
    fn once_json_seeds_statuses_via_plane_tick() {
        let src = include_str!("doorbell.rs");
        let needle = ["model.doorbell.statuses ", "= status_by_pin"].concat();
        assert!(
            !src.contains(&needle),
            "RED: once_json still map-assigns statuses; tick Msg::PlaneStatus instead"
        );
        let mut working = BTreeMap::new();
        working.insert("BlueRidge".into(), "working".into());
        let json = once_json(kind9_at_blueridge(), &working);
        assert_eq!(json, "[]", "working pin must not inject: {json}");
        let mut idle = BTreeMap::new();
        idle.insert("BlueRidge".into(), "idle".into());
        let json = once_json(kind9_at_blueridge(), &idle);
        assert_eq!(
            json, "[]",
            "hc-only idle must not inject without presence authority: {json}"
        );
    }

    #[test]
    fn s_proof_why_producer_journal_path() {
        let dir = std::env::temp_dir().join(format!("fw-sproof-path-{}", std::process::id()));
        let path = journal_file(&dir, "ws1");
        assert_eq!(
            path,
            dir.join("journals").join("doorbell-journal-ws1.jsonl"),
            "journal path contract violated: {path:?}"
        );
    }

    /// x3s2: a project's digest scope is its own workspaces, never the host's.
    ///
    /// Three workspaces are present: the project's canonical label, a
    /// dispatcher carrying the project in its sidecar under a label of its
    /// own, and a third workspace belonging to nobody asked about. The scope
    /// must hold the first two and refuse the third, because the digest's
    /// whole job is answering "what is queued for THIS project".
    #[test]
    fn project_workspaces_scopes_to_the_named_project() {
        let dir = std::env::temp_dir().join(format!("fw-x3s2-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("journals")).unwrap();
        std::fs::create_dir_all(dir.join("doorbell")).unwrap();
        for ws in ["flywheel-beads", "flywheel-other", "adrx1", "session:test"] {
            std::fs::write(
                dir.join("journals")
                    .join(format!("doorbell-journal-{ws}.jsonl")),
                "",
            )
            .unwrap();
        }
        write_state(
            &state_file(&dir, "adrx1"),
            &DoorbellState {
                project: Some("beads".into()),
                ..Default::default()
            },
        )
        .unwrap();
        write_state(
            &state_file(&dir, "session:test"),
            &DoorbellState {
                project: Some("beads".into()),
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(
            dir.join("doorbell")
                .join("flywheel-elm-effect-rs.unanswered"),
            "SomePin\n",
        )
        .unwrap();

        let beads = project_workspaces(&dir, "beads");
        assert!(beads.contains("flywheel-beads"), "{beads:?}");
        assert!(beads.contains("adrx1"), "sidecar mapping lost: {beads:?}");
        assert!(
            beads.contains("session:test"),
            "a session host's unified project record must stay in scope: {beads:?}"
        );
        assert!(
            !beads.contains("flywheel-other"),
            "another project's workspace leaked into the scope: {beads:?}"
        );

        let effect = project_workspaces(&dir, "elm-effect-rs");
        assert_eq!(
            effect.into_iter().collect::<Vec<_>>(),
            vec!["flywheel-elm-effect-rs".to_string()],
            "the canonical label must be claimed from its unanswered file alone"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s_proof_why_fold_reproduces_cmds() {
        let dir = std::env::temp_dir().join(format!("fw-sproof-cmds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let msg = crate::workspace::Msg::Receipt {
            corr: "FM-SPROOF".into(),
            receipt: crate::workspace::Receipt {
                state: "owed".into(),
                wake: "tasked".into(),
                due_at: None,
                result_path: None,
            },
        };
        let (_, cmds) = crate::workspace::tick(&crate::workspace::WorkspaceModel::default(), &msg);
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                crate::workspace::Cmd::SqliteUpsert { corr, .. } if corr == "FM-SPROOF"
            )),
            "seed must produce SqliteUpsert, got {cmds:?}"
        );
        journal_append_workspace(&dir, "ws1", &msg, &cmds, serde_json::json!({}), Some(&[]));
        let entries = journal_read_all(&dir);
        assert_eq!(entries.len(), 1, "roundtrip must read 1 entry: {entries:?}");
        let mut folded = crate::workspace::WorkspaceModel::default();
        for (workspace, entry) in &entries {
            assert_eq!(workspace, "ws1");
            if let Some(ps) = entry.get("pins").and_then(|p| p.as_array()) {
                for pin in ps.iter().filter_map(|v| v.as_str()) {
                    folded.doorbell.index.insert_pin(pin.to_string(), None);
                }
            }
            let m: crate::workspace::Msg =
                serde_json::from_value(entry.get("msg").cloned().unwrap()).unwrap();
            let expected: Vec<crate::workspace::Cmd> =
                serde_json::from_value(entry.get("actions").cloned().unwrap()).unwrap();
            let (n, actual) = crate::workspace::tick(&folded, &m);
            folded = n;
            assert_eq!(
                actual, expected,
                "fold must reproduce recorded Cmds for {m:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s_proof_why_fold_reproduces_prompt_with_pins() {
        let dir = std::env::temp_dir().join(format!("fw-sproof-prompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pins = vec!["BlueRidge".to_string()];
        let mut model = crate::workspace::WorkspaceModel::default();
        for p in &pins {
            model.doorbell.index.insert_pin(p.clone(), None);
        }
        let idle = crate::workspace::Msg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        };
        // The journal records what the fold EMITTED, so the seed keeps the
        // actions too: an idle edge now asks for the inbox (bd-0uzrq.2), and a
        // replay that emitted nothing would no longer match its own record.
        let (seeded, idle_cmds) = crate::workspace::tick(&model, &idle);
        model = seeded;
        let presence = crate::workspace::Msg::Presence {
            pin: "BlueRidge".into(),
            state: "idle".into(),
        };
        let (seeded, presence_cmds) = crate::workspace::tick(&model, &presence);
        model = seeded;
        let msg = crate::workspace::Msg::WatchNdjson {
            line: r#"{"kind":14,"id":"u1","tags":[["p","BlueRidge"],["toron-kind","request-release"]],"content":"release?"}"#.to_string(),
        };
        let (next, cmds) = crate::workspace::tick(&model, &msg);
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                crate::workspace::Cmd::Prompt { pin, .. } if pin == "BlueRidge"
            )),
            "seed must produce a Prompt, got {cmds:?}"
        );
        let _ = next;
        journal_append_workspace(
            &dir,
            "ws1",
            &presence,
            &presence_cmds,
            serde_json::json!({}),
            Some(&pins),
        );
        journal_append_workspace(
            &dir,
            "ws1",
            &idle,
            &idle_cmds,
            serde_json::json!({}),
            Some(&pins),
        );
        journal_append_workspace(&dir, "ws1", &msg, &cmds, serde_json::json!({}), Some(&pins));
        let entries = journal_read_all(&dir);
        assert_eq!(entries.len(), 3, "roundtrip must read 3 entries");
        let mut folded = crate::workspace::WorkspaceModel::default();
        for (workspace, entry) in &entries {
            assert_eq!(workspace, "ws1");
            if let Some(ps) = entry.get("pins").and_then(|p| p.as_array()) {
                for pin in ps.iter().filter_map(|v| v.as_str()) {
                    folded.doorbell.index.insert_pin(pin.to_string(), None);
                }
            }
            let m: crate::workspace::Msg =
                serde_json::from_value(entry.get("msg").cloned().unwrap()).unwrap();
            let expected: Vec<crate::workspace::Cmd> =
                serde_json::from_value(entry.get("actions").cloned().unwrap()).unwrap();
            let (n, actual) = crate::workspace::tick(&folded, &m);
            folded = n;
            assert_eq!(
                actual, expected,
                "fold must reproduce recorded Cmds exactly, including Prompt"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edge_triage_journal_roundtrip_full_cycle() {
        use crate::workspace::{Cmd, Msg, WorkspaceModel};
        let dir = std::env::temp_dir().join(format!("fw-edge-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pins = vec!["BlueRidge".to_string()];
        let mut model = WorkspaceModel::default();
        for p in &pins {
            model.doorbell.index.insert_pin(p.clone(), None);
        }
        let presence = Msg::Presence {
            pin: "BlueRidge".into(),
            state: "idle".into(),
        };
        let (next, cmds) = crate::workspace::tick(&model, &presence);
        assert_eq!(cmds, [] as [crate::workspace::Cmd; 0]);
        journal_append_workspace(
            &dir,
            "ws1",
            &presence,
            &cmds,
            serde_json::json!({}),
            Some(&pins),
        );
        model = next;
        let idle = Msg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        };
        let (next, cmds) = crate::workspace::tick(&model, &idle);
        journal_append_workspace(
            &dir,
            "ws1",
            &idle,
            &cmds,
            serde_json::json!({}),
            Some(&pins),
        );
        model = next;
        let rows = [
            r#"{"kind":9,"id":"b1","tags":[["h","ch-1"]],"content":"room talk"}"#,
            r#"{"kind":9,"id":"r1","tags":[["p","BlueRidge"],["h","ch-1"]],"content":"@BlueRidge hi"}"#,
            r#"{"kind":43001,"id":"c1","tags":[["p","BlueRidge"],["h","steer-x"]],"content":"job ready"}"#,
            r#"{"kind":14,"id":"u1","tags":[["p","BlueRidge"],["toron-kind","request-release"]],"content":"release?"}"#,
        ];
        for line in rows {
            let msg = Msg::WatchNdjson {
                line: line.to_string(),
            };
            let (next, cmds) = crate::workspace::tick(&model, &msg);
            journal_append_workspace(&dir, "ws1", &msg, &cmds, serde_json::json!({}), Some(&pins));
            model = next;
        }
        let prompts: Vec<_> = model
            .wake
            .digests
            .iter()
            .filter(|e| e.kind == "urgent-prompt")
            .collect();
        assert_eq!(
            prompts.len(),
            1,
            "urgent row recorded once: {:?}",
            model.wake.digests
        );
        let entries = journal_read_all(&dir);
        assert_eq!(entries.len(), 6, "presence+idle+4 rows round-trip");
        let mut folded = WorkspaceModel::default();
        let mut live_prompts = 0;
        for (workspace, entry) in &entries {
            assert_eq!(workspace, "ws1");
            if let Some(ps) = entry.get("pins").and_then(|p| p.as_array()) {
                for pin in ps.iter().filter_map(|v| v.as_str()) {
                    folded.doorbell.index.insert_pin(pin.to_string(), None);
                }
            }
            let m: Msg = serde_json::from_value(entry.get("msg").cloned().unwrap()).unwrap();
            let expected: Vec<Cmd> =
                serde_json::from_value(entry.get("actions").cloned().unwrap()).unwrap();
            let (n, actual) = crate::workspace::tick(&folded, &m);
            folded = n;
            assert_eq!(actual, expected, "fold reproduces recorded Cmds for {m:?}");
            live_prompts += actual
                .iter()
                .filter(|c| matches!(c, Cmd::Prompt { .. }))
                .count();
        }
        assert_eq!(live_prompts, 1, "only the urgent row injects on refold");
        assert_eq!(
            folded.wake.digests.len(),
            2,
            "captain entry plus urgent record: {:?}",
            folded.wake.digests
        );
        assert!(
            folded.wake_counters.get("routine").copied().unwrap_or(0) >= 1
                && folded.wake_counters.get("benign").copied().unwrap_or(0) >= 1,
            "markers advance on refold: {:?}",
            folded.wake_counters
        );
        let (drained, cmds) = crate::workspace::tick(&folded, &Msg::Tick { now: 1_000_000 });
        assert!(
            cmds.iter().any(|c| matches!(c, Cmd::Digest { .. })),
            "digest batch emits: {cmds:?}"
        );
        assert_eq!(
            drained.wake.digests,
            [] as [doorbell_core::wake_core::DigestEntry; 0]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "bd-l72k LIVE probe: needs live toron daemon + flywheel project + TurquoiseSparrow pin"]
    fn edge_triage_live_probe_urgent_only_injects() {
        use std::process::Command;
        let proj = "flywheel";
        let pin = "TurquoiseSparrow";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let marker = format!("edge-probe-{}-{}", std::process::id(), now);
        let run = |args: &[&str]| -> String {
            let out = Command::new("toron")
                .args(args)
                .output()
                .expect("toron CLI on PATH for live probe");
            assert!(
                out.status.success(),
                "live probe needs the toron CLI to succeed: {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        run(&[
            "channel",
            "create",
            "edge-triage-probe",
            "--name",
            "edge-triage-probe",
            "--project",
            proj,
            "--as",
            pin,
        ]);
        run(&[
            "channel",
            "join",
            "edge-triage-probe",
            "--project",
            proj,
            "--as",
            pin,
        ]);
        run(&[
            "channel",
            "post",
            "edge-triage-probe",
            "--project",
            proj,
            "--as",
            pin,
            "--body",
            &format!("benign noise {marker}"),
        ]);
        run(&[
            "mail",
            "send",
            "--project",
            proj,
            "--as",
            pin,
            "--to",
            pin,
            "--subject",
            &format!("urgent {marker}"),
            "--body",
            "release please",
            "--importance",
            "urgent",
        ]);
        let mut benign_line = None;
        for _ in 0..3 {
            let out = run(&[
                "watch",
                "--project",
                proj,
                "--kinds",
                "9",
                "--channel",
                "edge-triage-probe",
                "--once",
                "--timeout-ms",
                "8000",
            ]);
            benign_line = out.lines().find_map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).ok()?;
                if v.get("content")
                    .and_then(|c| c.as_str())
                    .is_some_and(|c| c.contains(&marker))
                {
                    Some(l.to_string())
                } else {
                    None
                }
            });
            if benign_line.is_some() {
                break;
            }
        }
        let benign_line = benign_line.expect("live probe must observe its benign post");
        let mut urgent_row: Option<serde_json::Value> = None;
        for _ in 0..5 {
            let out = Command::new("flywheel")
                .args([
                    "mail",
                    "inbox",
                    proj,
                    "--as",
                    pin,
                    "--since",
                    "1970-01-01T00:00:00Z",
                    "--json",
                ])
                .output()
                .expect("flywheel CLI on PATH for live probe");
            if let Ok(v) =
                serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&out.stdout))
            {
                let items = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    vec![v]
                };
                urgent_row = items.into_iter().find(|r| {
                    r.get("subject")
                        .and_then(|s| s.as_str())
                        .is_some_and(|s| s.contains(&marker))
                });
            }
            if urgent_row.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        let urgent_row = urgent_row.expect("live probe must observe its urgent mail");
        let mut model = crate::workspace::WorkspaceModel::default();
        model.doorbell.index = SelfIndex::from_pins([pin.to_string()]);
        model
            .doorbell
            .statuses
            .insert(pin.to_string(), "idle".into());
        model.presence.insert(
            pin.to_string(),
            crate::workspace::Presence::from_str("idle"),
        );
        let (m1, cmds1) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::WatchNdjson { line: benign_line },
        );
        assert!(
            cmds1
                .iter()
                .all(|c| !matches!(c, crate::workspace::Cmd::Prompt { .. })),
            "live benign noise spends zero prompts: {cmds1:?}"
        );
        let (m2, cmds2) = crate::workspace::tick(
            &m1,
            &crate::workspace::Msg::InboxRows {
                rows: vec![urgent_row],
                pin: pin.to_string(),
            },
        );
        let urgent_prompts: Vec<_> = cmds2
            .iter()
            .filter_map(|c| match c {
                crate::workspace::Cmd::Prompt { pin, line, .. } => {
                    Some((pin.clone(), line.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            urgent_prompts.len(),
            1,
            "live urgent mail injects exactly once, got {urgent_prompts:?}"
        );
        let _ = m2;
    }

    #[test]
    fn s_proof_why_fold_without_pins_never_invents_idle() {
        let mut folded = crate::workspace::WorkspaceModel::default();
        let m = crate::workspace::Msg::WatchNdjson {
            line: kind9_at_blueridge().to_string(),
        };
        let (_, cmds) = crate::workspace::tick(&folded, &m);
        assert!(
            cmds.iter()
                .all(|c| !matches!(c, crate::workspace::Cmd::Prompt { .. })),
            "pins-less fold must never invent a Prompt, got {cmds:?}"
        );
        let _ = &mut folded;
    }

    #[test]
    fn sc_d3_working_queues_then_drains_on_idle() {
        let mut model = crate::workspace::WorkspaceModel::default();
        model
            .doorbell
            .statuses
            .insert("BlueRidge".into(), "working".into());
        model.doorbell.index = SelfIndex::from_pins(["BlueRidge"]);
        let (next, cmds) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::WatchNdjson {
                line: kind9_at_blueridge().to_string(),
            },
        );
        let prompts: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                crate::workspace::Cmd::Prompt { pin, line, .. } => {
                    Some((pin.clone(), line.clone()))
                }
                _ => None,
            })
            .collect();
        assert!(prompts.is_empty(), "working pin must not inject");
        assert_eq!(next.doorbell.queues.get("BlueRidge").map(Vec::len), Some(1));
        let mut next = next;
        next.presence.insert(
            "BlueRidge".into(),
            crate::workspace::Presence::from_str("idle"),
        );
        let (next2, cmds2) = crate::workspace::tick(
            &next,
            &crate::workspace::Msg::PlaneStatus {
                pin: "BlueRidge".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        let drained: Vec<_> = cmds2
            .iter()
            .filter_map(|c| match c {
                crate::workspace::Cmd::Prompt { pin, line, .. } => {
                    Some((pin.clone(), line.clone()))
                }
                _ => None,
            })
            .collect();
        assert!(
            drained.is_empty(),
            "bd-l72k: drained routine wakes spend zero prompts, got {drained:?}"
        );
        assert!(
            next2
                .doorbell
                .queues
                .get("BlueRidge")
                .is_none_or(Vec::is_empty),
            "drain still empties the doorbell queue"
        );
    }

    #[test]
    fn sc_d1_kind9_npub_p_tag_rings_pin() {
        let npub = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        let line = format!(
            r#"{{"kind":9,"id":"ab","tags":[["p","{npub}"],["toron-kind","ack-sla-expired"],["h","steer-x"]],"content":"sealed"}}"#
        );
        let mut index = SelfIndex::default();
        index.insert_pin("BlueRidge".into(), Some(npub.into()));
        index.insert_pin("LilacChapel".into(), None);
        let mut model = crate::workspace::WorkspaceModel::default();
        model
            .doorbell
            .statuses
            .insert("BlueRidge".into(), "idle".into());
        model
            .doorbell
            .statuses
            .insert("LilacChapel".into(), "idle".into());
        model.doorbell.index = index;
        model.presence.insert(
            "BlueRidge".into(),
            crate::workspace::Presence::from_str("idle"),
        );
        let (_, cmds) =
            crate::workspace::tick(&model, &crate::workspace::Msg::WatchNdjson { line });
        let prompts: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                crate::workspace::Cmd::Prompt { pin, line, .. } => {
                    Some((pin.clone(), line.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            prompts.len(),
            1,
            "npub p-tag must resolve to pin, got {prompts:?}"
        );
        assert_eq!(prompts[0].0, "BlueRidge");
        assert!(prompts[0].1.contains("[wake]"));
    }

    #[test]
    fn sc_d1_kind9_at_pin_in_content_rings_without_pin_p_tag() {
        let npub = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        let line = format!(
            r#"{{"kind":9,"id":"ab","tags":[["p","{npub}"],["h","steer-x"]],"content":"@BlueRidge take the repro"}}"#
        );
        let mut model = crate::workspace::WorkspaceModel::default();
        model
            .doorbell
            .statuses
            .insert("BlueRidge".into(), "idle".into());
        model.doorbell.index = SelfIndex::from_pins(["BlueRidge"]);
        model.presence.insert(
            "BlueRidge".into(),
            crate::workspace::Presence::from_str("idle"),
        );
        model
            .doorbell
            .index
            .insert_pin("BlueRidge".into(), Some(npub.into()));
        let targets = watch_targets(&line, &model.doorbell.index);
        assert_eq!(
            targets,
            vec!["BlueRidge".to_string()],
            "content @pin must route even when p is npub, got {targets:?}"
        );
    }

    #[test]
    fn sc_d2_inbox_request_release_rings() {
        let raw = r#"{"importance":"high","tags":[["toron-kind","request-release"]],"created_ts":"2026-08-20T00:00:01Z"}"#;
        let (class, hint) = parse_inbox_item(&serde_json::from_str(raw).unwrap()).expect("ring");
        assert_eq!(class, EventClass::RequestRelease);
        assert!(hint.contains("toron next"));
    }

    #[test]
    fn sc_d2_routine_inbox_is_a_wake_not_a_silent_drop() {
        // bd-0uzrq.8: SC-D2 read "routine inbox does not ring" from a fold that
        // DROPPED the row entirely, which is how a captain brief vanished while
        // a peer wake rang. Routine mail is now a wake of the lowest ringing
        // class; only a machine notice is silent.
        let raw = r#"{"importance":"normal","ack_only":false}"#;
        let (class, _hint) = parse_inbox_item(&serde_json::from_str(raw).unwrap())
            .expect("routine mail is a wake, never silence");
        assert_eq!(class, EventClass::PlanePMail);
        let ack_only = r#"{"importance":"normal","ack_only":true}"#;
        assert!(
            parse_inbox_item(&serde_json::from_str(ack_only).unwrap()).is_none(),
            "ack-only rows stay out of the wake path"
        );
    }

    #[test]
    fn plane_p_urgent_injects_when_idle() {
        use crate::workspace::{Msg, WorkspaceModel};
        let mut model = WorkspaceModel::default();
        model.doorbell.index.insert_pin("BlueRidge".into(), None);
        model.presence.insert(
            "BlueRidge".into(),
            crate::workspace::Presence::from_str("idle"),
        );
        let (model, _) = crate::workspace::tick(
            &model,
            &Msg::PlaneStatus {
                pin: "BlueRidge".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        let row = serde_json::json!({
            "importance": "urgent",
            "created_ts": "2026-08-20T00:00:02Z",
        });
        let (_, cmds) = crate::workspace::tick(
            &model,
            &Msg::InboxRows {
                rows: vec![row],
                pin: "BlueRidge".into(),
            },
        );
        let prompts: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                crate::workspace::Cmd::Prompt { pin, line, .. } => {
                    Some((pin.clone(), line.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].1.contains("[wake]"));
        assert!(prompts[0].1.contains("toron next"));
        let raw = r#"{"messages":[{"importance":"urgent","created_ts":"2026-08-20T00:00:02Z"}]}"#;
        assert_eq!(
            inbox_high_water(raw).as_deref(),
            Some("2026-08-20T00:00:02Z")
        );
    }

    #[test]
    fn inbox_high_water_reads_created_ts_us_from_live_json() {
        let us = chrono::DateTime::parse_from_rfc3339("2026-08-20T00:00:02Z")
            .unwrap()
            .timestamp_micros();
        let raw = format!(
            r#"{{"messages":[{{"importance":"urgent","created_ts_us":{us},"body_md":"hi"}}]}}"#
        );
        let hw = inbox_high_water(&raw).expect("high-water from created_ts_us");
        let got = parse_rfc3339_micros(&hw).expect("hw is RFC3339");
        assert_eq!(got, us, "cursor must follow rumor time, not wall-clock now");
    }

    #[test]
    fn the_fourth_prompt_in_thirty_minutes_is_digested() {
        // ADR default PinBudget = 3 prompts / 30 min. The 4th mail in the
        // window must be dropped by take_allowed (the caller digests it).
        let mut budgets = BTreeMap::new();
        let injects: Vec<(String, String)> = (1..=4)
            .map(|i| ("PinA".to_string(), format!("mail {i}")))
            .collect();
        let allowed = take_allowed(injects, &mut budgets, 1_000);
        assert_eq!(allowed.len(), 3, "the 4th prompt is over budget");
        assert_eq!(allowed[2].1, "mail 3");
    }

    #[test]
    fn budget_stops_after_max_prompts() {
        let mut budgets = BTreeMap::new();
        budgets.insert("BlueRidge".into(), PinBudget::new(30, 1, 0));
        let injects = vec![
            ("BlueRidge".into(), "[doorbell] a".into()),
            ("BlueRidge".into(), "[doorbell] b".into()),
        ];
        let out = take_allowed(injects, &mut budgets, 10);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, "[doorbell] a");
    }

    #[test]
    fn budget_rolls_after_window() {
        let mut budgets = BTreeMap::new();
        budgets.insert("BlueRidge".into(), PinBudget::new(1, 1, 0));
        let out = take_allowed(
            vec![("BlueRidge".into(), "[doorbell] a".into())],
            &mut budgets,
            0,
        );
        assert_eq!(out.len(), 1);
        let out = take_allowed(
            vec![("BlueRidge".into(), "[doorbell] b".into())],
            &mut budgets,
            10,
        );
        assert!(out.is_empty(), "still within 1m window");
        let out = take_allowed(
            vec![("BlueRidge".into(), "[doorbell] c".into())],
            &mut budgets,
            70,
        );
        assert_eq!(out.len(), 1, "rolling window should refill after 1m");
    }

    #[test]
    fn identity_prime_is_one_ascii_line() {
        let line = identity_prime("flywheel-toron-coder", "BlueRidge", "toron");
        assert!(line.contains("You are flywheel-toron-coder"));
        assert!(line.contains("your mail pin is BlueRidge (project toron)"));
        assert!(
            line.contains("toron presence publish --project toron --as BlueRidge --state idle")
        );
        assert!(line.contains("Guard blocks"));
        assert!(line.is_ascii());
        assert!(!line.chars().any(char::is_control));
    }

    #[test]
    fn sc_d5_status_line_up_and_down() {
        let dir = std::env::temp_dir().join(format!("fw-doorbell-st-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("doorbell"));
        assert_eq!(dispatcher_status_line(&dir, "w1"), "dispatcher: down");
        write_state(
            &state_file(&dir, "w1"),
            &DoorbellState {
                pid: Some(std::process::id()),
                ..Default::default()
            },
        )
        .expect("pid");
        let line = dispatcher_status_line(&dir, "w1");
        assert!(line.starts_with("dispatcher: up"), "{line}");
        let _ = std::fs::remove_file(state_file(&dir, "w1"));
        assert_eq!(dispatcher_status_line(&dir, "w1"), "dispatcher: down");
        write_state(
            &state_file(&dir, "w1"),
            &DoorbellState {
                pid: Some(999_998),
                ..Default::default()
            },
        )
        .expect("stale");
        stop(&dir, "w1");
        assert!(!state_file(&dir, "w1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatcher_token_absent_down_up() {
        let dir = std::env::temp_dir().join(format!("fw-doorbell-token-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("doorbell"));
        assert_eq!(dispatcher_token(&dir, "w1"), "absent");
        write_state(
            &state_file(&dir, "w1"),
            &DoorbellState {
                pid: Some(999_998),
                ..Default::default()
            },
        )
        .expect("stale");
        assert_eq!(dispatcher_token(&dir, "w1"), "down");
        write_state(
            &state_file(&dir, "w1"),
            &DoorbellState {
                pid: Some(std::process::id()),
                ..Default::default()
            },
        )
        .expect("live");
        assert_eq!(dispatcher_token(&dir, "w1"), "up");
        let _ = std::fs::remove_file(state_file(&dir, "w1"));
        assert_eq!(dispatcher_token(&dir, "w1"), "absent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn candidate_workspaces_includes_swarm_label_when_registry_empty() {
        let keys = candidate_workspaces("flywheel-toron", None, &[]);
        assert_eq!(keys, vec!["flywheel-toron".to_string()]);
        let keys = candidate_workspaces("flywheel-toron", Some("custom-ws"), &[]);
        assert!(keys.contains(&"flywheel-toron".to_string()));
        assert!(keys.contains(&"custom-ws".to_string()));
    }

    #[test]
    fn preferred_workspace_ignores_stale_meta() {
        let token = |l: &str| match l {
            "flywheel-toron" => "down",
            "adrx28" => "absent",
            _ => "absent",
        };
        assert_eq!(
            preferred_workspace("flywheel-toron", Some("adrx28"), token),
            "flywheel-toron"
        );
        let live = |l: &str| match l {
            "flywheel-toron" => "up",
            _ => "absent",
        };
        assert_eq!(
            preferred_workspace("flywheel-toron", Some("adrx28"), live),
            "flywheel-toron"
        );
    }

    #[test]
    fn hear_pubkey_clears_pending() {
        let mut h = HearTracker::default();
        let npub = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        h.note_inject("PaleHarbor", Some(npub), 10);
        h.note_heard_pubkey(npub);
        assert_eq!(h.unanswered_pins(), [] as [String; 0]);
        assert_eq!(h.expire(200, UNANSWERED_SECS), [] as [String; 0]);
    }

    #[test]
    fn hear_timeout_marks_unanswered() {
        let mut h = HearTracker::default();
        h.note_inject("PaleHarbor", None, 10);
        assert_eq!(
            h.expire(10 + UNANSWERED_SECS - 1, UNANSWERED_SECS),
            [] as [String; 0]
        );
        let expired = h.expire(10 + UNANSWERED_SECS, UNANSWERED_SECS);
        assert_eq!(expired, vec!["PaleHarbor".to_string()]);
        assert_eq!(h.unanswered_pins(), vec!["PaleHarbor".to_string()]);
    }

    #[test]
    fn hear_after_unanswered_clears() {
        let mut h = HearTracker::default();
        h.note_inject("PaleHarbor", None, 0);
        let _ = h.expire(UNANSWERED_SECS, UNANSWERED_SECS);
        h.note_heard_pin("PaleHarbor");
        assert_eq!(h.unanswered_pins(), [] as [String; 0]);
    }

    #[test]
    fn hear_npub_filled_late_still_matches() {
        let mut h = HearTracker::default();
        let npub = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        h.note_inject("PaleHarbor", None, 10);
        h.remember_npub("PaleHarbor", Some(npub));
        h.note_heard_pubkey(npub);
        assert_eq!(
            h.expire(10 + UNANSWERED_SECS, UNANSWERED_SECS),
            [] as [String; 0]
        );
        assert_eq!(h.unanswered_pins(), [] as [String; 0]);
    }

    #[test]
    fn hear_late_post_clears_unanswered() {
        let mut h = HearTracker::default();
        let npub = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        h.note_inject("PaleHarbor", Some(npub), 0);
        let _ = h.expire(UNANSWERED_SECS, UNANSWERED_SECS);
        assert_eq!(h.unanswered_pins(), vec!["PaleHarbor".to_string()]);
        h.note_heard_pubkey(npub);
        assert_eq!(h.unanswered_pins(), [] as [String; 0]);
    }

    #[test]
    fn report_text_names_unanswered_pins() {
        let dir = std::env::temp_dir().join(format!("fw-hear-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("doorbell"));
        write_unanswered(
            &unanswered_file(&dir, "w1"),
            &["PaleHarbor".into(), "LiveWillow".into()],
        )
        .expect("write");
        let text = report_text(&dir, "w1");
        assert!(text.contains("dispatcher: down"), "{text}");
        assert!(
            text.contains("doorbell: unanswered pin=") && text.contains("PaleHarbor"),
            "{text}"
        );
        stop(&dir, "w1");
        assert_eq!(
            read_unanswered(&unanswered_file(&dir, "w1")),
            [] as [String; 0]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_pubkey_from_live_shape() {
        let line = r#"{"kind":9,"id":"ab","pubkey":"AABBCC","tags":[],"content":"hi"}"#;
        assert_eq!(watch_pubkey(line).as_deref(), Some("aabbcc"));
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fw-gen-{name}-{}", std::process::id()));
        let _ = fs::create_dir_all(d.join("doorbell"));
        d
    }

    #[test]
    fn gen_roundtrip_via_state_file() {
        let dir = scratch("rt");
        let path = gen_file(&dir, "w1");
        let record = WatcherGen {
            started_unix: 10,
            binary_mtime_unix: 5,
            binary_len: 77,
            binary_hash: String::new(),
        };
        write_gen(&path, &record).expect("write");
        assert_eq!(read_gen(&path), Some(record));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_write_preserves_lease_and_respawn_drops_absent_generation() {
        let dir = scratch("state-lease");
        let path = state_file(&dir, "w1");
        let record = WatcherGen {
            started_unix: 10,
            binary_mtime_unix: 5,
            binary_len: 77,
            binary_hash: String::new(),
        };
        write_state(
            &path,
            &DoorbellState {
                pid: Some(999_997),
                project: Some("proj".into()),
                generation: Some(record),
            },
        )
        .expect("initial state");
        let lease = doorbell_rt::lease::acquire_lease(&dir, "w1", 100).expect("lease");
        write_state(
            &path,
            &DoorbellState {
                pid: Some(999_998),
                project: Some("proj".into()),
                generation: None,
            },
        )
        .expect("respawn state");
        let state = read_state(&dir, "w1").expect("state");
        assert_eq!(state.pid, Some(999_998), "respawn replaces the pid");
        assert!(state.generation.is_none(), "absent generation is removed");
        assert_eq!(
            doorbell_rt::lease::read_lease(&dir, "w1"),
            Some(lease),
            "a dispatcher write keeps the owner lease"
        );
        stop(&dir, "w1");
        assert!(read_state(&dir, "w1").is_none());
        assert!(doorbell_rt::lease::read_lease(&dir, "w1").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn respawn_cycle_replaces_pid_and_generation() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("respawn");
        let exe = dir.join("fake-doorbell");
        fs::write(&exe, "#!/bin/sh\nexec sleep 30\n").expect("fake exe");
        let mut permissions = fs::metadata(&exe).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&exe, permissions).expect("chmod");

        spawn_child_in(&exe, &dir, "proj", "w1", &dir).expect("first spawn");
        let first = read_state(&dir, "w1").expect("first state");
        assert_eq!(first.project.as_deref(), Some("proj"));
        assert!(first.pid.is_some_and(pid_alive));
        stop(&dir, "w1");
        assert!(read_state(&dir, "w1").is_none());

        spawn_child_in(&exe, &dir, "proj", "w1", &dir).expect("second spawn");
        let second = read_state(&dir, "w1").expect("second state");
        assert!(second.pid.is_some_and(pid_alive));
        assert_ne!(first.pid, second.pid, "respawn installs the new child pid");
        assert!(second.generation.is_some(), "respawn captures a generation");
        stop(&dir, "w1");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A respawn into a new workspace leaves exactly one dispatcher per
    /// project: the old workspace's record is retired, another project's
    /// record and this workspace's own are kept.
    #[test]
    fn starting_a_dispatcher_retires_the_same_projects_other_workspaces() {
        let dir = tempfile::tempdir().expect("state dir");
        let state_dir = dir.path();
        fs::create_dir_all(state_dir.join("doorbell")).unwrap();
        let write = |ws: &str, project: &str| {
            fs::write(
                state_file(state_dir, ws),
                serde_json::json!({"pid": 999_999_999u32, "project": project}).to_string(),
            )
            .unwrap();
        };
        write("session:old", "wm");
        write("session:new", "wm");
        write("session:other", "elsewhere");
        let retired = retire_other_workspaces(state_dir, "wm", "session:new");
        assert_eq!(retired, vec!["session:old".to_string()]);
        assert!(read_state(state_dir, "session:old").is_none());
        assert!(read_state(state_dir, "session:new").is_some());
        assert!(read_state(state_dir, "session:other").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_running_nudges_and_spawns_nothing_while_the_owner_lease_is_live() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("owner-live");
        let exe = dir.join("fake-doorbell");
        let marker = dir.join("spawned");
        fs::write(
            &exe,
            format!("#!/bin/sh\ntouch {}\nexec sleep 2\n", marker.display()),
        )
        .expect("fake exe");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).expect("chmod");
        doorbell_rt::lease::acquire_lease(&dir, OWNER_LEASE_WORKSPACE, unix_now())
            .expect("owner lease");

        ensure_running(&exe, &dir, "w1", "proj").expect("ensure");

        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(
            !marker.exists(),
            "the owner hosts the loop; no child starts"
        );
        assert!(read_state(&dir, "w1").is_none());
        assert!(take_owner_nudge(&dir), "the caller left a nudge");
        assert!(!take_owner_nudge(&dir), "a nudge is read once");
        stop(&dir, "w1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_running_leaves_the_owner_a_hint_naming_the_project_and_its_dir() {
        let dir = scratch("owner-hint");
        let exe = dir.join("fake-doorbell");
        doorbell_rt::lease::acquire_lease(&dir, OWNER_LEASE_WORKSPACE, unix_now())
            .expect("owner lease");
        let project_dir = dir.join("proj-dir");
        fs::create_dir_all(&project_dir).expect("project dir");
        let arg = project_dir.to_string_lossy().into_owned();

        ensure_running(&exe, &dir, "w1", &arg).expect("ensure");

        let key = doorbell_core::registry_key(&arg);
        let hint = read_owner_hint(&dir, &key).expect("hint under the registry key");
        assert_eq!(hint.project, "proj-dir");
        assert_eq!(hint.env.get("PATH"), None, "only identity vars are carried");
        assert_eq!(
            PathBuf::from(&hint.dir),
            project_dir.canonicalize().expect("canonical")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_child_env_keeps_flywheel_identity_vars_and_drops_secrets() {
        let vars = [
            ("AGENT_NAME", "GateCaptain"),
            ("FLYWHEEL_ROOT", "/r"),
            ("FLYWHEEL_STATE_DIR", "/s"),
            ("TORON_MCP_URL", "http://127.0.0.1:2"),
            ("REX_BLOCK", "block:1"),
            ("XDG_STATE_HOME", "/x"),
            ("TORON_PASSPHRASE", "hunter2"),
            ("FLYWHEEL_OPERATOR_NSEC", "nsec1abc"),
            ("FLYWHEEL_API_TOKEN", "t"),
            ("PATH", "/bin"),
            ("HOME", "/h"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let kept = owner_child_env(vars);
        let names: Vec<&str> = kept.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "AGENT_NAME",
                "FLYWHEEL_ROOT",
                "FLYWHEEL_STATE_DIR",
                "REX_BLOCK",
                "TORON_MCP_URL",
                "XDG_STATE_HOME"
            ]
        );
    }

    #[test]
    fn the_owner_is_off_for_the_env_flag_and_for_the_marker() {
        assert!(owner_enabled_with(None, false));
        assert!(owner_enabled_with(Some("1"), false));
        assert!(!owner_enabled_with(Some("0"), false));
        assert!(!owner_enabled_with(None, true));
    }

    #[cfg(unix)]
    #[test]
    fn a_disabled_owner_lets_ensure_running_spawn_the_old_way() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("owner-disabled");
        let exe = dir.join("fake-doorbell");
        let marker = dir.join("spawned");
        fs::write(
            &exe,
            format!("#!/bin/sh\ntouch {}\nexec sleep 2\n", marker.display()),
        )
        .expect("fake exe");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).expect("chmod");
        doorbell_rt::lease::acquire_lease(&dir, OWNER_LEASE_WORKSPACE, unix_now())
            .expect("owner lease");
        fs::write(owner_disabled_marker(&dir), b"").expect("marker");

        ensure_running(&exe, &dir, "w1", "proj").expect("ensure");

        let mut waited = 0;
        while !marker.exists() && waited < 50 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            waited += 1;
        }
        assert!(marker.exists(), "the per-project path spawns the child");
        assert!(!take_owner_nudge(&dir), "no nudge when the owner is off");
        stop(&dir, "w1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_legacy_heal_lists_only_dead_dispatchers_with_a_project() {
        let dir = scratch("legacy-heal");
        write_state(
            &state_file(&dir, "dead"),
            &DoorbellState {
                pid: Some(u32::MAX - 1),
                project: Some("proj".into()),
                generation: None,
            },
        )
        .expect("state");
        assert_eq!(
            dead_dispatchers(&dir),
            [("dead".to_string(), "proj".to_string())]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_watchdog_leaves_a_live_owner_alone_and_revives_a_stale_one() {
        let dir = scratch("watchdog");
        let revived = std::cell::Cell::new(0);
        let revive = || {
            revived.set(revived.get() + 1);
            Ok("restarted".to_string())
        };
        assert_eq!(
            owner_watchdog(&dir, unix_now(), revive).expect("no lease"),
            ["restarted"]
        );
        let mut lease = doorbell_rt::lease::acquire_lease(&dir, OWNER_LEASE_WORKSPACE, unix_now())
            .expect("owner lease");
        assert!(
            owner_watchdog(&dir, unix_now(), revive)
                .expect("live")
                .is_empty()
        );
        assert_eq!(revived.get(), 1, "a live lease starts nothing");
        let old = unix_now() - 3 * doorbell_rt::lease::LEASE_STALE_SECS;
        assert!(doorbell_rt::lease::refresh_lease(
            &dir,
            OWNER_LEASE_WORKSPACE,
            &mut lease,
            old
        ));
        assert_eq!(
            owner_watchdog(&dir, unix_now(), revive).expect("stale"),
            ["restarted"]
        );
        assert_eq!(revived.get(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unified_state_roundtrips_and_stop_removes_it() {
        let dir = scratch("state");
        let path = state_file(&dir, "w1");
        let record = WatcherGen {
            started_unix: 10,
            binary_mtime_unix: 5,
            binary_len: 77,
            binary_hash: String::new(),
        };
        let state = DoorbellState {
            pid: Some(999_998),
            project: Some("proj".into()),
            generation: Some(record),
        };
        write_state(&path, &state).expect("write state");
        assert_eq!(read_state(&dir, "w1"), Some(state));
        stop(&dir, "w1");
        assert_eq!(read_state(&dir, "w1"), None, "stop removes unified state");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn changed_binary_is_stale_and_refuses_inject() {
        let dir = scratch("chg");
        let exe = dir.join("fake-bin");
        fs::write(&exe, b"v1").expect("exe");
        let record = WatcherGen::capture(&exe, 100).expect("capture");
        assert!(!record.stale(&exe), "unchanged binary is live");
        assert!(inject_allowed(&record, &exe));
        fs::write(&exe, b"v2-longer").expect("rebuild");
        assert!(record.stale(&exe), "changed binary must read stale");
        assert!(
            !inject_allowed(&record, &exe),
            "acceptance: watcher older than its own binary must not inject"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn older_recorded_mtime_same_len_is_stale() {
        let dir = scratch("mt");
        let exe = dir.join("fake-bin-mtime");
        fs::write(&exe, b"abcd").expect("exe");
        let (mtime, len) = binary_identity(&exe).expect("identity");
        let older = WatcherGen {
            started_unix: 0,
            binary_mtime_unix: mtime.max(1) - 1,
            binary_len: len,
            binary_hash: String::new(),
        };
        assert!(older.stale(&exe));
        assert!(!inject_allowed(&older, &exe));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_binary_fails_closed_no_inject() {
        let record = WatcherGen {
            started_unix: 0,
            binary_mtime_unix: 1,
            binary_len: 1,
            binary_hash: String::new(),
        };
        assert!(record.stale(Path::new("/nonexistent/flywheel-bin")));
        assert!(!inject_allowed(
            &record,
            Path::new("/nonexistent/flywheel-bin")
        ));
    }

    #[test]
    fn banner_stamp_carries_up_and_bin_mtime() {
        let record = WatcherGen {
            started_unix: 1700,
            binary_mtime_unix: 1600,
            binary_len: 1,
            binary_hash: String::new(),
        };
        let line = stamp_line(
            &doorbell_line(EventClass::RequestRelease, "toron next"),
            &record,
        );
        assert!(line.contains("a request to release a file"), "{line}");
        assert!(line.contains("Read it with: toron next"), "{line}");
        assert!(line.contains("watcher up=1700"), "{line}");
        assert!(line.contains("bin_mtime=1600"), "{line}");
    }

    #[test]
    fn report_text_carries_generation_when_present() {
        let dir = scratch("rep");
        let record = WatcherGen {
            started_unix: 1234,
            binary_mtime_unix: 1200,
            binary_len: 9,
            binary_hash: String::new(),
        };
        write_state(
            &state_file(&dir, "w9"),
            &DoorbellState {
                generation: Some(record),
                ..Default::default()
            },
        )
        .expect("gen");
        let text = report_text(&dir, "w9");
        assert!(text.contains("dispatcher:"), "{text}");
        assert!(
            text.contains("watcher up=1234") && text.contains("bin_mtime=1200"),
            "{text}"
        );
        assert_eq!(
            report_text(&dir, "w10").lines().next(),
            Some("dispatcher: down"),
            "absent gen keeps the bare shape"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_generation_supersedes_live_pre_fix_watcher() {
        let dir = scratch("lock");
        let pid = pid_file(&dir, "ws");
        write_pid(&pid, 424_242).expect("pid");
        let gpath = gen_file(&dir, "ws");
        let cur = Some((50u64, 10u64));
        assert_eq!(
            inspect_lock_generation(&pid, &gpath, cur, |_| true),
            LockAction::Superseded { pid: 424_242 },
            "alive pid with no gen file = pre-fix watcher, replace it"
        );
        write_gen(
            &gpath,
            &WatcherGen {
                started_unix: 40,
                binary_mtime_unix: 50,
                binary_len: 10,
                binary_hash: String::new(),
            },
        )
        .expect("gen");
        assert_eq!(
            inspect_lock_generation(&pid, &gpath, cur, |_| true),
            LockAction::Attach { pid: 424_242 }
        );
        write_gen(
            &gpath,
            &WatcherGen {
                started_unix: 40,
                binary_mtime_unix: 49,
                binary_len: 10,
                binary_hash: String::new(),
            },
        )
        .expect("gen");
        assert_eq!(
            inspect_lock_generation(&pid, &gpath, cur, |_| true),
            LockAction::Superseded { pid: 424_242 },
            "rebuilt binary supersedes even with a gen file present"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_cleanup_removes_only_orphaned_legacy_sidecars() {
        let dir = scratch("legacy-cleanup");
        for ws in ["dead", "orphan", "live", "unreadable"] {
            write_gen(
                &gen_file(&dir, ws),
                &WatcherGen {
                    started_unix: 1,
                    binary_mtime_unix: 1,
                    binary_len: 1,
                    binary_hash: String::new(),
                },
            )
            .expect("gen");
            fs::write(project_sidecar(&dir, ws), "proj").expect("project");
        }
        write_pid(&pid_file(&dir, "dead"), 999_998).expect("dead pid");
        write_pid(&pid_file(&dir, "live"), std::process::id()).expect("live pid");
        fs::write(pid_file(&dir, "unreadable"), "not-a-pid\n").expect("bad pid");

        assert_eq!(cleanup_legacy_sidecars(&dir), 5);
        for ws in ["live", "unreadable"] {
            assert!(pid_file(&dir, ws).exists(), "{ws} pid preserved");
            assert!(gen_file(&dir, ws).exists(), "{ws} gen preserved");
            assert!(project_sidecar(&dir, ws).exists(), "{ws} project preserved");
        }
        for ws in ["dead", "orphan"] {
            assert!(!pid_file(&dir, ws).exists(), "{ws} pid removed");
            assert!(!gen_file(&dir, ws).exists(), "{ws} gen removed");
            assert!(!project_sidecar(&dir, ws).exists(), "{ws} project removed");
        }
        assert_eq!(cleanup_legacy_sidecars(&dir), 0, "sweep is idempotent");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_clears_generation_file() {
        let dir = scratch("stop");
        write_state(
            &state_file(&dir, "wst"),
            &DoorbellState {
                generation: Some(WatcherGen {
                    started_unix: 1,
                    binary_mtime_unix: 1,
                    binary_len: 1,
                    binary_hash: String::new(),
                }),
                ..Default::default()
            },
        )
        .expect("gen");
        stop(&dir, "wst");
        assert!(read_state(&dir, "wst").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wake state round-trips through disk: since_by_pin high-waters + the
    /// last-wake stamp survive a dispatcher crash (at-least-once redelivery
    /// reads the same file on restart).
    #[test]
    fn wake_state_roundtrips_through_disk() {
        let dir = std::env::temp_dir().join(format!("dbllngf-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = wake_state_file(&dir, "wst");
        let mut st = WakeState::default();
        st.since_by_pin
            .insert("QuietFjord".into(), "2026-08-23T01:00:00Z".into());
        st.since_by_pin
            .insert("IronHarbor".into(), "2026-08-23T02:00:00Z".into());
        note_wake(&mut st, "QuietFjord", 1_787_440_000);
        save_wake_state(&path, &st).expect("save");

        let back = load_wake_state(&path);
        assert_eq!(
            back.since_by_pin.get("QuietFjord").map(String::as_str),
            Some("2026-08-23T01:00:00Z")
        );
        assert_eq!(back.last_wake_unix, Some(1_787_440_000));
        assert_eq!(back.last_wake_pin.as_deref(), Some("QuietFjord"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-7qg6: one writer, one ratchet — a same-second or behind stamp is
    /// refused so rapid double prompts cannot fake liveness for `send --wait`.
    #[test]
    fn note_wake_refuses_non_advancing_stamp() {
        let mut st = WakeState::default();
        assert!(note_wake(&mut st, "A", 100));
        assert_eq!(st.last_wake_unix, Some(100));
        assert_eq!(st.last_wake_pin.as_deref(), Some("A"));
        assert!(
            !note_wake(&mut st, "B", 100),
            "same-second re-note must not bump"
        );
        assert!(
            !note_wake(&mut st, "B", 99),
            "behind stamp must not clobber"
        );
        assert_eq!(st.last_wake_unix, Some(100));
        assert_eq!(st.last_wake_pin.as_deref(), Some("A"));
        assert!(note_wake(&mut st, "B", 101));
        assert_eq!(st.last_wake_pin.as_deref(), Some("B"));
    }

    /// A missing/corrupt wake state file loads as DEFAULT (never a crash) —
    /// at-least-once degrades to re-delivery, which is idempotent.
    #[test]
    fn load_wake_state_defaults_on_missing_or_corrupt() {
        let dir = std::env::temp_dir().join(format!("dbllngf-miss-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let st = load_wake_state(&wake_state_file(&dir, "nope"));
        assert!(st.since_by_pin.is_empty());
        assert!(st.last_wake_unix.is_none());
        let corrupt = dir.join("corrupt.json");
        std::fs::write(&corrupt, "{not json").unwrap();
        assert!(load_wake_state(&corrupt).since_by_pin.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Heal scope: the dispatcher key is the workspace LABEL (the pid/gen
    /// file stem `swarm_label` writes), NEVER the hc pane-id prefix —
    /// a label-keyed heal finds the real pid files (bd-durable-doorbell-
    /// lngf graduation finding: w8B vs flywheel-flywheel).
    #[test]
    fn wake_state_file_uses_workspace_label_key() {
        let dir = std::env::temp_dir().join(format!("dbllngf-label-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = wake_state_file(&dir, "flywheel-flywheel");
        assert!(
            path.to_string_lossy()
                .contains("doorbell-wake-flywheel-flywheel")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gs006_mail_delivered_kind9_is_mail_not_channel() {
        let line = r#"{"kind":9,"id":"aa","tags":[["p","BlueRidge"],["t","flywheel"],["toron-kind","mail-delivered"],["h","thread-123"]],"content":"sealed"}"#;
        let (class, hint) = parse_watch_ndjson(line, &SelfIndex::from_pins(["BlueRidge"]))
            .expect("mail-delivered must ring");
        assert_ne!(
            class,
            EventClass::Channel,
            "mail-delivered must not be Channel"
        );
        assert_eq!(
            class,
            EventClass::PlanePMail,
            "mail-delivered is routine inbox-pull, urgency comes from the fold"
        );
        assert!(
            hint.contains("toron next"),
            "hint must be mail inbox, got {hint}"
        );
    }

    /// bd-pe5o: live kind-9 channel-post frame contract. A real
    /// `channel post --mention` frame (h channel tag + t project tag +
    /// p npub-hex tag + @Pin content, exactly as toron emits) must ring
    /// Channel for the mentioned pin. Tripwire for the post-to-wake path:
    /// when wakes stop arriving, this test says whether the flywheel half
    /// still holds its end of the seam.
    #[test]
    fn doorbell_wake_kind9_mention_post_rings_channel() {
        let mut index = SelfIndex::default();
        index.insert_pin(
            "BrightBadger".into(),
            Some("699d97318e69efb667767a917972bebf396d63a10bd6d68bec01e698a903b746".into()),
        );
        let line = r#"{"kind":9,"id":"17baed1e20b74f424c1c2117bdf7b0b334d928bec923b7194c46cf33116b8b49","tags":[["h","steer-flywheel"],["t","flywheel"],["p","699d97318e69efb667767a917972bebf396d63a10bd6d68bec01e698a903b746"]],"content":"@BrightBadger wake probe4 bd-pe5o"}"#;
        let (class, _) = parse_watch_ndjson(line, &index).expect("mention post must ring");
        assert_eq!(class, EventClass::Channel);
        let bare = r#"{"kind":9,"id":"cc","tags":[["h","steer-flywheel"],["t","flywheel"]],"content":"@BrightBadger ping"}"#;
        let (class, _) = parse_watch_ndjson(bare, &index).expect("@mention must ring");
        assert_eq!(class, EventClass::Channel);
        let chatter = r#"{"kind":9,"id":"dd","tags":[["h","steer-flywheel"],["t","flywheel"]],"content":"hello room"}"#;
        assert!(parse_watch_ndjson(chatter, &index).is_none());
    }

    #[test]
    fn gs006_kind39002_join_leave_rings_when_addressed() {
        let line = r#"{"kind":39002,"id":"bb","tags":[["p","BlueRidge"],["t","flywheel"]],"content":"join"}"#;
        let (class, _) = parse_watch_ndjson(line, &SelfIndex::from_pins(["BlueRidge"]))
            .expect("39002 must ring when addressed");
        assert!(
            matches!(
                class,
                EventClass::Channel
                    | EventClass::Job
                    | EventClass::PlanePUrgent
                    | EventClass::PlanePMail
                    | EventClass::RequestRelease
                    | EventClass::ReservationConflict
            ),
            "39002 addressed should map to a wake class, got {class:?}"
        );
    }

    /// bd-yw4s: journal_append + journal_read_all roundtrip — `doorbell why`
    /// replays this; corrupt lines are skipped, never fatal.
    #[test]
    fn doorbell_journal_roundtrip_and_corrupt_tolerant() {
        let dir = std::env::temp_dir().join(format!("dbljrn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let msg = crate::doorbell_tick::DoorbellMsg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        };
        let actions = vec![crate::doorbell_tick::DoorbellAction::Prompt {
            pin: "BlueRidge".into(),
            line: "[doorbell] test".into(),
            event_id: None,
        }];
        journal_append(
            &dir,
            "w1",
            &msg,
            &actions,
            serde_json::json!({"stage":"drain"}),
        );
        let path = journal_file(&dir, "w1");
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(f, "{{not json").unwrap();
        journal_append(
            &dir,
            "w2",
            &msg,
            &actions,
            serde_json::json!({"stage":"drain"}),
        );
        let all = journal_read_all(&dir);
        assert_eq!(all.len(), 2, "two good entries survive the corrupt line");
        assert_eq!(all[0].0, "w1");
        assert_eq!(all[1].1["msg"]["PlaneStatus"]["pin"], "BlueRidge");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-swad: `why` is the trust surface, so the tear line it prints has to
    /// answer "how bad" without a second command.
    ///
    /// The numbers existed in the LoudMiss audit row (bd-9ase) and in
    /// /health's torn_tails (bd-5qyt), and neither is the line an operator
    /// reads first. Rendered through `reason` alone they were prose, present
    /// only for the seq-gap case, and silent about rows_withheld in every case
    /// — so a 16-row hole and the 5,175-row one in flywheel-chiebukuro read the
    /// same.
    #[test]
    fn why_names_the_tear_size_and_what_it_hid() {
        let dir = std::env::temp_dir().join(format!("dblwhy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("journals"));
        let mut body = String::new();
        for seq in [1u64, 2, 3, 10, 11] {
            body.push_str(&format!(
                "{{\"v\":2,\"seq\":{seq},\"actions\":[],\"executed\":{{}}}}\n"
            ));
        }
        std::fs::write(journal_file(&dir, "probe"), body).expect("write journal");

        let (torn, first_seq) = journal_fold_status(&dir, "probe");
        let line = torn.expect("a six-seq hole is a tear, and silence is the bug");
        assert!(
            line.contains("missing=6"),
            "the line must carry the hole's SIZE, not just that one exists: {line}"
        );
        assert!(
            line.contains("range=4..=9"),
            "and WHICH seqs are gone, so another surface is not needed: {line}"
        );
        assert!(
            line.contains("withheld=2"),
            "and how much history the stop makes unreachable (the row at the tear \
             plus the one after it): {line}"
        );
        assert_eq!(first_seq, Some(1), "the foldable head is unchanged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn journal_v1_v2_fold_and_v3_refusal() {
        assert!(journal_version_accepted(&serde_json::json!({})));
        assert!(journal_version_accepted(&serde_json::json!({"v": 1})));
        assert!(journal_version_accepted(&serde_json::json!({"v": 2})));
        assert!(!journal_version_accepted(&serde_json::json!({"v": 3})));
        let dir = std::env::temp_dir().join(format!("dbll-v12-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = doorbell_rt::FileStore::new(&dir);
        store
            .append_journal(
                "w",
                &serde_json::json!({"rt_kind": "Legacy"}),
                &serde_json::json!([]),
                serde_json::json!({"stage": "sweep"}),
                &[],
            )
            .unwrap();
        let fold = store.fold_workspace("w");
        assert_eq!(fold.rows.len(), 1, "v1 legacy row folds");
        assert!(fold.torn.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roster_scoped_rows_and_render() {
        let pins = vec![
            ("P".to_string(), "pi".to_string()),
            ("Q".to_string(), "pi".to_string()),
        ];
        let mut roles = BTreeMap::new();
        roles.insert("Q".to_string(), "coder".to_string());
        let presence = vec![("Q".to_string(), "working".to_string(), 900u64)];
        let mut beads = BTreeMap::new();
        beads.insert("Q".to_string(), "bd-1".to_string());
        let rows = build_roster(&pins, &roles, &presence, &beads, 1000);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].state, "unknown");
        assert_eq!(rows[0].recency_secs, None);
        assert_eq!(rows[0].role, "");
        assert_eq!(rows[1].role, "coder");
        assert_eq!(rows[1].state, "working");
        assert_eq!(rows[1].recency_secs, Some(100));
        assert_eq!(rows[1].bead, "bd-1");
        let rendered = render_roster(&rows);
        assert!(rendered[0].starts_with("ROSTER"));
        assert!(rendered[2].contains('Q') && rendered[2].contains("bd-1"));
    }

    #[test]
    fn nearby_join_keeps_unbound_panes_and_holds() {
        let registry = vec![(
            "QuietHeron".to_string(),
            "wP:p2".to_string(),
            "grok".to_string(),
        )];
        let hc = vec![
            (
                "wP:p2".to_string(),
                "grok".to_string(),
                "working".to_string(),
            ),
            (
                "w6:p2".to_string(),
                "BoardAgent".to_string(),
                "idle".to_string(),
            ),
        ];
        let leases = vec![("QuietHeron".to_string(), "src/main.rs".to_string())];
        let rows = join_nearby(&registry, &hc, &leases);
        assert_eq!(rows.len(), 2, "{rows:?}");
        let bound = rows.iter().find(|r| r.pin == "QuietHeron").expect("bound");
        assert_eq!(bound.pane, "wP:p2");
        assert_eq!(bound.state, "working");
        assert_eq!(bound.held, "src/main.rs");
        let unbound = rows
            .iter()
            .find(|r| r.name == "BoardAgent")
            .expect("unbound");
        assert!(unbound.pin.is_empty(), "unbound pane has no pin");
        assert_eq!(unbound.pane, "w6:p2");
        let rendered = render_nearby(&rows);
        assert!(rendered[0].starts_with("NEARBY"));
        assert!(rendered.iter().any(|l| l.contains("BoardAgent")));
        assert!(rendered.iter().any(|l| l.contains("held=src/main.rs")));
    }

    #[test]
    fn introduce_steps_are_contact_then_channel_then_subscribe() {
        let steps = introduce_steps(
            "flywheel",
            "BoardAgent",
            "QuietHeron",
            "intro-boardagent",
            "flywheel-flywheel",
        );
        assert_eq!(
            steps.iter().map(|s| s.verb).collect::<Vec<_>>(),
            ["contact", "channel", "subscribe"]
        );
        assert!(
            steps[0]
                .argv
                .windows(2)
                .any(|w| w == ["--to", "BoardAgent"]),
            "contact requests the peer: {:?}",
            steps[0].argv
        );
        assert!(
            steps[1].argv.iter().any(|a| a == "intro-boardagent"),
            "channel create uses the intro id: {:?}",
            steps[1].argv
        );
        assert!(
            steps[2]
                .argv
                .windows(2)
                .any(|w| w == ["--pin", "BoardAgent"])
                && steps[2]
                    .argv
                    .windows(2)
                    .any(|w| w == ["--project", "flywheel"]),
            "subscribe names pin+project: {:?}",
            steps[2].argv
        );
        assert_eq!(introduce_channel_id("BoardAgent"), "intro-boardagent");
    }

    #[test]
    fn introduce_idempotent_does_not_swallow_missing_peer() {
        assert!(introduce_idempotent("channel already exists"));
        assert!(introduce_idempotent("already a member"));
        assert!(introduce_idempotent("idempotent bootstrap"));
        assert!(
            !introduce_idempotent("agent BoardAgent does not exist"),
            "missing peer is a hard fail, not success"
        );
        assert!(!introduce_idempotent("project flywheel does not exist"));
    }

    #[test]
    fn cron_tick_wake_journals_fact_row() {
        let dir = std::env::temp_dir().join(format!("dbll-cron-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let msg = crate::workspace::Msg::Fact {
            summary: "cron nightly tick t1 completed".into(),
        };
        journal_append_workspace(
            &dir,
            "proj",
            &msg,
            &[],
            serde_json::json!({ "stage": "cron_tick", "summary": "x" }),
            None,
        );
        let rows = doorbell_rt::FileStore::new(&dir)
            .fold_workspace("proj")
            .rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["executed"]["stage"], serde_json::json!("cron_tick"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cron_sink_flag_off_writes_nothing() {
        let _home = crate::config::test_state_home();
        let cfg_dir = crate::config::config_dir();
        std::fs::create_dir_all(&cfg_dir).expect("cfg dir");
        std::fs::write(
            crate::config::config_file(),
            "[doorbell]\nbeads_poller = false\ncron_doorbell_sink = false\n",
        )
        .expect("write hermetic config");
        let listed = || -> Vec<String> {
            std::fs::read_dir(crate::config::state_dir().join("journals"))
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default()
        };
        let before = listed();
        cron_tick_wake("flagprobe-ws", "nightly", "t1", "completed");
        assert_eq!(before, listed(), "flag-off tick must not touch journals");
    }

    fn emit_services() -> std::collections::HashMap<String, crate::config::ServiceEmit> {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"tok-ci-1");
        let hex = format!("{:x}", h.finalize());
        let mut m = std::collections::HashMap::new();
        m.insert(
            "ci".to_string(),
            crate::config::ServiceEmit {
                token_sha256: hex,
                channels: vec!["captain".to_string()],
                rate_per_min: 6,
            },
        );
        m
    }

    #[test]
    fn emit_authorize_matrix() {
        let m = emit_services();
        assert_eq!(authorize_emit(&m, "ci", "tok-ci-1", "captain"), Ok(6));
        assert_eq!(
            authorize_emit(&m, "nope", "tok-ci-1", "captain"),
            Err(EmitDeny::UnknownService)
        );
        assert_eq!(
            authorize_emit(&m, "ci", "wrong", "captain"),
            Err(EmitDeny::BadToken)
        );
        assert_eq!(
            authorize_emit(&m, "ci", "tok-ci-1", "someone-else"),
            Err(EmitDeny::ScopeDenied)
        );
    }

    #[test]
    fn emit_revoked_service_refused() {
        let mut m = emit_services();
        m.remove("ci");
        assert_eq!(
            authorize_emit(&m, "ci", "tok-ci-1", "captain"),
            Err(EmitDeny::UnknownService)
        );
    }

    #[test]
    fn emit_wake_journals_service_row() {
        let tmp = tempfile::tempdir().expect("state dir");
        let dir = tmp.path().to_path_buf();
        service_emit_wake_in(&dir, "proj", "ci", "captain");
        let rows = doorbell_rt::FileStore::new(&dir)
            .fold_workspace("proj")
            .rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["executed"]["stage"], serde_json::json!("emit"));
        assert_eq!(rows[0]["executed"]["service"], serde_json::json!("ci"));
        let pend = dir
            .join("facts")
            .join(format!("{}-pending.jsonl", crate::state::state_key("proj")));
        let body = std::fs::read_to_string(&pend).unwrap_or_default();
        assert!(
            body.contains("emit ci -> captain"),
            "the wake is queued in the given state dir"
        );
    }

    fn seed_home_sub(dir: &std::path::Path, ws: &str, pin: &str) {
        use doorbell_rt::subscribe::*;
        let mut store = SubscriptionStore::open(dir);
        let sub = Subscription {
            id: format!("spawn-{ws}-{pin}"),
            identity: Identity::Pin(pin.to_string()),
            scope: Scope::One(ws.to_string()),
            filter: Filter::default(),
            sink: SinkKind::Hc,
            budget: Budget::default_530(),
            project: Some("proj".into()),
            endpoint: None,
        };
        store
            .subscribe(Actor::local_process(), sub, ws)
            .expect("seed home sub");
    }

    #[test]
    fn cross_widen_many_deduped() {
        let dir = std::env::temp_dir().join(format!("dbll-xw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        seed_home_sub(&dir, "wA", "P");
        let ws = subscribe_extra_workspace_in(&dir, "wA", "P", "wB", true, true).expect("widen");
        assert_eq!(ws, vec!["wA".to_string(), "wB".to_string()]);
        let ws2 =
            subscribe_extra_workspace_in(&dir, "wA", "P", "wB", true, true).expect("re-widen");
        assert_eq!(ws2.len(), 2, "dedupe: no second wB");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_widen_refusals() {
        let dir = std::env::temp_dir().join(format!("dbll-xwref-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        seed_home_sub(&dir, "wA", "P");
        assert_eq!(
            subscribe_extra_workspace_in(&dir, "wA", "P", "wB", true, false),
            Err(CrossScopeDeny::FlagOff)
        );
        assert_eq!(
            subscribe_extra_workspace_in(&dir, "wA", "P", "wB", false, true),
            Err(CrossScopeDeny::NeedsOperator)
        );
        assert_eq!(
            subscribe_extra_workspace_in(&dir, "wA", "NOBODY", "wB", true, true),
            Err(CrossScopeDeny::NoSubscription)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inject_journals_row_and_queues_wake() {
        let tmp = tempfile::tempdir().expect("state dir");
        let dir = tmp.path().to_path_buf();
        let proj = "inject-probe";
        let out = inject_wake_in(&dir, proj, "manual", "P", "hello", 1_700_000).expect("inject");
        assert!(out.contains('P') && out.contains("hello"));
        let rows = doorbell_rt::FileStore::new(&dir)
            .fold_workspace("manual")
            .rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["executed"]["stage"], serde_json::json!("inject"));
        assert_eq!(rows[0]["executed"]["pin"], serde_json::json!("P"));
        let pend = dir
            .join("facts")
            .join(format!("{}-pending.jsonl", crate::state::state_key(proj)));
        let body = std::fs::read_to_string(&pend).unwrap_or_default();
        assert!(
            body.contains("hello"),
            "one wake queued in the given state dir"
        );
    }

    #[test]
    fn inject_ratchet_refuses_same_second_dup() {
        let tmp = tempfile::tempdir().expect("state dir");
        let dir = tmp.path().to_path_buf();
        let proj = "inject-probe-r";
        inject_wake_in(&dir, proj, "manual", "P", "hello", 1_700_000).expect("first");
        assert_eq!(
            inject_wake_in(&dir, proj, "manual", "P", "hello", 1_700_000),
            Err(InjectDeny::Ratchet)
        );
        inject_wake_in(&dir, proj, "manual", "P", "hello", 1_700_001).expect("next second");
    }

    #[test]
    fn inject_budget_denies_fourth_in_window() {
        let tmp = tempfile::tempdir().expect("state dir");
        let dir = tmp.path().to_path_buf();
        let proj = "inject-probe-b";
        for i in 0..3 {
            inject_wake_in(
                &dir,
                proj,
                "manual",
                "P",
                &format!("m{i}"),
                1_700_000 + i * 10,
            )
            .expect("within budget");
        }
        assert_eq!(
            inject_wake_in(&dir, proj, "manual", "P", "m3", 1_700_030),
            Err(InjectDeny::Budget)
        );
        inject_wake_in(&dir, proj, "manual", "P", "later", 1_700_000 + 1801).expect("rolled");
    }

    /// governed-by: bd-z7w0 — resolve_host Embedded arms reachability.
    /// Dead configured URL → TakeLease embedded (+ loud WARNING).
    /// KEEP: fires whenever the configured daemon is down.
    #[test]
    fn degraded_audit_resolve_host_embedded_on_dead_url() {
        let dir = std::env::temp_dir().join(format!("dbll-audit-dead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let host = resolve_host(
            &dir,
            Some(format!("http://127.0.0.1:{port}")),
            Some(("proj", "ws")),
            1_700_000_000,
        );
        assert_eq!(host, DoorbellHost::Embedded, "dead daemon URL embeds");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// governed-by: bd-z7w0 — RefuseDoubleRun arm reachability. A live
    /// lease held by another writer refuses the second loop (embedded).
    /// KEEP: fires on every concurrent-loop attempt.
    #[test]
    fn degraded_audit_resolve_host_refuses_double_run() {
        use doorbell_rt::lease::{OwnerLease, owner_file};
        let dir = std::env::temp_dir().join(format!("dbll-audit-lease-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("doorbell")).unwrap();
        let now = 1_700_000_000;
        let lease = OwnerLease {
            pid: std::process::id(),
            boot_id: doorbell_rt::lease::boot_id(),
            host: "audit".into(),
            started_unix: now,
            heartbeat_unix: now,
            process_start_unix: doorbell_rt::lease::process_start_unix(std::process::id())
                .unwrap_or(now),
            kind: None,
        };
        std::fs::write(
            owner_file(&dir, "ws"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();
        let host = resolve_host(&dir, None, Some(("proj", "ws")), 1_700_000_000);
        assert_eq!(
            host,
            DoorbellHost::Embedded,
            "live foreign lease refuses the second loop"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod bd_2zqk_health_probe_tests {
    use super::{
        HEALTH_CONNECT_TIMEOUT_MS, HEALTH_READ_TIMEOUT_MS, HealthProbeFailure, daemon_health_probe,
    };

    /// bd-2zqk: the budgets must clear the daemon's measured latency tail. The
    /// old 200ms/500ms pair sat ON the tail (measured max 506ms on a ~1.4KB
    /// body) and reported 4 of 12 healthy daemons as unreachable. This row pins
    /// the ordering, not the exact numbers, so a future tweak cannot shrink the
    /// budget back under the tail.
    #[test]
    fn the_probe_budget_clears_the_measured_daemon_tail() {
        let measured_tail_ms: u64 = 506;
        assert!(
            HEALTH_READ_TIMEOUT_MS >= 3 * measured_tail_ms,
            "read budget {HEALTH_READ_TIMEOUT_MS}ms must clear 3x the measured {measured_tail_ms}ms \
             tail, or a busy daemon reads as dead again"
        );
        assert!(
            HEALTH_CONNECT_TIMEOUT_MS > measured_tail_ms,
            "connect budget {HEALTH_CONNECT_TIMEOUT_MS}ms must clear the tail too"
        );
    }

    /// The whole point of the enum: a daemon that is LISTENING but slow must not
    /// be described as unreachable, because the remediation for unreachable
    /// ("start a daemon") is actively wrong — one is already running.
    #[test]
    fn a_slow_but_live_daemon_is_never_reported_as_unreachable() {
        let e = HealthProbeFailure::ReadTimedOut;
        let reason = e.reason();
        assert!(
            reason.contains("NOT a dead daemon") && reason.contains("do not start a second one"),
            "the reason must refuse the restart advice: {reason}"
        );
        assert!(
            !reason.contains("unreachable"),
            "must not use the word that sends the operator to start a second daemon: {reason}"
        );
    }

    /// One row per failure mode. Each must be distinguishable in the message,
    /// because the operator action differs: only NotListening means "start one".
    #[test]
    fn every_failure_mode_names_its_own_cause() {
        let rows = [
            (HealthProbeFailure::UnparseableUrl, "host:port"),
            (HealthProbeFailure::NotListening, "nothing is listening"),
            (HealthProbeFailure::ReadTimedOut, "accepted the connection"),
            (HealthProbeFailure::BadPayload, "non-JSON"),
            (HealthProbeFailure::ProtocolMismatch, "not doorbell.v1"),
        ];
        for (failure, must_contain) in rows {
            let reason = failure.reason();
            assert!(
                reason.contains(must_contain),
                "{failure:?} must mention {must_contain:?}: {reason}"
            );
        }
    }

    /// A wrong port must report NotListening (so "start one" is still correct),
    /// and must not hang: the connect budget is bounded.
    #[test]
    fn a_dead_port_reports_not_listening_promptly() {
        let started = std::time::Instant::now();
        let err = daemon_health_probe("http://127.0.0.1:1").expect_err("must fail");
        assert_eq!(err, HealthProbeFailure::NotListening);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(HEALTH_CONNECT_TIMEOUT_MS * 2),
            "a refused connection must return fast, not burn the whole budget"
        );
    }

    /// An unparseable url is its own mode, so it never masquerades as a dead
    /// daemon (which would send the operator to start one).
    #[test]
    fn an_unparseable_url_is_its_own_failure_mode() {
        assert_eq!(
            daemon_health_probe("not-a-url").expect_err("must fail"),
            HealthProbeFailure::UnparseableUrl
        );
    }
}

#[cfg(test)]
mod audit_gc_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn write_audit(dir: &Path, workspace: &str) -> PathBuf {
        let path = audit_file(dir, workspace);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\"i\":1}\n").unwrap();
        path
    }

    fn record_project(dir: &Path, workspace: &str, project: &str) {
        write_state(
            &state_file(dir, workspace),
            &DoorbellState {
                project: Some(project.to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    }

    /// A dispatcher that is still up owns its file, however old it looks. The
    /// pid is the only signal that says "this workspace will be served again".
    #[test]
    fn a_live_dispatcher_keeps_its_audit() {
        let dir = tempfile::tempdir().unwrap();
        write_audit(dir.path(), "live");
        write_state(
            &state_file(dir.path(), "live"),
            &DoorbellState {
                pid: Some(4242),
                ..Default::default()
            },
        )
        .unwrap();
        let found = dead_audit_files(dir.path(), 0, SystemTime::now(), |pid| pid == 4242);
        assert!(found.is_empty(), "{found:?}");
    }

    /// A sidecar that records an absolute project path which no longer exists
    /// is a finished gate run's temp root. It is dead now, not in 30 days: the
    /// workspace can never be started again.
    #[test]
    fn a_vanished_project_path_is_dead_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        write_audit(dir.path(), "flywheel-fw-gate-1");
        record_project(
            dir.path(),
            "flywheel-fw-gate-1",
            "/tmp/gone-forever-fw-gate-1",
        );
        let found = dead_audit_files(dir.path(), 30, SystemTime::now(), |_| false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason, "project-gone");
        assert_eq!(found[0].workspace, "flywheel-fw-gate-1");
    }

    /// A bare project name (how `doorbell start` records a human project)
    /// cannot be tested for existence, so it prunes on age only. Fresh and
    /// quiet is kept; past the horizon it goes.
    #[test]
    fn a_bare_project_name_only_prunes_on_age() {
        let dir = tempfile::tempdir().unwrap();
        write_audit(dir.path(), "flywheel");
        record_project(dir.path(), "flywheel", "flywheel");
        let mtime = std::fs::metadata(audit_file(dir.path(), "flywheel"))
            .unwrap()
            .modified()
            .unwrap();

        let fresh = dead_audit_files(dir.path(), 30, mtime + Duration::from_secs(86_400), |_| {
            false
        });
        assert!(
            fresh.is_empty(),
            "a quiet week must not delete a project log"
        );

        let idle = dead_audit_files(
            dir.path(),
            30,
            mtime + Duration::from_secs(31 * 86_400),
            |_| false,
        );
        assert_eq!(idle.len(), 1);
        assert_eq!(idle[0].reason, "idle");
    }

    /// Only `.audit.jsonl` is a candidate: the small per-workspace status
    /// files stay, so `doorbell status` still knows the workspace existed.
    #[test]
    fn siblings_and_other_suffixes_are_never_candidates() {
        let dir = tempfile::tempdir().unwrap();
        write_audit(dir.path(), "ws");
        std::fs::write(dir.path().join("doorbell").join("ws.audit.loudmiss"), "x").unwrap();
        std::fs::write(dir.path().join("doorbell").join("ws.gen"), "x").unwrap();
        record_project(dir.path(), "ws", "/tmp/gone-forever-ws");
        let found = dead_audit_files(dir.path(), 30, SystemTime::now(), |_| false);
        assert_eq!(found.len(), 1);
        assert!(found[0].path.ends_with("ws.audit.jsonl"));
    }

    /// gc/one-rule (bd-io2ws): the on-demand door and the daemon's hourly
    /// prune must reach the SAME verdict, because they share one pure
    /// predicate (`doorbell_rt::store::audit_abandon_reason`). Three shapes:
    /// vanished project (dead at any age), idle past the horizon, young.
    #[test]
    fn doorbell_gc_and_daemon_prune_share_one_rule() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let now_secs = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();

        write_audit(dir.path(), "project-gone");
        record_project(dir.path(), "project-gone", "/tmp/gone-forever-io2ws");
        write_audit(dir.path(), "idle");
        record_project(dir.path(), "idle", "idle");
        let old = now - Duration::from_secs(40 * 86_400);
        std::fs::File::open(audit_file(dir.path(), "idle"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        write_audit(dir.path(), "young");

        let found = dead_audit_files(dir.path(), 30, now, |_| false);
        let gc: std::collections::BTreeMap<&str, &str> = found
            .iter()
            .map(|f| (f.workspace.as_str(), f.reason))
            .collect();
        assert_eq!(gc.get("project-gone"), Some(&"project-gone"));
        assert_eq!(gc.get("idle"), Some(&"idle"));
        assert!(!gc.contains_key("young"), "a young log is not a candidate");

        let live = std::collections::BTreeSet::new();
        let mtime = |ws: &str| {
            std::fs::metadata(audit_file(dir.path(), ws))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        };
        let daemon = |ws: &str, project_gone: bool| {
            doorbell_rt::store::audit_abandon_reason(
                ws,
                mtime(ws),
                project_gone,
                &live,
                30 * 86_400,
                now_secs,
            )
        };
        assert_eq!(
            daemon("project-gone", true),
            Some(doorbell_rt::store::AuditAbandon::ProjectGone)
        );
        assert_eq!(
            daemon("idle", false),
            Some(doorbell_rt::store::AuditAbandon::Idle)
        );
        assert_eq!(daemon("young", false), None);
    }
}

#[cfg(test)]
mod audit_rotation_tests {
    use super::*;

    /// The live dispatcher appends audit rows for hours, so the file must be
    /// byte-bounded even though `audit_append` is not the doorbell-rt store.
    /// Before the rotation call, one workspace file reached 17 MB.
    #[test]
    fn audit_append_stays_under_the_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        let filler = "x".repeat(900);
        for i in 0..8_000 {
            audit_append(dir.path(), "ws", serde_json::json!({"i": i, "f": filler}));
        }
        let path = audit_file(dir.path(), "ws");
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(
            len <= doorbell_rt::file_host::AUDIT_MAX_BYTES + 4096,
            "audit file is {len} bytes, over the {} byte cap",
            doorbell_rt::file_host::AUDIT_MAX_BYTES
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"i\":7999"),
            "the newest row was rotated away"
        );
    }
}

/// bd-gefp: a host must not outlive the workspace it watches.
#[cfg(test)]
mod bd_gefp_host_exit_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fw-gefp-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The bead's witness: the host retires only on a sustained `Gone` read,
    /// and journals WHY. `Unreadable` never retires a live host (a plane
    /// mid-restart is not an absent workspace), and one `Present` resets the
    /// streak, so a flicker cannot accumulate into an exit.
    #[test]
    fn doorbell_host_exits_when_its_workspace_is_gone() {
        let dir = scratch("exit");
        let ws = "flywheel-scratch-100927";
        let mut seen = 0u32;

        assert_eq!(
            host_exit_check(&dir, ws, &mut seen, WorkspacePresence::Present),
            None
        );
        assert_eq!(seen, 0);
        assert_eq!(
            host_exit_check(&dir, ws, &mut seen, WorkspacePresence::Unreadable),
            None
        );
        assert_eq!(
            host_exit_check(&dir, ws, &mut seen, WorkspacePresence::Gone),
            None,
            "one Gone is a plane hiccup, not an exit"
        );
        assert_eq!(
            host_exit_check(&dir, ws, &mut seen, WorkspacePresence::Present),
            None
        );
        assert_eq!(seen, 0);
        assert_eq!(
            host_exit_check(&dir, ws, &mut seen, WorkspacePresence::Gone),
            None
        );
        assert_eq!(
            host_exit_check(&dir, ws, &mut seen, WorkspacePresence::Gone),
            None
        );
        let reason = host_exit_check(&dir, ws, &mut seen, WorkspacePresence::Gone)
            .expect("WORKSPACE_GONE_STREAK consecutive Gone reads retire the host");
        assert_eq!(reason, "workspace-gone");

        let store = doorbell_rt::FileStore::new(dir.clone());
        let audit = std::fs::read_to_string(store.audit_file(ws))
            .expect("the exit reason must be journaled, not just printed");
        assert!(audit.contains("\"kind\":\"host_exit\""), "audit: {audit}");
        assert!(
            audit.contains("\"reason\":\"workspace-gone\""),
            "audit: {audit}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Empty listings prove nothing: a plane mid-restart must read
    /// `Unreadable`, never `Gone`. Scripted lookups: one miss survives,
    /// only sustained confirmed `Gone` retires.
    #[test]
    fn transient_miss_never_retires() {
        assert_eq!(
            classify_list_presence(true, false),
            WorkspacePresence::Unreadable
        );
        assert_eq!(
            classify_list_presence(false, false),
            WorkspacePresence::Gone
        );
        assert_eq!(
            classify_list_presence(false, true),
            WorkspacePresence::Present
        );
        let dir = scratch("scripted");
        let ws = "flywheel-scratch-scripted";
        let mut seen = 0u32;
        let script = [
            WorkspacePresence::Gone,
            WorkspacePresence::Unreadable,
            WorkspacePresence::Gone,
            WorkspacePresence::Gone,
            WorkspacePresence::Present,
            WorkspacePresence::Gone,
            WorkspacePresence::Gone,
        ];
        for presence in script {
            assert_eq!(host_exit_check(&dir, ws, &mut seen, presence), None);
        }
        let reason = host_exit_check(&dir, ws, &mut seen, WorkspacePresence::Gone)
            .expect("three consecutive Gone retire");
        assert_eq!(reason, "workspace-gone");
        let store = doorbell_rt::FileStore::new(dir.clone());
        let audit = std::fs::read_to_string(store.audit_file(ws)).expect("exit must journal");
        assert!(audit.contains("\"streak\":3"), "audit: {audit}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The wiring, not just the decision: the embedded host's liveness poll
    /// must CALL the shared check. Deleting the call (or reverting to a bare
    /// eprintln) must not stay green.
    #[test]
    fn the_liveness_poll_calls_the_shared_exit_check() {
        let src = include_str!("doorbell_host.rs")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            src.contains(
                "doorbell::host_exit_check(&probe_dir, &probe_ws, &mut gone_streak, presence)"
            ),
            "the liveness poll must evaluate and journal through host_exit_check"
        );
        assert!(
            src.contains("doorbell::probe_workspace_presence(&cfg_p, &project_p, &ws_p)"),
            "the poll must ask the SELECTED plane, not read a stale local file"
        );
        assert!(
            src.contains("doorbell::retire_workspace"),
            "a confirmed workspace-gone retire must drop the state record, or supervise re-arms it forever"
        );
    }

    /// `doorbell_project_workspaces` arms every workspace with a state file.
    /// A retired host must remove its own record, and must not remove a
    /// replacement that already rewrote it.
    #[test]
    fn a_retired_workspace_drops_its_state_record() {
        let dir = scratch("retire");
        let ws = "flywheel-scratch-retire";
        write_state(
            &state_file(&dir, ws),
            &DoorbellState {
                pid: Some(4242),
                project: Some("toron".into()),
                generation: None,
            },
        )
        .unwrap();
        assert!(read_state(&dir, ws).is_some());
        retire_workspace(&dir, ws, 4242);
        assert!(
            read_state(&dir, ws).is_none(),
            "a retained record is re-armed by the next supervise tick"
        );
        write_state(
            &state_file(&dir, ws),
            &DoorbellState {
                pid: Some(7),
                project: Some("toron".into()),
                generation: None,
            },
        )
        .unwrap();
        retire_workspace(&dir, ws, 4242);
        assert_eq!(
            read_state(&dir, ws).and_then(|s| s.pid),
            Some(7),
            "a retired pid must not delete the replacement host's record"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Dropping a `Child` does not reap it, so a repeating supervisor kept one
    /// `<defunct>` entry per respawn. `spawn_child` must hand the child to a
    /// waiter: after the child exits, `ps` must have no entry at all (an
    /// unreaped child would still show `Z`).
    #[test]
    fn a_spawned_child_is_reaped() {
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::PermissionsExt as _;
            let dir = scratch("reap");
            let script = dir.join("slow-child.sh");
            let mut f = std::fs::File::create(&script).unwrap();
            writeln!(f, "#!/bin/sh\nsleep 0.2").unwrap();
            drop(f);
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            spawn_child_in(&script, &dir, "proj", "ws", &dir).unwrap();
            let pid = read_state(&dir, "ws")
                .and_then(|s| s.pid)
                .expect("spawn_child records its pid");
            let stat = |pid: u32| -> String {
                let out = std::process::Command::new("ps")
                    .args(["-p", &pid.to_string(), "-o", "stat="])
                    .output()
                    .map(|o| o.stdout)
                    .unwrap_or_default();
                String::from_utf8_lossy(&out).trim().to_string()
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !stat(pid).is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(
                stat(pid).is_empty(),
                "pid {pid} is still in the process table (zombie = unreaped): {}",
                stat(pid)
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod child_contract_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fw-child-contract-{tag}-{}-{}",
            std::process::id(),
            unix_now()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn lease_at(heartbeat_unix: u64) -> doorbell_rt::lease::OwnerLease {
        doorbell_rt::lease::OwnerLease {
            pid: std::process::id(),
            boot_id: doorbell_rt::lease::boot_id(),
            host: doorbell_rt::lease::host_name(),
            started_unix: heartbeat_unix,
            heartbeat_unix,
            process_start_unix: doorbell_rt::lease::process_start_unix(std::process::id())
                .unwrap_or(1),
            kind: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_child_starts_in_the_project_dir() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        let state = scratch("cwd-state");
        let project_dir = scratch("cwd-project");
        let out = state.join("pwd.txt");
        let script = state.join("child.sh");
        let mut f = fs::File::create(&script).unwrap();
        writeln!(f, "#!/bin/sh\npwd -P > '{}'", out.display()).unwrap();
        drop(f);
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        spawn_child_in(&script, &state, "proj", "ws", &project_dir).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !out.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        let seen = fs::read_to_string(&out).expect("child wrote its cwd");
        assert_eq!(seen.trim(), project_dir.to_str().unwrap());
        let _ = fs::remove_dir_all(&state);
        let _ = fs::remove_dir_all(&project_dir);
    }

    #[test]
    fn two_projects_with_one_folder_name_keep_two_keys() {
        let state = scratch("collide-state");
        let root = scratch("collide-root");
        let a = root.join("a/proj");
        let b = root.join("b/proj");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let a = a.canonicalize().unwrap();
        let b = b.canonicalize().unwrap();

        assert_eq!(canonical_project_in(&state, a.to_str().unwrap()), "proj");
        claim_project_dir(&state, "proj", &a).unwrap();

        let key_a = canonical_project_in(&state, a.to_str().unwrap());
        let key_b = canonical_project_in(&state, b.to_str().unwrap());
        assert_eq!(key_a, "proj", "the claimant keeps the bare slug");
        assert_ne!(
            key_b, key_a,
            "a second dir of the same name must not share state"
        );
        assert!(key_b.starts_with("proj-"), "{key_b}");
        assert_eq!(
            key_b,
            canonical_project_in(&state, b.to_str().unwrap()),
            "the key is stable"
        );
        assert_eq!(canonical_project_in(&state, "proj"), "proj");
        let _ = fs::remove_dir_all(&state);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_claim_keeps_its_first_dir() {
        let state = scratch("claim-state");
        let first = scratch("claim-first");
        let second = scratch("claim-second");
        claim_project_dir(&state, "proj", &first).unwrap();
        claim_project_dir(&state, "proj", &second).unwrap();
        assert_eq!(claimed_project_dir(&state, "proj"), Some(first.clone()));
        assert_eq!(claimed_project_dir(&state, "other"), None);
        let _ = fs::remove_dir_all(&state);
        let _ = fs::remove_dir_all(&first);
        let _ = fs::remove_dir_all(&second);
    }

    #[test]
    fn no_owner_lease_reads_not_live() {
        let state = scratch("owner-none");
        assert!(!owner_lease_live(&state, unix_now()));
        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn a_fresh_owner_lease_reads_live_and_an_old_one_stale() {
        let state = scratch("owner-fresh");
        let now = unix_now();
        let path = doorbell_rt::lease::state_file(&state, OWNER_LEASE_WORKSPACE);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_lease_file(&path, &lease_at(now));
        assert!(owner_lease_live(&state, now), "fresh heartbeat is live");
        write_lease_file(&path, &lease_at(now - 200));
        assert!(!owner_lease_live(&state, now), "an old heartbeat is stale");
        let _ = fs::remove_dir_all(&state);
    }

    fn write_lease_file(path: &Path, lease: &doorbell_rt::lease::OwnerLease) {
        let body = serde_json::json!({ "lease": lease });
        fs::write(path, serde_json::to_vec(&body).unwrap()).unwrap();
    }
}

/// bd-r07zr: a project whose last seat is gone must never be re-armed.
#[cfg(test)]
mod bd_r07zr_retired_project_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fw-r07zr-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(dir.join("doorbell")).unwrap();
        dir
    }

    fn write_door(dir: &Path, ws: &str, project: &str, pid: u32) {
        fs::write(
            state_file(dir, ws),
            format!(r#"{{"pid":{pid},"project":"{project}"}}"#),
        )
        .unwrap();
    }

    #[test]
    fn retiring_a_project_stops_every_door_and_marks_the_project_retired() {
        let dir = scratch("all-doors");
        write_door(&dir, "session-a", "temp-proj", 9_999_999);
        write_door(&dir, "session-b", "temp-proj", 9_999_998);
        write_door(&dir, "keep", "other-proj", 9_999_997);

        let stopped = retire_project_dispatchers(&dir, "temp-proj").unwrap();

        assert_eq!(stopped, 2, "every door of the retired project is stopped");
        assert!(project_retired(&dir, "temp-proj"));
        assert!(!state_file(&dir, "session-a").exists());
        assert!(!state_file(&dir, "session-b").exists());
        assert!(state_file(&dir, "keep").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_retired_project_refuses_to_arm_a_dispatcher() {
        let dir = scratch("no-heal");
        mark_project_retired(&dir, "temp-proj").unwrap();
        let exe = std::env::current_exe().unwrap();
        let err = ensure_running(&exe, &dir, "session-a", "temp-proj")
            .unwrap_err()
            .to_string();
        assert!(err.contains("retired"), "{err}");
        assert!(!state_file(&dir, "session-a").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn registering_a_seat_revives_a_retired_project() {
        let dir = scratch("revive");
        mark_project_retired(&dir, "temp-proj").unwrap();
        assert!(project_retired(&dir, "temp-proj"));
        clear_project_retired(&dir, "temp-proj").unwrap();
        assert!(!project_retired(&dir, "temp-proj"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn standin(ignore_term: bool, workspace: &str, dir: &std::path::Path) -> std::process::Child {
        let marker = dir.join(format!("ready-{workspace}"));
        let code = if ignore_term {
            "import signal,time,sys; signal.signal(signal.SIGTERM, signal.SIG_IGN); open(sys.argv[1],'w').write('ok'); time.sleep(30)"
        } else {
            "import time,sys; open(sys.argv[1],'w').write('ok'); time.sleep(30)"
        };
        let child = Command::new("python3")
            .args([
                "-c",
                code,
                marker.to_str().expect("utf8 path"),
                "__doorbell",
                "--workspace",
                workspace,
            ])
            .spawn()
            .expect("spawn a stand-in");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(marker.exists(), "the stand-in never became ready");
        child
    }

    #[test]
    fn a_dispatcher_that_accepts_term_stops_well_under_the_timeout() {
        let dir = scratch("stop-term");
        let mut child = standin(false, "quick", &dir);
        let pid = child.id();
        write_door(&dir, "quick", "temp-proj", pid);
        let started = std::time::Instant::now();
        let result = stop_and_wait_with_timeout(&dir, "quick", std::time::Duration::from_secs(5));
        assert!(result.is_ok(), "TERM must end the dispatcher: {result:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "TERM must be tried before the timeout: {:?}",
            started.elapsed()
        );
        assert!(!pid_alive(pid), "pid {pid} survived TERM");
        assert!(!state_file(&dir, "quick").exists());
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_waits_for_a_dispatcher_that_ignores_term() {
        let dir = scratch("stop-wait");
        let mut child = standin(true, "stubborn", &dir);
        let pid = child.id();
        write_door(&dir, "stubborn", "temp-proj", pid);
        let result =
            stop_and_wait_with_timeout(&dir, "stubborn", std::time::Duration::from_millis(200));
        assert!(result.is_ok(), "the stand-in must be stopped: {result:?}");
        assert!(!pid_alive(pid), "pid {pid} survived stop_and_wait");
        assert!(!state_file(&dir, "stubborn").exists());
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_by_label_stops_a_session_keyed_dispatcher() {
        let dir = scratch("stop-label");
        let mut child = standin(true, "session:01a2deadbeef", &dir);
        let pid = child.id();
        write_door(&dir, "flywheel-temp-proj", "temp-proj", pid);
        let result = stop_and_wait_with_timeout(
            &dir,
            "flywheel-temp-proj",
            std::time::Duration::from_millis(200),
        );
        assert!(
            result.is_ok(),
            "the label folds to the argv session id: {result:?}"
        );
        assert!(
            !pid_alive(pid),
            "the session-keyed dispatcher must be stopped by label"
        );
        let audit =
            std::fs::read_to_string(audit_file(&dir, "flywheel-temp-proj")).unwrap_or_default();
        assert!(
            !audit.contains("stop_stale_pid"),
            "a live session door is not stale: {audit}"
        );
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reused_pid_is_never_signalled() {
        let dir = scratch("stop-reuse");
        let mut child = standin(true, "someone-else", &dir);
        let pid = child.id();
        write_door(&dir, "reused", "temp-proj", pid);
        let result =
            stop_and_wait_with_timeout(&dir, "reused", std::time::Duration::from_millis(200));
        assert!(result.is_ok(), "a stale record is not an error: {result:?}");
        assert!(
            pid_alive(pid),
            "a recycled pid belonging to another workspace must not be signalled"
        );
        assert!(!state_file(&dir, "reused").exists());
        let audit = std::fs::read_to_string(audit_file(&dir, "reused")).unwrap_or_default();
        assert!(audit.contains("stop_stale_pid"), "audit: {audit}");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_project_path_slug_and_label_name_the_same_dispatchers() {
        let dir = scratch("project-key");
        write_door(&dir, "session-key", "temp-proj", 9_999_999);
        for name in [
            "/Users/bangedorrunt/workspace/temp-proj",
            "temp-proj",
            "flywheel-temp-proj",
        ] {
            assert_eq!(project_key(name), "temp-proj", "{name}");
            let doors = project_dispatchers(&dir, name);
            assert_eq!(doors.len(), 1, "{name}: {doors:?}");
        }
        let stopped =
            retire_project_dispatchers(&dir, "/Users/bangedorrunt/workspace/temp-proj").unwrap();
        assert_eq!(stopped, 1, "a kill by full path stops the slug-keyed door");
        assert!(project_retired(&dir, "temp-proj"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fresh_spawn_into_a_retired_project_clears_the_mark_before_arming() {
        let _home = crate::config::test_state_home();
        let state_dir = crate::config::state_dir();
        let project = "revived-proj";
        mark_project_retired(&state_dir, project).unwrap();
        assert!(project_retired(&state_dir, project));
        crate::state::save_spawn_registry(
            project,
            &[crate::state::SpawnEntry::profiled(
                "w:revived",
                "crew",
                "coder",
                "opencode",
                None,
            )],
        )
        .unwrap();
        assert!(
            !project_retired(&state_dir, project),
            "the spawn registry save clears the retired mark"
        );
        let action = ensure_running(Path::new("/usr/bin/true"), &state_dir, "w:revived", project)
            .expect("a revived project arms its doorbell");
        assert_eq!(action, LockAction::Start);
        assert!(state_file(&state_dir, "w:revived").exists());
    }
}
