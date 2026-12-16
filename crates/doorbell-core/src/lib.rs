// governed-by: ADR-0012
//! Doorbell pure core (ADR-0012 Phase 0): ring rules, queue coalesce, inject
//! gate, watch/inbox parsing, and the Elm tick. Moved verbatim from
//! `src/doorbell.rs` (pure fns, no signature changes) and `src/doorbell_tick.rs`
//! (verbatim). No I/O, no `&mut` across the API, no tokio/toron/hc/resonate.
//! The effect layer (`cmd_internal_doorbell`, pid files, supervision) stays in
//! flywheel. Tests assert `same Msg log -> byte-identical Action sequence`.

use std::collections::{BTreeMap, BTreeSet};

/// The ONE owner of agent-facing wake text (bd-ofa1s).
pub mod agent_text;
/// Pure decision core of the machine-wide doorbell owner.
pub mod owner_core;
/// Fenced wake kernel (bd-0nem): Model/Msg/Effect/tick live here.
pub mod wake_core;
#[allow(unused_imports)]
use wake_core::{GateDecision, InjectGate, RouteInput, inject_gate};
/// Compat re-exports: decision vocabulary moved into `wake_core` (single
/// home); these paths keep existing users resolving while call sites
/// migrate to `wake_core::`.
pub use wake_core::{PresenceVerdict, parse_presence_word};

/// One class of doorbell. Queued last-write-wins per class (ADR-0005 D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventClass {
    Channel,
    Job,
    RequestRelease,
    ReservationConflict,
    PlanePUrgent,
    /// Sealed-mail delivery notice (bd-v8vi): urgency unknowable on the
    /// watch path, so it rings a routine inbox-pull. True urgency comes
    /// from the inbox fold (`parse_inbox_item` reads importance).
    PlanePMail,
    /// Peer directive (bd-ncgyf): a `p2p:<verb>` mail rings the peer line,
    /// never the system-notice digest.
    P2p,
}

pub mod observe;

/// A watch/inbox edge the dispatcher might ring on.
#[derive(Debug, Clone)]
pub(crate) struct RingInput {
    pub kind: u16,
    /// Kind-9 `p` / job assignee / request-release target is this pin.
    pub addressed_to_self: bool,
    pub toron_kind_request_release: bool,
    pub toron_kind_mail_delivered: bool,
    /// Kind-9 `ack-sla-expired`: the ack never came — urgent by nature,
    /// unlike a routine delivery (bd-v8vi split).
    pub toron_kind_ack_sla: bool,
    pub importance_high_or_urgent: bool,
    pub reservation_conflicts_self: bool,
    /// Room chatter: kind 9 with no self address.
    pub is_presence: bool,
    pub is_ack_only: bool,
}

/// Classify a bus/inbox edge. `None` = do not ring.
pub(crate) fn classify(ev: &RingInput) -> Option<EventClass> {
    if ev.is_presence || ev.is_ack_only {
        return None;
    }
    if ev.toron_kind_request_release && ev.addressed_to_self {
        return Some(EventClass::RequestRelease);
    }
    if ev.reservation_conflicts_self && ev.kind == 30031 {
        return Some(EventClass::ReservationConflict);
    }
    if ev.addressed_to_self && ev.kind == 43001 {
        return Some(EventClass::Job);
    }
    if ev.addressed_to_self && ev.kind == 9 && ev.toron_kind_ack_sla {
        return Some(EventClass::PlanePUrgent);
    }
    if ev.addressed_to_self
        && ev.kind == 9
        && ev.toron_kind_mail_delivered
        && ev.importance_high_or_urgent
    {
        return Some(EventClass::PlanePUrgent);
    }
    if ev.addressed_to_self && ev.kind == 9 && ev.toron_kind_mail_delivered {
        return Some(EventClass::PlanePMail);
    }
    if ev.addressed_to_self && ev.kind == 9 {
        return Some(EventClass::Channel);
    }
    if ev.addressed_to_self && ev.kind == 39002 {
        return Some(EventClass::Channel);
    }
    if ev.importance_high_or_urgent && ev.addressed_to_self {
        return Some(EventClass::PlanePUrgent);
    }
    None
}

