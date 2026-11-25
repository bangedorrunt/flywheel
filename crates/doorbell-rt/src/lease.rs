// governed-by: ADR-0012
//! Ownership lease + deference decision (D9, bd-asr2.3). Three layers keep
//! exactly one writer per workspace: the lease file, the bind fence (in
//! `doorbell-cli`), and the embedded deference ping. `WatcherGen` stays
//! the fourth fence. The flywheel spawn-path call site lands in bd-asr2.5;
//! the pure decision function and all three layers' tests land here.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Seconds without a heartbeat before a live-pid lease counts stale.
pub const LEASE_STALE_SECS: u64 = 90;

/// `state_dir/doorbell/owner-{workspace}.json`: who runs the loop for
/// that workspace right now. Per-workspace (D9: one writer PER workspace;
/// bd-ene2 fixes the Phase-1 global file that wrongly excluded a second
/// workspace's loop). Pre-per-ws `owner.json` files are orphaned, never read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerLease {
    pub pid: u32,
    pub boot_id: String,
    pub host: String,
    pub started_unix: u64,
    pub heartbeat_unix: u64,
    /// Stable per-process start stamp (unix secs) of the holder.
    /// Legacy files lack it (0) and read stale immediately.
    #[serde(default)]
    pub process_start_unix: u64,
    /// What the holder does with the workspace. `None` = a ringing writer
    /// (the legacy lease and the embedded host). [`KIND_NO_TEXT`] = a daemon
    /// host under the comms flag: it holds the workspace's journal and
    /// brain but types nothing, so it is not "the ringer" (follow-up a).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// The lease kind of a daemon host that types nothing (comms flag on).
pub const KIND_NO_TEXT: &str = "no-text";

/// Does the holder of `lease` ring panes? A no-text daemon host does not, so
/// a sender must not defer to it and `flywheel __doorbell` may run its inbox
/// host beside it.
pub fn is_ringer(lease: &OwnerLease) -> bool {
    lease.kind.as_deref() != Some(KIND_NO_TEXT)
}

/// The lease key of the INBOX host (the pane writer under the comms flag) for
/// `workspace`: a second lease, so two inbox hosts cannot ring one workspace
/// even while a no-text daemon holds the workspace lease itself.
pub fn inbox_lease_key(workspace: &str) -> String {
    format!("inbox-{workspace}")
}
pub fn owner_file(state_dir: &Path, workspace: &str) -> PathBuf {
    state_dir
        .join("doorbell")
        .join(format!("owner-{workspace}.json"))
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The unified doorbell record: pid, project, watcher generation and the
/// owner lease in one atomically-replaced JSON object. `owner-*.json` remains
/// a read fallback for one migration window.
pub fn state_file(state_dir: &Path, workspace: &str) -> PathBuf {
    state_dir
        .join("doorbell")
        .join(format!("{workspace}.state.json"))
}

pub fn boot_id() -> String {
    if let Some(id) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
    {
        return id;
    }
    if let Some(id) = macos_boot_id() {
        return id;
    }
    if let Some(btime) = linux_btime() {
        return format!("boot-{btime}");
    }
    format!("unknown-{}", host_name())
}

fn macos_boot_id() -> Option<String> {
    let out = std::process::Command::new("sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    let sec = s.split("sec = ").nth(1)?.split(',').next()?.trim();
    let sec: u64 = sec.parse().ok()?;
    Some(format!("boot-{sec}"))
}

fn linux_btime() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    for line in stat.lines() {
        if let Some(rest) = line.strip_prefix("btime ") {
            return rest.trim().parse().ok();
        }
    }
    None
}

pub fn host_name() -> String {
    if let Some(h) = std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
    {
        return h;
    }
    if let Some(h) = std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return h;
    }
    "localhost".into()
}

/// Stable start stamp (unix secs) for `pid`, or `None` when the platform
/// cannot answer. Linux reads `/proc`; macOS parses `ps -o lstart=`.
pub fn process_start_unix(pid: u32) -> Option<u64> {
    if pid <= 1 {
        return None;
    }
    if let Some(t) = linux_process_start(pid) {
        return Some(t);
    }
    macos_process_start(pid)
}

