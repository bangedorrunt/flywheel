// governed-by: ADR-0041 (toron), build-plan §5 (Phase 2)
//! `flywheel send --via-inbox` and the loop's `__send` on the comms inbox.
//!
//! One send is:
//!
//! 1. resolve every address to an npub at the CLI edge (`npub`, `pin`, or
//!    `pin@project`); an unknown or ambiguous name is a typed error and
//!    nothing is sent;
//! 2. build one `task@1` envelope per recipient ([`task_envelope`], pure);
//! 3. append it through toron's `mail.append` effect
//!    ([`toron_core::outbox::send_and_recover`]): the intent is journaled
//!    before the append, `Durability::Durable { key = msg_id }`, and an
//!    unknown outcome is reconciled through
//!    `kernel::plan_attempt(.., &outbox::MAIL_APPEND)`, never retried blind;
//! 4. ring the recipient's pane with the constant wake line only
//!    ([`crate::pane_write::PaneWrite::WakeLine`]). No brief byte reaches a
//!    pane; the reader pulls with `toron next`.
//!
//! Idempotency: the msg id for `(sender, task id, recipient)` is recorded in
//! flywheel's intent file before toron's journal sees it, so a retry with
//! the same task id re-sends the SAME msg id ([`plan_send`]), and the log
//! appends it once. Each run mints under an epoch claimed from the log
//! itself (`InboxStore::claim_epoch`, atomic, toron#19), so two runs, in one
//! process or many, never share an epoch and flywheel keeps no lock or epoch
//! file. A claim fences every lower epoch at once, so a run whose append is
//! refused as fenced (and was therefore never delivered) mints again under a
//! fresh claim.
//!
//! A different payload under an existing msg id is `PayloadConflict`
//! (toron#18): never a replay. When a concurrent writer minted that id for
//! its own task, this run's intent never landed and is re-minted under a
//! fresh triple; the same task id with a different brief is still a hard
//! error, caught on this run's recorded intent before any send.
//!
//! Default on. Opt out with `TORON_COMMS_INBOX=0` or `[comms] inbox_log = false`.

use anyhow::{Result, anyhow};
use serde::Serialize;
use serde_json::{Value, json};
use toron_core::contracts::task_v1::TaskV1;
use toron_core::inbox::InboxStore;
#[cfg(any(test, feature = "backend-superlogical"))]
use toron_plane::backend::AgentInfo;

use crate::config::Config;
use crate::pane_write::{PaneTyper, PaneWrite, Urgency, Wm};

/// The comms flag. Absent config and an unset env are on.
/// `inbox_log = false` opts out. A set `TORON_COMMS_INBOX` wins:
/// `1|true|on` on, `0|false|off` and any other value off.
pub fn enabled(cfg: &Config) -> bool {
    toron_core::inbox::try_enabled_with(cfg.comms.as_ref().and_then(|c| c.inbox_log))
        .unwrap_or(false)
}

pub use toron_core::comms_task::{Address, SendError, parse_address};

/// One recipient's result.
#[derive(Debug, Clone, Serialize)]
pub struct SentRow {
    pub to: String,
    pub npub: String,
    pub msg_id: String,
    /// `appended`, `already-appended`, `unknown`, or `refused: ...`.
    pub state: String,
    pub offset: Option<u64>,
    /// `rung`, `no-pane`, `skipped: ...`, or `failed: ...`.
    pub wake: String,
    /// ADR-0019 D5 delivery word, from the single constructor
    /// `captain_directory::delivery_of` — never a second reading of `wake`.
    pub delivery: String,
    /// The recipient's log head after the send: the mark a ring names.
    #[serde(skip)]
    pub head: u64,
}

/// Boundary: append the task to every recipient through toron serve, the
/// only writer of the comms log. A typed refusal comes back as [`SendError`].
fn append_via_serve(
    project: &str,
    from: &str,
    to: &[String],
    task_id: &str,
    task: &TaskV1,
) -> Result<Vec<SentRow>> {
    let body = serde_json::to_value(toron_core::comms_task::TaskSend {
        project: project.to_string(),
        from: from.to_string(),
        to: to.to_vec(),
        task_id: task_id.to_string(),
        task: task.clone(),
    })?;
    let (status, v) = crate::toron_http::post_v1("/v1/task/send", &body)?;
    match status {
        200 => {
            let rows: Vec<toron_core::comms_task::SentRow> =
                serde_json::from_value(v["rows"].clone())?;
            Ok(rows
                .into_iter()
                .map(|r| SentRow {
                    to: r.to,
                    npub: r.npub,
                    msg_id: r.msg_id,
                    state: r.state,
                    offset: r.offset,
                    wake: String::new(),
                    delivery: String::new(),
                    head: r.head,
                })
                .collect())
        }
        422 => Err(serde_json::from_value::<SendError>(v["refused"].clone())?.into()),
        _ => Err(anyhow!(
            "toron serve refused the send ({status}): {}",
            v["error"].as_str().unwrap_or("no reason given")
        )),
    }
}