/// bd-b2b3-serialize: `SelfIndex` is reachable from `WorkspaceModel`, which the
/// run-state checkpoint log must serialize. Both maps are pin -> npub strings;
/// npubs are public keys, so a local snapshot carries no secret.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SelfIndex {
    pins: BTreeMap<String, String>,
    npubs: BTreeMap<String, String>,
}

impl SelfIndex {
    pub fn from_pins<I, S>(pins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut idx = Self::default();
        for p in pins {
            idx.insert_pin(p.into(), None);
        }
        idx
    }

    pub fn insert_pin(&mut self, pin: String, npub: Option<String>) {
        if let Some(n) = npub.filter(|s| !s.is_empty()) {
            let n = n.to_lowercase();
            self.npubs.insert(n.clone(), pin.clone());
            self.pins.insert(pin, n);
        } else {
            self.pins.entry(pin).or_default();
        }
    }

    pub fn resolve(&self, token: &str) -> Option<String> {
        if self.pins.contains_key(token) {
            return Some(token.to_string());
        }
        let lower = token.to_lowercase();
        if let Some(pin) = self.npubs.get(&lower) {
            return Some(pin.clone());
        }
        self.pins
            .keys()
            .find(|pin| pin.eq_ignore_ascii_case(token))
            .cloned()
    }

    pub fn pin_names(&self) -> impl Iterator<Item = &str> {
        self.pins.keys().map(String::as_str)
    }

    pub fn npub(&self, pin: &str) -> Option<&str> {
        let n = self.pins.get(pin)?;
        if n.is_empty() { None } else { Some(n.as_str()) }
    }
}

/// Seconds after inject with no agent-originated event before the pin is
/// unanswered (presence / kind-9 / reaction from their npub).
pub const UNANSWERED_SECS: u64 = 120;

/// bd-durable-doorbell-lngf: when NO wake-state high-water exists (first
/// run, or state lost), the inbox sweep looks this far back instead of
/// `now` — mail that arrived while the dispatcher was dead still wakes.
/// Bounded so a never-seen inbox does not replay forever; the `[doorbell]`
/// line + per-pin budget keep the replay idempotent and cheap.
pub(crate) const REDELIVERY_LOOKBACK_HOURS: u64 = 24;

/// Bounded backfill floor for cursor-less pins (bd-5d0v): sweep `since` is
/// wall-clock now, so fetching strictly-newer-than-now for a pin with no
/// `since_by_pin` entry returns empty forever — and the cursor never
/// initializes because the high-water only advances on non-empty batches.
/// The floor bounds the backfill instead; steady state resumes from the
/// row high-water after the first non-empty batch.
pub fn redelivery_floor_rfc3339(now_unix: u64) -> String {
    let floor = now_unix.saturating_sub(REDELIVERY_LOOKBACK_HOURS * 3600);
    chrono::DateTime::from_timestamp(floor as i64, 0)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".into())
}

/// fnv1a64 (bd-z5ou): single owner of the registry-key hash. Formerly
/// duplicated byte-identically in flywheel `state` and doorbell-rt
/// `file_host` behind "mirrors" comments — the second copy is how key
/// skew goes silent.
pub fn fnv1a64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Registry key (bd-z5ou): bare slugs pass through, slash paths hash to
/// `{base}-{8hex}`. Single owner; both the flywheel registry and the
/// daemon resolver read through this.
pub fn registry_key(project: &str) -> String {
    if project.contains('/') {
        let base = project.rsplit('/').next().unwrap_or(project);
        let h = fnv1a64(project);
        format!("{base}-{:08x}", (h & 0xffff_ffff) as u32)
    } else {
        project.to_string()
    }
}