fn linux_process_start(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after.split_whitespace().collect();
    let starttime: u64 = fields.get(19)?.parse().ok()?;
    let btime = linux_btime()?;
    // SAFETY: sysconf with _SC_CLK_TCK only reads a system constant.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    Some(btime + starttime / ticks)
}

fn macos_process_start(pid: u32) -> Option<u64> {
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        return None;
    }
    chrono::NaiveDateTime::parse_from_str(&s, "%a %b %e %H:%M:%S %Y")
        .ok()
        .and_then(|naive| naive.and_local_timezone(chrono::Local).single())
        .map(|dt| dt.timestamp() as u64)
}

pub fn pid_alive(pid: u32) -> bool {
    // The checking process is alive by definition — no `ps` spawn needed.
    if pid == std::process::id() {
        return true;
    }
    if pid <= 1 {
        return false;
    }
    // `kill -0` succeeds for a zombie. A zombie cannot poll or type, so it is
    // dead for lease and `/health` purposes; otherwise a stopped host remains
    // "live" until its parent reaps it.
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
        .map(|out| out.stdout)
        .unwrap_or_default();
    let stat = String::from_utf8_lossy(&out).trim().to_string();
    !stat.is_empty() && !stat.starts_with('Z')
}

pub fn read_lease(state_dir: &Path, workspace: &str) -> Option<OwnerLease> {
    read_lease_at(&state_file(state_dir, workspace))
}

fn read_lease_at(path: &Path) -> Option<OwnerLease> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&raw).ok()?;
    serde_json::from_value(value.get("lease")?.clone()).ok()
}

/// Live (non-stale) leases across workspaces — the ws-blind deference
/// probe (flywheel `resolve_host` has no workspace yet at decide time).
///
/// Current writers put the lease in `<ws>.state.json`; `owner-<ws>.json`
/// remains a read fallback for the migration window. Reading only the unified
/// shape made a live legacy lease invisible to the hourly audit prune, which
/// then removed the audit log of a live, unhosted workspace.
pub fn live_leases(state_dir: &Path, now_unix: u64) -> Vec<(String, OwnerLease)> {
    let mut found = std::collections::BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(state_dir.join("doorbell")) else {
        return Vec::new();
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let (ws, lease) = if let Some(ws) = name.strip_suffix(".state.json") {
            (ws, read_lease(state_dir, ws))
        } else if let Some(ws) = name
            .strip_prefix("owner-")
            .and_then(|n| n.strip_suffix(".json"))
        {
            (ws, read_owner_lease_at(&entry.path()))
        } else {
            continue;
        };
        if ws.is_empty() {
            continue;
        }
        if let Some(lease) = lease
            && !lease_stale(&lease, now_unix)
        {
            found.entry(ws.to_string()).or_insert(lease);
        }
    }
    found.into_iter().collect()
}

fn read_owner_lease_at(path: &Path) -> Option<OwnerLease> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Injected observations for the pure staleness predicate: no clock, no
/// spawn, no ambient reads inside the fold.
pub struct LeaseInputs<'a> {
    pub current_boot: &'a str,
    pub pid_alive: bool,
    pub pid_start: Option<u64>,
}

/// Pure staleness: different boot or mismatched start is stale now; a live
/// pid on the same boot still needs a fresh heartbeat.
pub fn lease_stale_pure(lease: &OwnerLease, now_unix: u64, inputs: &LeaseInputs) -> bool {
    if lease.boot_id != inputs.current_boot {
        return true;
    }
    if lease.process_start_unix == 0 {
        return true;
    }
    if !inputs.pid_alive {
        return true;
    }
    if let Some(start) = inputs.pid_start
        && start != lease.process_start_unix
    {
        return true;
    }
    now_unix.saturating_sub(lease.heartbeat_unix) > LEASE_STALE_SECS
}

/// The checking process's own identity, resolved once. `boot_id()` spawns
/// `sysctl` and `process_start_unix` spawns `ps` on macOS; under a fully
/// parallel suite those external reads can fail transiently, so two calls
/// about the same live process can disagree (bd-6v6ec). Cache them once.
fn self_boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(boot_id)
}

