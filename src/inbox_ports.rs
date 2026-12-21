// governed-by: ADR-0041
//! The flywheel side of the Phase 3 inbox host: [`FlywheelPorts`] implements
//! [`crate::inbox_host::Ports`] over the live machinery. This is the only
//! place the wake path touches the store, hc and the filesystem.
//!
//! - observe: the spawn registry names the recipients; the in-process comms
//!   store answers `head` and `cursor`; the selected backend's `pane.list`
//!   gives the pane state and the `report_metadata` tokens the binding is
//!   verified against (hc today; other backends list but cannot stamp
//!   tokens yet, so their bindings stay unverified).
//! - ring: the closed [`crate::pane_write::PaneWrite::WakeLine`], by pane id.
//!   Nothing else can reach a pane from here.
//! - facts: `bind` and `deaf` facts append to
//!   `<state>/facts/<project-key>-inbox.jsonl`, keyed and idempotent.
//! - notify: a `notify@1` envelope appended to the supervisor's / captain's
//!   inbox under a synthetic, stable system producer (flywheel has no
//!   key of its own); the normal wake then rings that pane like any other.
//! - urgency: an unread urgent row (toron's `pending_urgent`, the rule of
//!   `toron next --peek --urgent`). A `steer@1` body whose `priority` is
//!   `urgent` is an urgent wake (interrupt, then the urgent line). Anything
//!   else, including a `notify@1` whose text says "urgent", is normal.
//!   The supervisor does not type that wake; appending is its job.

use crate::config::Config;
use crate::toron_inbox::{InboxPort, RemoteInbox};
use std::collections::BTreeMap;

/// The live inbox port: npub lookup, epoch claims and envelope appends,
/// all through toron serve.
pub struct FlywheelPorts {
    cfg: Config,
    project: String,
    store: Option<RemoteInbox>,
    npubs: BTreeMap<String, String>,
}

/// Which pane id arrive binds. Rex first: a set `REX_BLOCK` is the block
/// this process is typing in. An empty or whitespace value is the same as
/// unset, and only then does `HC_TERMINAL_ID` apply. Both empty means there
/// is no pane to push into.
pub fn arrive_pane_from_env<'a>(
    rex_block: Option<&'a str>,
    plane_pane: Option<&'a str>,
) -> Option<&'a str> {
    let rex = rex_block.map(str::trim).filter(|s| !s.is_empty());
    if rex.is_some() {
        return rex;
    }
    plane_pane.map(str::trim).filter(|s| !s.is_empty())
}

/// A rex block id. A background flywheel process often has no
/// `REX_SESSION` of its own (launchd, a respawn). The pane id is the fact that says which
/// typer to use, not the child's environment.
pub fn is_rex_block(pane_id: &str) -> bool {
    pane_id.starts_with("block:")
}

/// Pure: the system producer flywheel's notifications are sent as (a
/// stable 64-hex id per project; no key, `from` only has to equal it). The
/// hash seed is an identity: changing it would orphan stored epochs.
pub fn system_producer(project: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(
        format!("flywheel-doorbell:{project}").as_bytes(),
    ))
}

impl FlywheelPorts {
    pub fn new(cfg: &Config, project: &str) -> Self {
        Self {
            cfg: cfg.clone(),
            project: project.to_string(),
            store: None,
            npubs: BTreeMap::new(),
        }
    }

    pub(crate) fn store(&mut self) -> Option<&RemoteInbox> {
        let project = self.project.clone();
        Some(
            self.store
                .get_or_insert_with(|| crate::comms_send::store(&project)),
        )
    }

    pub(crate) fn npub_of(&mut self, pin: &str) -> Option<String> {
        if let Some(n) = self.npubs.get(pin) {
            return Some(n.clone());
        }
        let key = crate::project_dir_str(&self.cfg, &self.project).ok()?;
        let mail = crate::backend::mail_backend(&self.cfg).ok()?;
        let w = crate::backend::run_mail(mail.whois(&key, pin)).ok()?;
        if w.npub.is_empty() {
            return None;
        }
        self.npubs.insert(pin.to_string(), w.npub.clone());
        Some(w.npub)
    }

    /// Claim the next producer epoch for flywheel's system producer.
    /// Callers that append `steer@1` / `escalate@1` use it so the triple is
    /// fresh. Flag-off never reaches here: only the supervisor host calls it,
    /// and that host runs only while the comms flag is on.
    pub(crate) fn claim_producer_epoch(&mut self) -> Result<(String, u64), String> {
        let producer = system_producer(&self.project);
        let epoch = self.claim_epoch_as(&producer)?;
        Ok((producer, epoch))
    }

    /// Claim the next epoch for `producer` (a nested lead steers as its own
    /// lead context's key, rv23 #6).
    pub(crate) fn claim_epoch_as(&mut self, producer: &str) -> Result<u64, String> {
        let store = self.store().ok_or("no comms store")?.clone();
        let p2 = producer.to_string();
        crate::mail::block_on(async move {
            store
                .claim_epoch(&p2, &format!("flywheel:{}", std::process::id()))
                .await
                .map(|c| c.epoch)
                .map_err(|e| e.to_string())
        })
    }

    /// Append one already-validated envelope. The caller built it.
    pub(crate) fn append_env(
        &mut self,
        env: toron_core::envelope::Envelope,
    ) -> Result<u64, String> {
        let store = self.store().ok_or("no comms store")?.clone();
        crate::mail::block_on(async move {
            env.validate().map_err(|e| format!("{e:?}"))?;
            store
                .append_envelope(&env)
                .await
                .map(|a| a.offset)
                .map_err(|e| e.to_string())
        })
    }
}

/// The two levels the fold reads for one recipient: the newest offset of its
/// mail (the watermark) and the cursor `toron next` commits.
///
/// The cursor is keyed `(reader, stream)` with the stream being the reader's
/// OWN npub (`toron next` defaults to it; naming anyone else's is refused).
/// `INBOX_STREAM` is the log's name, not a cursor stream: reading the cursor
/// there never sees an ack, so the host would ring an agent that had already
/// read (found by the live fixture; pinned by
/// `the_cursor_the_host_reads_is_the_one_toron_next_commits`).
pub(crate) async fn head_and_cursor(store: &impl InboxPort, npub: &str) -> (u64, u64) {
    let head = store.head(npub).await.unwrap_or(0);
    let cursor = store.cursor(npub).await.unwrap_or(0);
    (head, cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrive_pane_prefers_rex_block_and_falls_back_when_it_is_empty() {
        assert_eq!(
            arrive_pane_from_env(Some("block:abc"), Some("w6:p1")),
            Some("block:abc")
        );
        assert_eq!(
            arrive_pane_from_env(Some("  "), Some("w6:p1")),
            Some("w6:p1")
        );
        assert_eq!(arrive_pane_from_env(None, Some("w6:p1")), Some("w6:p1"));
        assert_eq!(arrive_pane_from_env(Some(""), None), None);
        assert!(is_rex_block("block:abc"));
        assert!(!is_rex_block("w6:p1"));
    }
}