/// Captain-fact promotion, split in two so both hosts share the rule
/// (bd-z5ou): `fact_captain_pin` owns the role precedence (captain, else
/// wheelhouse); `fact_prompt_line` owns the line shape. The Idle check
/// stays host-side (workspace reads its Presence map, the daemon its
/// sticky verdicts) — only the precedence + format unify.
pub fn fact_captain_pin(roles: &BTreeMap<String, String>) -> Option<String> {
    roles
        .get("captain")
        .or_else(|| roles.get("wheelhouse"))
        .cloned()
}

pub fn fact_prompt_line(summary: &str) -> String {
    format!("{} {summary}", agent_text::WAKE_PREFIX)
}

pub fn watch_pubkey(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    v.get("pubkey")
        .and_then(|p| p.as_str())
        .map(str::to_lowercase)
}

/// `created_at` unix secs on a watch NDJSON line (gap 1 fix: plane-S cursor).
pub fn watch_created_at(line: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    v.get("created_at").and_then(serde_json::Value::as_u64)
}

/// Persisted per-workspace wake state (bd-durable-doorbell-lngf). File I/O
/// stays in flywheel; this struct + `note_wake` are the pure core.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct WakeState {
    /// plane-P inbox high-water per pin (RFC3339) — survives restarts.
    #[serde(default)]
    pub since_by_pin: BTreeMap<String, String>,
    /// plane-S high-water (unix micros of newest seen watch event) — gap 1 fix.
    #[serde(default)]
    pub plane_s_cursor_us: Option<i64>,
    /// last successful wake injection (unix secs) — status liveness.
    #[serde(default)]
    pub last_wake_unix: Option<u64>,
    #[serde(default)]
    pub last_wake_pin: Option<String>,
}

/// Record one delivered wake (the stamp `status` liveness reads).
/// bd-7qg6: one writer, one ratchet — refuse a same-second or behind stamp
/// so rapid double prompts cannot fake liveness for `send --wait`.
/// Returns true when the stamp advanced.
pub fn note_wake(st: &mut WakeState, pin: &str, now_unix: u64) -> bool {
    if let Some(prev) = st.last_wake_unix
        && now_unix <= prev
    {
        return false;
    }
    st.last_wake_unix = Some(now_unix);
    st.last_wake_pin = Some(pin.to_string());
    true
}

pub fn watch_targets(line: &str, index: &SelfIndex) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return Vec::new();
    };
    let mut out = BTreeSet::new();
    if let Some(tags) = v.get("tags").and_then(|t| t.as_array()) {
        for t in tags {
            let Some(a) = t.as_array() else { continue };
            let Some(key) = a.first().and_then(|x| x.as_str()) else {
                continue;
            };
            let Some(val) = a.get(1).and_then(|x| x.as_str()) else {
                continue;
            };
            if matches!(key, "p" | "assignee")
                && let Some(pin) = index.resolve(val)
            {
                out.insert(pin);
            }
        }
    }
    if v.get("kind").and_then(serde_json::Value::as_u64) == Some(9)
        && let Some(content) = v.get("content").and_then(|c| c.as_str())
    {
        for pin in index.pin_names() {
            if content.contains(&format!("@{pin}")) {
                out.insert(pin.to_string());
            }
        }
    }
    out.into_iter().collect()
}