fn self_process_start() -> u64 {
    static START: OnceLock<u64> = OnceLock::new();
    *START.get_or_init(|| process_start_unix(std::process::id()).unwrap_or_else(unix_now))
}

/// Stale = different boot OR pid dead OR start mismatch OR heartbeat older
/// than 90s. Edge: cheap checks first (heartbeat age, boot, legacy stamp
/// need no subprocess), then pid liveness and start stamp only when those
/// pass — the supervisor calls this for every known workspace each heal
/// tick, and the common dead/stale verdict must not cost a `ps` spawn.
/// The verdict still goes through [`lease_stale_pure`].
pub fn lease_stale(lease: &OwnerLease, now_unix: u64) -> bool {
    if now_unix.saturating_sub(lease.heartbeat_unix) > LEASE_STALE_SECS {
        return true;
    }
    let is_self = lease.pid == std::process::id();
    let current_boot = if is_self {
        self_boot_id().to_string()
    } else {
        boot_id()
    };
    if lease.boot_id != current_boot {
        return true;
    }
    if lease.process_start_unix == 0 {
        return true;
    }
    let alive = pid_alive(lease.pid);
    let start = if is_self {
        Some(self_process_start())
    } else {
        process_start_unix(lease.pid)
    };
    lease_stale_pure(
        lease,
        now_unix,
        &LeaseInputs {
            current_boot: &current_boot,
            pid_alive: alive,
            pid_start: start,
        },
    )
}

/// Writer side: claim the lease (fails when a live lease holds it) and
/// refresh the heartbeat every sweep. Same-host pid comparison only —
/// cross-host fleets revisit this in the federation ADR (D10).
pub fn acquire_lease(
    state_dir: &Path,
    workspace: &str,
    now_unix: u64,
) -> Result<OwnerLease, LeaseDenied> {
    acquire_lease_kind(state_dir, workspace, now_unix, None)
}

/// [`acquire_lease`] recording what the holder does ([`KIND_NO_TEXT`]).
pub fn acquire_lease_kind(
    state_dir: &Path,
    workspace: &str,
    now_unix: u64,
    kind: Option<&str>,
) -> Result<OwnerLease, LeaseDenied> {
    // Check and claim under the same state lock. Reading outside the lock
    // let two writers both observe "free" and both overwrite the lease.
    let path = state_file(state_dir, workspace);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| LeaseDenied::Io)?;
    }
    let _lock = lock_state(&path)?;
    if let Some(cur) = read_lease_at(&path)
        && !lease_stale(&cur, now_unix)
    {
        return Err(LeaseDenied::Held(cur));
    }
    let lease = OwnerLease {
        pid: std::process::id(),
        boot_id: self_boot_id().to_string(),
        host: host_name(),
        started_unix: now_unix,
        heartbeat_unix: now_unix,
        process_start_unix: self_process_start(),
        kind: kind.map(str::to_string),
    };
    write_lease_at(&path, &lease)?;
    Ok(lease)
}

pub fn refresh_lease(
    state_dir: &Path,
    workspace: &str,
    lease: &mut OwnerLease,
    now_unix: u64,
) -> bool {
    lease.heartbeat_unix = now_unix;
    write_lease(state_dir, workspace, lease).is_ok()
}

pub fn release_lease(state_dir: &Path, workspace: &str, lease: &OwnerLease) {
    let path = state_file(state_dir, workspace);
    let Ok(_lock) = lock_state(&path) else {
        return;
    };
    match read_lease_at(&path) {
        Some(cur)
            if cur.pid == lease.pid
                && cur.boot_id == lease.boot_id
                && (cur.process_start_unix == 0
                    || lease.process_start_unix == 0
                    || cur.process_start_unix == lease.process_start_unix) =>
        {
            if let Ok(mut value) = read_state_object(&path) {
                value.remove("lease");
                let _ = write_state_object(&path, &value);
            }
        }
        _ => {}
    }
    let _ = std::fs::remove_file(owner_file(state_dir, workspace));
}