/// What the sender does for one recipient pane. The harness record decides
/// whether a ring is possible at all (bd-harness-caps-6r1x): typing into a
/// harness with no injection door is a wake nobody receives, so the send row
/// says so instead of reporting a ring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SendWake {
    Ring,
    /// Nothing was typed. The note lands in the send result row and names
    /// the fallback.
    Skip(String),
}

/// The one policy the sender asks. Pure; `hook_installed` is the caller's
/// reading of the operator hook file.
#[cfg(test)]
pub(crate) fn send_wake(kind: &str, hook_installed: bool) -> SendWake {
    send_wake_for(kind, None, hook_installed)
}

/// bd-f888z: the API-aware policy. A recorded opencode session selects the API
/// route (still a real Ring); otherwise the pane route decides.
pub(crate) fn send_wake_for(kind: &str, session: Option<&str>, hook_installed: bool) -> SendWake {
    match crate::harness_caps::wake_route_for_seat(kind, session, hook_installed) {
        crate::harness_caps::WakeRoute::Inject { .. } => SendWake::Ring,
        crate::harness_caps::WakeRoute::Api { .. } => SendWake::Ring,
        crate::harness_caps::WakeRoute::NoDoor(no_door) => {
            SendWake::Skip(crate::harness_caps::no_door_line(&no_door))
        }
    }
}

/// Boundary: ring one recipient with the constant wake line for its head.
/// A failed ring never re-sends the envelope; the next ring for the same
/// head is the same line.
#[cfg(test)]
pub fn ring(panes: &dyn PaneTyper, target: &str, wm: Wm) -> Result<Wm> {
    ring_with_route(panes, target, wm, "", "", None)
}

/// bd-f888z: ring with an optional pre-decided route. An `Api` route goes
/// through the transport; `Inject`/`None` type the pane as before.
pub fn ring_with_route(
    panes: &dyn PaneTyper,
    target: &str,
    wm: Wm,
    project: &str,
    pin: &str,
    route: Option<crate::harness_caps::WakeRoute>,
) -> Result<Wm> {
    // brief AmberGorge-1796300926658012: the typed line names the reader's
    // exact pull command — the same shared formatter the doorbell drain
    // renders — never the bare canonical line.
    // brief AmberGorge-1796301091737137: every directly typed ring is
    // journaled in the project log, so `doorbell why` can attribute a ring
    // no doorbell-journal row typed.
    let line = crate::pane_write::wake_line_for(wm, Urgency::Normal, project, pin, "");
    let typer_line = || {
        crate::pane_write::write(
            panes,
            target,
            &PaneWrite::WakeLine {
                wm,
                urgency: Urgency::Normal,
                project: project.to_string(),
                pin: pin.to_string(),
            },
        )
    };
    if let Some(crate::harness_caps::WakeRoute::Api { .. }) = &route {
        let r = route.expect("checked api");
        crate::harness_api::dispatch(
            &r,
            &line,
            &format!("wm-{:x}", wm.0),
            target,
            false,
            typer_line,
        )?;
    } else {
        typer_line()?;
    }
    crate::wake_measure::ring(
        crate::wake_measure::COMMS_DIRECT,
        project,
        pin,
        &format!("wm-{:x}", wm.0),
        None,
        None,
    );
    crate::log(
        project,
        crate::state::EventKind::Send,
        serde_json::json!({"op": "direct-ring", "pin": pin, "line": line}),
    );
    Ok(wm)
}

/// The comms inbox log in toron's index. toron serve owns the schema; this
/// handle reads the log and appends to it (moving those appends behind toron
/// serve is the wake work's next step).
pub fn store() -> Result<InboxStore> {
    #[cfg(test)]
    let pool = crate::mail::mailbox()
        .index_pool()
        .cloned()
        .ok_or_else(|| anyhow!("comms inbox needs the index pool"))?;
    #[cfg(not(test))]
    let pool = {
        let (_, index) = crate::mail::mailbox_roots();
        let index = index.display().to_string();
        crate::mail::block_on(toron_core::index::schema::connect(&index))?
    };
    Ok(InboxStore::new(pool))
}

/// The sender pin: `--as`, else `AGENT_NAME`. The same two rungs as the guard.
pub fn sender_token(
    from: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String, SendError> {
    crate::authority::select_agent_identity(from, env).ok_or(SendError::NoSender)
}

/// One full send from sync code (CLI and the `__send` leaf).
pub struct Request<'a> {
    pub project: &'a str,
    pub from: Option<&'a str>,
    pub to: &'a str,
    pub task_id: &'a str,
    pub task: TaskV1,
}

/// ADR-0019 D12, pure: an address naming another project is refused.
/// Mail has no steer payload to park, so a cross-project send never parks.
fn cross_project_refusal(
    req_project: &str,
    tokens: &[String],
    parsed: &[Address],
) -> Option<SendError> {
    tokens
        .iter()
        .zip(parsed.iter())
        .find_map(|(token, addr)| match addr {
            Address::Pin {
                project: Some(p), ..
            } if p.as_str() != req_project => Some(SendError::Unarrived {
                token: token.clone(),
                why: format!("address names project {p}, not {req_project}"),
            }),
            _ => None,
        })
}