/// Parse one `toron watch` NDJSON line (`{kind,id,tags,content}`).
pub fn parse_watch_ndjson(line: &str, index: &SelfIndex) -> Option<(EventClass, String)> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let kind = v.get("kind")?.as_u64()? as u16;
    let tags = v.get("tags")?.as_array()?;
    let addressed_to_self = !watch_targets(line, index).is_empty();
    let toron_kind_request_release = tags.iter().any(|t| {
        t.as_array()
            .map(|a| {
                a.first().and_then(|x| x.as_str()) == Some("toron-kind")
                    && a.get(1).and_then(|x| x.as_str()) == Some("request-release")
            })
            .unwrap_or(false)
    });
    let toron_kind_is = |want: &str| {
        tags.iter().any(|t| {
            t.as_array()
                .map(|a| {
                    a.first().and_then(|x| x.as_str()) == Some("toron-kind")
                        && a.get(1).and_then(|x| x.as_str()) == Some(want)
                })
                .unwrap_or(false)
        })
    };
    let toron_kind_mail_delivered = toron_kind_is("mail-delivered");
    let toron_kind_ack_sla = toron_kind_is("ack-sla-expired");
    let class = classify(&RingInput {
        kind,
        addressed_to_self,
        toron_kind_request_release,
        toron_kind_mail_delivered,
        toron_kind_ack_sla,
        importance_high_or_urgent: tags.iter().any(|t| {
            t.as_array().is_some_and(|a| {
                a.first().and_then(|x| x.as_str()) == Some("importance")
                    && matches!(a.get(1).and_then(|x| x.as_str()), Some("urgent" | "high"))
            })
        }),
        reservation_conflicts_self: kind == 30031 && addressed_to_self,
        is_presence: kind == 20001,
        is_ack_only: false,
    })?;
    let h = tags.iter().find_map(|t| {
        let a = t.as_array()?;
        if a.first()?.as_str()? == "h" {
            a.get(1)?.as_str()
        } else {
            None
        }
    });
    let hint = pull_hint(class, h);
    Some((class, hint))
}

fn pull_hint(class: EventClass, channel: Option<&str>) -> String {
    match class {
        EventClass::Channel => match channel {
            Some(h) => format!("toron channel read h={h}"),
            None => "toron channel read".into(),
        },
        EventClass::Job => "toron job list".into(),
        // ADR-0041 per-message door (bd-next-envelope-ingest-yl0cx made it
        // real: next returns every live straggler; ack advances one). The
        // high-water `mail inbox --since last` can skip messages after the
        // one an agent answers, so the wake points at `next`.
        EventClass::RequestRelease
        | EventClass::PlanePUrgent
        | EventClass::PlanePMail
        | EventClass::P2p => "toron next".into(),
        EventClass::ReservationConflict => "toron reserve list".into(),
    }
}

/// Rumor-time of one inbox JSON row: live ToJson uses `created_ts_us` (i64
/// micros); CLI/legacy blobs may still carry `created_ts` RFC3339.
pub(crate) fn row_created_us(v: &serde_json::Value) -> Option<i64> {
    if let Some(n) = v.get("created_ts_us") {
        if let Some(i) = n.as_i64() {
            return Some(i);
        }
        if let Some(u) = n.as_u64() {
            return Some(u as i64);
        }
        if let Some(s) = n.as_str() {
            return s.parse().ok();
        }
    }
    v.get("created_ts")
        .and_then(|t| t.as_str())
        .and_then(|s| parse_rfc3339_micros(s).ok())
}

fn us_to_rfc3339(us: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_micros(us)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
}

pub fn inbox_high_water_from_values(items: Vec<&serde_json::Value>) -> Option<String> {
    let mut best: Option<(i64, String)> = None;
    for i in items {
        let Some(us) = row_created_us(i) else {
            continue;
        };
        let label = i
            .get("created_ts")
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .or_else(|| us_to_rfc3339(us));
        let Some(label) = label else {
            continue;
        };
        if best.as_ref().map(|(u, _)| us > *u).unwrap_or(true) {
            best = Some((us, label));
        }
    }
    best.map(|(_, s)| s)
}

pub fn parse_rfc3339_micros(ts: &str) -> Result<i64, chrono::ParseError> {
    chrono::DateTime::parse_from_rfc3339(ts).map(|dt| dt.timestamp_micros())
}

/// Render one agent-facing wake for its reader. `toron next` cannot read a
/// mailbox without --project and --as, so the read door is rendered here,
/// once, for both immediate and queued wakes.
pub fn doorbell_line_for(class: EventClass, hint: &str, project: &str, pin: &str) -> String {
    doorbell_line_with_preview(class, hint, project, pin, "")
}

/// Render one agent-facing wake with an optional sanitized preview line.
pub(crate) fn doorbell_line_with_preview(
    class: EventClass,
    hint: &str,
    project: &str,
    pin: &str,
    preview: &str,
) -> String {
    if class == EventClass::P2p {
        return p2p_line_from_hint(hint, project, pin);
    }
    agent_text::render(
        class,
        &agent_text::WakeCtx {
            command: hint,
            project,
            recipient: pin,
            preview,
            ..Default::default()
        },
    )
}

