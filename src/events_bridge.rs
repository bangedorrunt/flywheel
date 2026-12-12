//! SEP-3415 events-client core for harness bridges (ADR-0039 D8, bd-si4b5).
//!
//! ONE reusable client is shared by every bridge (Claude channel now; pi/omp
//! later; opencode uses its native client). It polls/streams a toron events
//! endpoint through a pluggable transport, persists a cursor per subscription,
//! dedupes by `eventId`, and handles gap/truncated + heartbeat liveness +
//! jittered reconnect. The mapping to a harness's inbound door is pure: it
//! emits only the D2 hint ("mail pending, run `toron next`"), never the body.
//!
//! Effect law: every decision is a pure function; the transport and the sink
//! are ports the caller implements. Unit tests use a fake server.

use std::collections::{HashSet, VecDeque};

/// One shared formatter with the doorbell drain: the channel hint names the
/// seat's exact pull command. See [`hint_for`].
pub fn hint_for(project: &str, pin: &str) -> String {
    doorbell_core::doorbell_line_for(
        doorbell_core::EventClass::PlanePMail,
        "toron next",
        project,
        pin,
    )
}

/// Minimum event shape a bridge needs. `payload` is intentionally opaque: the
/// mapper must not read or forward it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeEvent {
    pub id: String,
    pub kind: String,
    pub payload: String,
    /// bd-cdite: typed urgency from the occurrence's data.importance. Never
    /// parsed out of the body; `None` when the producer did not supply it.
    pub importance: Option<String>,
}

/// What a bridge sends into the harness inbound door. No body field exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelNotice {
    pub hint: String,
    /// The delivered mail's id from the occurrence payload (bd-ith5e):
    /// the identity the doorbell wake carries for the same mail.
    pub mail_id: Option<String>,
    /// bd-cdite: carried to the plugin as meta.importance so urgency is typed
    /// end to end, never inferred from the hint's words.
    pub importance: Option<String>,
    /// The bus event id (or a synthetic `gap:<cursor>`), so the doorbell/bridge
    /// pair can dedupe a seat reached by both (ADR-0039 D8). For a coalesced
    /// burst this is the FIRST event's id.
    pub event_id: String,
    /// The toron catalogue event name, used as `meta.event_name`.
    pub event_name: String,
    /// How many wake events this one hint stands for (bd-si4b5 Phase B). A
    /// burst is one hint, not one hint per event.
    pub count: usize,
}

/// Toron catalogue names that wake an agent (ADR-0039 D8) — not the invented
/// `mail|mention|...` set. `heartbeat`/`active`/`terminated` are notifications.
pub fn is_wake_event(event: &BridgeEvent) -> bool {
    matches!(
        event.kind.as_str(),
        "mail.addressed"
            | "reservation.conflict"
            | "ack_sla_expired"
            | "role.changed"
            | "policy.changed"
            | "gap"
    )
}

/// Pure event -> notice mapping. The hint is fixed; the payload/body is never
/// inspected or forwarded.
pub fn event_to_notice(event: &BridgeEvent, project: &str, pin: &str) -> Option<ChannelNotice> {
    if !is_wake_event(event) || event.id.is_empty() {
        return None;
    }
    Some(ChannelNotice {
        hint: hint_for(project, pin),
        mail_id: serde_json::from_str::<serde_json::Value>(&event.payload)
            .ok()
            .and_then(|v| {
                v.get("data")
                    .and_then(|d| d.get("mailId"))?
                    .as_str()
                    .map(str::to_string)
            }),
        event_id: event.id.clone(),
        event_name: event.kind.clone(),
        importance: event.importance.clone(),
        count: 1,
    })
}

/// Merge a burst of wake notices into ONE hint (bd-si4b5 Phase B). The first
/// event's id/name identify the batch; `count` carries the size. Callers dedupe
/// per event id before this, so a reconnect does not stack the same hint twice.
pub fn coalesce(notices: Vec<ChannelNotice>) -> Option<ChannelNotice> {
    let mut iter = notices.into_iter();
    let mut first = iter.next()?;
    let mut count = first.count;
    let mut mixed = false;
    for notice in iter {
        count += notice.count;
        mixed |= notice.event_name != first.event_name;
        // bd-cdite: a burst with any urgent mail stays urgent; dropping the bit
        // here would downgrade it at the plugin.
        if notice.importance.as_deref() == Some("urgent") {
            first.importance = Some("urgent".to_string());
        }
    }
    if mixed {
        first.event_name = "mixed".to_string();
    }
    first.count = count;
    Some(first)
}