/// Resolve, append once, ring. Returns the rows (one per recipient).
pub fn send(cfg: &Config, req: Request<'_>) -> Result<Vec<SentRow>> {
    if !enabled(cfg) {
        return Err(SendError::Disabled.into());
    }
    let tokens: Vec<String> = req
        .to
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if tokens.is_empty() {
        return Err(SendError::BadAddress {
            token: req.to.to_string(),
        }
        .into());
    }
    let parsed: Vec<Address> = tokens
        .iter()
        .map(|t| parse_address(t))
        .collect::<Result<_, _>>()?;
    if let Some(refusal) = cross_project_refusal(req.project, &tokens, &parsed) {
        return Err(refusal.into());
    }
    let sender_tok = sender_token(req.from, &|k| std::env::var(k).ok())?;
    let project = req.project.to_string();
    let mut rows = append_via_serve(&project, &sender_tok, &tokens, req.task_id, &req.task)?;
    #[cfg(feature = "backend-superlogical")]
    if crate::backend::resolve_plane(cfg).plane != crate::backend::Plane::Hc {
        for (row, addr) in rows.iter_mut().zip(parsed.iter()) {
            row.wake = match addr.pin() {
                None => "no-pane (npub address; Phase 3 rings by binding)".into(),
                Some(pin) => wake_via_backend(cfg, &project, pin, Wm(row.head)),
            };
        }
        let pins: Vec<Option<&str>> = parsed.iter().map(|a| a.pin()).collect();
        stamp_delivery(&project, &mut rows, &pins);
        return Ok(rows);
    }
    let mut hc = crate::hc::Client::connect(Some(&cfg.socket_path()));
    for (row, addr) in rows.iter_mut().zip(parsed.iter()) {
        row.wake = match (&mut hc, addr.pin()) {
            (_, None) => "no-pane (npub address; Phase 3 rings by binding)".into(),
            (Err(e), _) => format!("skipped: hc unavailable ({e})"),
            (Ok(c), Some(pin)) => match wake_target(c, &project, pin) {
                Err(e) => format!("no-pane ({e:#})"),
                Ok(target) => {
                    let ws = crate::find_workspace_info(c, &project).ok();
                    if doorbell_owner(&project, ws.as_ref()).is_some() {
                        "left to the doorbell host (budgeted, level-triggered)".to_string()
                    } else {
                        let entry = crate::state::load_spawn_registry(&project)
                            .into_iter()
                            .find(|e| e.mail_identity.as_deref() == Some(pin));
                        let kind = entry
                            .as_ref()
                            .and_then(|e| e.harness.as_ref())
                            .cloned()
                            .unwrap_or_default();
                        let session = entry.and_then(|e| e.harness_session);
                        match send_wake_for(
                            &kind,
                            session.as_deref(),
                            crate::harness_caps::installed_from_env(),
                        ) {
                            SendWake::Skip(note) => note,
                            SendWake::Ring => {
                                let panes = crate::pane_write::HcPanes(c);
                                let route = Some(crate::harness_caps::wake_route_for_seat(
                                    &kind,
                                    session.as_deref(),
                                    crate::harness_caps::installed_from_env(),
                                ));
                                match ring_with_route(
                                    &panes,
                                    &target,
                                    Wm(row.head),
                                    &project,
                                    pin,
                                    route,
                                ) {
                                    Ok(wm) => format!("rung wm {:x}", wm.0),
                                    Err(e) => format!("failed: {e:#}"),
                                }
                            }
                        }
                    }
                }
            },
        };
    }
    let pins: Vec<Option<&str>> = parsed.iter().map(|a| a.pin()).collect();
    stamp_delivery(&project, &mut rows, &pins);
    Ok(rows)
}

/// A live doorbell owner for this project's workspace (embedded or daemon
/// host), by its lease: the writer that rings with a budget. `None` = nobody
/// is hosting, so the sender's own ring is the only wake there is.
pub fn doorbell_owner(project: &str, workspace: Option<&crate::hc::WorkspaceInfo>) -> Option<u32> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    owner_of_workspace(&crate::config::state_dir(), project, workspace, now)
}

/// The sender's lookup for an hc workspace: by the key its doorbell host
/// was spawned under ([`host_key`]), never by the hc workspace id.
fn owner_of_workspace(
    state_dir: &std::path::Path,
    project: &str,
    workspace: Option<&crate::hc::WorkspaceInfo>,
    now: u64,
) -> Option<u32> {
    doorbell_owner_in(state_dir, project, workspace.map(host_key), now)
}

/// A doorbell host runs as `__doorbell --workspace <label>`: its pid file,
/// owner lease and inbox lease ([`crate::doorbell::inbox_owner_key`]) all
/// carry the hc workspace LABEL (prod: `owner-inbox-flywheel-flywheel.json`).
fn host_key(ws: &crate::hc::WorkspaceInfo) -> &str {
    &ws.label
}

fn doorbell_owner_in(
    state_dir: &std::path::Path,
    project: &str,
    workspace: Option<&str>,
    now: u64,
) -> Option<u32> {
    let inbox = workspace.map(crate::doorbell::inbox_owner_key);
    doorbell_rt::lease::live_leases(state_dir, now)
        .into_iter()
        .find(|(ws, l)| {
            (ws == project || Some(ws.as_str()) == workspace) && doorbell_rt::lease::is_ringer(l)
                || Some(ws) == inbox.as_ref()
        })
        .map(|(_, l)| l.pid)
}