/// What a queued ring line carries, parsed back out of the line itself so the
/// queue stays plain strings across the journal. Order is the ring's priority:
/// a captain-side wake is never hidden behind a peer or machine line.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) enum WakeKind {
    /// Machine chatter: journaled, never rung on its own.
    Notice,
    /// Routine mail / digest: rides the next real wake.
    Digest,
    /// Peer directive.
    Peer,
    /// Act at idle: a mail wake. Outranks a peer line, so a captain brief is
    /// never buried under peer chatter.
    AtIdle,
    /// Act now (urgent mail, release request).
    ActNow,
}

impl WakeKind {}

/// The separator `parse_inbox_item` uses to carry a peer directive's verb,
/// sender and path through the `(class, hint)` shape.
pub(crate) const P2P_HINT_SEP: char = '\u{1f}';

/// The peer line a `p2p:` mail rings: the same shape the CLI types, minus the
/// mail watermark (the doorbell has no cursor for the recipient).
pub(crate) fn p2p_line_from_hint(hint: &str, project: &str, pin: &str) -> String {
    let mut parts = hint.split(P2P_HINT_SEP);
    match (parts.next(), parts.next(), parts.next()) {
        (Some(verb), Some(sender), Some(path)) => agent_text::render(
            EventClass::P2p,
            &agent_text::WakeCtx {
                sender,
                path,
                command: verb,
                project,
                recipient: pin,
                ..Default::default()
            },
        ),
        _ => agent_text::render(
            EventClass::P2p,
            &agent_text::WakeCtx {
                project,
                recipient: pin,
                ..Default::default()
            },
        ),
    }
}

/// Parse `--status pin=idle` pairs for the hc-mock (`__doorbell --once`).
pub fn parse_status_pair(s: &str) -> Option<(String, String)> {
    let (pin, st) = s.split_once('=')?;
    if pin.is_empty() || st.is_empty() {
        return None;
    }
    Some((pin.to_string(), st.to_string()))
}

/// bd-b2b3-serialize: reachable from `WorkspaceModel`; see the run-state
/// checkpoint log in toron-core. Serialization is a CAPABILITY here, not a
/// behaviour change: every field is a plain map/set of primitives, so a
/// round trip is exact. The reducer stays pure and untouched.
/// Why a drain was parked. `None` is a normal idle drain; `TimedOut` means the
/// events door missed its ack bound and the wake must be typed on fallback.
/// The wire form stays a bool so journals written before this split still load.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(from = "bool", into = "bool")]
pub(crate) enum EventsFallback {
    #[default]
    None,
    TimedOut,
}

impl From<bool> for EventsFallback {
    fn from(value: bool) -> Self {
        if value { Self::TimedOut } else { Self::None }
    }
}

impl From<EventsFallback> for bool {
    fn from(value: EventsFallback) -> Self {
        matches!(value, EventsFallback::TimedOut)
    }
}

/// bd-slt2n: an events-door seat's pump may never arm (bad token, MCP refusal)
/// or may not deliver inside the ack window. After this bound the doorbell
/// types the wake itself, so a seat is never left silent by a dead pump.
pub const EVENTS_ACK_BOUND_US: u64 = 30_000_000;

/// Per-pin 5/30/3 budget (D1 item 2, D4.5 home).
/// Rolling token bucket: 3 prompts per 30-min window, refilled continuously.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PinBudget {
    pub budget_minutes: u32,
    pub max_prompts: u32,
    /// unix secs of each granted prompt (rolling window)
    pub prompts: Vec<u64>,
    pub started_unix: u64,
}

impl PinBudget {
    pub fn adr_default(started_unix: u64) -> Self {
        Self::new(30, 3, started_unix)
    }

