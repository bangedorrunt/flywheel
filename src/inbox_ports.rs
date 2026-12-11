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

use crate::backend::MultiplexerBackend;
use crate::config::{self, Config};
use crate::hc::{AgentStatus, Client};
use crate::inbox_host::{Bind, Observation, Ports, Seen};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use toron_core::inbox::InboxStore;
use toron_core::inbox_program::DeafCause;
use toron_core::wake::{PaneState, Urgency};
use toron_plane::backend::types::{TOKEN_NPUB, TOKEN_PIN};

/// How a verified binding is named in the `bind` fact.
pub const VERIFIED_BY: &str = "report_metadata";

pub struct FlywheelPorts {
    cfg: Config,
    project: String,
    workspace: String,
    store: Option<InboxStore>,
    npubs: BTreeMap<String, String>,
    plane_was_down: bool,
    facts_seen: BTreeSet<String>,
    warned_store: bool,
    /// Unread urgency from the last `observe`, keyed by npub. `ring` reads it.
    urgencies: BTreeMap<String, Urgency>,
    /// The reader cursor read by the same `observe` that judged unread mail;
    /// `deaf_step` uses it so the ring and the deaf key share one read.
    cursors: BTreeMap<String, u64>,
    /// ADR-0041/bd-4xthm: a pin's wake baseline (the tip at first sight), so a
    /// fresh pin or a restart never replays pre-registration backlog.
    baselines: BTreeMap<String, u64>,
    baselines_dirty: bool,
}

/// Pure: hc's word to the wake rule's pane state.
pub fn pane_state(s: AgentStatus) -> PaneState {
    match s {
        AgentStatus::Idle => PaneState::Idle,
        AgentStatus::Done => PaneState::Done,
        AgentStatus::Working => PaneState::Working,
        AgentStatus::Blocked => PaneState::Blocked,
        AgentStatus::Unknown => PaneState::Unknown,
    }
}

/// Pure: the binding for `pin`/`npub` from a pane's stamped tokens. Verified
/// only when BOTH the pin and the npub the spawn stamped match; a missing or
/// different stamp is an unverified binding (escalated, never rung).
pub fn verify_tokens(
    tokens: &serde_json::Map<String, Value>,
    pin: &str,
    npub: &str,
    pane_id: &str,
    session: &str,
) -> Bind {
    let get = |k: &str| tokens.get(k).and_then(Value::as_str).unwrap_or("");
    Bind {
        pane_id: pane_id.to_string(),
        plane_session: session.to_string(),
        verified: get(TOKEN_PIN) == pin && get(TOKEN_NPUB) == npub && !npub.is_empty(),
        verified_by: VERIFIED_BY.to_string(),
    }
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

/// Two capitalised words, letters only. A block label with that shape is
/// another pin, so it must not be rung for this one. `shell` and a
/// kebab-case label are not pins.
fn looks_like_pin(label: &str) -> bool {
    let mut chars = label.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    let mut caps = 1u32;
    let mut prev_cap = true;
    for c in chars {
        if !c.is_ascii_alphabetic() {
            return false;
        }
        if c.is_ascii_uppercase() {
            if prev_cap {
                return false;
            }
            caps += 1;
            prev_cap = true;
        } else {
            prev_cap = false;
        }
    }
    caps == 2 && !prev_cap
}

/// Pure: the binding for `pin`/`npub` from a rex block. A rex block carries
/// no stamped tokens, so the binding is three visible facts: the block
/// label is the pin (set by spawn/rename, the only trusted writer), the
/// block lives in the host's session, and the npub is the directory's
/// answer for the pin. `session_id` is the rex session id, never a label:
/// labels collide across sessions, ids do not. Provenance reads
/// `rex-label`, never `report_metadata`.
pub fn verify_rex_binding(
    pane: &crate::hc::PaneInfo,
    session_id: &str,
    pin: &str,
    npub: &str,
) -> Bind {
    Bind {
        pane_id: pane.pane_id.clone(),
        plane_session: pane.workspace_id.clone(),
        verified: pane.label.as_deref() == Some(pin)
            && pane.workspace_id == session_id
            && !npub.is_empty(),
        verified_by: "rex-label".to_string(),
    }
}

/// Registry-bound operator block. Arrive wrote this pane id from
/// `REX_BLOCK`. The block label is whatever Rex named the terminal
/// (`shell`), not the pin, and the session is the operator's session, not
/// the project workspace label. A label that is a *different* pin stays
/// unverified: that block belongs to someone else.
pub fn verify_rex_block(pane: &crate::hc::PaneInfo, pin: &str, npub: &str) -> Bind {
    let other_pin = pane
        .label
        .as_deref()
        .is_some_and(|label| label != pin && looks_like_pin(label));
    Bind {
        pane_id: pane.pane_id.clone(),
        plane_session: pane.workspace_id.clone(),
        verified: is_rex_block(&pane.pane_id) && !npub.is_empty() && !pin.is_empty() && !other_pin,
        verified_by: "rex-block".to_string(),
    }
}

/// Pure: the system producer the doorbell's notifications are sent as (a
/// stable 64-hex id per project; no key, `from` only has to equal it).
pub fn system_producer(project: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(
        format!("flywheel-doorbell:{project}").as_bytes(),
    ))
}

/// Pure: the notice text for a deaf recipient.
pub fn deaf_text(pin: &str, wm: u64, cause: DeafCause) -> String {
    let why = match cause {
        DeafCause::NoAnswer => "was rung the whole budget and never ran `toron next`",
        DeafCause::Unbound => "has mail but no verified pane binding",
    };
    let _ = wm; // machine id stays typed data, never in wake prose (bd-tdpix)
    format!(
        "{} No response from {}: {why}. Check its pane; the message stays in its inbox.",
        doorbell_core::agent_text::WAKE_PREFIX,
        crate::redact::present(pin),
    )
}

/// One deaf episode's escalation decision: self-directed facts never mail,
/// and the key is the reader's committed cursor, so a head rise from the
/// escalation itself does not open a new episode.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeafStep {
    Escalate(String),
    SelfOnly(String),
    Already(String),
}

fn cause_tag(cause: DeafCause) -> &'static str {
    match cause {
        DeafCause::NoAnswer => "no_answer",
        DeafCause::Unbound => "unbound",
    }
}

pub(crate) fn deaf_step(
    role: &str,
    npub: &str,
    who: &str,
    role_pin: Option<&str>,
    cause: DeafCause,
    cursor: u64,
    seen: &std::collections::BTreeSet<String>,
) -> DeafStep {
    let key = format!("deaf-{role}:{npub}:{}:{cursor}", cause_tag(cause));
    if seen.contains(&key) {
        return DeafStep::Already(key);
    }
    if role_pin == Some(who) {
        return DeafStep::SelfOnly(key);
    }
    DeafStep::Escalate(key)
}