/// Pure: the wake target pane for a pin from a backend listing. Mirrors
/// `wake_target`'s exactly-one-or-typed-error contract: a pin names its
/// block label (set by spawn/rename) or its agent name, never a substring.
#[cfg(feature = "backend-superlogical")]
pub(crate) fn backend_wake_target(agents: &[AgentInfo], pin: &str) -> Result<String, String> {
    let mut hits = agents
        .iter()
        .filter(|a| a.name.as_deref() == Some(pin) || a.display_agent.as_deref() == Some(pin));
    match (hits.next(), hits.next()) {
        (Some(a), None) => Ok(a.pane_id.clone()),
        (None, _) => Err(format!("{pin} has no pane")),
        (Some(_), Some(_)) => Err(format!("{pin} matches multiple panes; not ringing")),
    }
}

/// Sender-side wake through the selected backend: resolve the pin to its
/// block, gate on the harness door, and ring the constant line through the
/// rex typer. String in, string out, matching the hc arm's report
/// shapes (`rung wm …`, skip notes, `no-pane …`, `failed: …`).
#[cfg(feature = "backend-superlogical")]
fn wake_via_backend(cfg: &Config, project: &str, pin: &str, wm: Wm) -> String {
    let backend = match crate::backend::multiplexer_backend(cfg) {
        Ok(b) => b,
        Err(e) => return format!("skipped: backend unavailable ({e})"),
    };
    let target = match backend
        .agent_list()
        .map_err(|e| format!("no-pane ({e:#})"))
        .and_then(|agents| backend_wake_target(&agents, pin))
    {
        Ok(t) => t,
        Err(e) => return e,
    };
    let entry = crate::state::load_spawn_registry(project)
        .into_iter()
        .find(|e| e.mail_identity.as_deref() == Some(pin));
    let kind = entry
        .as_ref()
        .and_then(|e| e.harness.as_ref())
        .cloned()
        .unwrap_or_default();
    let session = entry.and_then(|e| e.harness_session);
    match send_wake_for(
        &kind,
        session.as_deref(),
        crate::harness_caps::installed_from_env(),
    ) {
        SendWake::Skip(note) => note,
        SendWake::Ring => {
            let panes = crate::pane_write::RexPanes(&*backend);
            let route = Some(crate::harness_caps::wake_route_for_seat(
                &kind,
                session.as_deref(),
                crate::harness_caps::installed_from_env(),
            ));
            match ring_with_route(&panes, &target, wm, project, pin, route) {
                Ok(wm) => format!("rung wm {:x}", wm.0),
                Err(e) => format!("failed: {e:#}"),
            }
        }
    }
}

fn wake_target(c: &mut crate::hc::Client, project: &str, pin: &str) -> Result<String> {
    let ws = crate::find_workspace(c, project)?;
    let agents = crate::resolve_agents(c, &ws, project, pin)?;
    match agents.as_slice() {
        [a] => Ok(crate::agent_target(a).to_string()),
        [] => Err(anyhow!("{pin} has no pane in {project}")),
        many => Err(anyhow!("{pin} matches {} panes; not ringing", many.len())),
    }
}

/// The rows as the CLI's JSON.
pub fn rows_json(rows: &[SentRow]) -> Value {
    json!({ "via": "inbox", "sent": rows })
}

/// ADR-0019 D5: delivery word for one sent row, from the single constructor.
/// `wake` is evidence of the prompt attempt only through this mapping —
/// a test that reads `wake` as proof of delivery must fail against
/// `delivery` instead.
fn append_of(state: &str) -> crate::captain_directory::AppendState {
    use crate::captain_directory::AppendState;
    if state == "appended" {
        AppendState::Appended
    } else if state == "already-appended" {
        AppendState::AlreadyAppended
    } else {
        AppendState::Unknown
    }
}

/// Refused appends never reach here with a prompt word; anything starting
/// `refused` is the refusal, and the delivery word stays out of it.
fn append_of_row(row: &SentRow) -> crate::captain_directory::AppendState {
    use crate::captain_directory::AppendState;
    if row.state.starts_with("refused") {
        AppendState::Refused
    } else {
        append_of(&row.state)
    }
}

/// Prompt facts read off the wake line: (live pane, prompt supported,
/// prompt outcome). `None` outcome = not asked (or not answered): no-pane,
/// skipped, left-to-host, and Skip notes never claim a prompt. A Skip note
/// (`no <cap> door for harness ...`) still means the pane was found — the
/// door is closed, not the pane gone.
fn wake_facts(wake: &str) -> (bool, bool, Option<bool>) {
    if wake.starts_with("rung") {
        (true, true, Some(true))
    } else if wake.starts_with("failed:") {
        (true, true, Some(false))
    } else if wake.contains("left to the doorbell host") {
        (true, true, None)
    } else if wake.starts_with("no-pane") || wake.starts_with("skipped:") {
        (false, false, None)
    } else if wake.starts_with("no ") && wake.contains("door for harness") {
        (true, false, None)
    } else {
        (false, false, None)
    }
}

