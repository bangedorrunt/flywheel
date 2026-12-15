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
//!   inbox under a synthetic, stable system producer (the doorbell has no
//!   key of its own); the normal wake then rings that pane like any other.
//! - urgency: an unread urgent row (toron's `pending_urgent`, the rule of
//!   `toron next --peek --urgent`). A `steer@1` body whose `priority` is
//!   `urgent` is an urgent wake (interrupt, then the urgent line). Anything
//!   else, including a `notify@1` whose text says "urgent", is normal.
//!   The supervisor does not type that wake; appending is its job.

use crate::config::Config;
use crate::toron_inbox::{InboxPort, RemoteInbox};
use std::collections::BTreeMap;
use toron_core::wake::Urgency;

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

/// A rex block id. The doorbell child often has no `REX_SESSION` of its
/// own (launchd, a respawn). The pane id is the fact that says which
/// typer to use, not the child's environment.
pub fn is_rex_block(pane_id: &str) -> bool {
    pane_id.starts_with("block:")
}

/// Pure: the system producer the doorbell's notifications are sent as (a
/// stable 64-hex id per project; no key, `from` only has to equal it).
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

    /// Claim the next producer epoch for the doorbell's system producer.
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
                .claim_epoch(&p2, &format!("doorbell:{}", std::process::id()))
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

/// What a ring did. `NoDoor` is the honest "nothing was typed": the harness
/// has no injection door (bd-harness-caps-6r1x), so the caller takes the
/// fallback instead of counting a wake that never happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RingDone {
    Typed,
    NoDoor(crate::harness_caps::NoDoor),
    /// The pane is not ours to type into right now (operator text in the box,
    /// or a box we could not read). The wake stays queued for the next idle
    /// edge — bd-0uzrq.3.
    Deferred(&'static str),
}