    pub fn new(budget_minutes: u32, max_prompts: u32, started_unix: u64) -> Self {
        Self {
            budget_minutes,
            max_prompts,
            prompts: Vec::new(),
            started_unix,
        }
    }

    fn window_secs(&self) -> u64 {
        u64::from(self.budget_minutes) * 60
    }

    pub fn allows(&self, now_unix: u64) -> bool {
        let window = self.window_secs();
        let recent = self
            .prompts
            .iter()
            .filter(|t| now_unix.saturating_sub(**t) < window)
            .count();
        (recent as u32) < self.max_prompts
    }

    pub fn record_at(&mut self, now_unix: u64) {
        let window = self.window_secs();
        self.prompts
            .retain(|t| now_unix.saturating_sub(*t) < window);
        self.prompts.push(now_unix);
    }
}

/// Drop injects that exceed the pin's budget (rolling). Pure model
/// transition over the map (D4.5): no clock reads, `now` arrives as a
/// parameter — replayable, refoldable.
pub fn take_allowed(
    injects: Vec<(String, String)>,
    budgets: &mut BTreeMap<String, PinBudget>,
    now_unix: u64,
) -> Vec<(String, String)> {
    take_allowed_like(injects, budgets, now_unix, 30, 3)
}

/// Budget gate with a subscription override template (D5).
pub fn take_allowed_like(
    injects: Vec<(String, String)>,
    budgets: &mut BTreeMap<String, PinBudget>,
    now_unix: u64,
    window_minutes: u32,
    max_prompts: u32,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (pin, msg) in injects {
        let b = budgets
            .entry(pin.clone())
            .or_insert_with(|| PinBudget::new(window_minutes, max_prompts, now_unix));
        if b.allows(now_unix) {
            b.record_at(now_unix);
            out.push((pin, msg));
        }
    }
    out
}

/// A job assignment wake. Only a job whose text @mentions its target reaches
/// a pane (edge triage digests plain assignments), so a pane-bound one is a
/// direct address.
pub fn is_job_wake(line: &str) -> bool {
    line.contains("a new job assignment")
}