/// Tier snapshot for one mail recipient. Turn never applies on the send
/// path (no hook fires here); hosted location comes from the binding.
fn tier_of_recipient(
    project: &str,
    pin: Option<&str>,
    live: bool,
    prompt_supported: bool,
) -> crate::captain_directory::Tier {
    use crate::captain_directory::{Tier, TierSnapshot};
    let Some(pin) = pin else {
        return Tier::Unknown;
    };
    let registry = crate::state::load_spawn_registry(project);
    let entry = registry
        .iter()
        .find(|e| e.mail_identity.as_deref() == Some(pin));
    let kind = entry.and_then(|e| e.harness.clone()).unwrap_or_default();
    let caps = crate::harness_caps::row(kind.as_str());
    let location_hosted = crate::agent_ref::binding_location_for(project, pin)
        == crate::agent_ref::BindingLocation::Hosted;
    crate::captain_directory::tier_of(&TierSnapshot {
        live_block: live,
        prompt_supported,
        hook_some: caps.is_some_and(|c| c.hook.is_some()),
        verified_some: caps.is_some_and(|c| c.verified_by.is_some()),
        pin_registered: entry.is_some(),
        location_hosted,
        has_block: live,
        inbox_enabled: true,
        rex_degraded: false,
        positive_no_receiver: false,
    })
}

/// Stamp every row's delivery word. Pure over the rows + pins; the only
/// I/O is the registry/binding reads the tier needs (same sources the
/// wake arms already consulted).
fn stamp_delivery(project: &str, rows: &mut [SentRow], pins: &[Option<&str>]) {
    use crate::captain_directory::delivery_of;
    for (row, pin) in rows.iter_mut().zip(pins.iter()) {
        let (live, prompt_supported, prompt) = wake_facts(&row.wake);
        let tier = if row.wake.starts_with("skipped:") {
            crate::captain_directory::Tier::Unknown
        } else {
            tier_of_recipient(project, *pin, live, prompt_supported)
        };
        row.delivery = delivery_of(append_of_row(row), tier, prompt)
            .as_str()
            .to_string();
    }
}

/// Pure: the `task@1` body for a free-text send (title = first line).
pub fn task_from_text(text: &str, bead: Option<&str>, scope_paths: Vec<String>) -> TaskV1 {
    let title: String = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("task")
        .chars()
        .take(120)
        .collect();
    TaskV1 {
        title,
        brief: text.to_string(),
        scope_paths,
        acceptance: Vec::new(),
        bead: bead.map(str::to_string),
    }
}

/// Pure: the deterministic task id of one loop send (so a re-executed leaf
/// re-sends the same msg id). The text digest keeps two different prompts
/// of one iteration distinct.
pub fn loop_task_id(invocation: &str, iteration: u64, name: &str, text: &str) -> String {
    use sha2::Digest;
    let d = hex::encode(&sha2::Sha256::digest(text.as_bytes())[..4]);
    format!("loop-{invocation}-{iteration}-{name}-{d}")
}