impl FlywheelPorts {
    pub fn new(cfg: &Config, project: &str, workspace: &str) -> Self {
        let mut p = Self {
            cfg: cfg.clone(),
            project: project.to_string(),
            workspace: workspace.to_string(),
            store: None,
            npubs: BTreeMap::new(),
            plane_was_down: false,
            facts_seen: BTreeSet::new(),
            warned_store: false,
            urgencies: BTreeMap::new(),
            cursors: BTreeMap::new(),
            baselines: BTreeMap::new(),
            baselines_dirty: false,
        };
        p.load_facts();
        p.load_baselines();
        p
    }

    fn facts_path(&self) -> std::path::PathBuf {
        config::state_dir().join("facts").join(format!(
            "{}-inbox.jsonl",
            crate::state::state_key(&self.project)
        ))
    }

    fn budget_path(&self) -> std::path::PathBuf {
        config::state_dir().join("inbox").join(format!(
            "{}-{}-ring-budget.json",
            crate::state::state_key(&self.project),
            crate::state::state_key(&self.workspace)
        ))
    }

    fn baseline_path(&self) -> std::path::PathBuf {
        config::state_dir().join("inbox").join(format!(
            "{}-{}-wake-baseline.json",
            crate::state::state_key(&self.project),
            crate::state::state_key(&self.workspace)
        ))
    }

    fn load_baselines(&mut self) {
        if let Ok(raw) = std::fs::read_to_string(self.baseline_path())
            && let Ok(map) = serde_json::from_str::<BTreeMap<String, u64>>(&raw)
        {
            self.baselines = map;
        }
    }

    fn save_baselines(&mut self) {
        if !self.baselines_dirty {
            return;
        }
        let path = self.baseline_path();
        if let Some(dir) = path.parent()
            && crate::private_fs::create_private_dir_all(dir).is_err()
        {
            return;
        }
        if crate::private_fs::write_private_atomic(
            &path,
            &serde_json::to_vec(&self.baselines).unwrap_or_default(),
        )
        .is_ok()
        {
            self.baselines_dirty = false;
        }
    }

    fn load_facts(&mut self) {
        if let Ok(s) = std::fs::read_to_string(self.facts_path()) {
            for l in s.lines() {
                if let Ok(v) = serde_json::from_str::<Value>(l)
                    && let Some(k) = v.get("key").and_then(Value::as_str)
                {
                    self.facts_seen.insert(k.to_string());
                }
            }
        }
    }

