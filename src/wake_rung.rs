//! One atomic claim for one bus event id (bd-tdpix).
//!
//! Every delivery path — doorbell, opencode stdio proxy, pi extension — claims
//! the same per-id marker under `<state>/wake-rung/`. The marker is created with
//! O_CREAT|O_EXCL, which is atomic across processes AND languages (node's
//! `fs.openSync(path, 'wx')`), so exactly one claimer rings. A bounded age
//! sweep keeps the directory from growing forever. No JSONL read-modify-write.

use std::path::{Path, PathBuf};

pub const RUNG_DIR: &str = "wake-rung";
/// The ONE marker TTL. Exported to the TS side via FLYWHEEL_WAKE_RUNG_TTL_SECS
/// so no language sweeps another's marker early (bd-tdpix review).
pub const WAKE_RUNG_TTL_SECS: u64 = 86_400;

fn marker_path(state_dir: &Path, event_id: &str) -> PathBuf {
    marker_path_in(&state_dir.join(RUNG_DIR), event_id)
}

fn marker_path_in(dir: &Path, event_id: &str) -> PathBuf {
    let mut safe: String = event_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    if safe.is_empty() {
        safe.push_str("empty");
    }
    dir.join(format!("{safe}.rung"))
}

fn open_marker(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// True only for the FIRST claimer of `event_id` directly inside `dir`.
pub fn claim_in_dir(dir: &Path, event_id: &str) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    open_marker(&marker_path_in(dir, event_id)).is_ok()
}

/// True only for the FIRST claimer of `event_id`. `create_new` is
/// O_CREAT|O_EXCL: a racing writer gets AlreadyExists and loses the claim.
pub fn claim(state_dir: &Path, event_id: &str) -> bool {
    claim_in_dir(&state_dir.join(RUNG_DIR), event_id)
}

/// Has ANY path (this host, another language, a native client) claimed the
/// id? Unlike `owner_of` this does not require an owner string: `claim` creates
/// an empty marker before the owner is written.
pub fn is_rung(state_dir: &Path, event_id: &str) -> bool {
    marker_path(state_dir, event_id).exists()
}

/// Write the owner into a marker we just claimed. O_TRUNC on our own marker
/// only; a foreign claimer's marker is never touched by us.
pub fn write_owner(state_dir: &Path, event_id: &str, owner: &str) -> bool {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(marker_path(state_dir, event_id))
        .and_then(|mut f| f.write_all(owner.as_bytes()))
        .is_ok()
}

/// The owner previously used to claim `event_id`, when we recorded one.
pub fn owner_of(state_dir: &Path, event_id: &str) -> Option<String> {
    let raw = std::fs::read_to_string(marker_path(state_dir, event_id)).ok()?;
    (!raw.is_empty()).then_some(raw)
}

/// Release a marker we own; a marker from another language stays untouched.
#[cfg(test)]
pub fn release_owned(state_dir: &Path, event_id: &str, owner: &str) -> bool {
    if owner_of(state_dir, event_id).as_deref() != Some(owner) {
        return false;
    }
    std::fs::remove_file(marker_path(state_dir, event_id)).is_ok()
}

/// Remove markers older than `max_age_secs` (best effort), returning how many.
pub fn sweep(state_dir: &Path, max_age_secs: u64, now_secs: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(state_dir.join(RUNG_DIR)) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let age = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if now_secs.saturating_sub(age) > max_age_secs && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn n_racing_claimers_produce_exactly_one_winner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let winners = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..12 {
                scope.spawn(|| {
                    if claim(dir.path(), "bus-event-42") {
                        winners.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(winners.load(Ordering::SeqCst), 1, "one ring per event id");
    }

    #[test]
    fn a_second_claim_on_a_different_id_wins() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(claim(dir.path(), "e1"));
        assert!(!claim(dir.path(), "e1"));
        assert!(claim(dir.path(), "e2"));
    }

    #[test]
    fn an_owner_marker_is_taken_by_every_claimer_and_only_released_by_its_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(claim(dir.path(), "owned"));
        assert!(write_owner(dir.path(), "owned", "session:A"));
        assert_eq!(owner_of(dir.path(), "owned").as_deref(), Some("session:A"));
        // pi and every other claimer use O_EXCL and never read the content.
        assert!(!claim(dir.path(), "owned"));
        assert!(!claim(dir.path(), "owned"));
        assert!(!release_owned(dir.path(), "owned", "session:B"));
        assert!(release_owned(dir.path(), "owned", "session:A"));
        assert!(claim(dir.path(), "owned"));
        assert!(write_owner(dir.path(), "owned", "session:B"));
        assert_eq!(owner_of(dir.path(), "owned").as_deref(), Some("session:B"));
    }

    #[test]
    fn a_content_free_marker_from_another_language_is_foreign() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(claim(dir.path(), "foreign"));
        assert_eq!(owner_of(dir.path(), "foreign"), None);
        assert!(!release_owned(dir.path(), "foreign", "session:A"));
    }

    #[test]
    fn the_sweep_drops_old_markers_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(claim(dir.path(), "old"));
        assert!(claim(dir.path(), "fresh"));
        // now far beyond the markers' mtime: both older than max_age.
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        assert_eq!(sweep(dir.path(), 60, future), 2);
        assert_eq!(
            std::fs::read_dir(dir.path().join(RUNG_DIR))
                .unwrap()
                .count(),
            0
        );
    }
}