/// The loop's `__send` on the inbox (build-plan §5): the same `mail.append`
/// effect as `send --via-inbox`, no subprocess typing, no resend. Returns
/// the leaf's `SendOutcome` JSON: `landed` is the envelope fact (appended
/// once), `deduped` when a re-executed leaf found its envelope already in
/// the log.
pub fn loop_send(
    cfg: &Config,
    project: &str,
    name: &str,
    text: &str,
    task_id: &str,
) -> Result<Value> {
    let registry = crate::state::load_spawn_registry(project);
    let pin = crate::registry_entry_for_token(&registry, project, name)
        .and_then(|e| e.mail_identity.clone())
        .unwrap_or_else(|| name.to_string());
    let rows = send(
        cfg,
        Request {
            project,
            from: None,
            to: &pin,
            task_id,
            task: task_from_text(text, None, Vec::new()),
        },
    )?;
    let row = rows.first().ok_or_else(|| anyhow!("no recipient row"))?;
    let landed = row.state == "appended" || row.state == "already-appended";
    Ok(json!({
        "ok": landed,
        "name": name,
        "landed": landed,
        "status": format!("inbox:{}", row.state),
        "reason": format!("msg {} offset {:?}; wake {}", row.msg_id, row.offset, row.wake),
        "deduped": row.state == "already-appended",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn task() -> TaskV1 {
        task_from_text("Fix the doorbell\nsecret brief body", Some("bd-x"), vec![])
    }

    use toron_core::comms_task::append_task;

    async fn mem_store() -> InboxStore {
        let dir = tempfile::tempdir().unwrap().keep();
        let db = dir.join("index.sqlite");
        let pool = toron_core::index::schema::connect(&db.to_string_lossy())
            .await
            .unwrap();
        toron_core::index::schema::migrate(&pool).await.unwrap();
        InboxStore::new(pool)
    }

    async fn rows_for(store: &InboxStore, npub: &str) -> u64 {
        store.head(npub).await.unwrap()
    }

    struct Recorder(std::sync::Mutex<Vec<String>>, bool);
    impl PaneTyper for Recorder {
        fn prompt(&self, target: &str, line: &str) -> Result<()> {
            self.0.lock().unwrap().push(format!("{target} {line}"));
            if self.1 {
                Err(anyhow!("hc stall"))
            } else {
                Ok(())
            }
        }
        fn keys(&self, _: &str, _: &[&str]) -> Result<()> {
            Ok(())
        }
        fn close(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_cursor_the_host_reads_is_the_one_toron_next_commits() {
        let store = mem_store().await;
        let dir = tempfile::tempdir().unwrap();
        let rcpt = vec![("Birch".to_string(), B.to_string())];
        append_task(&store, dir.path(), A, &rcpt, "c", "t-1", &task())
            .await
            .unwrap();
        let (head, cursor) = crate::inbox_ports::head_and_cursor(&store, B).await;
        assert!(
            head > 0 && cursor == 0,
            "unread mail: head {head} > cursor 0"
        );
        let got = store.next(B, None, false).await.unwrap();
        assert_eq!(got.items.len(), 1);
        let (head2, cursor2) = crate::inbox_ports::head_and_cursor(&store, B).await;
        assert_eq!(
            (head2, cursor2),
            (head, head),
            "the ack is seen: cursor == head"
        );
        assert_eq!(
            store
                .cursor(B, toron_core::inbox::INBOX_STREAM)
                .await
                .unwrap(),
            0
        );
    }

    #[test]
    fn a_live_doorbell_lease_means_the_sender_does_not_ring() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_000_000;
        assert_eq!(doorbell_owner_in(dir.path(), "proj", None, now), None);
        let me = std::process::id();
        let lease = doorbell_rt::lease::acquire_lease(dir.path(), "proj", now).unwrap();
        assert_eq!(lease.pid, me);
        assert_eq!(doorbell_owner_in(dir.path(), "proj", None, now), Some(me));
        assert_eq!(doorbell_owner_in(dir.path(), "other", None, now), None);
        assert_eq!(
            doorbell_owner_in(dir.path(), "x", Some("proj"), now),
            Some(me)
        );
        assert_eq!(
            doorbell_owner_in(dir.path(), "proj", None, now + 1000),
            None
        );
    }

    /// Follow-up (a), the regression: a LIVE lease held by a daemon host that
    /// types nothing (comms flag) must not silence the sender; the inbox
    /// host's own lease is the ringer there.
    #[test]
    fn a_live_lease_held_by_a_no_text_daemon_does_not_silence_the_sender() {
        use doorbell_rt::lease::{KIND_NO_TEXT, acquire_lease_kind, inbox_lease_key};
        let dir = tempfile::tempdir().unwrap();
        let now = doorbell_rt::lease::unix_now();
        let held = acquire_lease_kind(dir.path(), "proj", now, Some(KIND_NO_TEXT)).unwrap();
        assert_eq!(held.pid, std::process::id(), "the holder is alive");
        assert_eq!(
            doorbell_owner_in(dir.path(), "proj", Some("proj"), now),
            None,
            "sender rings itself"
        );
        acquire_lease_kind(dir.path(), &inbox_lease_key("proj"), now, None).unwrap();
        assert_eq!(
            doorbell_owner_in(dir.path(), "proj", Some("proj"), now),
            Some(std::process::id())
        );
        assert_eq!(
            doorbell_owner_in(dir.path(), "other", Some("other"), now),
            None
        );
    }

    fn plane_ws(id: &str, label: &str) -> crate::hc::WorkspaceInfo {
        serde_json::from_value(json!({
            "workspace_id": id, "number": 1, "label": label, "focused": false,
            "pane_count": 1, "tab_count": 1, "active_tab_id": "t1", "agent_status": "idle"
        }))
        .expect("an hc workspace row")
    }

    /// rv23 S1/S2, the regression: the inbox host is spawned under the hc
    /// workspace LABEL and leases `inbox-<label>`; the sender resolved the
    /// workspace ID (`w1`) and looked up `inbox-w1`, found nobody, and rang
    /// the pane itself on every send (two wakes per send, plus one to an
    /// agent with no pane). The label differs from the id AND the project
    /// here, so no coincidence can make the lookup pass.
    #[test]
    fn the_sender_finds_the_inbox_host_by_the_workspace_label_not_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let now = doorbell_rt::lease::unix_now();
        let ws = plane_ws("w1", "flywheel-proj");
        assert_eq!(owner_of_workspace(dir.path(), "proj", Some(&ws), now), None);
        doorbell_rt::lease::acquire_lease(
            dir.path(),
            &crate::doorbell::inbox_owner_key("flywheel-proj"),
            now,
        )
        .unwrap();
        assert_eq!(
            owner_of_workspace(dir.path(), "proj", Some(&ws), now),
            Some(std::process::id()),
            "the sender must defer to the live inbox host: one wake per send"
        );
        let other = plane_ws("w1", "flywheel-other");
        assert_eq!(
            owner_of_workspace(dir.path(), "other", Some(&other), now),
            None
        );
    }

    /// bd-harness-caps-6r1x + bd-9tkm: the sender asks the harness record
    /// before typing. A row that records no door is skipped with a note; an
    /// unrecorded kind keeps its door, because the sink types into any hc
    /// pane and legacy registry rows carry no harness field at all.
    #[test]
    fn a_sender_rings_a_plane_pane_and_skips_a_row_with_no_door() {
        for kind in ["opencode", "oc", "fake", "claude", "codex", "", "widget"] {
            assert_eq!(send_wake(kind, true), SendWake::Ring, "kind {kind:?}");
        }
        let refusing = crate::harness_caps::HarnessCaps {
            inject: crate::harness_caps::Capability::unsupported(
                crate::harness_caps::Fallback::Mail,
            ),
            ..crate::harness_caps::row("opencode").expect("opencode row")
        };
        let note = match crate::harness_caps::route_for(Some(refusing), "opencode", false) {
            crate::harness_caps::WakeRoute::NoDoor(no_door) => {
                crate::harness_caps::no_door_line(&no_door)
            }
            other => panic!("a refusing row routed {other:?}"),
        };
        assert!(note.contains("fall back to mail"), "{note}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_wake_never_sends_a_second_envelope_and_rerings_the_same_line() {
        let _home = crate::config::test_state_home();
        let store = mem_store().await;
        let dir = tempfile::tempdir().unwrap();
        let rcpt = vec![("Birch".to_string(), B.to_string())];
        append_task(&store, dir.path(), A, &rcpt, "c", "t-1", &task())
            .await
            .unwrap();
        let head = rows_for(&store, B).await;
        let stalled = Recorder(Default::default(), true);
        assert!(ring(&stalled, "w1:p2", Wm(head)).is_err());
        let ok = Recorder(Default::default(), false);
        ring(&ok, "w1:p2", Wm(head)).unwrap();
        assert_eq!(rows_for(&store, B).await, head, "a ring never appends");
        let lines: Vec<String> = stalled
            .0
            .lock()
            .unwrap()
            .iter()
            .chain(ok.0.lock().unwrap().iter())
            .cloned()
            .collect();
        assert_eq!(lines[0], lines[1], "the re-ring is the same line");
        assert!(lines[0].contains("[wake]") && !lines[0].contains("secret brief body"));
        assert!(
            !lines[0].contains("Fix the doorbell"),
            "no payload in the pane"
        );
    }

    fn listed_agent(pane: &str, name: Option<&str>, display: Option<&str>) -> AgentInfo {
        AgentInfo {
            agent: None,
            agent_status: toron_plane::backend::AgentStatus::Working,
            cwd: None,
            display_agent: display.map(str::to_string),
            focused: false,
            foreground_cwd: None,
            interactive_ready: false,
            launch_pending: false,
            name: name.map(str::to_string),
            pane_id: pane.to_string(),
            revision: 0,
            state_change_seq: 0,
            completion_seq: None,
            state_labels: serde_json::Map::new(),
            tab_id: String::new(),
            terminal_id: String::new(),
            terminal_title: None,
            workspace_id: String::new(),
        }
    }

    /// The sender wake resolves a pin to exactly one block by name or
    /// display label: missing, case-drifted, substring, and ambiguous
    /// addresses all refuse instead of ringing the wrong pane.
    #[test]
    fn backend_wake_target_matches_name_or_display_exactly_once() {
        let one = vec![listed_agent("block:a", Some("TealOtter"), None)];
        assert_eq!(
            backend_wake_target(&one, "TealOtter").as_deref(),
            Ok("block:a")
        );
        let via_display = vec![listed_agent("block:b", None, Some("TealOtter"))];
        assert_eq!(
            backend_wake_target(&via_display, "TealOtter").as_deref(),
            Ok("block:b")
        );
        assert!(backend_wake_target(&[], "TealOtter").is_err());
        assert!(backend_wake_target(&one, "tealotter").is_err());
        assert!(backend_wake_target(&one, "Teal").is_err());
        let two = vec![
            listed_agent("block:a", Some("TealOtter"), None),
            listed_agent("block:c", None, Some("TealOtter")),
        ];
        assert!(backend_wake_target(&two, "TealOtter").is_err());
    }

    /// ADR-0019 D5: wake lines map to prompt facts; only a `rung` claims
    /// a prompt. Skip notes and unrecognized lines never invent one.
    #[test]
    fn wake_facts_map_only_rung_to_prompted() {
        assert_eq!(wake_facts("rung wm 1a2b"), (true, true, Some(true)));
        assert_eq!(wake_facts("failed: timeout"), (true, true, Some(false)));
        assert_eq!(
            wake_facts("left to the doorbell host (budgeted, level-triggered)"),
            (true, true, None)
        );
        assert_eq!(wake_facts("no-pane (no live block)"), (false, false, None));
        assert_eq!(
            wake_facts("skipped: backend unavailable (x)"),
            (false, false, None)
        );
        assert_eq!(
            wake_facts("no inject door for harness grok: fall back to mail (x)"),
            (true, false, None)
        );
        assert_eq!(wake_facts("mystery"), (false, false, None));
    }

    /// ADR-0019 D12: an address naming another project is refused with
    /// `unarrived`, never resolved cross-project.
    #[test]
    fn cross_project_send_is_unarrived() {
        let tokens = vec!["Pin@other".to_string(), "Pin".to_string()];
        let parsed = vec![
            Address::Pin {
                pin: "Pin".to_string(),
                project: Some("other".to_string()),
            },
            Address::Pin {
                pin: "Pin".to_string(),
                project: None,
            },
        ];
        let refusal =
            cross_project_refusal("here", &tokens, &parsed).expect("cross-project refuses");
        assert!(matches!(refusal, SendError::Unarrived { .. }));
        assert!(
            refusal.to_string().contains("unarrived"),
            "the code is the result: {refusal}"
        );
        assert!(cross_project_refusal("here", &tokens[1..], &parsed[1..]).is_none());
        assert!(cross_project_refusal("other", &tokens[..1], &parsed[..1]).is_none());
    }

    /// ADR-0019 D5: delivery comes from the single constructor, not from a
    /// reading of `wake`. A row the doorbell host owns is `queued` even
    /// though mail was accepted — a wake-only test (`wake` contains rung)
    /// does not pass on it.
    #[test]
    fn sent_rows_carry_the_delivery_word() {
        fn row(state: &str, wake: &str) -> SentRow {
            SentRow {
                to: "Pin".to_string(),
                npub: "npub".to_string(),
                msg_id: "m".to_string(),
                state: state.to_string(),
                offset: None,
                wake: wake.to_string(),
                head: 0,
                delivery: String::new(),
            }
        }
        let mut rows = vec![
            row("appended", "rung wm 1a2b"),
            row(
                "appended",
                "left to the doorbell host (budgeted, level-triggered)",
            ),
            row("appended", "failed: timeout"),
            row("refused: fenced out", "no-pane (x)"),
        ];
        let pins = vec![None, None, None, None];
        stamp_delivery("no-such-project", &mut rows, &pins);
        assert_eq!(rows[0].delivery, "woke");
        assert_eq!(rows[1].delivery, "queued");
        assert!(!rows[1].wake.contains("rung"));
        assert_eq!(rows[2].delivery, "queued");
        assert_eq!(rows[3].delivery, "denied");
    }
}

/// bd-wake-line-wm-placeholder-on26: the wake line's `wm` is the recipient's
/// recorded inbox head, not a per-pin ring counter. These tests are the
/// bead's VERIFY filter (`test --bin flywheel -- wake_only_tests`): a
/// vacuous 0-match run proves nothing, so this module must stay non-empty.
#[cfg(test)]
mod wake_only_tests {
    use super::*;
    use toron_core::comms_task::append_task;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn task() -> TaskV1 {
        task_from_text("Fix the doorbell\nsecret brief body", Some("bd-x"), vec![])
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

    struct Rec(std::sync::Mutex<Vec<String>>);
    impl PaneTyper for Rec {
        fn prompt(&self, target: &str, line: &str) -> Result<()> {
            self.0.lock().unwrap().push(format!("{target} {line}"));
            Ok(())
        }
        fn keys(&self, _: &str, _: &[&str]) -> Result<()> {
            Ok(())
        }
        fn close(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    /// Append one task and return the head toron reports for the recipient.
    async fn append_one(store: &InboxStore, task_id: &str) -> Wm {
        let dir = tempfile::tempdir().unwrap();
        let rcpt = vec![("Birch".to_string(), B.to_string())];
        let rows = append_task(store, dir.path(), A, &rcpt, "c", task_id, &task())
            .await
            .unwrap();
        assert_eq!(rows[0].state, "appended");
        Wm(rows[0].head)
    }

    /// The rung `wm` equals the recorded head, and ringing twice with no new
    /// mail repeats the same watermark — a per-ring counter would advance.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wm_is_the_recorded_head_not_a_counter() {
        let _home = crate::config::test_state_home();
        let store = mem_store().await;
        let reported = append_one(&store, "t-1").await;
        let head = store.head(B).await.unwrap();
        assert!(head > 0, "one envelope lands above the empty head");
        assert_eq!(reported, Wm(head), "the send reports the recorded head");

        let panes = Rec(std::sync::Mutex::new(Vec::new()));
        let first = ring(&panes, "pane-1", reported).unwrap();
        assert_eq!(first, Wm(head), "the rung wm is the recorded head");
        let second = ring(&panes, "pane-1", reported).unwrap();
        assert_eq!(
            second, first,
            "no new mail: the watermark repeats, a counter would not"
        );
        let lines = panes.0.lock().unwrap();
        assert_eq!(lines.len(), 2);
        let want = crate::pane_write::wake_line_for(Wm(head), Urgency::Normal, "", "", "");
        assert!(
            lines.iter().all(|l| l == &format!("pane-1 {want}")),
            "both rings type the same recorded-head line: {lines:?}"
        );
    }

    /// New mail moves the head, and the next ring follows it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wm_follows_the_log_when_new_mail_lands() {
        let _home = crate::config::test_state_home();
        let store = mem_store().await;
        let first = append_one(&store, "t-1").await;
        let panes = Rec(std::sync::Mutex::new(Vec::new()));
        let before = ring(&panes, "pane-1", first).unwrap();
        let second = append_one(&store, "t-2").await;
        let after = ring(&panes, "pane-1", second).unwrap();
        assert!(
            after > before,
            "the watermark follows the log: {before:?} -> {after:?}"
        );
        assert_eq!(after, Wm(store.head(B).await.unwrap()));
    }
}