fn write_lease(state_dir: &Path, workspace: &str, lease: &OwnerLease) -> Result<(), LeaseDenied> {
    let path = state_file(state_dir, workspace);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| LeaseDenied::Io)?;
    }
    let _lock = lock_state(&path)?;
    write_lease_at(&path, lease)
}

fn write_lease_at(path: &Path, lease: &OwnerLease) -> Result<(), LeaseDenied> {
    let value = serde_json::to_value(lease).map_err(|_| LeaseDenied::Io)?;
    let mut object = read_state_object(path)?;
    object.insert("lease".into(), value);
    write_state_object(path, &object)
}

fn read_state_object(
    path: &Path,
) -> Result<serde_json::Map<String, serde_json::Value>, LeaseDenied> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .ok_or(LeaseDenied::Io),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(_) => Err(LeaseDenied::Io),
    }
}

fn write_state_object(
    path: &Path,
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), LeaseDenied> {
    let tmp = path.with_extension("state.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec(object).map_err(|_| LeaseDenied::Io)?,
    )
    .map_err(|_| LeaseDenied::Io)?;
    std::fs::rename(&tmp, path).map_err(|_| LeaseDenied::Io)?;
    Ok(())
}

/// Exclusive advisory lock shared with flywheel's dispatcher-state writer.
/// Bounded so a wedged writer cannot park every heartbeat forever.
fn lock_state(path: &Path) -> Result<std::fs::File, LeaseDenied> {
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    const POLL: std::time::Duration = std::time::Duration::from_millis(5);
    let lock_path = path.with_extension("state.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|_| LeaseDenied::Io)?;
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(POLL);
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(LeaseDenied::Io),
            Err(std::fs::TryLockError::Error(_)) => return Err(LeaseDenied::Io),
        }
    }
}

#[derive(Debug)]
pub enum LeaseDenied {
    Held(OwnerLease),
    Io,
}

/// Embedded deference decision (pure; the flywheel spawn path calls this
/// in bd-asr2.5 after its 200ms UDS probe — D9 layer 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deference {
    /// Daemon alive and healthy: attach as API client, never run a loop.
    DeferToDaemon,
    /// No lease or stale lease: take it and run embedded (degraded mode).
    TakeLease,
    /// Live lease held by another writer: refuse to start (no double run).
    RefuseDoubleRun,
}