    pub(crate) fn store(&mut self) -> Option<&InboxStore> {
        if self.store.is_none() {
            match crate::comms_send::store() {
                Ok(s) => self.store = Some(s),
                Err(e) => {
                    if !self.warned_store {
                        self.warned_store = true;
                        eprintln!("flywheel inbox: no in-process comms store ({e:#}); not ringing");
                    }
                }
            }
        }
        self.store.as_ref()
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

    fn client(&self) -> Option<Client> {
        Client::connect(Some(&self.cfg.socket_path())).ok()
    }

    /// bd-0uzrq.3: the input line this pane is showing, read through the ONE
    /// read port so hc and rex answer the same question. An unreadable pane is
    /// a refusal ("deferred"), never a type.
    fn pane_input_line(
        &self,
        pane_id: &str,
        harness: &str,
    ) -> Result<crate::pane_screen::InputLine, String> {
        if !is_rex_block(pane_id) {
            let client = self.client().ok_or("hc unreachable")?;
            return crate::pane_read::gate(
                &crate::pane_read::HcReader(&client),
                harness,
                pane_id,
                &self.project,
                None,
            );
        }
        let backend = crate::backend::multiplexer_backend(&self.cfg).map_err(|e| e.to_string())?;
        crate::pane_read::gate(
            &crate::pane_read::PlaneReader(&*backend),
            harness,
            pane_id,
            &self.project,
            None,
        )
    }

    /// The pane's program status for the guard. Unknown on any read failure
    /// (fails closed).
    fn program_status(&self, pane_id: &str) -> toron_plane::guard::ProgramStatus {
        let panes = if !is_rex_block(pane_id) {
            self.client()
                .and_then(|c| c.pane_list().ok())
                .unwrap_or_default()
        } else {
            crate::backend::multiplexer_backend(&self.cfg)
                .ok()
                .and_then(|b| b.pane_list(None).ok())
                .unwrap_or_default()
        };
        panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .map_or(toron_plane::guard::ProgramStatus::Unknown, |p| {
                toron_plane::guard::ProgramStatus::from(p.agent_status)
            })
    }

    /// Pure: project a backend agent row onto the pane shape the wake rule
    /// folds. `agent_list` (unlike `pane_list`) classifies status through
    /// block records plus the process fallback; rex rows carry no stamped
    /// tokens, so verification downstream takes the label path by
    /// construction. Label prefers the agent name, falling back to display.
    fn agent_to_pane(a: &crate::hc::AgentInfo) -> crate::hc::PaneInfo {
        crate::hc::PaneInfo {
            pane_id: a.pane_id.clone(),
            terminal_id: a.terminal_id.clone(),
            workspace_id: a.workspace_id.clone(),
            tab_id: a.tab_id.clone(),
            focused: a.focused,
            agent_status: a.agent_status,
            revision: a.revision,
            title: a.terminal_title.clone(),
            cwd: a.cwd.clone(),
            agent: a.agent.clone(),
            agent_session: None,
            display_agent: a.display_agent.clone(),
            foreground_cwd: a.foreground_cwd.clone(),
            label: a.name.clone().or_else(|| a.display_agent.clone()),
            scroll: None,
            state_labels: a.state_labels.clone(),
            terminal_title: a.terminal_title.clone(),
            terminal_title_stripped: None,
            tokens: serde_json::Map::new(),
        }
    }

    /// The host's session id on a non-hc backend (label→id; empty when
    /// unresolvable, which verifies nothing). Labels collide across
    /// sessions, ids do not.
    fn host_session_for(backend: &dyn MultiplexerBackend, workspace: &str) -> String {
        backend
            .workspace_list()
            .ok()
            .and_then(|ws| {
                ws.iter()
                    .find_map(|w| session_id_for(&w.label, &w.workspace_id, workspace))
            })
            .unwrap_or_default()
    }

    /// Pure: pane state + binding for one registry entry given a listing.
    /// Found → the pane's status with its token binding; missing with the
    /// backend up → Gone; missing with it down → Unknown (never a false
    /// Gone when the backend itself is unreachable).
    fn pane_observation(
        panes: &[crate::hc::PaneInfo],
        pane_id: &str,
        up: bool,
        pin: &str,
        npub: &str,
        backend_name: &str,
        host_session: &str,
    ) -> (PaneState, Option<Bind>) {
        match panes.iter().find(|p| p.pane_id == pane_id) {
            Some(p) => {
                let bind = if backend_name != "hc" && !p.tokens.contains_key(TOKEN_PIN) {
                    let by_label = verify_rex_binding(p, host_session, pin, npub);
                    // A bound block outside this host's session is still the
                    // captain's pane: the block id is the fact, and the plane
                    // resolves it across sessions (bd-cf5kb).
                    if by_label.verified {
                        by_label
                    } else if is_rex_block(&p.pane_id) {
                        verify_rex_block(p, pin, npub)
                    } else {
                        by_label
                    }
                } else {
                    verify_tokens(&p.tokens, pin, npub, &p.pane_id, &p.workspace_id)
                };
                (pane_state(p.agent_status), Some(bind))
            }
            None if up => (PaneState::Gone, None),
            None => (PaneState::Unknown, None),
        }
    }

    fn pin_of_npub(&self, npub: &str) -> String {
        self.npubs
            .iter()
            .find(|(_, n)| n.as_str() == npub)
            .map(|(p, _)| p.clone())
            .unwrap_or_default()
    }

    /// The pin to notify for a role: a bound role, else the captain alias.
    fn role_pin(&self, roles: &[&str]) -> Option<String> {
        let binds = crate::state::load_role_binds(&self.project).unwrap_or_default();
        for r in roles {
            if let Some(p) = binds.get(*r) {
                return Some(p.clone());
            }
        }
        crate::state::load_captain_alias(&self.project)
    }

    fn notify_pin(&mut self, pin: &str, text: String, key: &str) -> Result<(), String> {
        self.append_notify(pin, text, key, 0).map(|_| ())
    }

    /// Append one `escalate@1` to `pin` as the system producer: `reason` is
    /// the notice, `key` the evidence that names it.
    fn escalate_pin(&mut self, pin: &str, reason: &str, key: &str) -> Result<(), String> {
        let to = self
            .npub_of(pin)
            .ok_or_else(|| format!("no npub for {pin}"))?;
        let (producer, epoch) = self.claim_producer_epoch()?;
        let env = crate::supervisor_host::escalate_envelope(
            &self.project,
            &producer,
            epoch,
            &to,
            reason,
            &[key.to_string()],
        )?;
        self.append_env(env).map(|_| ())
    }

    /// Append one `notify@1` to `pin`'s inbox as the system producer; returns
    /// the log offset. `generation` is the envelope's (a steer carries the
    /// child's incarnation).
    pub(crate) fn append_notify(
        &mut self,
        pin: &str,
        text: String,
        key: &str,
        generation: u64,
    ) -> Result<u64, String> {
        let to = self
            .npub_of(pin)
            .ok_or_else(|| format!("no npub for {pin}"))?;
        let producer = system_producer(&self.project);
        let store = self.store().ok_or("no comms store")?.clone();
        let (project, key) = (self.project.clone(), key.to_string());
        crate::mail::block_on(async move {
            use toron_core::contracts::notify_v1::NotifyV1;
            use toron_core::envelope::{
                Class, ContextId, ContractId, ENVELOPE_V, Envelope, MsgId, Recipient,
            };
            let claim = store
                .claim_epoch(&producer, &format!("doorbell:{}", std::process::id()))
                .await
                .map_err(|e| e.to_string())?;
            let env = Envelope {
                v: ENVELOPE_V,
                msg: MsgId {
                    producer: producer.clone(),
                    epoch: claim.epoch,
                    seq: 0,
                },
                from: producer,
                to: Recipient::Npub(to),
                class: Class::Notify,
                contract: ContractId::new("notify", 1),
                context: ContextId(format!("{project}:{key}")),
                task: None,
                generation: u32::try_from(generation).unwrap_or(u32::MAX),
                causation: None,
                deadline_ts_us: None,
                lease_ms: None,
                body: serde_json::to_value(NotifyV1 { text }).map_err(|e| e.to_string())?,
            };
            env.validate().map_err(|e| format!("{e:?}"))?;
            store
                .append_envelope(&env)
                .await
                .map(|a| a.offset)
                .map_err(|e| e.to_string())
        })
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
pub(crate) async fn head_and_cursor(store: &InboxStore, npub: &str) -> (u64, u64) {
    let head = store.head(npub).await.unwrap_or(0);
    let cursor = store.cursor(npub, npub).await.unwrap_or(0);
    (head, cursor)
}

/// ADR-0041/bd-4xthm: the cursor the wake fold reads. The reader's real cursor
/// wins when it is ahead of the persisted first-sight baseline; at first sight
/// the baseline is the current head, so backlog that predates the wake host is
/// never replayed. One door, one watermark per pin.
pub(crate) fn effective_cursor(store_cursor: u64, head: u64, baseline: Option<u64>) -> u64 {
    store_cursor.max(baseline.unwrap_or(head))
}

/// The urgency `observe` hands `ring`, and whether it read the store for it.
///
/// `Urgent` while `npub` has an unread urgent row: toron's `pending_urgent`,
/// the same rule as `toron next --peek --urgent`. An unread urgent steer stays
/// urgent when newer normal mail lands behind it, and a read one no longer
/// counts. Nothing unread (`head <= cursor`) is no read. A failed read is
/// normal: a missing read must not invent an urgent wake.
pub(crate) async fn urgency_of_unread(
    store: &InboxStore,
    npub: &str,
    head: u64,
    cursor: u64,
) -> (Urgency, bool) {
    if head <= cursor {
        return (Urgency::Normal, false);
    }
    let pending = store
        .pending_urgent(npub, cursor)
        .await
        .ok()
        .flatten()
        .is_some();
    let urgency = if pending {
        Urgency::Urgent
    } else {
        Urgency::Normal
    };
    (urgency, true)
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
    // An unknown status with a readable empty box still types: the box is
    // the operator-text guard, and some harnesses (pi) never leave Unknown,
    // so refusing on status alone would defer their wakes forever.
    let unknown_empty = matches!(status, toron_plane::guard::ProgramStatus::Unknown)
        && matches!(input_box, toron_plane::guard::InputBox::Empty);
    // The pane-typing fallback. An API wake skips the operator-text guard; an
    // Inject wake honours it. Both share this one closure (bd-f888z).
    let inject = || -> anyhow::Result<()> {
        if !unknown_empty && let Some(reason) = crate::pane_write::refusal(status, input_box) {
            anyhow::bail!("guarded send refused: {reason:?}");
        }
        match urgency {
            Urgency::Urgent => {
                if interrupt {
                    crate::pane_write::write(typer, pane_id, &PaneWrite::Interrupt)?;
                }
                if unknown_empty {
                    crate::pane_write::write(
                        typer,
                        pane_id,
                        &PaneWrite::WakeLine {
                            wm: Wm(wm),
                            urgency: U::Urgent,
                            project: project.to_string(),
                            pin: pin.to_string(),
                        },
                    )?;
                } else {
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
            }
            Urgency::Normal => {
                if unknown_empty {
                    crate::pane_write::write(
                        typer,
                        pane_id,
                        &PaneWrite::WakeLine {
                            wm: Wm(wm),
                            urgency: U::Normal,
                            project: project.to_string(),
                            pin: pin.to_string(),
                        },
                    )?;
                } else {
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
        if !(unknown_empty && matches!(reason, RefuseReason::StatusUnknown)) {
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
    }
    inject().map_err(|e| e.to_string())?;
    Ok(RingDone::Typed)
}

impl Ports for FlywheelPorts {
    fn observe(&mut self) -> Observation {
        self.urgencies.clear();
        let registry = crate::state::load_spawn_registry(&self.project);
        // The serving plane, not the configured name: `auto` resolving to hc
        // must take this arm, and `auto`-on-rex must not pass "auto" as a
        // `pane_keep` identity (it matches "hc"/"rex" exactly).
        let selected = crate::backend::resolve_plane(&self.cfg)
            .serving()
            .to_string();
        let (panes, up, host_session) = if selected == "hc" {
            let client = self.client();
            let up = client.is_some();
            let panes = client
                .as_ref()
                .and_then(|c| c.pane_list().ok())
                .unwrap_or_default();
            (panes, up, String::new())
        } else {
            match crate::backend::multiplexer_backend(&self.cfg).ok() {
                Some(b) => {
                    let host_session = Self::host_session_for(&*b, &self.workspace);
                    match b.agent_list().ok() {
                        Some(agents) => (
                            agents.iter().map(Self::agent_to_pane).collect(),
                            true,
                            host_session,
                        ),
                        None => (Vec::new(), false, host_session),
                    }
                }
                None => (Vec::new(), false, String::new()),
            }
        };
        let plane_restarted = up && self.plane_was_down;
        self.plane_was_down = !up;
        let mut seen = Vec::new();
        for e in &registry {
            let Some(pin) = e.mail_identity.clone() else {
                continue;
            };
            let Some(npub) = self.npub_of(&pin) else {
                continue;
            };
            let Some(store) = self.store() else {
                self.urgencies.clear();
                return Observation::default();
            };
            let store = store.clone();
            let n2 = npub.clone();
            let (head, store_cursor) =
                crate::mail::block_on(async move { head_and_cursor(&store, &n2).await });
            let baseline = self.baselines.get(&pin).copied();
            if baseline.is_none() {
                self.baselines.insert(pin.clone(), head);
                self.baselines_dirty = true;
            }
            let cursor = effective_cursor(store_cursor, head, baseline);
            self.cursors.insert(npub.clone(), cursor);
            let n3 = npub.clone();
            let store = self.store().expect("store read above").clone();
            let (urgency, _) =
                crate::mail::block_on(
                    async move { urgency_of_unread(&store, &n3, head, cursor).await },
                );
            let n4 = npub.clone();
            let store = self.store().expect("store read above").clone();
            let oldest_unread = crate::mail::block_on(async move {
                store
                    .unread_head(&n4, cursor)
                    .await
                    .ok()
                    .flatten()
                    .map(|h| h.offset.get())
            });
            self.urgencies.insert(npub.clone(), urgency);
            let (state, bind) = Self::pane_observation(
                &panes,
                &e.pane_id,
                up,
                &pin,
                &npub,
                &selected,
                &host_session,
            );
            seen.push(Seen {
                npub,
                pin,
                head,
                cursor,
                oldest_unread,
                urgency,
                pane: state,
                bind,
            });
        }
        self.save_baselines();
        Observation {
            seen,
            plane_restarted,
        }
    }

    fn reverify(&mut self, npub: &str) -> Option<Bind> {
        let pin = self.pin_of_npub(npub);
        let registry = crate::state::load_spawn_registry(&self.project);
        let e = registry
            .iter()
            .find(|e| e.mail_identity.as_deref() == Some(pin.as_str()))?;
        let serving = crate::backend::resolve_plane(&self.cfg).serving();
        if serving != "hc" {
            let backend = crate::backend::multiplexer_backend(&self.cfg).ok()?;
            let p = backend
                .agent_list()
                .ok()?
                .into_iter()
                .find(|p| p.pane_id == e.pane_id)?;
            let pane = Self::agent_to_pane(&p);
            let host_session = Self::host_session_for(&*backend, &self.workspace);
            let (_, bind) = Self::pane_observation(
                std::slice::from_ref(&pane),
                &pane.pane_id,
                true,
                &pin,
                npub,
                serving,
                &host_session,
            );
            return bind;
        }
        let client = self.client()?;
        let p = client
            .pane_list()
            .ok()?
            .into_iter()
            .find(|p| p.pane_id == e.pane_id)?;
        Some(verify_tokens(
            &p.tokens,
            &pin,
            npub,
            &p.pane_id,
            &p.workspace_id,
        ))
    }

    fn ring(&mut self, npub: &str, pane_id: &str, wm: u64, line: &str) -> Result<(), String> {
        let urgency = self.urgencies.get(npub).copied().unwrap_or(Urgency::Normal);
        let entry = crate::state::load_spawn_registry(&self.project)
            .into_iter()
            .find(|e| e.pane_id == pane_id);
        let kind = entry
            .as_ref()
            .and_then(|e| e.harness.as_ref())
            .cloned()
            .unwrap_or_default();
        let session = entry.and_then(|e| e.harness_session);
        // bd-0uzrq.3: the operator supervises through these same panes. Never
        // type over a half-typed line, and never type into a pane we cannot
        // read — a deferral is reported as a refusal, so the wake re-rings on
        // the next idle edge instead of a timer firing into their input.
        let input = self.pane_input_line(pane_id, &kind)?;
        let status = self.program_status(pane_id);
        let route = crate::harness_caps::wake_route_for_seat(
            &kind,
            session.as_deref(),
            crate::harness_caps::installed_from_env(),
        );
        if !is_rex_block(pane_id) {
            let client = self.client().ok_or("hc unreachable")?;
            return match ring_wake(
                &crate::pane_write::HcPanes(&client),
                pane_id,
                wm,
                &self.project,
                &self.pin_of_npub(npub),
                line,
                urgency,
                route,
                input,
                status,
            )? {
                RingDone::Typed => Ok(()),
                RingDone::NoDoor(no_door) => Err(crate::harness_caps::no_door_line(&no_door)),
                RingDone::Deferred(why) => Err(format!("deferred ({pane_id}): {why}")),
            };
        }
        #[cfg(feature = "backend-superlogical")]
        {
            let backend =
                crate::backend::multiplexer_backend(&self.cfg).map_err(|e| e.to_string())?;
            match ring_wake(
                &crate::pane_write::RexPanes(&*backend),
                pane_id,
                wm,
                &self.project,
                &self.pin_of_npub(npub),
                line,
                urgency,
                route,
                input,
                status,
            )? {
                RingDone::Typed => Ok(()),
                RingDone::NoDoor(no_door) => Err(crate::harness_caps::no_door_line(&no_door)),
                RingDone::Deferred(why) => Err(format!("deferred ({pane_id}): {why}")),
            }
        }
        #[cfg(not(feature = "backend-superlogical"))]
        {
            Err("rex backend is not compiled in".to_string())
        }
    }

    fn load_budget(&mut self) -> BTreeMap<String, crate::inbox_host::Budget> {
        std::fs::read_to_string(self.budget_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_budget(
        &mut self,
        budget: &BTreeMap<String, crate::inbox_host::Budget>,
    ) -> Result<(), String> {
        let path = self.budget_path();
        if let Some(dir) = path.parent() {
            crate::private_fs::create_private_dir_all(dir).map_err(|e| e.to_string())?;
        }
        crate::private_fs::write_private_atomic(
            &path,
            &serde_json::to_vec(budget).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())
    }

    fn fact(&mut self, key: &str, mut fact: Value) -> Result<(), String> {
        if self.facts_seen.contains(key) {
            return Ok(());
        }
        if let Some(o) = fact.as_object_mut() {
            o.insert("key".into(), json!(key));
            o.insert("workspace".into(), json!(self.workspace));
            o.insert("ts".into(), json!(chrono::Utc::now().to_rfc3339()));
        }
        let path = self.facts_path();
        if let Some(dir) = path.parent() {
            crate::private_fs::create_private_dir_all(dir).map_err(|e| e.to_string())?;
        }
        use std::io::Write as _;
        let mut f = crate::private_fs::open_private_append(&path).map_err(|e| e.to_string())?;
        writeln!(f, "{fact}").map_err(|e| e.to_string())?;
        self.facts_seen.insert(key.to_string());
        Ok(())
    }

    fn notify_supervisor(&mut self, npub: &str, wm: u64, cause: DeafCause) -> Result<(), String> {
        let who = self.pin_of_npub(npub);
        let sup = self.role_pin(&["supervisor", "lead"]);
        let cursor = deaf_cursor(self, npub);
        let key = match deaf_step(
            "supervisor",
            npub,
            &who,
            sup.as_deref(),
            cause,
            cursor,
            &self.facts_seen,
        ) {
            DeafStep::Already(_) => return Ok(()),
            DeafStep::SelfOnly(key) => {
                eprintln!("flywheel inbox: SUPERVISOR: {}", deaf_text(&who, wm, cause));
                return self.fact(
                    &key,
                    json!({"kind": "deaf-self", "to": sup, "role": "supervisor"}),
                );
            }
            DeafStep::Escalate(key) => key,
        };
        let Some(sup) = sup else {
            return Err("no supervisor, lead or captain pin bound".into());
        };
        self.notify_pin(&sup, deaf_text(&who, wm, cause), &key)?;
        self.fact(
            &key,
            json!({"kind": "notified", "to": sup, "role": "supervisor"}),
        )
    }

    fn notify_captain(&mut self, npub: &str, wm: u64, cause: DeafCause) -> Result<(), String> {
        let who = self.pin_of_npub(npub);
        let cap = crate::state::load_captain_alias(&self.project);
        let cursor = deaf_cursor(self, npub);
        let key = match deaf_step(
            "captain",
            npub,
            &who,
            cap.as_deref(),
            cause,
            cursor,
            &self.facts_seen,
        ) {
            DeafStep::Already(_) => return Ok(()),
            DeafStep::SelfOnly(key) => {
                eprintln!("flywheel inbox: CAPTAIN: {}", deaf_text(&who, wm, cause));
                return self.fact(
                    &key,
                    json!({"kind": "deaf-self", "to": cap, "role": "captain"}),
                );
            }
            DeafStep::Escalate(key) => key,
        };
        let text = deaf_text(&who, wm, cause);
        eprintln!("flywheel inbox: CAPTAIN: {text}");
        let Some(cap) = cap else {
            return self.fact(
                &key,
                json!({"kind": "notified", "to": null, "role": "captain"}),
            );
        };
        self.escalate_pin(&cap, &text, &key)?;
        self.fact(
            &key,
            json!({"kind": "notified", "to": cap, "role": "captain"}),
        )
    }
}

/// The reader's committed cursor, the deaf episode's boundary. Unknown
/// (no store) is 0: one episode per cause until the store answers.
fn deaf_cursor(ports: &mut FlywheelPorts, npub: &str) -> u64 {
    if let Some(cursor) = ports.cursors.get(npub) {
        return *cursor;
    }
    let Some(store) = ports.store().cloned() else {
        return 0;
    };
    let n = npub.to_string();
    crate::mail::block_on(async move { head_and_cursor(&store, &n).await.1 })
}

/// The host session for a workspace arg: labels and session ids both name
/// the same live workspace, and the doorbell host now carries the id (the
/// plane resolves ids, labels collide across sessions). A label-only match
/// left `host_session` empty for an id host, which failed every rex binding
/// and declared live mail recipients DEAF.
fn session_id_for(label: &str, workspace_id: &str, workspace: &str) -> Option<String> {
    (label == workspace || workspace_id == workspace).then(|| workspace_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// bd-4xthm: a fresh pin's cursor is initialised to the current tip so
    /// registration never replays pre-registration backlog; the real cursor
    /// wins once the reader has advanced it.
    #[test]
    fn wake_cursor_seeds_to_head_and_real_cursor_wins() {
        assert_eq!(effective_cursor(0, 709, None), 709);
        assert_eq!(effective_cursor(0, 709, Some(0)), 0);
        assert_eq!(effective_cursor(0, 709, Some(100)), 100);
        assert_eq!(effective_cursor(710, 710, Some(709)), 710);
        assert_eq!(effective_cursor(700, 710, Some(709)), 709);
        assert_eq!(effective_cursor(0, 0, None), 0);
    }

    /// A host carrying the session id (the plane key) must resolve the same
    /// session as one carrying the label. The id branch is the live wake
    /// path: label-only matching declared every recipient DEAF.
    #[test]
    fn session_id_for_matches_a_label_or_a_session_id() {
        assert_eq!(
            session_id_for("flywheel-toron", "session:abc", "flywheel-toron").as_deref(),
            Some("session:abc")
        );
        assert_eq!(
            session_id_for("flywheel-toron", "session:abc", "session:abc").as_deref(),
            Some("session:abc")
        );
        assert_eq!(
            session_id_for("flywheel-toron", "session:abc", "other"),
            None
        );
    }
    use toron_core::envelope::{
        Class, ContextId, ContractId, ENVELOPE_V, Envelope, MsgId, Recipient, TaskId,
    };
    use toron_core::inbox::InboxStore;
    /// The rule `pending_urgent` applies, row by row (toron's, not a copy).
    use toron_core::inbox::urgency_of as urgency_of_envelope;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn pin_of_npub_miss_returns_empty_not_hex() {
        let cfg = crate::config::Config::default();
        let mut ports = FlywheelPorts::new(&cfg, "proj", "ws");
        ports
            .npubs
            .insert("CalmFalcon".to_string(), "npub1abc".to_string());
        assert_eq!(ports.pin_of_npub("npub1abc"), "CalmFalcon");
        assert_eq!(ports.pin_of_npub("npub1missing"), "");
    }

    #[test]
    fn one_deaf_escalation_per_episode_even_as_the_head_rises() {
        let mut seen = std::collections::BTreeSet::new();
        let mut escalations = 0;
        for _ in 10..15 {
            if let DeafStep::Escalate(key) = deaf_step(
                "captain",
                "npub",
                "DeafPin",
                Some("Cap"),
                DeafCause::NoAnswer,
                5,
                &seen,
            ) {
                escalations += 1;
                seen.insert(key);
            }
        }
        assert_eq!(escalations, 1, "one episode, one escalation");
    }

    #[test]
    fn a_deaf_captain_is_never_escalated_to_itself() {
        let seen = std::collections::BTreeSet::new();
        for role in ["captain", "supervisor"] {
            let step = deaf_step(
                role,
                "npub",
                "QuietWarden",
                Some("QuietWarden"),
                DeafCause::NoAnswer,
                5,
                &seen,
            );
            assert!(matches!(step, DeafStep::SelfOnly(_)), "{role}: {step:?}");
        }
        // A tick after the self fact landed prints nothing: Already wins.
        for role in ["captain", "supervisor"] {
            let mut seen = std::collections::BTreeSet::new();
            seen.insert(format!("deaf-{role}:npub:no_answer:5"));
            let step = deaf_step(
                role,
                "npub",
                "QuietWarden",
                Some("QuietWarden"),
                DeafCause::NoAnswer,
                5,
                &seen,
            );
            assert!(matches!(step, DeafStep::Already(_)), "{role}: {step:?}");
        }
    }

    #[test]
    fn a_cursor_advance_starts_a_new_deaf_episode() {
        let mut seen = std::collections::BTreeSet::new();
        let DeafStep::Escalate(key) = deaf_step(
            "captain",
            "npub",
            "DeafPin",
            Some("Cap"),
            DeafCause::NoAnswer,
            5,
            &seen,
        ) else {
            panic!("the first episode must escalate");
        };
        seen.insert(key);
        let same = deaf_step(
            "captain",
            "npub",
            "DeafPin",
            Some("Cap"),
            DeafCause::NoAnswer,
            5,
            &seen,
        );
        assert!(matches!(same, DeafStep::Already(_)), "{same:?}");
        let next = deaf_step(
            "captain",
            "npub",
            "DeafPin",
            Some("Cap"),
            DeafCause::NoAnswer,
            9,
            &seen,
        );
        assert!(
            matches!(next, DeafStep::Escalate(_)),
            "a read opens a new episode: {next:?}"
        );
    }

    #[test]
    fn a_deaf_notice_quotes_the_pin_and_hides_a_token() {
        let token = "ghp_ABCDEFGHIJKLMNOPQRST";
        let pin = format!("TealBirch\n{token}");
        let text = deaf_text(&pin, 0xab, DeafCause::NoAnswer);
        assert!(!text.contains('\n'), "{text}");
        assert!(!text.contains(token), "{text}");
        assert!(text.contains("`TealBirch"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
    }

    fn env(name: &str, major: u32, class: Class, body: Value, task: bool) -> Envelope {
        Envelope {
            v: ENVELOPE_V,
            msg: MsgId {
                producer: A.into(),
                epoch: 0,
                seq: 0,
            },
            from: A.into(),
            to: Recipient::Npub(B.into()),
            class,
            contract: ContractId::new(name, major),
            context: ContextId("proj".into()),
            task: task.then(|| TaskId("crew".into())),
            generation: 1,
            causation: None,
            deadline_ts_us: None,
            lease_ms: None,
            body,
        }
    }

    fn steer(op: &str, priority: &str) -> Envelope {
        env(
            "steer",
            1,
            Class::Control,
            json!({"op": op, "priority": priority, "sup_epoch": 0}),
            true,
        )
    }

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
    fn steer_priority_makes_the_observation_urgent_and_a_non_steer_does_not() {
        let urgent = steer("resume", "urgent");
        let normal = steer("cancel", "normal");
        let notify = env(
            "notify",
            1,
            Class::Notify,
            json!({"text": "priority: urgent and op != resume"}),
            false,
        );
        assert_eq!(urgency_of_envelope(&urgent), Urgency::Urgent);
        assert_eq!(urgency_of_envelope(&normal), Urgency::Normal);
        assert_eq!(urgency_of_envelope(&notify), Urgency::Normal);

        let pane = Rec::default();
        let interrupt = crate::harness_caps::WakeRoute::Inject { interrupt: true };
        ring_wake(
            &pane,
            "w1:a",
            7,
            "",
            "",
            &fold_line(7),
            urgency_of_envelope(&urgent),
            interrupt.clone(),
            crate::pane_screen::InputLine::Empty,
            toron_plane::guard::ProgramStatus::Idle,
        )
        .unwrap();
        ring_wake(
            &pane,
            "w1:a",
            8,
            "",
            "",
            &fold_line(8),
            urgency_of_envelope(&notify),
            interrupt,
            crate::pane_screen::InputLine::Empty,
            toron_plane::guard::ProgramStatus::Idle,
        )
        .unwrap();
        let writes = pane.0.lock().unwrap().clone();
        let urgent_lines = writes
            .iter()
            .filter(|w| w.to_ascii_lowercase().contains("urgent mail"))
            .count();
        assert_eq!(urgent_lines, 1, "{writes:?}");
        assert!(
            writes
                .iter()
                .any(|w| w.to_ascii_lowercase().contains("urgent mail")),
            "{writes:?}"
        );
        assert_eq!(
            writes.iter().filter(|w| w.contains("keys")).count(),
            1,
            "one interrupt for the urgent observation: {writes:?}"
        );
        assert!(
            writes
                .iter()
                .any(|w| w.to_ascii_lowercase().contains("new mail")),
            "the non-steer observation is a normal wake: {writes:?}"
        );
        assert_eq!(
            writes
                .iter()
                .filter(|w| w.to_ascii_lowercase().contains("urgent mail"))
                .count(),
            1,
            "only the steer rings urgent; the non-steer stays normal: {writes:?}"
        );
    }

    async fn mem_store() -> InboxStore {
        let dir = tempfile::tempdir().unwrap().keep();
        let db = dir.join("index.sqlite");
        let pool = toron_core::index::schema::connect(&db.to_string_lossy())
            .await
            .unwrap();
        toron_core::index::schema::migrate(&pool).await.unwrap();
        InboxStore::new(pool)
    }

    fn stored(seq: u64, class: Class, name: &str, body: Value, task: bool) -> Envelope {
        let mut e = env(name, 1, class, body, task);
        e.msg.seq = seq;
        e
    }

    /// rv23 #6: the deaf CAPTAIN notice is escalate@1; the supervisor's stays
    /// notify@1, and nothing else changed shape.
    #[test]
    fn the_deaf_captain_notice_is_an_escalate_and_the_supervisor_notice_a_notify() {
        let src = include_str!("inbox_ports.rs");
        let body = |name: &str| {
            let at = src.find(name).expect(name);
            &src[at..at + src[at..].find("\n    }\n").expect("end")]
        };
        let cap = body("fn notify_captain(");
        assert!(
            cap.contains("self.escalate_pin(&cap, &text, &key)?"),
            "{cap}"
        );
        assert!(!cap.contains("notify_pin("), "{cap}");
        let sup = body("fn notify_supervisor(");
        assert!(sup.contains("self.notify_pin(&sup,"), "{sup}");
        let esc = body("fn escalate_pin(");
        assert!(esc.contains("escalate_envelope("), "{esc}");
        let env = crate::supervisor_host::escalate_envelope(
            "proj",
            A,
            0,
            B,
            &deaf_text("Pin", 0xab, DeafCause::NoAnswer),
            &["deaf-captain:x:171".into()],
        )
        .unwrap();
        assert_eq!(env.contract, ContractId::new("escalate", 1));
    }

    /// B's urgency as `observe` reads it, and whether it read the store.
    async fn urgency_now(store: &InboxStore) -> (Urgency, bool) {
        let (head, cursor) = head_and_cursor(store, B).await;
        urgency_of_unread(store, B, head, cursor).await
    }

    /// The urgency is toron's `pending_urgent` (the same rule as `toron next
    /// --peek --urgent`): an unread urgent steer stays urgent when a notify or
    /// a normal steer lands behind it, and turns normal once it is read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unread_steer_stays_urgent_behind_later_mail_and_is_normal_once_read() {
        let store = mem_store().await.with_operator(A.to_string());
        let steer = stored(
            0,
            Class::Control,
            "steer",
            json!({"op": "pause", "priority": "urgent", "sup_epoch": 0}),
            true,
        );
        steer.validate().unwrap();
        store.append_envelope(&steer).await.unwrap();
        assert_eq!(urgency_now(&store).await.0, Urgency::Urgent);
        let notify = stored(
            1,
            Class::Notify,
            "notify",
            json!({"text": "priority: urgent"}),
            false,
        );
        notify.validate().unwrap();
        store.append_envelope(&notify).await.unwrap();
        assert_eq!(
            urgency_now(&store).await.0,
            Urgency::Urgent,
            "the unread steer is still pending behind the notify"
        );
        let normal = stored(
            2,
            Class::Control,
            "steer",
            json!({"op": "resume", "priority": "normal", "sup_epoch": 0}),
            true,
        );
        normal.validate().unwrap();
        store.append_envelope(&normal).await.unwrap();
        assert_eq!(urgency_now(&store).await.0, Urgency::Urgent);
        store.next(B, None, false).await.unwrap();
        assert_eq!(urgency_now(&store).await, (Urgency::Normal, false));
        let later = stored(
            3,
            Class::Notify,
            "notify",
            json!({"text": "priority: urgent"}),
            false,
        );
        later.validate().unwrap();
        store.append_envelope(&later).await.unwrap();
        assert_eq!(
            urgency_now(&store).await,
            (Urgency::Normal, true),
            "the read steer no longer counts; the unread notify is normal"
        );
    }

    /// Nothing unread is no read at all; unread mail is one `pending_urgent`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_urgency_check_does_not_read_when_nothing_is_unread() {
        let store = mem_store().await.with_operator(A.to_string());
        assert_eq!(urgency_now(&store).await, (Urgency::Normal, false));
        let steer = stored(
            0,
            Class::Control,
            "steer",
            json!({"op": "pause", "priority": "urgent", "sup_epoch": 0}),
            true,
        );
        steer.validate().unwrap();
        store.append_envelope(&steer).await.unwrap();
        assert_eq!(urgency_now(&store).await, (Urgency::Urgent, true));
        let mut other = steer.clone();
        // Same recipient scope, so the next seq is 1. A second recipient
        // would need its own lead registration in this context (toron rejects
        // an unled recipient with `NoLead`) — out of scope for this probe.
        other.msg.seq = 1;
        store.append_envelope(&other).await.unwrap();
        assert_eq!(urgency_now(&store).await, (Urgency::Urgent, true));
        store.next(B, None, false).await.unwrap();
        assert_eq!(urgency_now(&store).await, (Urgency::Normal, false));
    }

    /// The urgency comes from toron's API, not a query of its tables.
    #[test]
    fn the_urgency_reads_toron_pending_urgent_not_its_schema() {
        let src = include_str!("inbox_ports.rs");
        let prod = &src[..src.find("#[cfg(test)]\nmod tests").expect("tests")];
        assert!(prod.contains(".pending_urgent(npub, cursor)"));
        for gone in ["inbox_log", "sqlx::", "read_stream("] {
            assert!(!prod.contains(gone), "{gone} is toron's to read");
        }
    }

    fn listed_pane(id: &str, status: AgentStatus, pin: &str, npub: &str) -> crate::hc::PaneInfo {
        crate::hc::PaneInfo {
            pane_id: id.to_string(),
            terminal_id: String::new(),
            workspace_id: "w1".to_string(),
            tab_id: "t1".to_string(),
            focused: false,
            agent_status: status,
            revision: 0,
            title: None,
            cwd: None,
            agent: None,
            agent_session: None,
            display_agent: None,
            foreground_cwd: None,
            label: None,
            scroll: None,
            state_labels: serde_json::Map::new(),
            terminal_title: None,
            terminal_title_stripped: None,
            tokens: [
                (TOKEN_PIN.to_string(), Value::String(pin.to_string())),
                (TOKEN_NPUB.to_string(), Value::String(npub.to_string())),
            ]
            .into_iter()
            .collect(),
        }
    }

    /// The wake rule's pane reading, backend-agnostic: found panes fold
    /// status plus token binding; a missing pane is Gone only when the
    /// backend is up, never a false Gone on an unreachable backend.
    /// Off hc, an unstamped pane verifies through the rex label binding
    /// (label plus session); a label or session mismatch stays unverified.
    #[test]
    fn pane_observation_folds_found_gone_and_unknown() {
        let pin = "DustySparrow";
        let npub = "npub1test";
        let panes = vec![listed_pane("w1:p1", AgentStatus::Working, pin, npub)];
        let (state, bind) =
            FlywheelPorts::pane_observation(&panes, "w1:p1", true, pin, npub, "hc", "w1");
        assert_eq!(state, PaneState::Working);
        assert!(bind.is_some_and(|b| b.verified));

        let (state, bind) =
            FlywheelPorts::pane_observation(&panes, "w1:p1", true, pin, "npub1other", "hc", "w1");
        assert_eq!(state, PaneState::Working);
        assert!(bind.is_some_and(|b| !b.verified));

        let (state, bind) =
            FlywheelPorts::pane_observation(&panes, "w1:p9", true, pin, npub, "hc", "w1");
        assert_eq!(state, PaneState::Gone);
        assert_eq!(bind, None);

        let (state, bind) =
            FlywheelPorts::pane_observation(&panes, "w1:p9", false, pin, npub, "hc", "w1");
        assert_eq!(state, PaneState::Unknown);
        assert_eq!(bind, None);
    }

    fn listed_block(id: &str, session: &str, label: &str) -> crate::hc::PaneInfo {
        let mut pane = listed_pane(id, AgentStatus::Idle, label, "npub1x");
        pane.workspace_id = session.to_string();
        pane.label = Some(label.to_string());
        pane.tokens = serde_json::Map::new();
        pane
    }

    #[test]
    fn pane_observation_verifies_rex_blocks_by_label_and_session() {
        let pin = "DustySparrow";
        let npub = "npub1test";
        let panes = vec![listed_block("block:fake-1", "session:fake-1", pin)];
        let (state, bind) = FlywheelPorts::pane_observation(
            &panes,
            "block:fake-1",
            true,
            pin,
            npub,
            "superlogical",
            "session:fake-1",
        );
        assert_eq!(state, PaneState::Idle);
        assert!(bind.is_some_and(|b| b.verified && b.verified_by == "rex-label"));

        let (state, bind) = FlywheelPorts::pane_observation(
            &panes,
            "block:fake-1",
            true,
            pin,
            npub,
            "superlogical",
            "session:other",
        );
        assert_eq!(state, PaneState::Idle);
        assert!(
            bind.is_some_and(|b| b.verified && b.verified_by == "rex-block"),
            "a bound block outside the host session still verifies (bd-cf5kb)"
        );

        let other = vec![listed_block("block:fake-1", "session:fake-1", "SomeOther")];
        let (_, bind) = FlywheelPorts::pane_observation(
            &other,
            "block:fake-1",
            true,
            pin,
            npub,
            "superlogical",
            "session:fake-1",
        );
        assert!(bind.is_some_and(|b| !b.verified));

        let stamped = vec![listed_pane("block:fake-1", AgentStatus::Working, pin, npub)];
        let (_, bind) = FlywheelPorts::pane_observation(
            &stamped,
            "block:fake-1",
            true,
            pin,
            npub,
            "superlogical",
            "session:fake-1",
        );
        assert!(bind.is_some_and(|b| b.verified && b.verified_by == "report_metadata"));

        let (_, bind) = FlywheelPorts::pane_observation(
            &panes,
            "block:fake-1",
            true,
            pin,
            npub,
            "superlogical",
            "",
        );
        assert!(
            bind.is_some_and(|b| b.verified && b.verified_by == "rex-block"),
            "a bound block with no host-session evidence is still addressable"
        );

        let shell = vec![listed_block(
            "block:01a170b3",
            "session:fading-summit",
            "shell",
        )];
        let (_, bind) = FlywheelPorts::pane_observation(
            &shell,
            "block:01a170b3",
            true,
            pin,
            npub,
            "superlogical",
            "session:project",
        );
        assert!(bind.is_some_and(|b| b.verified && b.verified_by == "rex-block"));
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

    /// The agent-to-pane projection carries the classified status, the
    /// label for binding, and the session id — and no stamped tokens, so
    /// projected panes always take the label path downstream.
    #[test]
    fn agent_projection_carries_status_label_and_session() {
        let agent = crate::hc::AgentInfo {
            agent: Some("com.superlogical.terminal".to_string()),
            agent_status: AgentStatus::Idle,
            cwd: None,
            display_agent: Some("TealOtter".to_string()),
            focused: false,
            foreground_cwd: None,
            interactive_ready: true,
            launch_pending: false,
            name: Some("TealOtter".to_string()),
            pane_id: "block:fake-1".to_string(),
            revision: 0,
            state_change_seq: 0,
            completion_seq: None,
            state_labels: serde_json::Map::new(),
            tab_id: "window:fake-1".to_string(),
            terminal_id: String::new(),
            terminal_title: None,
            workspace_id: "session:fake-1".to_string(),
        };
        let pane = FlywheelPorts::agent_to_pane(&agent);
        assert_eq!(pane.pane_id, "block:fake-1");
        assert_eq!(pane.agent_status, AgentStatus::Idle);
        assert_eq!(pane.label.as_deref(), Some("TealOtter"));
        assert_eq!(pane.workspace_id, "session:fake-1");
        assert!(pane.tokens.is_empty());
        let (state, bind) = FlywheelPorts::pane_observation(
            std::slice::from_ref(&pane),
            "block:fake-1",
            true,
            "TealOtter",
            "npub1test",
            "superlogical",
            "session:fake-1",
        );
        assert_eq!(state, PaneState::Idle);
        assert!(bind.is_some_and(|b| b.verified));
    }
}
