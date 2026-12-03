// governed-by: ADR-0012
//! File store — byte-identical layout to the live dispatcher so the Phase 3
//! migration copies state instead of converting it. Rotation (D4.3, bd-asr2.4):
//! active journal + `.N.jsonl` generations, 5k lines / 5MiB total retention,
//! `journal_rotated` audit rows. Torn-tail stop-and-loud (D4.4) via [`Fold`].

use std::path::PathBuf;

/// Journal/audit/wake files hold agent-mail wake metadata (pins, lines,
/// corr ids) — created owner-only (audit P2: the daemon carefully guards
/// its socket dir 0700 while the state files were umask-dependent).
/// `mode()` applies only at creation; existing files keep their perms.
#[cfg(unix)]
fn private_append(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        private_dir(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn private_append(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        private_dir(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Owner-only write (create/truncate).
#[cfg(unix)]
fn private_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        private_dir(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

#[cfg(not(unix))]
fn private_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// Replace a file's contents atomically: write a sibling temp file, then rename
/// over the target.
///
/// bd-xz7k: `std::fs::write` truncates FIRST, so its failure mode on a journal
/// rewrite was a destroyed file plus a discarded error. With a temp-and-rename a
/// failed rewrite is a no-op, and the original bytes are still there to fold.
fn private_replace(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = tmp_beside(path);
    if let Err(e) = private_write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// The sibling temp file an atomic replace writes before renaming over its
/// target. Named beside the target so the rename stays on one filesystem.
fn tmp_beside(path: &std::path::Path) -> std::path::PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(".tmp");
    std::path::PathBuf::from(raw)
}

/// Create `dir` (all the way down) owner-only.
#[cfg(unix)]
fn private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Total retention across active + generations (D4.3: same bound as the old
/// head-trim, no silent loss within retention).
pub const RETENTION_LINES: usize = 5000;
pub const RETENTION_BYTES: u64 = 5 * 1024 * 1024;
/// Generations kept besides the active file.
pub const RETENTION_GENS: usize = 4;
/// Rows kept in the active journal by one rotation.
const KEEP_LINES: usize = 4000;

/// bd-oa4u (item C of bd-3uqz): the workspace a journal file belongs to, generation
/// suffix included.
///
/// Returns `None` for a file that is not a journal of ours.
///
/// The generation suffix is stripped because the LIVENESS guard in
/// `prune_unhosted_workspace_logs` has to recognise it. That guard reads
/// `doorbell-journal-<ws>.jsonl`, and for `doorbell-journal-flywheel.1.jsonl` a
/// naive prefix-strip plus `.jsonl` strip yields `flywheel.1` — a workspace that
/// is not in the hosted set even when `flywheel` is. The prune then deleted a live
/// crew's retained history on age. A comment claimed the generation file "is
/// covered by the same workspace name"; the code did not do that.
///
/// Only a trailing run of DIGITS is treated as the generation, because workspace
/// names legitimately contain dots — `flywheel-toron.dev` and `flywheel-torondev`
/// are both real rows in this state directory. Stripping the last dot-segment
/// unconditionally would merge those two distinct workspaces into one name and
/// hand a dead workspace's protection to a live one, which is the same class of
/// error pointed the other way.
pub fn journal_workspace(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("doorbell-journal-")?;
    let rest = rest.strip_suffix(".jsonl")?;
    let ws = match rest.rsplit_once('.') {
        Some((head, tail))
            if !head.is_empty() && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) =>
        {
            head
        }
        _ => rest,
    };
    if ws.is_empty() || ws.ends_with('.') {
        return None;
    }
    Some(ws)
}

/// bd-lorot: what a prune pass did. Counted so the hourly tick can be honest
/// about it rather than deleting silently.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// Journal files removed.
    pub journals_removed: usize,
    /// Bytes reclaimed.
    pub bytes_freed: u64,
    /// Files left alone because they were too young to be abandoned.
    pub skipped_young: usize,
    /// Liveness stamp files removed (`watch-<ws>.hb` / `.event`).
    pub stamps_removed: usize,
    /// Audit logs removed (`<ws>.audit.jsonl`). The `.audit.loudmiss`
    /// tombstone is never pruned (it dedups tears across audit pruning).
    pub audits_removed: usize,
    /// Dead-host records removed (`<ws>.pid|.gen|.project`).
    pub sidecars_removed: usize,
    /// Stale owner leases removed (`owner-<ws>.json`).
    pub leases_removed: usize,
    /// Files this process could not remove (permissions, a race with a writer).
    pub remove_failed: usize,
}

/// gc/one-rule (bd-io2ws): why one audit log is abandoned. The ONE decision
/// the daemon's hourly prune and `flywheel doorbell gc` both use; the doors
/// differ only in the horizon they pass (the daemon's automatic policy is
/// shorter because it also knows the live lease set) and in what they do with
/// the verdict (delete vs list).
///
/// A `.project` sidecar naming an ABSOLUTE path that no longer exists is
/// `ProjectGone` regardless of age: that is a finished gate run's temp root,
/// and waiting 30 days to reclaim it is pure litter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditAbandon {
    ProjectGone,
    Idle,
}

/// Pure: the shared audit-abandon decision. `audit_mtime` is the file's mtime
/// in unix seconds; `project_gone` is the caller's read of the `.project`
/// sidecar (absolute + missing); `live` is the caller's protected set.
pub fn audit_abandon_reason(
    workspace: &str,
    audit_mtime: u64,
    project_gone: bool,
    live: &std::collections::BTreeSet<String>,
    horizon_secs: u64,
    now_secs: u64,
) -> Option<AuditAbandon> {
    if live.contains(workspace) {
        return None;
    }
    if project_gone {
        return Some(AuditAbandon::ProjectGone);
    }
    (now_secs.saturating_sub(audit_mtime) >= horizon_secs).then_some(AuditAbandon::Idle)
}

pub struct FileStore {
    state_dir: PathBuf,
}

/// Failed audit-row appends process-wide, counted by the writer itself.
/// append_audit eprintln!s the cause on every failure path; it also bumps
/// this, so the failure is queryable (health, tests) and no call-site
/// `let _` can silently drop a journal write anymore — present or future.
static AUDIT_WRITE_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// How many audit-row appends have failed since process start.
#[allow(dead_code)]
pub(crate) fn audit_write_failures() -> usize {
    AUDIT_WRITE_FAILURES.load(std::sync::atomic::Ordering::SeqCst)
}

/// Bump the write-failure count. Only the writer calls this.
pub(crate) fn note_audit_write_failure() {
    AUDIT_WRITE_FAILURES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

impl FileStore {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
        }
    }

    pub fn journal_file(&self, workspace: &str) -> PathBuf {
        self.state_dir
            .join("journals")
            .join(format!("doorbell-journal-{workspace}.jsonl"))
    }

    /// Generation file `.N` (1 = newest retained). Sorts before the active
    /// file byte-wise (`.1.jsonl` < `.jsonl`), so directory order is oldest
    /// first and every reader folds history in order.
    pub fn journal_gen_file(&self, workspace: &str, generation: usize) -> PathBuf {
        self.state_dir
            .join("journals")
            .join(format!("doorbell-journal-{workspace}.{generation}.jsonl"))
    }

    /// rv23 #3: the sweep beat. A no-op sweep writes no journal row any more,
    /// so `/health`'s `sweep.last_age_s` reads this stamp (its mtime) first
    /// and the journal's mtime only as the fallback for an older daemon.
    pub fn sweep_stamp_file(&self, workspace: &str) -> PathBuf {
        self.state_dir
            .join("doorbell")
            .join(format!("{workspace}.sweep"))
    }

    /// Stamp the sweep beat: one small overwrite, never an append.
    pub fn touch_sweep(&self, workspace: &str, now_unix: u64) -> std::io::Result<()> {
        let path = self.sweep_stamp_file(workspace);
        if let Some(parent) = path.parent() {
            private_dir(parent)?;
        }
        std::fs::write(&path, now_unix.to_string())
    }

    /// bd-lxwg6: the already-escalated observe episodes. One small overwrite
    /// beside the sweep stamp — never an append — so a host restart restores
    /// the dedup set instead of re-escalating an open episode.
    pub fn escalated_file(&self, workspace: &str) -> PathBuf {
        self.state_dir
            .join("doorbell")
            .join(format!("{workspace}.escalated.json"))
    }

    pub fn audit_file(&self, workspace: &str) -> PathBuf {
        self.state_dir
            .join("doorbell")
            .join(format!("{workspace}.audit.jsonl"))
    }

    /// bd-lorot: delete per-workspace state for workspaces this daemon no longer
    /// hosts AND has not touched recently.
    ///
    /// Every family here accumulates one-per-workspace and nothing ever removed
    /// it, so the set only grew: journals, `watch-*` liveness stamps, and the
    /// audit/host records added by gc/audit and gc/sidecars. `known_journal_workspaces`
    /// reads the journals directory and reports one entry per file, which is the
    /// input to `known_workspaces` and therefore to the standby wake-blind
    /// signal: a workspace the plane served once, months ago, kept the daemon
    /// reporting "a fleet expects rings I will not deliver" forever. Measured:
    /// 913 journal files, 20 MB, `known_workspaces` 858; then 470 files / 74 MB
    /// in `doorbell/` (16 audit logs = 20.5 MB, 23 dead pid + 71 gen + 57
    /// project + 31 stale leases).
    ///
    /// Two conditions, both required, and the second is what makes this safe:
    /// - the workspace is not in `live` (not currently hosted), AND
    /// - its newest log mtime is older than `max_age_secs`.
    ///
    /// The host-record families add their own liveness guard — a live pid for
    /// sidecars, a live lease for `owner-*.json` — because `.pid` is written
    /// once at spawn and never refreshed, so age alone would delete a live
    /// idle host's identity.
    ///
    /// A brand-new workspace whose host loop has not written yet is therefore
    /// never a candidate, so a just-spawned crew cannot have its journal deleted
    /// out from under it. Deleting live state is not reversible, so the age gate
    /// is deliberately generous; the caller passes the policy.
    pub fn prune_unhosted_workspace_logs(
        &self,
        live: &std::collections::BTreeSet<String>,
        max_age_secs: u64,
        now_secs: u64,
    ) -> PruneReport {
        let mut report = PruneReport::default();
        let age_ok = |mtime: u64| now_secs.saturating_sub(mtime) >= max_age_secs;

        if let Ok(entries) = std::fs::read_dir(self.state_dir.join("journals")) {
            for entry in entries.filter_map(std::result::Result::ok) {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(ws) = journal_workspace(&name) else {
                    continue;
                };
                if live.contains(ws) {
                    continue;
                }
                let Ok(md) = entry.metadata() else { continue };
                let Some(mtime) = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                else {
                    continue;
                };
                if !age_ok(mtime) {
                    report.skipped_young += 1;
                    continue;
                }
                match std::fs::remove_file(entry.path()) {
                    Ok(()) => {
                        report.journals_removed += 1;
                        report.bytes_freed += md.len();
                    }
                    Err(_) => report.remove_failed += 1,
                }
            }
        }
        let leased: std::collections::BTreeSet<String> =
            crate::lease::live_leases(&self.state_dir, now_secs)
                .into_iter()
                .map(|(ws, _)| ws)
                .collect();
        let mut live_hosts: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        if let Ok(hosts) = std::fs::read_dir(self.state_dir.join("doorbell")) {
            for entry in hosts.filter_map(std::result::Result::ok) {
                let name = entry.file_name().to_string_lossy().into_owned();
                let (ws, alive) = if let Some(ws) = name.strip_suffix(".state.json") {
                    let alive = std::fs::read_to_string(entry.path())
                        .ok()
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                        .and_then(|state| state["pid"].as_u64())
                        .and_then(|pid| u32::try_from(pid).ok())
                        .is_some_and(crate::lease::pid_alive);
                    (ws.to_string(), alive)
                } else if let Some(ws) = name.strip_suffix(".pid") {
                    let alive = std::fs::read_to_string(entry.path())
                        .ok()
                        .and_then(|raw| raw.trim().parse::<u32>().ok())
                        .is_some_and(crate::lease::pid_alive);
                    (ws.to_string(), alive)
                } else {
                    continue;
                };
                if alive {
                    live_hosts.insert(ws);
                }
            }
        }
        let mut project_gone: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        if let Ok(entries) = std::fs::read_dir(self.state_dir.join("doorbell")) {
            for entry in entries.filter_map(std::result::Result::ok) {
                let name = entry.file_name().to_string_lossy().into_owned();
                let (ws, project) = if let Some(ws) = name.strip_suffix(".state.json") {
                    let project = std::fs::read_to_string(entry.path())
                        .ok()
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                        .and_then(|state| state["project"].as_str().map(str::to_string));
                    (ws.to_string(), project)
                } else if let Some(ws) = name.strip_suffix(".project") {
                    let project = std::fs::read_to_string(entry.path())
                        .ok()
                        .map(|raw| raw.trim().to_string());
                    (ws.to_string(), project)
                } else {
                    continue;
                };
                let Some(project) = project else { continue };
                let project = std::path::Path::new(&project);
                if project.is_absolute() && !project.exists() {
                    project_gone.insert(ws);
                }
            }
        }
        #[derive(Clone, Copy)]
        enum Kind {
            Stamp,
            Audit,
            Sidecar,
            Lease,
        }
        let Ok(entries) = std::fs::read_dir(self.state_dir.join("doorbell")) else {
            return report;
        };
        for entry in entries.filter_map(std::result::Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let parsed: Option<(&str, Kind)> = if let Some(ws) = name
                .strip_prefix("watch-")
                .and_then(|n| n.strip_suffix(".hb"))
                .or_else(|| {
                    name.strip_prefix("watch-")
                        .and_then(|n| n.strip_suffix(".event"))
                }) {
                Some((ws, Kind::Stamp))
            } else if let Some(ws) = name.strip_suffix(".audit.jsonl") {
                Some((ws, Kind::Audit))
            } else if let Some(ws) = name
                .strip_suffix(".pid")
                .or_else(|| name.strip_suffix(".gen"))
                .or_else(|| name.strip_suffix(".project"))
                .or_else(|| name.strip_suffix(".state.json"))
            {
                Some((ws, Kind::Sidecar))
            } else if let Some(ws) = name
                .strip_prefix("owner-")
                .and_then(|n| n.strip_suffix(".json"))
            {
                Some((ws, Kind::Lease))
            } else {
                None
            };
            let Some((ws, kind)) = parsed else {
                continue;
            };
            if ws.is_empty() || live.contains(ws) {
                continue;
            }
            if matches!(kind, Kind::Sidecar)
                && (live_hosts.contains(ws)
                    || (name.ends_with(".state.json") && leased.contains(ws)))
            {
                continue;
            }
            if matches!(kind, Kind::Lease) && leased.contains(ws) {
                continue;
            }
            let Ok(md) = entry.metadata() else { continue };
            let Some(mtime) = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
            else {
                continue;
            };
            let abandoned = if matches!(kind, Kind::Audit) {
                audit_abandon_reason(
                    ws,
                    mtime,
                    project_gone.contains(ws),
                    live,
                    max_age_secs,
                    now_secs,
                )
                .is_some()
            } else {
                age_ok(mtime)
            };
            if !abandoned {
                report.skipped_young += 1;
                continue;
            }
            match std::fs::remove_file(entry.path()) {
                Ok(()) => {
                    match kind {
                        Kind::Stamp => report.stamps_removed += 1,
                        Kind::Audit => report.audits_removed += 1,
                        Kind::Sidecar => report.sidecars_removed += 1,
                        Kind::Lease => report.leases_removed += 1,
                    }
                    report.bytes_freed += md.len();
                }
                Err(_) => report.remove_failed += 1,
            }
        }
        report
    }

    pub fn wake_file(&self, workspace: &str) -> PathBuf {
        self.state_dir
            .join(format!("doorbell-wake-{workspace}.json"))
    }

    pub fn unanswered_file(&self, workspace: &str) -> PathBuf {
        self.state_dir
            .join("doorbell")
            .join(format!("{workspace}.unanswered"))
    }

    /// Append one journal row with the additive `v:1` envelope (D4.1) plus a
    /// per-workspace monotonic `seq` (D4.4 gap detection; `None` for legacy
    /// writers whose rows the fold tolerates without a contiguity check).
    /// Line-flushed; call [`FileStore::sync_journal`] before Prompt delivery
    /// for the decided-before-delivery write-ahead invariant (D4.2).
    pub fn append_journal(
        &self,
        workspace: &str,
        msg: &serde_json::Value,
        actions: &serde_json::Value,
        executed: serde_json::Value,
        pins: &[String],
    ) -> std::io::Result<()> {
        self.append_journal_seq(workspace, msg, actions, executed, pins, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_journal_seq(
        &self,
        workspace: &str,
        msg: &serde_json::Value,
        actions: &serde_json::Value,
        executed: serde_json::Value,
        pins: &[String],
        seq: Option<u64>,
        subscriber: Option<&str>,
    ) -> std::io::Result<()> {
        let path = self.journal_file(workspace);
        if let Some(parent) = path.parent() {
            private_dir(parent)?;
        }
        let mut entry = serde_json::json!({
            "v": crate::JOURNAL_V,
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "workspace": workspace,
            "msg": msg,
            "actions": actions,
            "executed": executed,
            "pins": pins,
        });
        if let (Some(seq), Some(obj)) = (seq, entry.as_object_mut()) {
            obj.insert("seq".into(), seq.into());
        }
        if let (Some(sub), Some(obj)) = (subscriber, entry.as_object_mut()) {
            obj.insert("subscriber".into(), sub.into());
        }
        // bd-bj9xk-adjacent (live tear): the line goes out in ONE write under
        // an exclusive cross-process lock. `writeln!` on a File issued several
        // syscalls (payload, then newline), so two appenders — the host and a
        // CLI — interleaved halves into an unparseable row; and a rotation
        // landing between them rewrote the file underneath the writer.
        let mut line = entry.to_string();
        line.push('\n');
        self.with_journal_lock(workspace, |_| {
            use std::io::Write;
            let mut f = private_append(&path)?;
            f.write_all(line.as_bytes())?;
            f.flush()?;
            Ok::<(), std::io::Error>(())
        })??;
        self.maybe_rotate(workspace);
        Ok(())
    }

    /// Exclusive cross-process lock for one journal (bd-bj9xk-adjacent):
    /// appenders and rotation share it, so a rewrite can never land between
    /// another process's append and its newline.
    fn with_journal_lock<T>(
        &self,
        workspace: &str,
        f: impl FnOnce(&std::fs::File) -> T,
    ) -> Result<T, std::io::Error> {
        self.with_file_lock(&self.journal_file(workspace), f)
    }

    /// The same exclusive cross-process lock, for any state file (bd-bj9xk
    /// adjacent). A CLI handoff and its host drain share it, so a write can
    /// never land between the other side's read and its rename. Open the file
    /// INSIDE the closure: an fd opened before a rename keeps writing into the
    /// moved inode, and that write would be read by nobody.
    pub fn with_file_lock<T>(
        &self,
        path: &std::path::Path,
        f: impl FnOnce(&std::fs::File) -> T,
    ) -> Result<T, std::io::Error> {
        let path = path.with_extension("lock");
        if let Some(parent) = path.parent() {
            private_dir(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(f(&file)),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(std::io::Error::other("journal lock timed out"));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// Rotation check after every append (D4.3). Cheap gate first: only
    /// journals past 512 KiB pay the full accounting; small journals stay
    /// O(1). Trigger on totals (not active alone) so steady state keeps
    /// generations instead of churning them.
    fn maybe_rotate(&self, workspace: &str) {
        let path = self.journal_file(workspace);
        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if bytes <= 512 * 1024 {
            return;
        }
        let (total_lines, total_bytes, oldest) = self.generation_totals(workspace);
        if total_lines <= RETENTION_LINES && total_bytes <= RETENTION_BYTES {
            return;
        }
        // bd-346jl: a journal can be over budget with nothing to move (the
        // active file is already at KEEP and no generation is left). Rotating
        // it again frees nothing but writes another row, so a full audit fills
        // with rotation noise and the real wakes stop being visible. Only
        // rotate when there is something rotatable.
        if oldest.is_none() && count_lines(&path) <= KEEP_LINES {
            return;
        }
        let _ = self.with_journal_lock(workspace, |_| self.rotate(workspace));
    }

    /// Move the active head into generations in chunks (D4.3): shift
    /// existing generations up, spill the oldest `active - KEEP` lines into
    /// a fresh `.1`, keep the newest KEEP lines active. Whole-file moves
    /// would let the totals enforcer delete everything at once — chunks
    /// keep the retained history dense. Every drop is an audit row.
    fn rotate(&self, workspace: &str) {
        let mut dropped_lines = 0usize;
        let mut dropped_bytes = 0u64;
        let mut drop_lo: Option<u64> = None;
        let mut drop_hi: Option<u64> = None;
        let mut failed: Vec<String> = Vec::new();
        fn note(acc: &mut Option<u64>, other: &mut Option<u64>, lo: Option<u64>, hi: Option<u64>) {
            if let Some(l) = lo {
                *acc = Some(acc.map_or(l, |x: u64| x.min(l)));
            }
            if let Some(h) = hi {
                *other = Some(other.map_or(h, |x: u64| x.max(h)));
            }
        }
        let active = self.journal_file(workspace);
        let active_lines = count_lines(&active);
        if active_lines > KEEP_LINES {
            let Ok(raw) = std::fs::read_to_string(&active) else {
                return;
            };
            let lines: Vec<&str> = raw.lines().collect();
            let (head, tail) = lines.split_at(lines.len() - KEEP_LINES);
            let overflow = self.journal_gen_file(workspace, RETENTION_GENS);
            if overflow.exists() {
                dropped_lines += count_lines(&overflow);
                dropped_bytes += file_bytes(&overflow);
                if let Ok(raw) = std::fs::read_to_string(&overflow) {
                    let lines: Vec<&str> = raw.lines().collect();
                    let (lo, hi) = seq_span(&lines);
                    note(&mut drop_lo, &mut drop_hi, lo, hi);
                }
                if let Err(e) = std::fs::remove_file(&overflow) {
                    failed.push(format!("remove {}: {e}", overflow.display()));
                }
            }
            for n in (1..RETENTION_GENS).rev() {
                let from = self.journal_gen_file(workspace, n);
                if from.exists()
                    && let Err(e) = std::fs::rename(&from, self.journal_gen_file(workspace, n + 1))
                {
                    failed.push(format!("shift {}: {e}", from.display()));
                }
            }
            if let Err(e) = private_replace(
                &self.journal_gen_file(workspace, 1),
                (head.join("\n") + "\n").as_bytes(),
            ) {
                failed.push(format!("write gen1: {e}"));
            }
            if failed.is_empty()
                && let Err(e) = private_replace(&active, (tail.join("\n") + "\n").as_bytes())
            {
                failed.push(format!("rewrite active: {e}"));
            }
        }
        while failed.is_empty() {
            let (total_lines, total_bytes, oldest) = self.generation_totals(workspace);
            if total_lines <= RETENTION_LINES && total_bytes <= RETENTION_BYTES {
                break;
            }
            let Some(p) = oldest else { break };
            let gl = count_lines(&p);
            let gb = file_bytes(&p);
            let excess_l = total_lines.saturating_sub(RETENTION_LINES);
            let excess_b = total_bytes.saturating_sub(RETENTION_BYTES);
            let avg = (total_bytes / total_lines.max(1) as u64).max(64);
            let need = excess_l.max((excess_b / avg) as usize + usize::from(excess_b > 0));
            if need == 0 || gl == 0 {
                break;
            }
            if need >= gl {
                dropped_lines += gl;
                dropped_bytes += gb;
                if let Ok(raw) = std::fs::read_to_string(&p) {
                    let lines: Vec<&str> = raw.lines().collect();
                    let (lo, hi) = seq_span(&lines);
                    note(&mut drop_lo, &mut drop_hi, lo, hi);
                }
                if let Err(e) = std::fs::remove_file(&p) {
                    failed.push(format!("remove {}: {e}", p.display()));
                    break;
                }
            } else if let Ok(raw) = std::fs::read_to_string(&p) {
                let rows: Vec<&str> = raw.lines().collect();
                let cut = need.min(rows.len());
                let keep = &rows[cut..];
                let (lo, hi) = seq_span(&rows[..cut]);
                note(&mut drop_lo, &mut drop_hi, lo, hi);
                dropped_lines += rows.len() - keep.len();
                dropped_bytes += gb - count_bytes(keep);
                if let Err(e) = private_replace(&p, (keep.join("\n") + "\n").as_bytes()) {
                    failed.push(format!("trim {}: {e}", p.display()));
                    break;
                }
            } else {
                break;
            }
        }
        if !failed.is_empty() {
            eprintln!(
                "doorbell-rt: journal ROTATION FAILED on {workspace} — refuse silent drop \
                 (GS-039); no seq range is recorded for this rotation: {}",
                failed.join("; ")
            );
        }
        if dropped_lines == 0 && failed.is_empty() {
            // bd-346jl: a rotation that removed nothing is not an event. One
            // row per real rotation, never one per attempt.
            return;
        }
        let mut row = serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "workspace": workspace,
            "kind": "journal_rotated",
            "dropped_lines": dropped_lines,
            "dropped_bytes": dropped_bytes,
        });
        if let Some(obj) = row.as_object_mut() {
            if failed.is_empty() {
                obj.insert("seq_from".into(), drop_lo.into());
                obj.insert("seq_to".into(), drop_hi.into());
            } else {
                obj.insert("rotate_failed".into(), failed.join("; ").into());
            }
        }
        let _ = self.append_audit(workspace, row);
    }

    /// (lines, bytes, oldest-generation-path) across active + generations.
    fn generation_totals(&self, workspace: &str) -> (usize, u64, Option<PathBuf>) {
        let mut lines = 0usize;
        let mut bytes = 0u64;
        let mut oldest: Option<PathBuf> = None;
        for n in 1..=RETENTION_GENS {
            let p = self.journal_gen_file(workspace, n);
            if p.exists() {
                lines += count_lines(&p);
                bytes += file_bytes(&p);
                oldest = Some(p);
            }
        }
        let active = self.journal_file(workspace);
        if active.exists() {
            lines += count_lines(&active);
            bytes += file_bytes(&active);
        }
        (lines, bytes, oldest)
    }

    /// bd-3uqz item E: sequence-number holes across the ACTIVE file and every
    /// retained generation, as one window.
    ///
    /// Generations are read oldest-first so the window is contiguous in the same
    /// order the reader folds them, and a rotation that dropped a contiguous range
    /// still reads as 0% holes rather than as a burn.
    pub fn journal_seq_holes(&self, workspace: &str) -> SeqHoles {
        let mut raws: Vec<String> = Vec::new();
        for n in (1..=RETENTION_GENS).rev() {
            let p = self.journal_gen_file(workspace, n);
            if let Ok(raw) = std::fs::read_to_string(&p) {
                raws.push(raw);
            }
        }
        if let Ok(raw) = std::fs::read_to_string(self.journal_file(workspace)) {
            raws.push(raw);
        }
        let refs: Vec<&str> = raws.iter().flat_map(|raw| raw.lines()).collect();
        seq_holes(&refs)
    }

    /// Retained journal rows (stats denominator for journal lag).
    pub fn journal_row_count(&self, workspace: &str) -> u64 {
        self.journal_chain(workspace)
            .iter()
            .map(|p| count_lines(p))
            .sum::<usize>() as u64
    }

    /// Highest seq across active + generations (0 when none). The Brain
    /// resumes its counter from here so seq stays monotonic per workspace.
    pub fn last_seq(&self, workspace: &str) -> u64 {
        let mut max = 0u64;
        for path in self.journal_chain(workspace) {
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            for line in raw.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                    && let Some(s) = v.get("seq").and_then(|s| s.as_u64())
                {
                    max = max.max(s);
                }
            }
        }
        max
    }

    /// Ordered journal chain, oldest first: generations ascending, active last.
    pub fn journal_chain(&self, workspace: &str) -> Vec<PathBuf> {
        let mut chain = Vec::new();
        for n in (1..=RETENTION_GENS).rev() {
            let p = self.journal_gen_file(workspace, n);
            if p.exists() {
                chain.push(p);
            }
        }
        let active = self.journal_file(workspace);
        if active.exists() {
            chain.push(active);
        }
        chain
    }

    /// bd-v7uu: the "have I already reported this tear?" memory, kept OUT of the
    /// audit on purpose.
    ///
    /// It used to be a `raw.contains(&fingerprint)` scan of the audit file — but
    /// the audit is pruned to `AUDIT_KEEP_LINES` / `AUDIT_MAX_BYTES`, so the
    /// memory had the same lifetime as the report it was suppressing. Measured on
    /// this host: `flywheel-toron.audit.jsonl` sat at 3965 of 4000 lines, so a
    /// tear reported before the next prune would be re-reported afterwards. The
    /// general shape is the receipt-tombstone one: a bounded store cannot hold
    /// dedup state for itself, because the state disappears exactly when it is
    /// still needed.
    ///
    /// One fingerprint per line, append-only, never pruned: the size is bounded by
    /// the number of DISTINCT tears, which is a handful, not by the traffic that
    /// produces reports.
    /// Raw journal lines the fold could not parse, kept beside the journal
    /// (bd-nrxgz): a skipped row is quarantined, never silently dropped.
    fn torn_quarantine_file(&self, workspace: &str) -> std::path::PathBuf {
        self.journal_file(workspace)
            .with_file_name(format!("doorbell-journal-{workspace}.torn"))
    }

    fn loudmiss_file(&self, workspace: &str) -> std::path::PathBuf {
        let dir = self.audit_file(workspace);
        let stem = dir.file_stem().and_then(|s| s.to_str()).unwrap_or("audit");
        dir.with_file_name(format!("{stem}.loudmiss"))
    }

    fn tear_already_reported(&self, workspace: &str, fingerprint: &str) -> bool {
        std::fs::read_to_string(self.loudmiss_file(workspace))
            .is_ok_and(|raw| raw.lines().any(|l| l == fingerprint))
    }

    fn mark_tear_reported(&self, workspace: &str, fingerprint: &str) {
        let path = self.loudmiss_file(workspace);
        if let Some(parent) = path.parent() {
            let _ = private_dir(parent);
        }
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(f, "{fingerprint}");
        }
    }

    /// Fold one workspace loud (D4.4): entries in order until the first
    /// unparseable line or seq gap, then stop. Missing `seq` reads as
    /// legacy (tolerated, no contiguity check). Every torn fold appends a
    /// `LoudMiss journal_torn_tail` audit row — silence is the bug.
    pub fn fold_workspace(&self, workspace: &str) -> Fold {
        self.fold_chain(workspace, true)
    }

    /// rv23 #3: the same loud fold, for a caller that only wants `torn` (and
    /// `first_seq`). `rows` comes back EMPTY: every row is parsed, checked and
    /// dropped on the spot instead of being held.
    ///
    /// Root cause of the idle daemon's RSS climb: `/health` refreshes every
    /// 15 s and its torn-tail probe called `fold_workspace`, which builds a
    /// `serde_json::Value` tree for EVERY retained row and holds them all at
    /// once, only to read `torn`. The peak grew with the journal (about 1.4
    /// no-op rows/s idle), and the freed small-zone pages stayed resident.
    /// Measured A/B, 240 s idle: 9.7 KB/s with the probe, 3.4 KB/s without
    /// `torn_tails_among`, 0.6 KB/s with no health refresh at all.
    pub fn torn_probe(&self, workspace: &str) -> Fold {
        self.fold_chain(workspace, false)
    }

    fn fold_chain(&self, workspace: &str, keep_rows: bool) -> Fold {
        let mut rows = Vec::new();
        let mut first_seq: Option<u64> = None;
        let mut prev_seq: Option<u64> = None;
        let mut torn: Option<TornTail> = None;
        let drops = self.retention_drops(workspace);
        let chain = self.journal_chain(workspace);
        let mut skipped = 0usize;
        let mut quarantined: Vec<String> = Vec::new();
        'files: for path in &chain {
            let Ok(raw) = std::fs::read_to_string(path) else {
                continue;
            };
            for (idx, line) in raw.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                    // bd-nrxgz: a torn row must not stop replay. Record the
                    // tear once, quarantine the raw line, and keep folding —
                    // the rows after the tear are the ones an operator needs.
                    skipped += 1;
                    if torn.is_none() {
                        torn = Some(TornTail {
                            at_line: idx + 1,
                            file: path.display().to_string(),
                            reason: "unparseable row".into(),
                            missing_seqs: 0,
                            missing_from: None,
                            missing_to: None,
                            rows_withheld: 0,
                            explained_by_drop: None,
                        });
                    }
                    quarantined.push(line.to_string());
                    continue;
                };
                if let Some(s) = v.get("seq").and_then(|s| s.as_u64()) {
                    if first_seq.is_none() {
                        first_seq = Some(s);
                    }
                    if let Some(p) = prev_seq
                        && s != p + 1
                    {
                        if s <= p {
                            torn = Some(TornTail {
                                at_line: idx + 1,
                                file: path.display().to_string(),
                                reason: format!(
                                    "seq regression: {p} -> {s} (journal is not monotonic; \
                                     the row was rewritten, duplicated, or rotated underneath \
                                     the writer)"
                                ),
                                missing_seqs: 0,
                                missing_from: None,
                                missing_to: None,
                                rows_withheld: 0,
                                explained_by_drop: None,
                            });
                            break 'files;
                        }
                        let missing_from = p + 1;
                        let missing_to = s - 1;
                        let missing = s - p - 1;
                        if torn.is_some() && missing <= skipped as u64 {
                            // The quarantined rows carried those seqs; the
                            // tear below already reports them.
                            prev_seq = Some(s);
                            if keep_rows {
                                rows.push(v);
                            }
                            continue;
                        }
                        match drops.iter().find(|d| d.explains(missing_from, missing_to)) {
                            Some(_) => {}
                            None => {
                                torn = Some(TornTail {
                                    at_line: idx + 1,
                                    file: path.display().to_string(),
                                    reason: format!(
                                        "seq gap: {p} -> {s} ({missing} seqs missing, \
                                         {missing_from}..={missing_to}, no retention record \
                                         accounts for them)"
                                    ),
                                    missing_seqs: missing,
                                    missing_from: Some(missing_from),
                                    missing_to: Some(missing_to),
                                    rows_withheld: 0,
                                    explained_by_drop: None,
                                });
                                break 'files;
                            }
                        }
                    }
                    prev_seq = Some(s);
                }
                if keep_rows {
                    rows.push(v);
                }
            }
        }
        // bd-nrxgz: quarantine the torn rows once, beside the audit trail, so
        // a skipped line is never silently lost; the fold above already
        // carried the rows after the tear.
        if keep_rows && !quarantined.is_empty() {
            let path = self.torn_quarantine_file(workspace);
            if let Some(parent) = path.parent() {
                let _ = private_dir(parent);
            }
            if let Ok(mut f) = private_append(&path) {
                use std::io::Write;
                for line in &quarantined {
                    let _ = writeln!(f, "{line}");
                }
                let _ = f.flush();
            }
        }
        if let Some(t) = torn.as_mut() {
            t.rows_withheld = rows_withheld_after(&chain, &t.file, t.at_line);
        }
        if let Some(t) = &torn {
            let fingerprint = format!("{}:{}:{}", t.file, t.at_line, t.reason);
            let already = self.tear_already_reported(workspace, &fingerprint);
            if !already {
                self.mark_tear_reported(workspace, &fingerprint);
                let _ = self.append_audit(
                    workspace,
                    serde_json::json!({
                        "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                        "workspace": workspace,
                        "kind": "LoudMiss",
                        "detail": "journal_torn_tail",
                        "file": t.file,
                        "at_line": t.at_line,
                        "reason": t.reason,
                        "missing_seqs": t.missing_seqs,
                        "missing_from": t.missing_from,
                        "missing_to": t.missing_to,
                        "rows_withheld": t.rows_withheld,
                        "fingerprint": fingerprint,
                    }),
                );
            }
        }
        Fold {
            rows,
            first_seq,
            torn,
        }
    }

    /// Cheap tail probe for `/health`: true when any workspace journal ends
    /// torn (unparseable tail row or trailing seq gap).
    /// Is any HOSTED workspace's journal torn?
    ///
    /// bd-lorot: this used to scan EVERY journal on disk, so an unhosted,
    /// abandoned workspace could hold a live daemon's `degraded` red forever.
    /// Measured live: workspace `flywheel` — not one of the two hosted — carried
    /// a frozen `seq gap: 366803 -> 366807` at line 3440, and
    /// `journal_torn_tail` never cleared, for a workspace nobody delivers to.
    /// An unhosted journal cannot affect delivery, so it cannot be evidence of
    /// a delivery fault.
    ///
    /// This is bd-gpj0.4's rule applied to the tail: one local miss is not a
    /// dead path. A tear on a workspace we HOST is degraded; a tear on one we
    /// abandoned is history.
    pub fn any_torn_tail_among(&self, hosted: &[&str]) -> bool {
        hosted.iter().any(|ws| self.torn_probe(ws).torn.is_some())
    }

    /// The SAME rule as [`Self::any_torn_tail_among`] (a tear on a workspace we
    /// abandon is history, not a delivery fault) but it hands back the numbers
    /// instead of one boolean: which workspace, how many seqs, which range, and
    /// how many rows the stopped fold cannot reach.
    ///
    /// The bare name read identically for a 16-row hole and a 5,175-row one, so
    /// `/health` could say a journal was torn and never how badly.
    #[must_use]
    pub fn torn_tails_among(&self, hosted: &[&str]) -> Vec<(String, TornTail)> {
        hosted
            .iter()
            .filter_map(|ws| self.torn_probe(ws).torn.map(|t| ((*ws).to_string(), t)))
            .collect()
    }

    /// fsync the active journal (D4.2: before Prompt-intent delivery).
    pub fn sync_journal(&self, workspace: &str) -> std::io::Result<()> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .open(self.journal_file(workspace))?;
        f.sync_data()
    }

    /// Retention drops this workspace's audit sidecar records, oldest first.
    /// A drop with no `seq_from`/`seq_to` is returned with both `None`: the
    /// daemon must not guess a range it never wrote, because a guessed range
    /// would silently excuse a real lost write.
    #[must_use]
    pub fn retention_drops(&self, workspace: &str) -> Vec<RetentionDrop> {
        let Ok(raw) = std::fs::read_to_string(self.audit_file(workspace)) else {
            return Vec::new();
        };
        raw.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|v| v.get("kind").and_then(|k| k.as_str()) == Some("journal_rotated"))
            .map(|v| RetentionDrop {
                seq_from: v.get("seq_from").and_then(|s| s.as_u64()),
                seq_to: v.get("seq_to").and_then(|s| s.as_u64()),
                dropped_lines: v.get("dropped_lines").and_then(|s| s.as_u64()).unwrap_or(0),
            })
            .collect()
    }

    /// Append one audit row, and refuse the silent drop on the way (bd-xz7k).
    ///
    /// The audit is the EVIDENCE channel — every tear report, every rotation and
    /// every relayed death is delivered through it — and its own write error
    /// used to be discarded twice over (the `private_dir`, and the `writeln!`
    /// inside an `if let Ok(...)`). So the channel could stop recording in total
    /// silence, which is the same defect bd-5qyt fixed one file over on the
    /// journal, where it mattered less.
    ///
    /// The error is both returned (a caller that can act may) and warned about
    /// here (so the many callers that cannot still say something out loud).
    pub fn append_audit(&self, workspace: &str, entry: serde_json::Value) -> std::io::Result<()> {
        let path = self.audit_file(workspace);
        if let Some(parent) = path.parent()
            && let Err(e) = private_dir(parent)
        {
            eprintln!(
                "doorbell-rt: AUDIT append FAILED on {workspace} (mkdir) — refuse silent \
                 drop (GS-039): {e:#}"
            );
            note_audit_write_failure();
            return Err(e);
        }
        let mut f = match private_append(&path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!(
                    "doorbell-rt: AUDIT append FAILED on {workspace} (open) — refuse silent \
                     drop (GS-039): {e:#}"
                );
                note_audit_write_failure();
                return Err(e);
            }
        };
        use std::io::Write;
        let mut line = match serde_json::to_string(&entry) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "doorbell-rt: AUDIT append REFUSED on {workspace} (serialize) — a row \
                     that cannot be serialized is not a row: {e:#}"
                );
                note_audit_write_failure();
                return Err(std::io::Error::other(e));
            }
        };
        line.push('\n');
        if let Err(e) = f.write_all(line.as_bytes()) {
            eprintln!(
                "doorbell-rt: AUDIT append FAILED on {workspace} (write) — refuse silent \
                 drop (GS-039): {e:#}"
            );
            note_audit_write_failure();
            return Err(e);
        }
        Ok(())
    }

    /// Missing or corrupt file → DEFAULT (never a crash): at-least-once
    /// redelivery with the 24h lookback floor lives in the caller.
    pub fn load_wake(&self, workspace: &str) -> doorbell_core::WakeState {
        std::fs::read_to_string(self.wake_file(workspace))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save_wake(
        &self,
        workspace: &str,
        st: &doorbell_core::WakeState,
    ) -> Result<(), crate::error::RtError> {
        let json = serde_json::to_string(st)?;
        let path = self.wake_file(workspace);
        if let Some(parent) = path.parent() {
            private_dir(parent)?;
        }
        private_write(&path, json.as_bytes())?;
        Ok(())
    }

    pub fn load_unanswered(&self, workspace: &str) -> Vec<String> {
        std::fs::read_to_string(self.unanswered_file(workspace))
            .map(|raw| {
                raw.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// bd-lxwg6: the already-escalated observe episodes. Missing or
    /// unparsable reads as empty (fail-open toward delivery, like the wake
    /// row: re-escalating beats going silent).
    pub fn load_escalated(
        &self,
        workspace: &str,
    ) -> Vec<(doorbell_core::observe::ObserveKind, String)> {
        std::fs::read_to_string(self.escalated_file(workspace))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Overwrite the escalated set (one small write, never an append).
    /// Atomic via temp + rename: a crash mid-write must not leave a
    /// half-written set that reads back empty and re-pages the captain.
    pub fn save_escalated(
        &self,
        workspace: &str,
        keys: &[(doorbell_core::observe::ObserveKind, String)],
    ) -> std::io::Result<()> {
        let path = self.escalated_file(workspace);
        if let Some(parent) = path.parent() {
            private_dir(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string(keys).unwrap_or_default())?;
        std::fs::rename(&tmp, &path)
    }

    pub fn save_unanswered(&self, workspace: &str, pins: &[String]) {
        let path = self.unanswered_file(workspace);
        if let Some(parent) = path.parent() {
            let _ = private_dir(parent);
        }
        let _ = private_write(&path, (pins.join("\n") + "\n").as_bytes());
    }

    /// Envelope version; missing `v` reads as 1, unknown `v` must refuse
    /// loudly at the fold (D4.1). TODO(bd-asr2.4): torn-tail stop-and-loud.
    pub fn entry_version(entry: &serde_json::Value) -> u64 {
        entry.get("v").and_then(|v| v.as_u64()).unwrap_or(1)
    }
}
/// Loud fold result (D4.4): rows in order until the first tear, if any.
#[derive(Debug, Clone)]
pub struct Fold {
    pub rows: Vec<serde_json::Value>,
    /// First seq-bearing seq (None when the fold holds no seq rows).
    /// A query for an older seq predates retention: say the first
    /// foldable seq instead of folding a partial proof.
    pub first_seq: Option<u64>,
    pub torn: Option<TornTail>,
}

#[derive(Debug, Clone)]
pub struct TornTail {
    pub at_line: usize,
    pub file: String,
    pub reason: String,
    /// How many seq values are missing at the tear (0 for an unparseable row).
    /// A bare boolean said only "torn"; the number is what makes it a finding —
    /// 16 missing is a lost append, 5,175 missing is retention with a paper cut.
    pub missing_seqs: u64,
    pub missing_from: Option<u64>,
    pub missing_to: Option<u64>,
    /// Rows the fold did NOT return because it stopped here. The fold stops, so
    /// everything past the tear is unreachable from `doorbell why` — that cost
    /// was previously invisible, not just unreported.
    pub rows_withheld: usize,
    /// A recorded retention drop that accounts for this gap. `Some` means rows
    /// were removed on purpose by `rotate()` and the record says so.
    pub explained_by_drop: Option<String>,
}

impl TornTail {
    /// One line for `doorbell why` — the surface whose whole job is to explain
    /// the journal, and the one an operator reads before `/health`.
    ///
    /// The numbers come from the FIELDS, never from `reason`, and stay greppable
    /// (`missing=`, `range=`, `withheld=`). Rendered out of `reason` they were
    /// prose: carried only by the seq-gap case, absent for an unparseable row,
    /// and silent about `rows_withheld` in every case — so a 16-row hole and the
    /// 5,175-row one in flywheel-chiebukuro read identically. The reason stays
    /// as the explanation, not as the carrier of the size.
    #[must_use]
    pub fn describe(&self) -> String {
        let range = match (self.missing_from, self.missing_to) {
            (Some(lo), Some(hi)) => format!("{lo}..={hi}"),
            _ => "none".to_string(),
        };
        format!(
            "fold stopped at {} line {}: missing={} range={} withheld={} — {}; nothing folds \
             past the tear, so those rows are unreachable from this command too",
            self.file, self.at_line, self.missing_seqs, range, self.rows_withheld, self.reason
        )
    }
}

/// One recorded retention drop: rows `rotate()` removed on purpose.
///
/// The audit row already existed; what it lacked was a LINK to the seq stream,
/// so a designed drop and a lost write both surfaced as "seq gap" and the fold
/// had no way to tell them apart. A drop with no range is recorded as exactly
/// that (`None`), never guessed.
#[derive(Debug, Clone)]
pub struct RetentionDrop {
    pub seq_from: Option<u64>,
    pub seq_to: Option<u64>,
    pub dropped_lines: u64,
}

impl RetentionDrop {
    /// True when this drop accounts for the missing range `(from ..= to)`.
    #[must_use]
    pub fn explains(&self, from: u64, to: u64) -> bool {
        match (self.seq_from, self.seq_to) {
            (Some(lo), Some(hi)) => lo <= from && hi >= to,
            _ => false,
        }
    }
}

/// Rows the fold did not return because it stopped at a tear: the rest of the
/// torn file plus every later file in the chain.
fn rows_withheld_after(chain: &[std::path::PathBuf], torn_file: &str, at_line: usize) -> usize {
    let mut withheld = 0usize;
    let mut reached = false;
    for path in chain {
        if !reached {
            if path.display().to_string() != torn_file {
                continue;
            }
            reached = true;
            withheld += count_lines(path).saturating_sub(at_line - 1);
        } else if let Ok(raw) = std::fs::read_to_string(path) {
            withheld += raw.lines().filter(|l| !l.trim().is_empty()).count();
        }
    }
    withheld
}

/// First and last `seq` in a run of raw journal lines. Used when rotation
/// removes rows: without it the drop record cannot be tied to the gap it made.
fn seq_span(lines: &[&str]) -> (Option<u64>, Option<u64>) {
    let mut lo: Option<u64> = None;
    let mut hi: Option<u64> = None;
    for line in lines {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
            && let Some(s) = v.get("seq").and_then(|s| s.as_u64())
        {
            lo = Some(lo.map_or(s, |x| x.min(s)));
            hi = Some(hi.map_or(s, |x| x.max(s)));
        }
    }
    (lo, hi)
}

/// bd-3uqz item E: how many sequence numbers a journal burned without recording a
/// row for them.
///
/// The cause was fixed in ad128f1 ("a failed journal append no longer burns a
/// seq"), but the condition was discoverable only by a forensic script because
/// health had no field for it. Measured 2026-09-28: flywheel-chiebukuro carried
/// 4939 rows across a 12901 seq span — 61.7% holes — while six other workspaces
/// were at 0.0%.
///
/// This counts a hole as a number inside [lo, hi] with no row behind it, and it
/// deliberately does NOT count a designed retention drop: `rotate` discards a
/// CONTIGUOUS range, so the oldest generation simply starts later and the span
/// stays dense. That is why a tail drop reads 0% here and a burn does not.
///
/// `duplicates` is reported separately rather than folded in. A duplicate write
/// and a burned number look identical if you only count rows against a span, and
/// they are different defects with different fixes: one is a replay, the other is
/// a failed append. Reporting only a percentage would have made them the same
/// event.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SeqHoles {
    /// Rows in the window, including rows that carry no `seq`.
    pub rows: usize,
    /// Rows that carried a `seq`.
    pub seq_rows: usize,
    /// Distinct `seq` values seen.
    pub distinct: usize,
    /// Lowest `seq`, if any row had one.
    pub seq_from: Option<u64>,
    /// Highest `seq`, if any row had one.
    pub seq_to: Option<u64>,
    /// Sequence numbers inside the span with no row behind them.
    pub holes: u64,
    /// `seq_rows - distinct`: the same number recorded twice.
    pub duplicates: usize,
}

impl SeqHoles {
    /// Size of the number range the window covers. Zero when no row had a `seq`.
    pub fn span(&self) -> u64 {
        match (self.seq_from, self.seq_to) {
            (Some(lo), Some(hi)) => hi.saturating_sub(lo).saturating_add(1),
            _ => 0,
        }
    }

    /// Holes as a percentage of the span, to two decimals. `None` rather than
    /// `0.0` when there is no span: a workspace with nothing sequenced is not a
    /// healthy 0%, it is an unmeasured one, and those read identically otherwise.
    pub fn holes_pct(&self) -> Option<f64> {
        let span = self.span();
        if span == 0 {
            return None;
        }
        Some(((self.holes as f64 / span as f64) * 10_000.0).round() / 100.0)
    }
}

/// bd-3uqz item E: the pure arithmetic behind `journal.holes_pct`. Counts DISTINCT
/// seq values rather than rows, so a replayed write cannot inflate the denominator
/// and hide real holes behind it.
pub fn seq_holes(lines: &[&str]) -> SeqHoles {
    let mut out = SeqHoles {
        rows: lines.iter().filter(|l| !l.trim().is_empty()).count(),
        ..SeqHoles::default()
    };
    let mut seen: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    for line in lines {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(s) = v.get("seq").and_then(|s| s.as_u64()) else {
            continue;
        };
        out.seq_rows += 1;
        out.seq_from = Some(out.seq_from.map_or(s, |x: u64| x.min(s)));
        out.seq_to = Some(out.seq_to.map_or(s, |x: u64| x.max(s)));
        seen.insert(s);
    }
    out.distinct = seen.len();
    out.duplicates = out.seq_rows - out.distinct;
    out.holes = out.span().saturating_sub(out.distinct as u64);
    out
}

fn count_lines(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .map(|raw| raw.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

fn file_bytes(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn count_bytes(rows: &[&str]) -> u64 {
    rows.iter().map(|l| l.len() as u64 + 1).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_roundtrip_and_missing_v_defaults() {
        let dir = std::env::temp_dir().join(format!("dbrt-{}", std::process::id()));
        let st = FileStore::new(&dir);
        st.append_journal(
            "w",
            &serde_json::json!({"rt_kind": "Sweep"}),
            &serde_json::json!([]),
            serde_json::json!({"stage": "sweep"}),
            &[],
        )
        .unwrap();
        let raw = std::fs::read_to_string(st.journal_file("w")).unwrap();
        let v: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(FileStore::entry_version(&v), 2);
        assert_eq!(FileStore::entry_version(&serde_json::json!({})), 1);
        assert!(st.load_wake("missing").since_by_pin.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// bd-v7uu: a store root unique per CALL, not per name.
    ///
    /// It was `dbrt-{name}-{pid}`, so two tests sharing a name shared a
    /// directory — and `test_store` REMOVES that directory on entry. Observed as
    /// a ~1-in-5 flake: the compiled binary registered
    /// `a_tear_is_reported_once_even_after_the_audit_is_emptied` twice (one
    /// definition in the source, two in `--list`, i.e. a stale build), the two
    /// instances ran in parallel, one wiped the other's journal, and the fold came
    /// back with zero rows and no tear.
    ///
    /// The pid does not save you. It makes roots unique across PROCESSES, and the
    /// hazard is two tests inside ONE process — which is exactly what parallel
    /// test threads are. And a name collision can be introduced by nothing more
    /// than a copy-pasted test, with no compile error to notice it.
    ///
    /// A per-call counter makes the root unique within the process, so the
    /// harness cannot be broken by duplication, by a stale binary, or by a
    /// future test reusing a name.
    fn test_store(name: &str) -> (FileStore, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("dbrt-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (FileStore::new(&dir), dir)
    }

    fn append_seq(st: &FileStore, ws: &str, seq: u64) {
        st.append_journal_seq(
            ws,
            &serde_json::json!({"rt_kind": "Sweep"}),
            &serde_json::json!([]),
            serde_json::json!({"stage": "sweep"}),
            &[],
            Some(seq),
            None,
        )
        .unwrap();
    }

    /// bd-swad: the `why` line renders from the FIELDS, so BOTH tear shapes
    /// carry their numbers.
    ///
    /// The seq gap is the shape with a size; an unparseable row is the shape
    /// without one, and it is the case the old prose line said nothing numeric
    /// about at all. `missing=0 range=none` is the honest reading there — no
    /// SEQ is missing, the row is — and `reason` is what names the fault.
    #[test]
    fn a_tear_line_names_its_size_range_and_withheld_rows() {
        let (st, _dir) = test_store("tear-describe");
        for seq in 1..=3u64 {
            append_seq(&st, "w", seq);
        }
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(st.journal_file("w"))
                .unwrap();
            writeln!(f, "{{not json").unwrap();
        }
        for seq in 4..=5u64 {
            append_seq(&st, "w", seq);
        }

        let t = st
            .fold_workspace("w")
            .torn
            .expect("a corrupt row is a tear, and silence is the bug");
        let line = t.describe();
        assert!(
            line.contains("missing=0") && line.contains("range=none"),
            "an unparseable row has no missing seqs and must say so rather than \
             borrow a number from somewhere: {line}"
        );
        assert_eq!(t.rows_withheld, 3, "the corrupt row and the two after it");
        assert!(
            line.contains("withheld=3"),
            "the count that the old line never carried: {line}"
        );
        assert!(
            line.contains("unparseable row"),
            "and the reason still names the fault: {line}"
        );
    }
    #[test]
    fn rotation_keeps_generations_and_audits_drops() {
        let (st, dir) = test_store("rot");
        for seq in 1..=6000u64 {
            append_seq(&st, "w", seq);
        }
        let (lines, _, _) = st.generation_totals("w");
        assert!(
            lines <= super::RETENTION_LINES,
            "total {lines} over retention"
        );
        assert!(st.journal_gen_file("w", 1).exists(), "generation retained");
        let audit = std::fs::read_to_string(st.audit_file("w")).unwrap();
        assert!(audit.contains("journal_rotated"), "{audit}");
        let fold = st.fold_workspace("w");
        assert!(fold.torn.is_none(), "rotation must not tear the fold");
        assert!(!fold.rows.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// bd-ifqqx: the audit must stay writable across a rotation BURST. Live,
    /// the audit went silent after one; here several rotations run and the
    /// rotation row after them still lands, with no tear in the fold.
    #[test]
    fn a_rotation_burst_keeps_the_audit_writable() {
        let (st, dir) = test_store("rot-burst");
        let rotations = |st: &FileStore| {
            std::fs::read_to_string(st.audit_file("w"))
                .map(|raw| {
                    raw.lines()
                        .filter(|l| l.contains("journal_rotated"))
                        .count()
                })
                .unwrap_or(0)
        };
        for seq in 1..=6000u64 {
            append_seq(&st, "w", seq);
        }
        let after_burst = rotations(&st);
        assert!(
            after_burst >= 2,
            "the burst must rotate more than once, got {after_burst}"
        );
        for seq in 6001..=6600u64 {
            append_seq(&st, "w", seq);
        }
        assert!(
            rotations(&st) > after_burst,
            "the audit keeps receiving rows after the burst"
        );
        let fold = st.fold_workspace("w");
        assert!(
            fold.torn.is_none(),
            "no tear across the burst: {:?}",
            fold.torn
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// bd-bj9xk-adjacent (live tear): concurrent appenders plus rotation never
    /// produce an unparseable row. The one-write-under-lock append is what
    /// makes it hold; the old `writeln!` issued two syscalls and a rotation
    /// could rewrite the file between them.
    #[test]
    fn concurrent_appends_never_tear_with_rotation() {
        let (st, dir) = test_store("tear-race");
        let st = std::sync::Arc::new(st);
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let mut handles = Vec::new();
        for t in 0..8u64 {
            let st = std::sync::Arc::clone(&st);
            let counter = std::sync::Arc::clone(&counter);
            handles.push(std::thread::spawn(move || {
                for _ in 0..150u64 {
                    let _seq = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    st.append_journal_seq(
                        "w",
                        &serde_json::json!({"rt_kind": "Sweep", "t": t}),
                        &serde_json::json!([]),
                        serde_json::json!({"stage": "race", "pad": "x".repeat(200)}),
                        &[],
                        None,
                        None,
                    )
                    .expect("append");
                }
            }));
        }
        {
            let st = std::sync::Arc::clone(&st);
            handles.push(std::thread::spawn(move || {
                for _ in 0..20 {
                    st.maybe_rotate("w");
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }));
        }
        {
            let st = std::sync::Arc::clone(&st);
            handles.push(std::thread::spawn(move || {
                for _ in 0..40 {
                    st.maybe_rotate("w");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }));
        }
        for h in handles {
            h.join().expect("thread");
        }
        let fold = st.fold_workspace("w");
        let tear = fold
            .torn
            .as_ref()
            .filter(|t| t.reason.contains("unparseable"));
        assert!(
            tear.is_none(),
            "concurrent appends must not produce an unparseable row: {tear:?}"
        );
        assert!(!fold.rows.is_empty(), "rows survive");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The lock itself, deterministically: hold it, and a second appender must
    /// WAIT (nothing lands), then land exactly once when it is released.
    /// A mutation that lets try_lock "succeed" while held reddens the wait.
    #[test]
    fn append_waits_for_the_journal_lock_then_lands_exactly_once() {
        use std::sync::mpsc;
        let (st, dir) = test_store("lock-witness");
        let st = std::sync::Arc::new(st);
        let lock_path = st.journal_file("w").with_extension("lock");
        std::fs::create_dir_all(lock_path.parent().expect("journals dir")).expect("mkdir");
        let held = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open lock");
        held.try_lock().expect("hold the journal lock");

        let (tx, rx) = mpsc::channel();
        let writer = {
            let st = std::sync::Arc::clone(&st);
            std::thread::spawn(move || {
                let ok = st
                    .append_journal(
                        "w",
                        &serde_json::json!({"rt_kind": "Sweep"}),
                        &serde_json::json!([]),
                        serde_json::json!({}),
                        &[],
                    )
                    .is_ok();
                let _ = tx.send(ok);
            })
        };

        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "the append must WAIT while the journal lock is held, not write through"
        );
        drop(held);
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10))
                .expect("the append completes once the lock is free"),
            "append succeeded"
        );
        writer.join().expect("writer thread");
        let fold = st.fold_workspace("w");
        assert_eq!(fold.rows.len(), 1, "the waiting append lands exactly once");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The LOCK, not just the single write: with rotation running beside the
    /// appenders, no row may be lost (rotation rewrites the file; an append
    /// that races the rewrite lands in a file that no longer exists).
    #[test]
    fn concurrent_appends_lose_no_rows() {
        const THREADS: u64 = 8;
        const PER_THREAD: u64 = 400;
        let (st, dir) = test_store("lock-loss");
        let st = std::sync::Arc::new(st);
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let pad = "y".repeat(1200);
        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let st = std::sync::Arc::clone(&st);
            let counter = std::sync::Arc::clone(&counter);
            let pad = pad.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..PER_THREAD {
                    let seq = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    st.append_journal_seq(
                        "w",
                        &serde_json::json!({"rt_kind": "Sweep"}),
                        &serde_json::json!([]),
                        serde_json::json!({"stage": "lock", "pad": pad, "n": seq}),
                        &[],
                        None,
                        None,
                    )
                    .expect("append");
                }
            }));
        }
        for h in handles {
            h.join().expect("thread");
        }

        let fold = st.fold_workspace("w");
        let tear = fold
            .torn
            .as_ref()
            .filter(|t| t.reason.contains("unparseable"));
        assert!(tear.is_none(), "no torn row: {tear:?}");
        let mut seqs: Vec<u64> = fold
            .rows
            .iter()
            .filter_map(|r| {
                r.get("executed")
                    .and_then(|e| e.get("n"))
                    .and_then(serde_json::Value::as_u64)
            })
            .collect();
        let before = seqs.len();
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(before, seqs.len(), "no row appears twice");

        let audit = std::fs::read_to_string(st.audit_file("w")).unwrap_or_default();
        let dropped: u64 = audit
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v.get("kind").and_then(|k| k.as_str()) == Some("journal_rotated"))
            .filter_map(|v| v.get("dropped_lines").and_then(serde_json::Value::as_u64))
            .sum();
        assert_eq!(
            seqs.len() as u64 + dropped,
            THREADS * PER_THREAD,
            "every appended row is either retained or recorded as a rotation drop              (retained {} + dropped {dropped}); a row that vanished is a lost append",
            seqs.len()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// bd-nrxgz: a torn row must not stop replay. Rows after the tear fold,
    /// the tear is reported once, and the raw line is quarantined beside the
    /// journal instead of vanishing.
    #[test]
    fn a_torn_row_is_quarantined_and_replay_continues() {
        let (st, dir) = test_store("torn-continue");
        let mut body = String::new();
        for seq in 1..=3u64 {
            body.push_str(&format!(
                "{{\"v\":2,\"seq\":{seq},\"actions\":[],\"executed\":{{}}}}\n"
            ));
        }
        body.push_str("{\"v\":2,\"seq\":4,\"actions\":[\"trunc\n");
        for seq in 5..=7u64 {
            body.push_str(&format!(
                "{{\"v\":2,\"seq\":{seq},\"actions\":[],\"executed\":{{}}}}\n"
            ));
        }
        let active = st.journal_file("w");
        std::fs::create_dir_all(active.parent().expect("journals dir")).expect("mkdir journals");
        std::fs::write(&active, &body).expect("torn journal");

        let fold = st.fold_workspace("w");
        let seqs: Vec<u64> = fold
            .rows
            .iter()
            .filter_map(|r| r.get("seq").and_then(serde_json::Value::as_u64))
            .collect();
        assert_eq!(
            seqs,
            vec![1, 2, 3, 5, 6, 7],
            "replay continues past the tear"
        );
        let torn = fold.torn.expect("the tear is still reported");
        assert!(torn.reason.contains("unparseable"), "{:?}", torn.reason);
        let sidecar = st
            .journal_file("w")
            .with_file_name("doorbell-journal-w.torn");
        let raw = std::fs::read_to_string(&sidecar).expect("quarantine sidecar");
        assert!(raw.contains("\"seq\":4"), "the raw line is kept: {raw}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// bd-346jl: one rotation of a burst is ONE summary row, never a row per
    /// dropped line (a 997-line burst once flooded the audit and the real
    /// wake rows stopped being visible).
    #[test]
    fn one_rotation_of_a_burst_writes_one_summary_row() {
        let (st, dir) = test_store("rot-burst");
        let mut body = String::new();
        for seq in 1..=6000u64 {
            body.push_str(&format!(
                "{{\"v\":2,\"seq\":{seq},\"actions\":[],\"executed\":{{}}}}\n"
            ));
        }
        let active = st.journal_file("w");
        std::fs::create_dir_all(active.parent().expect("journals dir")).expect("mkdir journals");
        std::fs::write(&active, &body).expect("oversized active journal");

        st.rotate("w");

        let audit = std::fs::read_to_string(st.audit_file("w")).expect("audit sidecar");
        let rows: Vec<&str> = audit.lines().collect();
        assert_eq!(
            rows.len(),
            1,
            "one rotation, one row (a per-line row is the bug): {audit}"
        );
        let row: serde_json::Value = serde_json::from_str(rows[0]).expect("json row");
        assert_eq!(row["kind"], "journal_rotated");
        assert!(
            row["dropped_lines"].as_u64().unwrap_or(0) >= 1000,
            "the whole burst is one count: {row}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// bd-346jl: a journal over budget with nothing rotatable (active already
    /// at KEEP, no generations) must not rotate on every append — that row
    /// storm is what crowded the audit.
    #[test]
    fn a_stuck_rotation_writes_no_rows() {
        let (st, dir) = test_store("rot-stuck");
        let pad = "x".repeat(1300);
        let mut body = String::new();
        for seq in 1..=4000u64 {
            body.push_str(&format!(
                "{{\"v\":2,\"seq\":{seq},\"pad\":\"{pad}\",\"actions\":[],\"executed\":{{}}}}\n"
            ));
        }
        let active = st.journal_file("w");
        std::fs::create_dir_all(active.parent().expect("journals dir")).expect("mkdir journals");
        std::fs::write(&active, &body).expect("big active journal");
        let (lines, bytes, _) = st.generation_totals("w");
        assert!(
            bytes > super::RETENTION_BYTES && lines <= super::RETENTION_LINES,
            "fixture must be over budget with nothing to move: {lines} lines / {bytes} bytes"
        );

        for _ in 0..5 {
            st.maybe_rotate("w");
        }

        let audit = std::fs::read_to_string(st.audit_file("w")).unwrap_or_default();
        assert!(
            !audit.contains("journal_rotated"),
            "a no-op rotation is not an event: {audit}"
        );
        assert_eq!(super::count_lines(&active), 4000, "and it rewrites nothing");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// bd-xz7k: a rotation that FAILS must hide no rows and must not claim the
    /// drop it did not perform.
    ///
    /// The failure is real, not mocked: a directory sits where the rewrite's
    /// sibling temp file goes, so the replace fails with EISDIR. Under the old
    /// code the active journal was rewritten IN PLACE with `let _ = ...`, so the
    /// error vanished, the rows were gone, and the audit row that followed still
    /// reported a clean drop carrying a seq range — a record that reads as
    /// "designed" and would excuse a real gap forever. That is the
    /// flywheel-chiebukuro shape: four generations on disk, 89 gaps, and a sum
    /// of recorded dropped_lines of zero.
    #[test]
    fn a_failed_rotation_hides_no_rows_and_claims_no_range() {
        let (st, dir) = test_store("rot-fail");
        let mut body = String::new();
        for seq in 1..=5000u64 {
            body.push_str(&format!(
                "{{\"v\":2,\"seq\":{seq},\"actions\":[],\"executed\":{{}}}}\n"
            ));
        }
        let active = st.journal_file("w");
        std::fs::create_dir_all(active.parent().expect("journals dir")).expect("mkdir journals");
        std::fs::write(&active, &body).expect("oversized active journal");
        let blocked = super::tmp_beside(&active);
        std::fs::create_dir_all(&blocked).expect("block the rewrite");

        st.rotate("w");

        assert_eq!(
            super::count_lines(&active),
            5000,
            "a rotation that could not rewrite the active journal must leave every row in it"
        );
        let audit = std::fs::read_to_string(st.audit_file("w")).expect("audit sidecar");
        assert!(
            audit.contains("journal_rotated"),
            "the attempt is still reported — silence is the bug: {audit}"
        );
        assert!(
            audit.contains("rotate_failed"),
            "and the failure NAMES itself: {audit}"
        );
        assert!(
            !audit.contains("seq_from"),
            "a range may only be recorded for rows we are SURE were removed, or a later \
             gap gets excused by a drop that never happened: {audit}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// bd-xz7k: the audit is the EVIDENCE channel — every tear report is
    /// delivered through it — so its own write failure cannot be discarded.
    /// The old shape swallowed both the mkdir and the writeln inside an
    /// `if let Ok(...)`.
    #[test]
    fn a_failed_audit_append_is_reported_not_swallowed() {
        let (st, dir) = test_store("audit-fail");
        std::fs::create_dir_all(st.audit_file("w")).expect("block the audit file");
        let result = st.append_audit("w", serde_json::json!({"kind": "probe"}));
        assert!(
            result.is_err(),
            "an audit row that did not land must be an error the caller can see, \
             not a discarded Result: {result:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn private_files_and_dirs() {
        let (st, dir) = test_store("perms");
        append_seq(&st, "w", 1);
        let _ = st.append_audit("w", serde_json::json!({"kind": "x"}));
        st.save_wake("w", &Default::default()).unwrap();
        st.save_unanswered("w", &["p".into()]);
        let mode = |p: &std::path::Path| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode(&st.journal_file("w")), 0o600, "journal");
        assert_eq!(mode(&st.audit_file("w")), 0o600, "audit");
        assert_eq!(mode(&st.wake_file("w")), 0o600, "wake");
        assert_eq!(mode(&st.unanswered_file("w")), 0o600, "unanswered");
        assert_eq!(mode(&dir.join("journals")), 0o700, "journals dir");
        assert_eq!(mode(&dir.join("doorbell")), 0o700, "doorbell dir");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// bd-v7uu: one row per distinct tear must survive the AUDIT's own retention.
    ///
    /// The dedup used to be `raw.contains(&fingerprint)` over the audit file — and
    /// the audit is pruned to `AUDIT_KEEP_LINES` / `AUDIT_MAX_BYTES`. So the memory
    /// had the same lifetime as the report it suppresses: measured on this host,
    /// `flywheel-toron.audit.jsonl` sat at 3965 of 4000 lines, so one prune and
    /// every previously-reported tear became reportable again, forever, at the
    /// re-detection rate. A bounded store cannot hold dedup state for itself; the
    /// state vanishes exactly when it is still needed.
    ///
    /// The audit is emptied here rather than pruned to the cap, which is the
    /// strongest form of the same failure.
    #[test]
    fn a_tear_is_reported_once_even_after_the_audit_is_emptied() {
        let (st, _dir) = test_store("torn-dedup-rot");
        for seq in 1..=3u64 {
            append_seq(&st, "w", seq);
        }
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(st.journal_file("w"))
            .unwrap();
        writeln!(f, "{{\"v\": 1, \"seq\": 4, BROKEN").unwrap();
        drop(f);

        let fold = st.fold_workspace("w");
        assert_eq!(
            fold.rows.len(),
            3,
            "fold must stop at the tear; if this is the failure the tear was never \
             detected, and if it is the count below then detection was fine"
        );
        assert!(
            fold.torn.is_some(),
            "the torn line must be detected; rows={} torn={:?}",
            fold.rows.len(),
            fold.torn.as_ref().map(|t| (t.at_line, t.reason.clone()))
        );
        let count = |st: &FileStore| {
            std::fs::read_to_string(st.audit_file("w"))
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains("journal_torn_tail"))
                .count()
        };
        assert_eq!(count(&st), 1, "the first fold reports the tear");

        st.fold_workspace("w");
        assert_eq!(count(&st), 1, "an un-deduped report repeats on every fold");

        std::fs::write(st.audit_file("w"), "").unwrap();
        st.fold_workspace("w");
        assert_eq!(
            count(&st),
            0,
            "an emptied audit must not resurrect a reported tear — the old \
             dedup read the audit, so pruning it made every old tear reportable again"
        );
        assert!(
            st.loudmiss_file("w").exists(),
            "the dedup memory must live OUTSIDE the rotating audit"
        );
        let marker = std::fs::read_to_string(st.loudmiss_file("w")).unwrap_or_default();
        assert!(
            marker
                .lines()
                .any(|l| l.contains("journal_torn_tail") || l.contains(".jsonl")),
            "the marker must name the tear, not just exist: {marker:?}"
        );
    }

    /// rv23 #3: the `/health` probe reads the tear WITHOUT holding the rows.
    /// Same verdict as the full fold (tear and seq gap), but `rows` is empty,
    /// so a 15 s probe no longer builds one `Value` tree per retained row.
    #[test]
    fn the_torn_probe_agrees_with_the_fold_and_holds_no_rows() {
        let (st, _dir) = test_store("rv23-probe");
        for seq in 1..=50u64 {
            append_seq(&st, "w", seq);
        }
        let clean = st.torn_probe("w");
        assert!(clean.torn.is_none());
        assert_eq!(clean.first_seq, Some(1));
        assert!(clean.rows.is_empty(), "the probe holds no rows");
        assert_eq!(st.fold_workspace("w").rows.len(), 50, "the fold still does");
        append_seq(&st, "w", 60);
        let (probe, fold) = (st.torn_probe("w"), st.fold_workspace("w"));
        let (p, f) = (probe.torn.expect("gap"), fold.torn.expect("gap"));
        assert_eq!((p.at_line, p.missing_seqs), (f.at_line, f.missing_seqs));
        assert!(probe.rows.is_empty());
    }

    /// rv23 #3: and the health entry points use the probe, not the fold.
    #[test]
    fn the_health_tear_probes_do_not_fold_the_rows() {
        let src = include_str!("store.rs");
        for name in ["pub fn torn_tails_among", "pub fn any_torn_tail_among"] {
            let at = src.find(name).expect(name);
            let body = &src[at..at + src[at..].find("\n    }\n").expect("body end")];
            assert!(
                body.contains("torn_probe("),
                "{name} must use torn_probe: {body}"
            );
            assert!(
                !body.contains("fold_workspace("),
                "{name} folds the rows: {body}"
            );
        }
    }

    /// bd-9blj: a seq that moves BACKWARDS is a tear, not a negative gap.
    /// The gap arithmetic (`s - 1`, `s - p - 1`) underflowed u64 and panicked
    /// the whole `doorbell digest` on an empty/rotated journal — and because
    /// the panic left the exit code at 0, every exit-code smoke stayed green.
    #[test]
    fn seq_regression_is_a_tear_not_a_panic() {
        let (st, dir) = test_store("seqreg");
        append_seq(&st, "w", 1);
        append_seq(&st, "w", 2);
        append_seq(&st, "w", 3);
        append_seq(&st, "w", 0);
        let fold = st.fold_workspace("w");
        let torn = fold.torn.expect("a backwards seq must report a tear");
        assert!(
            torn.reason.contains("seq regression"),
            "reason must name the regression, got {:?}",
            torn.reason
        );
        assert_eq!(torn.missing_seqs, 0, "a regression is not a forward gap");
        assert_eq!(torn.missing_from, None);
        assert_eq!(torn.missing_to, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn torn_tail_stops_fold_loud() {
        let (st, dir) = test_store("torn");
        for seq in 1..=3u64 {
            append_seq(&st, "w", seq);
        }
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(st.journal_file("w"))
            .unwrap();
        writeln!(f, "{{\"v\": 1, \"seq\": 4, BROKEN").unwrap();
        drop(f);
        let fold = st.fold_workspace("w");
        assert_eq!(fold.rows.len(), 3, "fold stops at the tear");
        let torn = fold.torn.expect("tear detected");
        assert_eq!(torn.at_line, 4);
        let audit = std::fs::read_to_string(st.audit_file("w")).unwrap();
        assert!(audit.contains("journal_torn_tail"), "{audit}");
        assert!(
            st.any_torn_tail_among(&["w"]),
            "health probe sees the tear on a HOSTED workspace"
        );
        assert!(
            !st.any_torn_tail_among(&["other"]),
            "an unhosted torn workspace degraded the daemon"
        );
        let rows_before = std::fs::read_to_string(st.audit_file("w"))
            .unwrap()
            .lines()
            .filter(|l| l.contains("journal_torn_tail"))
            .count();
        for _ in 0..5 {
            let _ = st.fold_workspace("w");
            let _ = st.any_torn_tail_among(&["w"]);
        }
        let rows_after = std::fs::read_to_string(st.audit_file("w"))
            .unwrap()
            .lines()
            .filter(|l| l.contains("journal_torn_tail"))
            .count();
        assert_eq!(
            rows_before, rows_after,
            "six folds of an unchanged tear wrote {rows_before} -> {rows_after} LoudMiss rows: \
             a report that repeats unchanged is noise that trains a reader to skip the field"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The tear signal said ONE thing: torn. It never said how big, where, or
    /// how much history that cost — so the 16-seq hole in opencode and the
    /// 5,175-seq hole in chiebukuro read identically, and `/health` had one
    /// permanently red boolean with no way to triage it.
    #[test]
    fn a_seq_gap_reports_its_size_its_range_and_what_it_hid() {
        let (st, dir) = test_store("gap-detail");
        for seq in 1..=3u64 {
            append_seq(&st, "w", seq);
        }
        for seq in 20..=21u64 {
            append_seq(&st, "w", seq);
        }
        let fold = st.fold_workspace("w");
        let torn = fold.torn.expect("an unexplained gap is still a tear");
        assert_eq!(torn.missing_seqs, 16, "the size is the finding: {torn:?}");
        assert_eq!(torn.missing_from, Some(4));
        assert_eq!(torn.missing_to, Some(19));
        assert_eq!(
            torn.rows_withheld, 2,
            "the fold stops at the tear, so the 2 rows after it are unreachable — that \
             cost was invisible before: {torn:?}"
        );
        assert!(
            torn.reason.contains("16 seqs missing") && torn.reason.contains("no retention record"),
            "the reason must name the size and say nothing accounts for it: {}",
            torn.reason
        );
        let audit = std::fs::read_to_string(st.audit_file("w")).unwrap();
        assert!(
            audit.contains("\"missing_seqs\":16") && audit.contains("\"rows_withheld\":2"),
            "the report must carry the numbers, not just the word torn: {audit}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// And the other half: a drop the daemon RECORDED is not a tear. Retention
    /// removes rows on purpose; if the record cannot excuse the gap it made,
    /// then every workspace that rotates reports `journal_torn_tail` forever
    /// and the flag stops meaning anything. The fold must also keep going:
    /// stopping threw away the readable tail of the file.
    #[test]
    fn a_recorded_retention_drop_is_not_a_tear() {
        let (st, dir) = test_store("drop-explains");
        for seq in 1..=3u64 {
            append_seq(&st, "w", seq);
        }
        for seq in 20..=21u64 {
            append_seq(&st, "w", seq);
        }
        let _ = st.append_audit(
            "w",
            serde_json::json!({
                "kind": "journal_rotated",
                "dropped_lines": 16,
                "seq_from": 4,
                "seq_to": 19,
            }),
        );
        let fold = st.fold_workspace("w");
        assert!(
            fold.torn.is_none(),
            "a recorded retention drop is not a tear: {:?}",
            fold.torn
        );
        assert_eq!(
            fold.rows.len(),
            5,
            "the fold must carry on past a designed drop instead of throwing the tail away"
        );
        let _ = st.append_audit(
            "w",
            serde_json::json!({"kind": "journal_rotated", "dropped_lines": 2, "seq_from": 4, "seq_to": 5}),
        );
        assert!(
            st.retention_drops("w").iter().any(|d| d.explains(4, 19)),
            "the first, covering record still explains it"
        );
        assert!(
            !st.retention_drops("w").iter().any(|d| d.explains(4, 900)),
            "a short record must not excuse a longer gap"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn seq_gap_stops_fold_and_legacy_rows_tolerated() {
        let (st, dir) = test_store("gap");
        append_seq(&st, "w", 1);
        st.append_journal(
            "w",
            &serde_json::json!({"rt_kind": "Legacy"}),
            &serde_json::json!([]),
            serde_json::json!({"stage": "sweep"}),
            &[],
        )
        .unwrap();
        append_seq(&st, "w", 2);
        append_seq(&st, "w", 4);
        let fold = st.fold_workspace("w");
        assert_eq!(fold.rows.len(), 3, "rows before the gap fold");
        assert_eq!(fold.first_seq, Some(1));
        assert!(fold.torn.is_some(), "gap is loud");
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn mixed_v1_v2_folds_in_order() {
        let (st, dir) = test_store("mixv");
        use std::io::Write;
        let path = st.journal_file("w");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(f, "{{\"v\":1,\"workspace\":\"w\",\"msg\":{{\"rt_kind\":\"Legacy\"}},\"actions\":[],\"executed\":{{\"stage\":\"sweep\"}},\"pins\":[]}}").unwrap();
        drop(f);
        st.append_journal_seq(
            "w",
            &serde_json::json!({"rt_kind": "Sweep"}),
            &serde_json::json!([]),
            serde_json::json!({"stage": "sweep"}),
            &[],
            Some(1),
            Some("workspace:w"),
        )
        .unwrap();
        let fold = st.fold_workspace("w");
        assert!(fold.torn.is_none(), "mixed v1/v2 must not tear");
        assert_eq!(fold.rows.len(), 2);
        assert_eq!(FileStore::entry_version(&fold.rows[0]), 1);
        assert_eq!(FileStore::entry_version(&fold.rows[1]), 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
#[cfg(test)]
mod audit_append_tests {
    use super::*;

    /// bd-sfvq: an audit row must land WHOLE or not at all.
    ///
    /// The writer opened `O_APPEND` and then wrote the row with
    /// `writeln!(f, "{entry}")`, where `entry` is a `serde_json::Value`. A
    /// `Value`'s `Display` emits the document in fragments (brace, key, value,
    /// comma...), and `write_fmt` turns each fragment into its own `write(2)`.
    /// `O_APPEND` makes each of those small writes land at the current end, so
    /// two appenders interleave FRAGMENTS and produce a line that is neither
    /// row. Measured live on 2026-09-28: 513 such rows in one workspace's
    /// audit, each one a splice of two or three writers' bytes.
    ///
    /// The fix is to serialize to a buffer and hand the file ONE write, which
    /// `O_APPEND` makes atomic against other appenders. Threads stand in for
    /// processes here: each holds its own descriptor, which is the same race.
    /// The rows are fat (4 KiB) on purpose — a thin row fragments into a
    /// handful of writes and the race stops being observable, so a green test
    /// would prove nothing.
    #[test]
    fn concurrent_audit_appends_never_splice_a_row() {
        const WRITERS: usize = 8;
        const PER_WRITER: usize = 12;
        let dir = std::env::temp_dir().join(format!("dbrt-auditappend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FileStore::new(&dir);
        let payloads: Vec<Vec<serde_json::Value>> = (0..WRITERS)
            .map(|w| {
                (0..PER_WRITER)
                    .map(|i| {
                        serde_json::json!({
                            "kind": "probe",
                            "writer": w,
                            "seq": i,
                            "filler": "x".repeat(4096),
                        })
                    })
                    .collect()
            })
            .collect();
        let mut handles = Vec::new();
        let mut seen: std::collections::BTreeSet<(Option<u64>, Option<u64>)> =
            std::collections::BTreeSet::new();
        for (w, rows) in payloads.into_iter().enumerate() {
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                let store = FileStore::new(&dir);
                for row in rows {
                    store.append_audit("ws", row).expect("append");
                }
                w
            }));
        }
        for h in handles {
            h.join().expect("writer thread");
        }
        let body = std::fs::read_to_string(store.audit_file("ws")).expect("audit body");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(
            lines.len(),
            WRITERS * PER_WRITER,
            "every row is its own line: a short count means rows were lost"
        );
        for (n, line) in lines.iter().enumerate() {
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("row {n} is not one row ({e}): {line:.200}"));
            let obj = parsed.as_object().expect("an audit row is an object");
            assert_eq!(
                obj.len(),
                4,
                "row {n} carries exactly this row's fields, so no other writer's \
                 fragment rode in: {line:.200}"
            );
            let pair = (obj["writer"].as_u64(), obj["seq"].as_u64());
            assert!(
                pair.0.is_some() && pair.1.is_some(),
                "row {n} is identifiable: {line:.120}"
            );
            assert!(
                seen.insert(pair),
                "row {n} duplicates an earlier one, so a row was written twice: {line:.120}"
            );
        }
        assert_eq!(
            seen.len(),
            WRITERS * PER_WRITER,
            "every row that was written is in the file exactly once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod prune_tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    fn ws_file(dir: &Path, ws: &str) -> PathBuf {
        dir.join("journals")
            .join(format!("doorbell-journal-{ws}.jsonl"))
    }

    fn ws_gen_file(dir: &Path, ws: &str, generation: usize) -> PathBuf {
        dir.join("journals")
            .join(format!("doorbell-journal-{ws}.{generation}.jsonl"))
    }

    /// bd-oa4u: the name parser, on its own, because the DOT cases are the ones
    /// that would regress silently. Only a trailing run of digits is a generation:
    /// `flywheel-toron.dev` and `flywheel-torondev` are both real workspaces in this
    /// state directory, so an unconditional last-dot-strip would merge two distinct
    /// workspaces and hand a dead one's protection to a live one — the same class
    /// of error pointed the other way.
    #[test]
    fn a_journal_name_resolves_to_its_workspace_generation_or_not() {
        for (name, want) in [
            ("doorbell-journal-flywheel.jsonl", Some("flywheel")),
            ("doorbell-journal-flywheel.1.jsonl", Some("flywheel")),
            ("doorbell-journal-flywheel.4.jsonl", Some("flywheel")),
            (
                "doorbell-journal-flywheel-toron.dev.jsonl",
                Some("flywheel-toron.dev"),
            ),
            (
                "doorbell-journal-flywheel-toron.dev.2.jsonl",
                Some("flywheel-toron.dev"),
            ),
            ("doorbell-journal-flywheel.abc.jsonl", Some("flywheel.abc")),
            ("doorbell-journal-flywheel.1x.jsonl", Some("flywheel.1x")),
            ("doorbell-journal-.jsonl", None),
            ("doorbell-journal-flywheel..jsonl", None),
            ("flywheel.audit.jsonl", None),
            ("doorbell-journal-flywheel.jsonl.bak", None),
        ] {
            assert_eq!(journal_workspace(name), want, "for {name}");
        }
    }

    /// bd-3uqz item D: the `.unanswered` file is what gate P2b reads to decide
    /// whether a crew is INVISIBLE, and it had no test at all. The bead asked for a
    /// row-retention policy; the measurement says retention is already structural,
    /// and this is the fence that proves it rather than a comment that claims it.
    ///
    /// `Hear::heard` and the late-pubkey path both `unanswered.remove(pin)`, and
    /// `persist_hear` REWRITES the whole file from the live set on every sweep. So a
    /// row exists if and only if the pin is unanswered right now. An unanswered pin
    /// from three weeks ago is not "stale data needing a window" — if it were still
    /// unanswered it would be re-written every sweep, and if it is not in the file
    /// it is already answered. There is nothing for an age policy to reclaim, and
    /// building one would add a SECOND mechanism for a job the daemon already does
    /// correctly, in the one file whose loss disarms a gate.
    #[test]
    fn unanswered_retention_is_structural_a_rewrite_drops_the_answered_pins() {
        let dir = std::env::temp_dir().join(format!("unans-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = FileStore::new(&dir);

        st.save_unanswered(
            "w",
            &[
                "EmberOtter".into(),
                "TealMarlin".into(),
                "IvoryRidge".into(),
            ],
        );
        let mut round_trip = st.load_unanswered("w");
        round_trip.sort();
        assert_eq!(
            round_trip,
            vec!["EmberOtter", "IvoryRidge", "TealMarlin"],
            "a round trip must preserve every pin: this file IS the P2b signal"
        );

        st.save_unanswered("w", &["TealMarlin".into(), "IvoryRidge".into()]);
        let mut after = st.load_unanswered("w");
        after.sort();
        assert_eq!(
            after,
            vec!["IvoryRidge", "TealMarlin"],
            "a pin that stopped being unanswered must LEAVE, with no age policy involved"
        );

        st.save_unanswered("w", &[]);
        assert!(
            st.unanswered_file("w").exists(),
            "the file must EXIST even with zero pins: P2b reads it by path, and a \
             missing file is indistinguishable from one that was never written"
        );
        assert!(
            st.load_unanswered("w").is_empty(),
            "and must read as no pins rather than as a phantom row"
        );

        assert!(
            st.load_unanswered("never-seen").is_empty(),
            "an absent file is an empty signal, not an error"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-3uqz item E: `seq_holes` on its own, because every case here encodes a
    /// different real event and a percentage alone is easy to agree with by
    /// accident.
    fn row(seq: Option<u64>) -> String {
        serde_json::json!({ "v": 1, "msg": "m", "seq": seq }).to_string()
    }

    #[test]
    fn a_dense_journal_has_no_holes_and_says_zero_percent() {
        let lines: Vec<String> = (1..=100).map(|s| row(Some(s))).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let h = seq_holes(&refs);
        assert_eq!((h.rows, h.distinct, h.holes), (100, 100, 0), "{h:?}");
        assert_eq!(h.holes_pct(), Some(0.0));
        assert_eq!(h.duplicates, 0);
    }

    /// The measured flywheel-chiebukuro shape was 4939 rows across a 12901 span.
    /// A percentage is only meaningful if the ARITHMETIC is pinned, so this uses
    /// a small exact case and asserts the numbers, not just the shape.
    #[test]
    fn a_burned_range_is_counted_against_the_span() {
        let mut lines: Vec<String> = (1..=6).map(|s| row(Some(s))).collect();
        lines.extend((16..=20).map(|s| row(Some(s))));
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let h = seq_holes(&refs);
        assert_eq!(h.rows, 11, "{h:?}");
        assert_eq!(h.span(), 20);
        assert_eq!(h.holes, 9);
        assert_eq!(h.holes_pct(), Some(45.0));
    }

    /// A DESIGNED retention drop must not read as a burn. `rotate` discards a
    /// CONTIGUOUS range, so the oldest generation simply starts later and the span
    /// stays dense. If this reported holes, every rotated workspace would look like
    /// flywheel-chiebukuro and the field would be pure noise.
    #[test]
    fn a_contiguous_tail_drop_is_a_drop_not_a_hole() {
        let lines: Vec<String> = (1001..=1100).map(|s| row(Some(s))).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let h = seq_holes(&refs);
        assert_eq!(h.holes, 0, "a contiguous drop is not a hole: {h:?}");
        assert_eq!(h.holes_pct(), Some(0.0));
    }

    /// A replayed write and a burned number are DIFFERENT defects. Counting rows
    /// against a span lets a duplicate inflate the denominator and hide real
    /// holes, so distinct values are counted and the repeats are named.
    #[test]
    fn a_duplicated_seq_is_named_and_does_not_hide_holes() {
        let mut lines: Vec<String> = (1..=5).map(|s| row(Some(s))).collect();
        lines.push(row(Some(3)));
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let h = seq_holes(&refs);
        assert_eq!(h.rows, 6);
        assert_eq!(h.seq_rows, 6);
        assert_eq!(h.distinct, 5, "6 rows carry 5 distinct numbers");
        assert_eq!(h.duplicates, 1, "the repeat is named, not absorbed");
        assert_eq!(h.holes, 0, "a replay must not invent a hole");
    }

    /// Rows with no `seq` are excluded from BOTH sides. Counting them in the
    /// denominator would report a hole where the only fault is a missing field.
    #[test]
    fn rows_without_a_seq_do_not_appear_in_either_side_of_the_ratio() {
        let mut lines: Vec<String> = (1..=10).map(|s| row(Some(s))).collect();
        lines.push(row(None));
        lines.push(row(None));
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let h = seq_holes(&refs);
        assert_eq!(h.rows, 12, "both unsequenced rows are still rows");
        assert_eq!(h.seq_rows, 10);
        assert_eq!(h.span(), 10);
        assert_eq!(h.holes, 0);
    }

    /// A window with nothing sequenced is UNMEASURED, not healthy. Returning 0.0
    /// would put a clean bill of health on a journal the scan never read.
    #[test]
    fn an_unsequenced_window_reports_absent_rather_than_zero_percent() {
        let lines: Vec<String> = vec![row(None), row(None)];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let h = seq_holes(&refs);
        assert_eq!(h.holes_pct(), None, "absent, not 0.0: {h:?}");
        assert_eq!(h.span(), 0);
        assert_eq!(seq_holes(&[]).holes_pct(), None);
    }

    /// bd-oa4u: the age prune's LIVENESS GUARD does not see a generation file.
    ///
    /// The guard parses the workspace name with
    /// `strip_prefix("doorbell-journal-")` then `strip_suffix(".jsonl")`. For
    /// `doorbell-journal-flywheel.1.jsonl` that yields the name `flywheel.1`, not
    /// `flywheel`, so `live.contains("flywheel.1")` is false for a workspace that
    /// is hosted RIGHT NOW. A comment above the guard asserts the opposite —
    /// "A generation file is covered by the same workspace name" — and the code
    /// does not do what the comment says.
    ///
    /// The consequence is silent and it eats the thing retention exists to keep:
    /// the daemon passes 7 days in production, so any generation file older than
    /// a week is deleted even for a live crew. `rotate` later shifts `.1 -> .2`
    /// over a hole, which is exactly the shape that made seven workspaces read
    /// "torn" for days while the daemon believed it had kept its history.
    ///
    /// The sibling test above only ever wrote the ACTIVE file, so this
    /// intersection — hosted workspace, generation file, aged out — was never
    /// exercised. A fence in a comment is not a fence.
    #[test]
    fn a_hosted_workspaces_rotation_generations_are_never_age_pruned() {
        let dir = std::env::temp_dir().join(format!("prune-gen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("journals")).expect("dirs");
        let store = FileStore::new(&dir);
        let now = 2_000_000_000u64;
        const OLD: u64 = 30 * 24 * 60 * 60;

        for generation in 0..=super::RETENTION_GENS {
            let path = if generation == 0 {
                ws_file(&dir, "live")
            } else {
                ws_gen_file(&dir, "live", generation)
            };
            std::fs::write(&path, "row\n").expect("write");
            let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - OLD);
            std::fs::File::open(&path)
                .and_then(|f| f.set_modified(old))
                .unwrap_or_else(|e| panic!("age {}: {e}", path.display()));
        }
        std::fs::write(ws_gen_file(&dir, "gone", 1), "row\n").expect("write");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - OLD);
        std::fs::File::open(ws_gen_file(&dir, "gone", 1))
            .and_then(|f| f.set_modified(old))
            .expect("age gone");

        let live = BTreeSet::from(["live".to_string()]);
        let report = store.prune_unhosted_workspace_logs(&live, 7 * 24 * 60 * 60, now);

        for generation in 0..=super::RETENTION_GENS {
            let path = if generation == 0 {
                ws_file(&dir, "live")
            } else {
                ws_gen_file(&dir, "live", generation)
            };
            assert!(
                path.exists(),
                "generation {generation} of a HOSTED workspace was pruned: {report:?}"
            );
        }
        assert!(
            !ws_gen_file(&dir, "gone", 1).exists(),
            "the control must still prune: an unhosted workspace's generation is the thing \
             this policy exists to reclaim"
        );
        assert_eq!(report.journals_removed, 1, "only the control: {report:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-lorot: an unhosted, old journal goes; a hosted one and a young one
    /// stay. All three conditions in one fence, because the dangerous case is
    /// deleting a LIVE crew's wake record.
    #[test]
    fn prune_takes_unhosted_and_old_and_spares_the_rest() {
        let dir = std::env::temp_dir().join(format!("prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("journals")).expect("dirs");
        let store = FileStore::new(&dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        const OLD: u64 = 30 * 24 * 60 * 60;

        for ws in ["gone-old", "live-old", "gone-young"] {
            std::fs::write(ws_file(&dir, ws), "row\n").expect("write");
        }
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - OLD);
        std::fs::File::open(ws_file(&dir, "gone-old"))
            .and_then(|f| f.set_modified(old))
            .expect("age gone-old");
        std::fs::File::open(ws_file(&dir, "live-old"))
            .and_then(|f| f.set_modified(old))
            .expect("age live-old");

        let live: BTreeSet<String> = BTreeSet::from(["live-old".to_string()]);
        let report = store.prune_unhosted_workspace_logs(&live, 7 * 24 * 60 * 60, now);

        assert_eq!(
            report.journals_removed, 1,
            "exactly one should go: {report:?}"
        );
        assert!(
            !ws_file(&dir, "gone-old").exists(),
            "the unhosted old journal must be gone"
        );
        assert!(
            ws_file(&dir, "live-old").exists(),
            "a HOSTED workspace's journal must never be pruned — that is a live crew's wake record"
        );
        assert!(
            ws_file(&dir, "gone-young").exists(),
            "a young journal is a just-started workspace, not an abandoned one"
        );
        assert_eq!(
            report.skipped_young, 1,
            "the young one is reported, not silently kept"
        );
        assert_eq!(report.remove_failed, 0);
        assert!(report.bytes_freed > 0, "freed bytes are reported");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// gc/audit: an unhosted workspace's audit log is the biggest file in the
    /// flywheel state dir and nothing ever removed it (74 MB measured in
    /// `doorbell/`, 17 MB of it one long-dead workspace). Same two guards as
    /// the journals — unhosted AND old. The `.audit.loudmiss` tombstone stays
    /// on purpose: its own comment says a bounded store cannot hold dedup
    /// state for itself, so pruning it would re-report a tear.
    #[test]
    fn prune_takes_unhosted_audit_logs_and_keeps_the_loudmiss_tombstone() {
        let dir = std::env::temp_dir().join(format!("prune-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("doorbell")).expect("dirs");
        let store = FileStore::new(&dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        const OLD: u64 = 30 * 24 * 60 * 60;

        for ws in ["gone-audit", "live-audit", "young-audit"] {
            std::fs::write(store.audit_file(ws), "line\n").expect("write");
        }
        let loudmiss = store
            .audit_file("gone-audit")
            .with_file_name("gone-audit.audit.loudmiss");
        std::fs::write(&loudmiss, "fingerprint\n").expect("write loudmiss");

        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - OLD);
        for ws in ["gone-audit", "live-audit"] {
            std::fs::File::open(store.audit_file(ws))
                .and_then(|f| f.set_modified(old))
                .expect("age audit");
        }
        std::fs::File::open(&loudmiss)
            .and_then(|f| f.set_modified(old))
            .expect("age loudmiss");

        let live: BTreeSet<String> = BTreeSet::from(["live-audit".to_string()]);
        let report = store.prune_unhosted_workspace_logs(&live, 7 * 24 * 60 * 60, now);

        assert_eq!(
            report.audits_removed, 1,
            "only the unhosted old audit log: {report:?}"
        );
        assert!(
            !store.audit_file("gone-audit").exists(),
            "a dead workspace's audit log is the file this policy exists to reclaim"
        );
        assert!(
            store.audit_file("live-audit").exists(),
            "a HOSTED workspace's audit log is evidence, never a candidate"
        );
        assert!(
            store.audit_file("young-audit").exists(),
            "a young audit log belongs to a workspace that may still be live"
        );
        assert!(
            loudmiss.exists(),
            "the loudmiss tombstone is never pruned (it dedups tears across audit pruning)"
        );
        assert_eq!(
            report.skipped_young, 1,
            "the young one is reported, not silently kept"
        );
        assert!(report.bytes_freed > 0, "freed bytes are reported");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// gc/sidecars: a dead host's pid/gen/project records and its stale owner
    /// lease go; a live host's stay even when the files are old, because
    /// `.pid` is written once at spawn and never refreshed — age alone would
    /// delete a live idle host's identity.
    #[test]
    fn prune_takes_dead_host_sidecars_and_stale_leases_but_spares_live_ones() {
        let dir = std::env::temp_dir().join(format!("prune-sidecar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("doorbell")).expect("dirs");
        let store = FileStore::new(&dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        const OLD: u64 = 30 * 24 * 60 * 60;
        let me = std::process::id();
        let boot = crate::lease::boot_id();
        let my_start = crate::lease::process_start_unix(me).unwrap_or(now);
        let lease = |pid: u32, heartbeat: u64| {
            serde_json::json!({
                "pid": pid,
                "boot_id": boot,
                "host": "test",
                "started_unix": heartbeat,
                "heartbeat_unix": heartbeat,
                "process_start_unix": my_start,
            })
            .to_string()
        };

        let doorbell = dir.join("doorbell");
        let files: Vec<(std::path::PathBuf, String)> = vec![
            (doorbell.join("gone.pid"), "999999\n".into()),
            (doorbell.join("gone.gen"), "{}".into()),
            (doorbell.join("gone.project"), "p".into()),
            (doorbell.join("owner-gone.json"), lease(999999, now - OLD)),
            (
                doorbell.join("gone.state.json"),
                format!(
                    r#"{{"pid":999999,"project":"p","lease":{}}}"#,
                    lease(999999, now - OLD)
                ),
            ),
            (doorbell.join("live.pid"), format!("{me}\n")),
            (doorbell.join("live.gen"), "{}".into()),
            (doorbell.join("live.project"), "p".into()),
            (doorbell.join("owner-live.json"), lease(me, now)),
            (
                doorbell.join("live.state.json"),
                format!(r#"{{"pid":{me},"project":"p","lease":{}}}"#, lease(me, now)),
            ),
        ];
        for (path, body) in &files {
            std::fs::write(path, body).expect("write");
        }
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - OLD);
        for (path, _) in &files {
            std::fs::File::open(path)
                .and_then(|f| f.set_modified(old))
                .expect("age");
        }

        let report = store.prune_unhosted_workspace_logs(&BTreeSet::new(), 7 * 24 * 60 * 60, now);

        assert!(
            !doorbell.join("gone.pid").exists()
                && !doorbell.join("gone.gen").exists()
                && !doorbell.join("gone.project").exists(),
            "a dead host's records are garbage: {report:?}"
        );
        assert!(
            !doorbell.join("owner-gone.json").exists()
                && !doorbell.join("gone.state.json").exists(),
            "a stale lease and its state record are reclaimable, not an owner"
        );
        assert!(
            doorbell.join("live.pid").exists()
                && doorbell.join("live.gen").exists()
                && doorbell.join("live.project").exists(),
            "a live pid protects its records even when they are old"
        );
        assert!(
            doorbell.join("owner-live.json").exists() && doorbell.join("live.state.json").exists(),
            "a live lease and its state record are the deference record; never a candidate"
        );
        assert_eq!(
            report.sidecars_removed, 4,
            "pid+gen+project+state: {report:?}"
        );
        assert_eq!(report.leases_removed, 1, "only the stale lease: {report:?}");
        assert_eq!(report.audits_removed, 0, "no audit files in this fixture");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fence that matters most: pruning twice is idempotent, and a second
    /// pass over an already-clean directory does not error or under-report.
    #[test]
    fn pruning_is_idempotent_and_reports_cleanly_when_there_is_nothing_to_do() {
        let dir = std::env::temp_dir().join(format!("prune-idem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("journals")).expect("dirs");
        let store = FileStore::new(&dir);
        let now = 2_000_000_000u64;
        let live = BTreeSet::new();

        let first = store.prune_unhosted_workspace_logs(&live, 0, now);
        assert_eq!(first.journals_removed, 0, "empty dir: {first:?}");
        assert_eq!(first.remove_failed, 0);

        std::fs::write(ws_file(&dir, "a"), "x\n").expect("write");
        let a = store.prune_unhosted_workspace_logs(&live, 0, now);
        assert_eq!(a.journals_removed, 1);
        let b = store.prune_unhosted_workspace_logs(&live, 0, now);
        assert_eq!(
            b.journals_removed, 0,
            "second pass must find nothing: {b:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Non-journal files in the journals directory are never touched — the prune
    /// matches the exact `doorbell-journal-<ws>.jsonl` shape and ignores the
    /// rest, so it cannot delete something it does not understand.
    #[test]
    fn the_prune_only_touches_journal_files_it_recognises() {
        let dir = std::env::temp_dir().join(format!("prune-narrow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("journals")).expect("dirs");
        let store = FileStore::new(&dir);
        let now = 2_000_000_000u64;

        let bystander = dir.join("journals").join("notes.jsonl");
        std::fs::write(&bystander, "keep me\n").expect("write");
        std::fs::write(ws_file(&dir, "gone"), "x\n").expect("write");

        let report = store.prune_unhosted_workspace_logs(&BTreeSet::new(), 0, now);
        assert_eq!(report.journals_removed, 1);
        assert!(
            bystander.exists(),
            "a file the prune does not recognise must survive: it matches no journal shape"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// bd-lorot: the LIVENESS stamps obey the same two guards as the journals,
    /// and the hosted one is the one that must never be touched — a live
    /// workspace's heartbeat is how /health knows its bus is delivering.
    #[test]
    fn prune_takes_unhosted_stale_stamps_and_spares_a_live_heartbeat() {
        let dir = std::env::temp_dir().join(format!("stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("journals")).expect("dirs");
        std::fs::create_dir_all(dir.join("doorbell")).expect("dirs");
        let store = FileStore::new(&dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        let old_t = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(now.saturating_sub(30 * 24 * 60 * 60));

        for ws in ["dead", "live", "young"] {
            std::fs::write(dir.join("doorbell").join(format!("watch-{ws}.hb")), "x").expect("hb");
            std::fs::write(dir.join("doorbell").join(format!("watch-{ws}.event")), "y")
                .expect("ev");
        }
        for ws in ["dead", "live"] {
            for suffix in ["hb", "event"] {
                std::fs::File::open(dir.join("doorbell").join(format!("watch-{ws}.{suffix}")))
                    .and_then(|f| f.set_modified(old_t))
                    .expect("age stamp");
            }
        }
        let live = BTreeSet::from(["live".to_string()]);
        let report = store.prune_unhosted_workspace_logs(&live, 7 * 24 * 60 * 60, now);

        assert_eq!(
            report.stamps_removed, 2,
            "the dead workspace's .hb AND .event both go: {report:?}"
        );
        assert!(
            !dir.join("doorbell").join("watch-dead.hb").exists(),
            "an unhosted stale heartbeat must be removed — it vouches for a workspace nobody watches"
        );
        assert!(
            dir.join("doorbell").join("watch-live.hb").exists(),
            "a HOSTED workspace's heartbeat is how /health knows its bus delivers; never prune it"
        );
        assert!(
            dir.join("doorbell").join("watch-live.event").exists(),
            "and its .event survives on the same ground"
        );
        assert_eq!(
            report.stamps_removed, 2,
            "exactly the dead workspace's two files: the live pair is held by the hosted guard \
             ALONE, since both were aged past the threshold"
        );
        assert!(
            dir.join("doorbell").join("watch-young.hb").exists(),
            "a YOUNG unhosted stamp is a workspace that just started, not an abandoned one — \
             deleting it on the unhosted guard alone would kill a live crew's liveness signal \
             during its first week"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