/// Does this line carry urgency worth classifying as such (wake class, digest
/// escalation)? Broader than [`is_act_now_line`] on purpose: a peer request is
/// urgent enough to name, never urgent enough to interrupt.
pub fn is_urgent_line(line: &str) -> bool {
    matches!(
        agent_text::classify(line),
        WakeKind::ActNow | WakeKind::Peer
    ) || line.contains("URGENT steer")
        || line.contains("ack-sla-expired")
        || line.contains("unacked for")
        || line.starts_with("[reclassify]")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// bd-iu806: probe the exact live line. A kind-9 channel mention
    /// must resolve to exactly the named pin (p-tag npub or @-mention),
    /// never zero and never a stranger.
    #[test]
    fn probe_live_mention_line_targets_only_the_named_pin() {
        let mut index = SelfIndex::default();
        index.insert_pin(
            "MaroonPanther".into(),
            Some("1c0dafa197dea24b0514d5a71ea1f8d1cfba26c4beaccc0621c255f9f9bffed1".into()),
        );
        index.insert_pin(
            "ProbeCaptain".into(),
            Some("ac8c31cc74e7fb93067c0c68b06a55909a183d32b001c4e19a69989a56d59ac7".into()),
        );
        let line = r#"{"kind":9,"id":"6c07ef4d93abf9e083ad1a0eca0ac0a9127ac0aca5b4c8fd6beadc879","pubkey":"1c0dafa197dea24b0514d5a71ea1f8d1cfba26c4beaccc0621c255f9f9bffed1","content":"@ProbeCaptain hello-mention-1 probe","tags":[["h","mpchan1"],["t","e2e-mentionprobe1"],["p","ac8c31cc74e7fb93067c0c68b06a55909a183d32b001c4e19a69989a56d59ac7"]],"created_at":1796327470}"#.to_string();
        let mut targets = super::watch_targets(&line, &index);
        targets.sort();
        assert_eq!(
            targets,
            vec!["ProbeCaptain".to_string()],
            "only the mentioned pin is a target: {targets:?}"
        );
    }

    #[test]
    fn presence_word_map_is_single_sourced() {
        for w in ["idle", "done", " IDLE "] {
            assert_eq!(parse_presence_word(w), PresenceVerdict::Idle);
        }
        for w in ["working", "busy"] {
            assert_eq!(parse_presence_word(w), PresenceVerdict::Busy);
        }
        assert_eq!(parse_presence_word("blocked"), PresenceVerdict::Blocked);
        for w in ["dead", "endpoint-dead", "endpoint"] {
            assert_eq!(parse_presence_word(w), PresenceVerdict::Dead);
        }
        for w in ["", "mystery", "null"] {
            assert_eq!(parse_presence_word(w), PresenceVerdict::Unknown);
        }
    }

    #[test]
    fn doorbell_line_with_preview_appends_summary_when_non_empty() {
        let plain = super::doorbell_line_with_preview(
            EventClass::PlanePMail,
            "toron next",
            "flywheel",
            "BlueRidge",
            "",
        );
        assert!(!plain.contains("Summary:"));
        let with_summary = super::doorbell_line_with_preview(
            EventClass::PlanePMail,
            "toron next",
            "flywheel",
            "BlueRidge",
            "check the gate",
        );
        assert!(with_summary.contains("Summary: check the gate."));
    }

    #[test]
    fn fact_promotion_prefers_captain_over_wheelhouse() {
        let mut roles = BTreeMap::new();
        assert_eq!(fact_captain_pin(&roles), None);
        roles.insert("wheelhouse".into(), "PinW".into());
        assert_eq!(fact_captain_pin(&roles).as_deref(), Some("PinW"));
        roles.insert("captain".into(), "PinC".into());
        assert_eq!(fact_captain_pin(&roles).as_deref(), Some("PinC"));
        assert_eq!(fact_prompt_line("deploy"), "[wake] deploy");
        assert!(
            is_urgent_line("[reclassify] vehicle: none (topology=open) — miss"),
            "GS-048 reclassify announce must deliver"
        );
        assert!(!is_urgent_line(
            "[wake] New message in the team room. Read it with: toron channel read"
        ));
    }

    #[test]
    fn redelivery_floor_is_now_minus_24h() {
        let now = 1_700_000_000u64;
        let floor = redelivery_floor_rfc3339(now);
        let us = parse_rfc3339_micros(&floor).expect("floor parses");
        assert_eq!(us, (now - 24 * 3600) as i64 * 1_000_000, "{floor}");
        assert!(parse_rfc3339_micros(&redelivery_floor_rfc3339(10)).is_ok());
    }

    #[test]
    fn ack_sla_expired_stays_urgent() {
        let index = SelfIndex::from_pins(["BlueRidge"]);
        let line = r#"{"kind":9,"id":"ab","tags":[["p","BlueRidge"],["toron-kind","ack-sla-expired"]],"content":"sealed"}"#;
        let (class, _) = parse_watch_ndjson(line, &index).expect("ack-sla-expired must ring");
        assert_eq!(class, EventClass::PlanePUrgent);
    }

    #[test]
    fn three_per_pin_per_window_then_cut() {
        use std::collections::BTreeMap;
        let mut m: BTreeMap<String, super::PinBudget> = BTreeMap::new();
        let one = |pin: &str| vec![(pin.to_string(), "x".into())];
        for _ in 0..3 {
            assert_eq!(super::take_allowed(one("p"), &mut m, 1000).len(), 1);
        }
        assert!(super::take_allowed(one("p"), &mut m, 1001).is_empty());
        assert_eq!(super::take_allowed(one("q"), &mut m, 1001).len(), 1);
        assert_eq!(super::take_allowed(one("p"), &mut m, 1000 + 1800).len(), 1);
    }

    // ---- bd-qcnuo: plugin delivery-log rung fact keyed by mail id ----

    // ---- bd-l5vb2: one ring per mail across wake.sock + events ----

    // ---- bd-doorbell-read-fallback-cnwtr: silent defer + fresh-cursor fallback ----
}