pub fn deference_decision(
    lease: Option<&OwnerLease>,
    daemon_healthy: bool,
    now_unix: u64,
) -> Deference {
    if daemon_healthy {
        return Deference::DeferToDaemon;
    }
    match lease {
        None => Deference::TakeLease,
        Some(l) if lease_stale(l, now_unix) => Deference::TakeLease,
        Some(_) => Deference::RefuseDoubleRun,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lease_kind_round_trips_and_a_legacy_file_is_a_ringer() {
        let d = std::env::temp_dir().join(format!("dbrt-lease-kind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let now = unix_now();
        let held = acquire_lease_kind(&d, "w", now, Some(KIND_NO_TEXT)).unwrap();
        let read = read_lease(&d, "w").unwrap();
        assert_eq!(read.kind.as_deref(), Some(KIND_NO_TEXT));
        assert!(!is_ringer(&read));
        release_lease(&d, "w", &held);
        std::fs::create_dir_all(d.join("doorbell")).unwrap();
        std::fs::write(
            owner_file(&d, "w"),
            r#"{"pid":1,"boot_id":"b","host":"h","started_unix":1,"heartbeat_unix":1}"#,
        )
        .unwrap();
        assert!(
            read_lease(&d, "w").is_none(),
            "a legacy owner file is never read in production"
        );
        let _ = std::fs::remove_file(owner_file(&d, "w"));
        let plain = acquire_lease(&d, "w", now).unwrap();
        assert!(
            !std::fs::read_to_string(state_file(&d, "w"))
                .unwrap()
                .contains("kind")
        );
        assert_eq!(inbox_lease_key("w"), "inbox-w");
        release_lease(&d, "w", &plain);
    }

    #[test]
    fn lease_merges_into_unified_state_and_preserves_other_fields() {
        let d = dir("unified");
        let now = unix_now();
        std::fs::create_dir_all(d.join("doorbell")).unwrap();
        std::fs::write(
            state_file(&d, "w"),
            r#"{"pid":42,"project":"proj","generation":{"started_unix":1}}"#,
        )
        .unwrap();
        let lease = acquire_lease(&d, "w", now).unwrap();
        let state: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(state_file(&d, "w")).unwrap()).unwrap();
        assert_eq!(state["pid"], 42);
        assert_eq!(state["project"], "proj");
        assert_eq!(state["lease"]["pid"], lease.pid);
        release_lease(&d, "w", &lease);
        let state: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(state_file(&d, "w")).unwrap()).unwrap();
        assert!(state.get("lease").is_none());
        assert_eq!(state["pid"], 42, "releasing the lease keeps static state");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dbrt-lease-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// `owner-*.json` is the migration-window record. A live one must still
    /// widen the prune's protected set even when no unified state file exists.
    #[test]
    fn live_leases_reads_the_legacy_owner_file() {
        let d = dir("legacy-live");
        let now = unix_now();
        let lease = crate::lease::acquire_lease(&d, "w", now).expect("lease");
        let owner = crate::lease::owner_file(&d, "w");
        std::fs::write(&owner, serde_json::to_vec(&lease).expect("json")).expect("owner");
        let _ = std::fs::remove_file(crate::lease::state_file(&d, "w"));
        let live = live_leases(&d, now);
        assert_eq!(live.len(), 1, "legacy owner must still be live: {live:?}");
        assert_eq!(live[0].0, "w");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn acquire_heartbeat_takeover_cycle() {
        let d = dir("cycle");
        let now = unix_now();
        let mut lease = acquire_lease(&d, "w", now).expect("first acquire");
        assert!(matches!(
            acquire_lease(&d, "w", now),
            Err(LeaseDenied::Held(_))
        ));
        assert!(acquire_lease(&d, "x", now).is_ok());
        assert!(refresh_lease(&d, "w", &mut lease, now + 10));
        assert_eq!(read_lease(&d, "w").unwrap().heartbeat_unix, now + 10);
        let mut dead = lease.clone();
        dead.pid = 999_999_999;
        dead.heartbeat_unix = now;
        write_lease(&d, "w", &dead).unwrap();
        assert!(lease_stale(&dead, now + 1));
        let next = acquire_lease(&d, "w", now + 1).expect("stale takeover");
        assert_eq!(next.pid, std::process::id());
        release_lease(&d, "w", &next);
        assert!(read_lease(&d, "w").is_none());
        assert_eq!(live_leases(&d, now + 10).len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn concurrent_acquire_has_exactly_one_winner() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let d = dir("race");
        let now = unix_now();
        let barrier = Barrier::new(8);
        let wins = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    if acquire_lease(&d, "w", now).is_ok() {
                        wins.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(wins.load(Ordering::SeqCst), 1, "one writer takes the lease");
        let held = read_lease(&d, "w").expect("winner lease");
        release_lease(&d, "w", &held);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn deference_matrix() {
        let now = unix_now();
        assert_eq!(deference_decision(None, false, now), Deference::TakeLease);
        assert_eq!(
            deference_decision(None, true, now),
            Deference::DeferToDaemon
        );
        let live = OwnerLease {
            pid: std::process::id(),
            boot_id: boot_id(),
            host: host_name(),
            started_unix: now,
            heartbeat_unix: now,
            process_start_unix: process_start_unix(std::process::id()).unwrap_or(now),
            kind: None,
        };
        assert_eq!(
            deference_decision(Some(&live), true, now),
            Deference::DeferToDaemon
        );
        assert_eq!(
            deference_decision(Some(&live), false, now),
            Deference::RefuseDoubleRun
        );
        let stale = OwnerLease {
            heartbeat_unix: now - LEASE_STALE_SECS - 1,
            ..live
        };
        assert!(lease_stale(&stale, now));
    }

    /// bd-lease-boot-identity-tm6cg: dead pid is stale; a reused pid with a
    /// different start stamp is stale now; a live holder with a fresh
    /// heartbeat stays. Pure predicate over injected inputs, no sleep.
    #[test]
    fn boot_and_start_identity_decide_staleness() {
        let now = unix_now();
        let boot = boot_id();
        let me = std::process::id();
        let my_start = process_start_unix(me).unwrap_or(now);
        let live = OwnerLease {
            pid: me,
            boot_id: boot.clone(),
            host: host_name(),
            started_unix: now,
            heartbeat_unix: now,
            process_start_unix: my_start,
            kind: None,
        };
        let live_inputs = LeaseInputs {
            current_boot: &boot,
            pid_alive: true,
            pid_start: Some(my_start),
        };
        assert!(!lease_stale_pure(&live, now, &live_inputs));
        let dead_inputs = LeaseInputs {
            current_boot: &boot,
            pid_alive: false,
            pid_start: None,
        };
        assert!(lease_stale_pure(&live, now, &dead_inputs));
        let reused_inputs = LeaseInputs {
            current_boot: &boot,
            pid_alive: true,
            pid_start: Some(my_start.wrapping_add(3600)),
        };
        assert!(lease_stale_pure(&live, now, &reused_inputs));
        let other_inputs = LeaseInputs {
            current_boot: "boot-0",
            pid_alive: true,
            pid_start: Some(my_start),
        };
        assert!(lease_stale_pure(&live, now, &other_inputs));
        let legacy = OwnerLease {
            process_start_unix: 0,
            ..live.clone()
        };
        assert!(lease_stale_pure(&legacy, now, &live_inputs));
        assert!(!lease_stale(&live, now));
    }

    #[test]
    fn lease_stale_boundary_uses_the_injected_now() {
        const NOW: u64 = 1_700_000_000;
        let boot = boot_id();
        let inputs = crate::lease::LeaseInputs {
            current_boot: &boot,
            pid_alive: true,
            pid_start: None,
        };
        let lease = crate::lease::OwnerLease {
            pid: std::process::id(),
            boot_id: boot.clone(),
            host: host_name(),
            started_unix: NOW - 100,
            heartbeat_unix: NOW - LEASE_STALE_SECS,
            process_start_unix: 12345,
            kind: None,
        };
        assert!(!crate::lease::lease_stale_pure(&lease, NOW, &inputs));
        assert!(crate::lease::lease_stale_pure(&lease, NOW + 1, &inputs));
    }

    /// bd-lease-stale-hotpath-awm4z: the cheap path decides stale without
    /// a start stamp. Heartbeat older than the window, or a boot mismatch
    /// on a fresh heartbeat, is stale with `pid_start: None` — no `ps`.
    #[test]
    fn cheap_checks_decide_stale_without_a_start_stamp() {
        let now = unix_now();
        let boot = boot_id();
        let no_start = LeaseInputs {
            current_boot: &boot,
            pid_alive: true,
            pid_start: None,
        };
        let old = OwnerLease {
            pid: std::process::id(),
            boot_id: boot.clone(),
            host: host_name(),
            started_unix: now - LEASE_STALE_SECS - 10,
            heartbeat_unix: now - LEASE_STALE_SECS - 10,
            process_start_unix: 12345,
            kind: None,
        };
        assert!(lease_stale_pure(&old, now, &no_start));
        let fresh = OwnerLease {
            heartbeat_unix: now,
            started_unix: now,
            ..old.clone()
        };
        let other_boot = LeaseInputs {
            current_boot: "boot-0",
            pid_alive: true,
            pid_start: None,
        };
        assert!(lease_stale_pure(&fresh, now, &other_boot));
        assert!(!lease_stale_pure(&fresh, now, &no_start));
    }

    #[cfg(unix)]
    #[test]
    fn pid_alive_rejects_zombies() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let stat = std::process::Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "stat="])
                .output()
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                .unwrap_or_default();
            if stat.starts_with('Z') {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child did not become a zombie: stat={stat}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!pid_alive(pid), "zombie pid must not read as live");
        let _ = child.wait();
    }
}