/// Type the wake for `wm`.
///
/// The fold always names the normal wake line; this checks that and then
/// types from `urgency`, which the caller took from the unread mail
/// ([`urgency_of_unread`]). Urgent is the urgent line. `route` decides whether
/// there is a door at all: [`crate::harness_caps::WakeRoute::Inject`] carries
/// the Interrupt choice (a hook-capable pane passes `interrupt = false`: the
/// ring stays, the next tool call is the hook's job), and a no-door route types
/// nothing. Normal is the normal line only. One call is one wake.
#[allow(clippy::too_many_arguments)]
pub(crate) fn ring_wake(
    typer: &dyn crate::pane_write::PaneTyper,
    pane_id: &str,
    wm: u64,
    project: &str,
    pin: &str,
    line: &str,
    urgency: Urgency,
    route: crate::harness_caps::WakeRoute,
    input: crate::pane_screen::InputLine,
    status: toron_plane::guard::ProgramStatus,
) -> Result<RingDone, String> {
    use crate::harness_caps::WakeRoute;
    use crate::pane_write::{PaneWrite, Urgency as U, Wm};
    // brief AmberGorge-1796300926658012: the fold names the reader's exact
    // pull command. The pane gets this same text, never the bare canonical
    // line — a bare "toron next" guesses the project and strands a crew
    // whose repo differs from its project.
    let normal = crate::pane_write::wake_line_for(Wm(wm), U::Normal, project, pin, "");
    if normal != line {
        return Err("fold line differs from the pane sink's wake line".into());
    }
    let is_api = matches!(route, WakeRoute::Api { .. });
    let interrupt = match &route {
        WakeRoute::Inject { interrupt } => *interrupt,
        WakeRoute::NoDoor(no_door) => return Ok(RingDone::NoDoor(*no_door)),
        WakeRoute::Api { .. } => false,
    };
    let input_box = crate::pane_screen::input_box(input);
    // The pane-typing fallback. An API wake skips the operator-text guard; an
    // Inject wake honours it. Both share this one closure (bd-f888z).
    let inject = || -> anyhow::Result<()> {
        if let Some(reason) = crate::pane_write::refusal(status, input_box) {
            anyhow::bail!("guarded send refused: {reason:?}");
        }
        match urgency {
            Urgency::Urgent => {
                if interrupt {
                    crate::pane_write::write(typer, pane_id, &PaneWrite::Interrupt)?;
                }
                crate::pane_write::write_guarded(
                    typer,
                    pane_id,
                    &PaneWrite::WakeLine {
                        wm: Wm(wm),
                        urgency: U::Urgent,
                        project: project.to_string(),
                        pin: pin.to_string(),
                    },
                    status,
                    input_box,
                )?;
            }
            Urgency::Normal => {
                crate::pane_write::write_guarded(
                    typer,
                    pane_id,
                    &PaneWrite::WakeLine {
                        wm: Wm(wm),
                        urgency: U::Normal,
                        project: project.to_string(),
                        pin: pin.to_string(),
                    },
                    status,
                    input_box,
                )?;
            }
        }
        Ok(())
    };
    if is_api {
        let seed = format!("wm-{wm:x}");
        let taken = crate::harness_api::dispatch(
            &route,
            line,
            &seed,
            pane_id,
            urgency == Urgency::Urgent,
            inject,
        )
        .map_err(|e| e.to_string())?;
        let carried = match taken {
            crate::harness_api::RouteTaken::Api => Some("api"),
            crate::harness_api::RouteTaken::Inject => Some("inject"),
            _ => None,
        };
        if carried.is_some() {
            crate::wake_measure::ring(
                crate::wake_measure::INBOX_HOST,
                project,
                pin,
                &seed,
                carried,
                None,
            );
        }
        return Ok(match taken {
            crate::harness_api::RouteTaken::Api | crate::harness_api::RouteTaken::Inject => {
                RingDone::Typed
            }
            crate::harness_api::RouteTaken::Deferred => {
                RingDone::Deferred("api wake did not start a turn")
            }
            crate::harness_api::RouteTaken::NoDoor => RingDone::Deferred("api wake had no door"),
        });
    }
    if let Some(reason) = crate::pane_write::refusal(status, input_box) {
        use toron_plane::guard::RefuseReason;
        let why = match reason {
            RefuseReason::OperatorTyping => {
                "operator text in the input line; the wake stays queued for the next idle edge"
            }
            RefuseReason::BoxUnknown => {
                "input box unreadable; the wake stays queued for the next idle edge"
            }
            RefuseReason::Busy => "pane is busy; the wake stays queued for the next idle edge",
            RefuseReason::StatusUnknown => {
                "pane status unknown; the wake stays queued for the next idle edge"
            }
        };
        return Ok(RingDone::Deferred(why));
    }
    inject().map_err(|e| e.to_string())?;
    crate::wake_measure::ring(
        crate::wake_measure::INBOX_HOST,
        project,
        pin,
        &format!("wm-{wm:x}"),
        Some("inject"),
        None,
    );
    Ok(RingDone::Typed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pane that records every write.
    #[derive(Default)]
    struct Rec(std::sync::Mutex<Vec<String>>);

    impl crate::pane_write::PaneTyper for Rec {
        fn prompt(&self, target: &str, line: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(format!("{target} line {line}"));
            Ok(())
        }
        fn keys(&self, target: &str, keys: &[&str]) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .push(format!("{target} keys {}", keys.join("+")));
            Ok(())
        }
        fn close(&self, target: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(format!("{target} close"));
            Ok(())
        }
    }

    fn fold_line(wm: u64) -> String {
        crate::pane_write::wake_line_for(
            crate::pane_write::Wm(wm),
            crate::pane_write::Urgency::Normal,
            "",
            "",
            "",
        )
    }

    /// bd-0uzrq.3: the operator supervises through these panes. A box holding
    /// their half-typed line defers the wake — nothing is typed, and the caller
    /// takes it as "not rung" so the next idle edge re-rings.
    #[test]
    fn pane_screen_defers_a_typed_box_and_types_nothing() {
        let pane = Rec::default();
        let done = ring_wake(
            &pane,
            "w1:a",
            9,
            "",
            "",
            &fold_line(9),
            Urgency::Normal,
            crate::harness_caps::WakeRoute::Inject { interrupt: false },
            crate::pane_screen::InputLine::OperatorText,
            toron_plane::guard::ProgramStatus::Idle,
        )
        .expect("a deferral is not an error");
        assert!(
            matches!(done, RingDone::Deferred(why) if why.contains("operator text")),
            "expected a deferral, got {done:?}"
        );
        assert!(
            pane.0.lock().unwrap().is_empty(),
            "a deferred wake types nothing"
        );
    }

    /// bd-s3-fallback-no-ring-nelgv (gate #5 pi leg): a pane whose status
    /// never leaves Unknown (pi emits no idle record) still gets its
    /// fallback wake typed when the input box is readable and empty —
    /// the box, not the status, is the operator-text guard.
    #[test]
    fn ring_wake_types_an_unknown_status_pane_with_an_empty_box() {
        use crate::pane_write::{Urgency as U, Wm};
        let pane = Rec::default();
        let fold = crate::pane_write::wake_line_for(Wm(11), U::Normal, "toron", "LagunaMar", "");
        let done = ring_wake(
            &pane,
            "w1:a",
            11,
            "toron",
            "LagunaMar",
            &fold,
            Urgency::Normal,
            crate::harness_caps::WakeRoute::Inject { interrupt: false },
            crate::pane_screen::InputLine::Empty,
            toron_plane::guard::ProgramStatus::Unknown,
        )
        .expect("an unknown-status ring is not an error");
        assert!(matches!(done, RingDone::Typed), "got {done:?}");
        let writes = pane.0.lock().unwrap().clone();
        assert!(
            writes
                .iter()
                .any(|w| w.contains("toron next --project toron --as LagunaMar")),
            "the typed text names the exact pull command: {writes:?}"
        );
    }

    /// brief AmberGorge-1796300926658012: the pane gets the qualified fold,
    /// never the bare canonical line. A bare "toron next" guesses the project.
    #[test]
    fn ring_wake_types_the_qualified_fold() {
        use crate::pane_write::{Urgency as U, Wm};
        let pane = Rec::default();
        let fold = crate::pane_write::wake_line_for(Wm(11), U::Normal, "toron", "LagunaMar", "");
        let done = ring_wake(
            &pane,
            "w1:a",
            11,
            "toron",
            "LagunaMar",
            &fold,
            Urgency::Normal,
            crate::harness_caps::WakeRoute::Inject { interrupt: false },
            crate::pane_screen::InputLine::Empty,
            toron_plane::guard::ProgramStatus::Idle,
        )
        .expect("a qualified fold rings");
        assert!(matches!(done, RingDone::Typed), "got {done:?}");
        let writes = pane.0.lock().unwrap().clone();
        assert!(
            writes
                .iter()
                .any(|w| w.contains("toron next --project toron --as LagunaMar")),
            "the typed text names the exact pull command: {writes:?}"
        );
    }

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