/// One synthetic gap notice: the server reset and handed back a fresh servable
/// cursor, so the agent must re-read authoritative state via `toron next`.
pub fn gap_notice(next_cursor: &str, project: &str, pin: &str) -> ChannelNotice {
    ChannelNotice {
        hint: hint_for(project, pin),
        mail_id: None,
        event_id: format!("gap:{next_cursor}"),
        event_name: "gap".to_string(),
        importance: None,
        count: 1,
    }
}

/// Bounded eventId dedupe as a FIFO: at cap, evict the OLDEST id, not the whole
/// set. Clearing everything made a reconnect right after a clear ring
/// duplicates.
#[derive(Debug, Default)]
pub struct Deduper {
    order: VecDeque<String>,
    seen: HashSet<String>,
    cap: usize,
}

impl Deduper {
    pub fn new(cap: usize) -> Self {
        Self {
            order: VecDeque::new(),
            seen: HashSet::new(),
            cap: cap.max(1),
        }
    }

    /// True only the first time an id is seen.
    pub fn is_new(&mut self, id: &str) -> bool {
        if self.seen.contains(id) {
            return false;
        }
        if self.order.len() >= self.cap
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        self.order.push_back(id.to_string());
        self.seen.insert(id.to_string());
        true
    }
}

/// One poll result. `gap`/`truncated` are NOT errors: SEP-3415 says the server
/// already reset and returned a fresh servable cursor in `next_cursor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub events: Vec<BridgeEvent>,
    pub next_cursor: String,
    pub gap: bool,
    pub truncated: bool,
}

impl Page {
    pub fn needs_resync(&self) -> bool {
        self.gap || self.truncated
    }
}

/// A command the pure layer emits; the interpreter performs it. Hints are
/// emitted BEFORE the cursor is journaled: for a wake hint that is at-least-once
/// delivery — a crash between them replays from the old cursor and the
/// eventId deduper absorbs the duplicate. (Opposite of an exactly-once ledger.)
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeCmd {
    Emit(ChannelNotice),
    JournalCursor(String),
}

/// Pure fold of one page into commands + the next cursor. Dedupe is applied
/// here, so the interpreter has no decision logic. A gap/truncated page still
/// delivers its events AND emits one gap hint, then journals the fresh cursor.
pub fn apply_page(
    deduper: &mut Deduper,
    cursor: &mut String,
    page: &Page,
    project: &str,
    pin: &str,
) -> Vec<BridgeCmd> {
    let mut cmds = Vec::new();
    if page.needs_resync() && deduper.is_new(&format!("gap:{}", page.next_cursor)) {
        cmds.push(BridgeCmd::Emit(gap_notice(&page.next_cursor, project, pin)));
    }
    let mut burst: Vec<ChannelNotice> = Vec::new();
    for event in &page.events {
        if deduper.is_new(&event.id)
            && let Some(notice) = event_to_notice(event, project, pin)
        {
            burst.push(notice);
        }
    }
    // One page or burst is ONE hint, regardless of how many wake events it
    // carried (bd-si4b5 Phase B). The gap hint stays separate.
    if let Some(notice) = coalesce(burst) {
        cmds.push(BridgeCmd::Emit(notice));
    }
    if !page.next_cursor.is_empty() {
        *cursor = page.next_cursor.clone();
        cmds.push(BridgeCmd::JournalCursor(page.next_cursor.clone()));
    }
    cmds
}

/// The notices carried by a command list (for callers that only need the
/// harness-visible half).
pub fn notices_of(cmds: &[BridgeCmd]) -> Vec<ChannelNotice> {
    cmds.iter()
        .filter_map(|c| match c {
            BridgeCmd::Emit(n) => Some(n.clone()),
            _ => None,
        })
        .collect()
}

/// Jittered reconnect delay in millis (exponential backoff + bounded jitter).
/// Pure: the jitter comes from `rand_unit` in `[0, 1)`, supplied by the caller.
pub fn reconnect_delay_ms(attempt: u32, base_ms: u64, cap_ms: u64, rand_unit: f64) -> u64 {
    let shift = attempt.min(16);
    let backoff = base_ms.saturating_mul(1u64 << shift).min(cap_ms);
    let jitter = (rand_unit.clamp(0.0, 0.9999) * backoff as f64) as u64;
    (backoff / 2 + jitter).min(cap_ms)
}

