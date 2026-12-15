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
#[cfg(any(test, feature = "backend-superlogical"))]
use toron_plane::backend::AgentInfo;

use crate::config::Config;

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

/// `project`'s comms inbox, through toron serve: flywheel never opens
/// toron's store.
pub fn store(project: &str) -> crate::toron_inbox::RemoteInbox {
    crate::toron_inbox::RemoteInbox::for_project(project)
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

/// The wake word on every appended row: toron serve wakes the recipient.
pub const WAKE_BY_TORON: &str = "left to toron (events adapter, else a typed note)";

/// Resolve and append once. Returns the rows (one per recipient).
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
    // ADR-0049: the sender only appends. toron serve wakes the recipient,
    // through its events adapter or, without one, by a typed note.
    for row in &mut rows {
        row.wake = WAKE_BY_TORON.to_string();
    }
    stamp_delivery(&mut rows);
    Ok(rows)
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

/// Stamp every row's delivery word. Pure over the rows + pins; the only
/// I/O is the registry/binding reads the tier needs (same sources the
/// wake arms already consulted).
fn stamp_delivery(rows: &mut [SentRow]) {
    use crate::captain_directory::{Tier, delivery_of};
    for row in rows {
        row.delivery = delivery_of(append_of_row(row), Tier::Unknown, None)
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
    use toron_core::inbox::InboxStore;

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

    /// ADR-0019 D5: delivery comes from the single constructor. An appended
    /// row is `queued` (toron wakes the seat); a refused one is `denied`.
    #[test]
    fn sent_rows_carry_the_delivery_word() {
        fn row(state: &str) -> SentRow {
            SentRow {
                to: "Pin".to_string(),
                npub: "npub".to_string(),
                msg_id: "m".to_string(),
                state: state.to_string(),
                offset: None,
                wake: WAKE_BY_TORON.to_string(),
                delivery: String::new(),
            }
        }
        let mut rows = vec![
            row("appended"),
            row("already-appended"),
            row("refused: fenced out"),
        ];
        stamp_delivery(&mut rows);
        assert_eq!(rows[0].delivery, "queued");
        assert_eq!(rows[1].delivery, "queued");
        assert_eq!(rows[2].delivery, "denied");
    }
}