/// Heartbeat liveness: a stream is dead after 3 missed heartbeat intervals.
pub fn heartbeat_dead(last_hb_ms: u64, now_ms: u64, interval_ms: u64) -> bool {
    now_ms.saturating_sub(last_hb_ms) > interval_ms.saturating_mul(3)
}

/// The transport port. Phase A tests and the stdio seam use a fake; Phase B
/// wires toron's `events/poll` / `events/stream` through the same trait.
pub trait EventsTransport {
    fn poll(&self, subscription: &str, cursor: &str) -> Result<Page, String>;
}

/// One interpreter tick: poll once and fold the page into commands. Pure except
/// for the injected transport; no clock, env, or global state.
pub fn tick<T: EventsTransport + ?Sized>(
    transport: &T,
    subscription: &str,
    deduper: &mut Deduper,
    cursor: &mut String,
    project: &str,
    pin: &str,
) -> Result<Vec<BridgeCmd>, String> {
    let page = transport.poll(subscription, cursor)?;
    Ok(apply_page(deduper, cursor, &page, project, pin))
}

/// The MCP method a bridge declares at `initialize`.
pub const CHANNEL_CAPABILITY: &str = "claude/channel";

/// Protocol revisions. Claude Code skips a channel negotiated on a modern
/// revision ("negotiated a modern protocol revision with no unsolicited
/// notification path"), so a bridge must answer with a pre-2026-07-28 date.
const MODERN_REVISION: &str = "2026-07-28";
const FALLBACK_REVISION: &str = "2025-11-25";

/// Pure JSON-RPC `initialize` result. Claude reads the capability under
/// `capabilities.experimental["claude/channel"]`; a top-level key is ignored
/// ("server did not declare claude/channel capability"). The version echoes a
/// client below the modern threshold, otherwise pins to a safe pre-threshold
/// date. No tool list, no body surface — only the channel door.
pub fn initialize_result(client_version: Option<&str>) -> serde_json::Value {
    let negotiated = match client_version {
        Some(v) if !v.is_empty() && v < MODERN_REVISION => v.to_string(),
        _ => FALLBACK_REVISION.to_string(),
    };
    serde_json::json!({
        "protocolVersion": negotiated,
        "capabilities": { "experimental": { CHANNEL_CAPABILITY: {} } },
        "serverInfo": { "name": "flywheel-events-bridge", "version": "1" }
    })
}

/// Pure mapping: one channel notice -> a JSON-RPC notification. Claude
/// validates `params` as `{content: string, meta?: Record<string,string>}` —
/// content is the hint STRING (not an array) and meta carries the ids. Never
/// the event body.
pub fn notice_to_rpc(notice: &ChannelNotice) -> serde_json::Value {
    let mut meta = serde_json::json!({
        "event_id": notice.event_id,
        "event_name": notice.event_name,
        "count": notice.count.to_string()
    });
    // bd-cdite: carry typed urgency across the wire. The plugin reads
    // meta.importance; absent means normal.
    if let Some(importance) = &notice.importance {
        meta["importance"] = serde_json::json!(importance);
    }
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/claude/channel",
        "params": {
            "content": notice.hint,
            "meta": meta
        }
    })
}

/// The result of one interpreter step the stdio server performs.
pub struct BridgeStep {
    pub notifications: Vec<serde_json::Value>,
    pub reconnect_ms: Option<u64>,
    pub dead: bool,
    /// The pure commands behind the notifications, so the interpreter can
    /// journal the cursor (emit-first, journal-after) without re-polling.
    pub cmds: Vec<BridgeCmd>,
}

/// Timing inputs for a step, bundled so the interpreter call stays small.
pub struct BridgeTiming {
    pub last_hb_ms: u64,
    pub now_ms: u64,
    pub interval_ms: u64,
    pub attempt: u32,
    pub rand_unit: f64,
}

/// One full interpreter step: liveness + reconnect timing + a poll + the RPC
/// notifications. Pure except for the injected transport. This is what the
/// `mcp-events` loop calls, so every core decision is wired into production.
pub fn bridge_step<T: EventsTransport + ?Sized>(
    transport: &T,
    subscription: &str,
    deduper: &mut Deduper,
    cursor: &mut String,
    timing: &BridgeTiming,
    project: &str,
    pin: &str,
) -> Result<BridgeStep, String> {
    let dead = heartbeat_dead(timing.last_hb_ms, timing.now_ms, timing.interval_ms);
    let reconnect_ms =
        dead.then(|| reconnect_delay_ms(timing.attempt, 500, 30_000, timing.rand_unit));
    let cmds = tick(transport, subscription, deduper, cursor, project, pin)?;
    let notifications = notices_of(&cmds).iter().map(notice_to_rpc).collect();
    Ok(BridgeStep {
        notifications,
        reconnect_ms,
        dead,
        cmds,
    })
}

/// One SEP-3415 stream notification after routing (ADR-0039 D7, bd-si4b5 Phase
/// B). Pure decode of one SSE `data:` JSON line; the real transport feeds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamFrame {
    pub method: String,
    pub event_id: String,
    pub event_name: String,
    /// bd-cdite: occurrence data.importance, forwarded to BridgeEvent.
    pub importance: Option<String>,
    pub cursor: Option<String>,
    pub terminated: bool,
    /// Final: a gap rides on `notifications/events/active` with truncated=true.
    pub truncated: bool,
}

/// Decode one `data:` payload from toron's `events/stream` SSE response.
/// Returns `None` for anything not routed to `subscription` (another sub's
/// frames, the JSON-RPC result echo, malformed lines). Heartbeats decode with
/// empty ids so the caller can refresh liveness without emitting a hint.
pub fn decode_stream_frame(data: &str, subscription: &str) -> Option<StreamFrame> {
    let v: serde_json::Value = serde_json::from_str(data).ok()?;
    let method = v.get("method")?.as_str()?.to_string();
    if !method.starts_with("notifications/events/") {
        return None;
    }
    let params = v.get("params")?;
    let routed = params
        .get("_meta")
        .and_then(|m| m.get("io.modelcontextprotocol/subscriptionId"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if routed != subscription {
        return None;
    }
    let str_field = |key: &str| {
        params
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let cursor = {
        let c = str_field("cursor");
        (!c.is_empty()).then_some(c)
    };
    let (event_id, event_name, importance) = match method.as_str() {
        "notifications/events/event" => {
            // Final: occurrence fields are the params themselves; tolerate the
            // old nested "event" during the transition (G13 constraint a).
            let event = params.get("event").unwrap_or(params);
            let id = event
                .get("eventId")
                .or_else(|| event.get("event_id"))
                .or_else(|| event.get("id"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string();
            let name = event
                .get("name")
                .or_else(|| event.get("kind"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string();
            // bd-cdite: the occurrence carries typed urgency in data.importance.
            let importance = event
                .get("data")
                .and_then(|d| d.get("importance"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            (id, name, importance)
        }
        "notifications/events/active" => (
            format!("gap:{}", cursor.as_deref().unwrap_or("")),
            "gap".to_string(),
            None,
        ),
        _ => (String::new(), String::new(), None),
    };
    Some(StreamFrame {
        terminated: method == "notifications/events/terminated",
        truncated: params
            .get("truncated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        method,
        event_id,
        event_name,
        importance,
        cursor,
    })
}

/// A no-op transport for Phase A's stdio seam: no events until Phase B (bd-o4bgx)
/// wires the real toron client. Keeps the one core compiled and exercised.
pub struct NoopTransport;
impl EventsTransport for NoopTransport {
    fn poll(&self, _sub: &str, _cursor: &str) -> Result<Page, String> {
        Ok(Page {
            events: vec![],
            next_cursor: String::new(),
            gap: false,
            truncated: false,
        })
    }
}

/// bd-tdpix: delegate to the ONE atomic claim module shared with the doorbell
/// and pi extension. O_CREAT|O_EXCL picks exactly one winner per bus event id.
pub fn rung_once(state_dir: &std::path::Path, event_id: &str) -> bool {
    crate::wake_rung::claim(state_dir, event_id)
}

/// One decision for both delivery paths: a notice rings only when its bus
/// event id wins the shared atomic claim. The doorbell (bd-f888z) claims the
/// same marker before it prompts, so a native hint and a fallback prompt for
/// one event produce one turn, not two.
pub fn should_ring(state_dir: &std::path::Path, notice: &serde_json::Value) -> bool {
    let event_id = notice
        .get("params")
        .and_then(|p| p.get("meta"))
        .and_then(|m| m.get("event_id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    event_id.is_empty() || rung_once(state_dir, event_id)
}

/// bd-o1z4m: the stdio proxy answers `events/list` locally so opencode's
/// native client can discover subscriptions before it subscribes.
pub fn native_list_result() -> serde_json::Value {
    let names = [
        "mail.addressed",
        "reservation.conflict",
        "ack_sla_expired",
        "role.changed",
        "policy.changed",
        "gap",
    ];
    let rows: Vec<serde_json::Value> = names
        .iter()
        .map(|name| {
            serde_json::json!({
                "name": name,
                "description": name,
                "delivery": ["poll"],
                "inputSchema": {"type": "object", "properties": {"project": {"type": "string"}}},
                "payloadSchema": {"type": "object", "properties": {"event_id": {"type": "string"}}},
            })
        })
        .collect();
    serde_json::json!({ "events": rows })
}

/// The local subscription result echoes the pin as the subscription id; the
/// upstream toron subscription was already opened at proxy startup.
pub fn native_subscribe_result(
    subscription: &str,
    cursor: &str,
    expires_us: i64,
) -> serde_json::Value {
    serde_json::json!({
        "id": subscription,
        "expiresAt": expires_us,
        "cursor": cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(id: &str, kind: &str) -> BridgeEvent {
        BridgeEvent {
            id: id.into(),
            kind: kind.into(),
            payload: "SECRET BODY MUST NOT LEAK".into(),
            importance: None,
        }
    }

    /// brief AmberGorge-1796300926658012: the channel hint names the seat's
    /// exact pull command. A bare "toron next" guesses the project and
    /// strands a seat whose repo differs from its project.
    #[test]
    fn channel_hint_names_the_exact_pull_command() {
        let line = hint_for("toron", "LagunaMar");
        assert!(
            line.contains("toron next --project toron --as LagunaMar"),
            "one shared formatter with the doorbell drain: {line}"
        );
        let n = event_to_notice(&ev("e1", "mail.addressed"), "toron", "LagunaMar")
            .expect("wake event maps");
        assert!(
            n.hint.contains("toron next --project toron --as LagunaMar"),
            "the mapped notice names the seat's exact pull command: {}",
            n.hint
        );
    }

    #[test]
    fn notice_never_carries_the_body() {
        let n = event_to_notice(&ev("e1", "mail.addressed"), "", "").expect("wake event maps");
        assert_eq!(n.hint, hint_for("", ""));
        assert_eq!(n.event_name, "mail.addressed");
        assert!(!format!("{n:?}").contains("SECRET BODY"), "{n:?}");
        assert!(event_to_notice(&ev("e2", "heartbeat"), "", "").is_none());
        assert!(
            event_to_notice(&ev("e3", "mail"), "", "").is_none(),
            "old kind rejected"
        );
    }

    #[test]
    fn dedupe_suppresses_repeated_event_ids() {
        let mut d = Deduper::new(16);
        assert!(d.is_new("e1"));
        assert!(!d.is_new("e1"));
        assert!(d.is_new("e2"));
    }

    #[test]
    fn dedupe_evicts_oldest_not_the_whole_set() {
        let mut d = Deduper::new(2);
        assert!(d.is_new("a"));
        assert!(d.is_new("b"));
        assert!(d.is_new("c")); // evicts a
        assert!(d.is_new("a")); // a is new again
        assert!(!d.is_new("c")); // b and c still remembered
    }

    #[test]
    fn a_burst_of_wake_events_is_one_hint_with_a_count() {
        let mut d = Deduper::new(16);
        let mut c = "c0".to_string();
        let cmds = apply_page(
            &mut d,
            &mut c,
            &Page {
                events: vec![
                    ev("e1", "mail.addressed"),
                    ev("e2", "mail.addressed"),
                    ev("e3", "role.changed"),
                ],
                next_cursor: "c1".into(),
                gap: false,
                truncated: false,
            },
            "",
            "",
        );
        let notices = notices_of(&cmds);
        assert_eq!(notices.len(), 1, "a burst is one hint: {notices:?}");
        assert_eq!(notices[0].count, 3);
        assert_eq!(notices[0].event_id, "e1");
        assert_eq!(notices[0].event_name, "mixed");
        let rpc = notice_to_rpc(&notices[0]);
        assert_eq!(rpc["params"]["meta"]["count"], "3");
        assert!(!rpc.to_string().contains("SECRET BODY"));
    }

    #[test]
    fn gap_delivers_events_and_advances_cursor_with_gap_hint() {
        let mut d = Deduper::new(16);
        let mut c = "c0".to_string();
        let page = Page {
            events: vec![ev("e1", "mail.addressed")],
            next_cursor: "c1".into(),
            gap: true,
            truncated: false,
        };
        let cmds = apply_page(&mut d, &mut c, &page, "", "");
        assert_eq!(c, "c1", "gap advances to the fresh cursor");
        let notices = notices_of(&cmds);
        assert_eq!(notices.len(), 2);
        assert!(notices.iter().any(|n| n.event_name == "gap"));
        assert!(notices.iter().any(|n| n.event_id == "e1"));
    }

    #[test]
    fn truncated_page_also_advances_and_emits_gap_hint() {
        let mut d = Deduper::new(16);
        let mut c = "c0".to_string();
        let cmds = apply_page(
            &mut d,
            &mut c,
            &Page {
                events: vec![],
                next_cursor: "c2".into(),
                gap: false,
                truncated: true,
            },
            "",
            "",
        );
        assert_eq!(c, "c2");
        assert_eq!(notices_of(&cmds).len(), 1);
    }

    #[test]
    fn emits_before_journal_cursor() {
        let mut d = Deduper::new(16);
        let mut c = "c0".to_string();
        let cmds = apply_page(
            &mut d,
            &mut c,
            &Page {
                events: vec![ev("e1", "mail.addressed")],
                next_cursor: "c7".into(),
                gap: false,
                truncated: false,
            },
            "",
            "",
        );
        assert!(matches!(cmds.first(), Some(BridgeCmd::Emit(_))), "{cmds:?}");
        assert!(matches!(cmds.last(), Some(BridgeCmd::JournalCursor(x)) if x == "c7"));
    }

    #[test]
    fn reconnect_backoff_is_jittered_and_bounded() {
        let a = reconnect_delay_ms(0, 100, 5000, 0.0);
        let b = reconnect_delay_ms(0, 100, 5000, 0.9);
        assert!(b > a, "jitter spreads retries: {a} {b}");
        assert_eq!(reconnect_delay_ms(20, 100, 5000, 0.5), 5000);
    }

    #[test]
    fn heartbeat_dead_after_three_intervals() {
        assert!(!heartbeat_dead(1000, 3000, 1000));
        assert!(!heartbeat_dead(1000, 3999, 1000));
        assert!(heartbeat_dead(1000, 4001, 1000));
    }

    struct FakeServer {
        pages: Vec<Page>,
    }
    impl EventsTransport for FakeServer {
        fn poll(&self, _sub: &str, _cursor: &str) -> Result<Page, String> {
            Ok(self.pages.first().cloned().unwrap_or(Page {
                events: vec![],
                next_cursor: String::new(),
                gap: false,
                truncated: false,
            }))
        }
    }

    #[test]
    fn tick_uses_the_transport_and_folds_purely() {
        let server = FakeServer {
            pages: vec![Page {
                events: vec![ev("x1", "mail.addressed")],
                next_cursor: "c9".into(),
                gap: false,
                truncated: false,
            }],
        };
        let mut d = Deduper::new(8);
        let mut c = "c0".into();
        let cmds = tick(&server, "sub-1", &mut d, &mut c, "toron", "LagunaMar").expect("tick");
        assert_eq!(notices_of(&cmds).len(), 1);
        assert_eq!(c, "c9");
        assert!(
            notices_of(&cmds)
                .iter()
                .all(|n| n.hint.contains("toron next --project toron --as LagunaMar")),
            "the tick's hint names the seat: {cmds:?}"
        );
    }

    #[test]
    fn bridge_step_wires_liveness_and_notifications() {
        let server = FakeServer {
            pages: vec![Page {
                events: vec![ev("x1", "mail.addressed")],
                next_cursor: "c9".into(),
                gap: false,
                truncated: false,
            }],
        };
        let mut d = Deduper::new(8);
        let mut c = "c0".into();
        let step = bridge_step(
            &server,
            "sub-1",
            &mut d,
            &mut c,
            &BridgeTiming {
                last_hb_ms: 1000,
                now_ms: 5000,
                interval_ms: 1000,
                attempt: 1,
                rand_unit: 0.5,
            },
            "",
            "",
        )
        .expect("step");
        assert!(step.dead, "4 intervals without heartbeat is dead");
        assert!(
            step.reconnect_ms.is_some(),
            "dead stream schedules reconnect"
        );
        assert_eq!(step.notifications.len(), 1);
    }

    #[test]
    fn stream_frames_are_routed_by_subscription_and_decoded() {
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/events/event",
            "params": {
                "_meta": {"io.modelcontextprotocol/subscriptionId": "sub-1"},
                "event": {"event_id": "e7", "name": "mail.addressed", "body": "SECRET"}
            }
        })
        .to_string();
        let decoded = decode_stream_frame(&frame, "sub-1").expect("routed frame");
        assert_eq!(decoded.event_id, "e7");
        assert_eq!(decoded.event_name, "mail.addressed");
        assert!(!decoded.terminated);
        assert!(
            decode_stream_frame(&frame, "other-sub").is_none(),
            "a frame for another subscription is ignored"
        );
        assert!(
            !format!("{decoded:?}").contains("SECRET"),
            "the event body never crosses the decode seam"
        );
    }

    #[test]
    fn gap_and_terminated_frames_carry_the_fresh_cursor() {
        let gap = serde_json::json!({
            "method": "notifications/events/active",
            "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": "s"}, "cursor": "42", "truncated": true, "heartbeatMs": 15000}
        })
        .to_string();
        let frame = decode_stream_frame(&gap, "s").expect("gap");
        assert_eq!(frame.event_id, "gap:42");
        assert_eq!(frame.cursor.as_deref(), Some("42"));
        let term = serde_json::json!({
            "method": "notifications/events/terminated",
            "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": "s"}, "cursor": "43"}
        })
        .to_string();
        let frame = decode_stream_frame(&term, "s").expect("terminated");
        assert!(frame.terminated);
        assert_eq!(frame.cursor.as_deref(), Some("43"));
    }

    #[test]
    fn initialize_capability_is_under_experimental() {
        let init = initialize_result(None);
        assert!(
            init["capabilities"]["experimental"][CHANNEL_CAPABILITY].is_object(),
            "must declare under capabilities.experimental: {init}"
        );
        assert!(
            init["capabilities"][CHANNEL_CAPABILITY].is_null(),
            "top-level key must be absent: {init}"
        );
    }

    #[test]
    fn initialize_echoes_old_version_and_falls_back_for_modern() {
        let old = initialize_result(Some("2024-11-05"));
        assert_eq!(old["protocolVersion"], "2024-11-05");
        let modern = initialize_result(Some("2026-07-28"));
        assert_eq!(modern["protocolVersion"], FALLBACK_REVISION);
        let none = initialize_result(None);
        assert_eq!(none["protocolVersion"], FALLBACK_REVISION);
    }

    #[test]
    fn native_proxy_round_trip_against_a_fake_toron() {
        // initialize -> subscribe -> poll, the three calls opencode's native
        // client makes against the stdio proxy (bd-o1z4m). No live daemon.
        let dir = tempfile::tempdir().expect("tempdir");
        let init = initialize_result(Some(super::MODERN_REVISION));
        assert!(
            init["protocolVersion"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "initialize returns a protocol version"
        );
        let sub = native_subscribe_result("ScarletCove", "c0", 1234);
        let (id, _, cursor) =
            crate::events_client::subscription_from_result(&sub).expect("subscribe result parses");
        assert_eq!(id, "ScarletCove");
        assert_eq!(cursor, "c0");

        let server = FakeServer {
            pages: vec![Page {
                events: vec![ev("e9", "mail.addressed")],
                next_cursor: "c1".into(),
                gap: false,
                truncated: false,
            }],
        };
        let mut deduper = Deduper::new(8);
        let mut c = cursor;
        let timing = BridgeTiming {
            last_hb_ms: 0,
            now_ms: 0,
            interval_ms: 1000,
            attempt: 0,
            rand_unit: 0.0,
        };
        let step = bridge_step(&server, &id, &mut deduper, &mut c, &timing, "", "").expect("poll");
        assert_eq!(
            step.notifications.len(),
            1,
            "one hint for one addressed mail"
        );
        assert!(super::rung_once(dir.path(), "e9"), "native path rings once");
        assert!(!super::rung_once(dir.path(), "e9"), "fallback stays silent");
    }

    #[test]
    fn one_event_id_rings_once_across_both_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let notice = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/claude/channel",
            "params": {"content": "hint", "meta": {"event_id": "evt-42"}},
        });
        assert!(
            super::should_ring(dir.path(), &notice),
            "the native stream rings first"
        );
        assert!(
            !super::should_ring(dir.path(), &notice),
            "the doorbell fallback must stay silent for the same event"
        );
        let marker = dir.path().join("wake-rung").join("evt-42.rung");
        assert!(marker.is_file(), "one shared claim marker per bus event id");
        let other = serde_json::json!({ "params": { "meta": { "event_id": "evt-43" } } });
        assert!(super::should_ring(dir.path(), &other), "a new event rings");
    }

    #[test]
    fn native_subscribe_result_matches_the_client_parser() {
        let v = native_subscribe_result("ScarletCove", "cur-1", 1234);
        let (id, expires, cursor) = crate::events_client::subscription_from_result(&v)
            .expect("the proxy result must parse with the real client parser");
        assert_eq!(id, "ScarletCove");
        assert_eq!(expires, 1234);
        assert_eq!(cursor, "cur-1");
    }

    #[test]
    fn native_list_result_has_six_hint_only_rows() {
        let v = native_list_result();
        let rows = v["events"].as_array().expect("events array");
        assert_eq!(rows.len(), 6);
        assert!(
            rows.iter()
                .all(|r| { r["payloadSchema"]["properties"]["event_id"]["type"] == "string" }),
            "hint payload carries an event_id string field"
        );
    }

    #[test]
    fn notice_rpc_schema_is_string_content_plus_meta() {
        let n = event_to_notice(&ev("e1", "mail.addressed"), "", "").unwrap();
        let rpc = notice_to_rpc(&n);
        assert_eq!(
            rpc["params"]["content"],
            serde_json::json!(hint_for("", ""))
        );
        assert!(
            rpc["params"]["content"].is_string(),
            "content is a string: {rpc}"
        );
        assert_eq!(rpc["params"]["meta"]["event_id"], "e1");
        assert_eq!(rpc["params"]["meta"]["event_name"], "mail.addressed");
        assert!(rpc.get("eventId").is_none(), "no top-level eventId: {rpc}");
        assert!(!rpc.to_string().contains("SECRET BODY"), "{rpc}");
    }

    /// bd-krzqu: the Claude plugin test must drive the frame the proxy really
    /// emits, never a hand-written one. This pins the checked-in fixture to
    /// `notice_to_rpc` itself, so a wire change cannot leave the plugin test
    /// green against a dead contract.
    #[test]
    fn proxy_notice_fixture_is_the_real_renderer_output() {
        let n =
            event_to_notice(&ev("evt-proxy-1", "mail.addressed"), "", "").expect("wake event maps");
        let real = notice_to_rpc(&n);
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/proxy-notice.json"))
                .expect("fixture is JSON");
        assert_eq!(real, fixture, "the fixture must be the proxy's real frame");
    }

    /// bd-cdite: importance from an urgent occurrence survives decode -> notice
    /// -> JSON-RPC meta. This is the flywheel half of the typed urgency chain.
    #[test]
    fn occurrence_importance_survives_the_bridge_to_the_wire() {
        let occurrence = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/events/event",
            "params": {
                "_meta": { "io.modelcontextprotocol/subscriptionId": "ScarletCove" },
                "eventId": "evt-urgent-1",
                "name": "mail.addressed",
                "data": { "project": "flywheel", "importance": "urgent" },
                "cursor": "7"
            }
        })
        .to_string();
        let frame = decode_stream_frame(&occurrence, "ScarletCove").expect("frame decodes");
        assert_eq!(frame.importance.as_deref(), Some("urgent"));
        let notice = event_to_notice(
            &BridgeEvent {
                id: frame.event_id,
                kind: frame.event_name,
                payload: String::new(),
                importance: frame.importance,
            },
            "",
            "",
        )
        .expect("wake event maps");
        assert_eq!(notice.importance.as_deref(), Some("urgent"));
        let rpc = notice_to_rpc(&notice);
        assert_eq!(rpc["params"]["meta"]["importance"], "urgent");

        // The checked-in urgent fixture is the proxy's real frame too.
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/proxy-notice-urgent.json"))
                .expect("fixture is JSON");
        assert_eq!(
            rpc, fixture,
            "the urgent fixture must be the proxy's real frame"
        );
    }

    #[test]
    fn coalescing_a_burst_keeps_an_urgent_member_urgent() {
        let mut urgent = ev("e-urgent", "mail.addressed");
        urgent.importance = Some("urgent".into());
        let notices = vec![
            event_to_notice(&ev("e1", "mail.addressed"), "", "").unwrap(),
            event_to_notice(&urgent, "", "").unwrap(),
        ];
        let merged = coalesce(notices).expect("coalesced");
        assert_eq!(merged.importance.as_deref(), Some("urgent"));
    }
}
