//! The turn-end hook: what `fw hook <event>` decides and prints, and how a
//! harness process runs that hook. A tool call's end is reported too (the
//! boundary where shared facts and steering arrive later); it decides nothing. Transport-free: the conductor supplies the
//! facts, this module supplies the decision and its wire shape.

use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::str::FromStr;

use serde_json::{Value, json};

/// The pane env var that names the session to every `fw` call a harness or
/// its hook makes.
pub const SESSION_ENV: &str = "FW_SESSION";

/// Blocks a session gets without `fw done` or `fw need` before it is stuck.
pub const MAX_BLOCKS: u32 = 3;

/// The nudge a block carries when no message is queued.
pub const NUDGE: &str = "You have not finished. Run `fw done --json '<result>'` when the task is done, or `fw need <kind> \"<what>\"` when you are blocked.";
/// The nudge of a crew in tree mode, whose work ends when it lands.
pub const TREE_NUDGE: &str = "Your work has not landed. Send your program (or only the correction) with `fw try`, or run `fw need help \"<what>\"` when you are blocked.";

/// A hook event, as `fw hook <event>` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    /// The harness is about to end its turn (claude `Stop`, pi `agent_settled`).
    TurnEnd,
    /// The turn failed (claude `StopFailure`, pi `aborted`).
    Failure,
    /// The provider failed and the harness retries by itself (pi `auto_retry_start`).
    Retry,
    /// The context is about to be compacted (claude `PreCompact`, pi `session_before_compact`).
    Compact,
    /// The session ended (claude `SessionEnd`).
    SessionEnd,
    /// A tool call finished (claude `PostToolUse`, pi `tool_execution_end`).
    ToolEnd,
}

impl HookEvent {
    pub const ALL: [Self; 6] = [
        Self::TurnEnd,
        Self::Failure,
        Self::Retry,
        Self::Compact,
        Self::SessionEnd,
        Self::ToolEnd,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TurnEnd => "turn-end",
            Self::Failure => "failure",
            Self::Retry => "retry",
            Self::Compact => "compact",
            Self::SessionEnd => "session-end",
            Self::ToolEnd => "tool-end",
        }
    }
}

impl FromStr for HookEvent {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|e| e.as_str() == s)
            .ok_or_else(|| format!("unknown hook event `{s}`"))
    }
}

/// One hook call as the `fw` binary receives it: `fw hook <event> [arg]` with
/// the harness's JSON payload on stdin. `arg` is the matcher the generated
/// hook file baked in (claude `StopFailure` error kinds).
#[derive(Debug, Clone, PartialEq)]
pub struct HookCall {
    pub event: HookEvent,
    pub arg: Option<String>,
    pub payload: Value,
}

impl HookCall {
    /// Parse the words after `fw hook` and the stdin payload (empty or not
    /// JSON reads as `null`).
    pub fn parse(args: &[String], stdin: &str) -> Result<Self, String> {
        let (event, rest) = args.split_first().ok_or("fw hook needs an event")?;
        Ok(Self {
            event: event.parse()?,
            arg: rest.first().cloned(),
            payload: serde_json::from_str(stdin).unwrap_or(Value::Null),
        })
    }
}

/// What the turn-end hook tells the harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Let the turn end.
    Allow,
    /// Keep working; the reason is the next prompt.
    Block { reason: String },
    /// Blocked [`MAX_BLOCKS`] times without a result: let the turn end, and
    /// the conductor marks the task stuck.
    Stuck,
}

impl Decision {
    /// Decide a turn end. `settled` is true once the session called `fw done`
    /// or `fw need` this turn; messages queued for a settled session are not
    /// delivered here (the conductor bounces or relaunches with them).
    #[must_use]
    pub fn decide(blocks_so_far: u32, settled: bool, queued: &[String]) -> Self {
        Self::decide_with(NUDGE, blocks_so_far, settled, queued)
    }

    /// [`Decision::decide`] with another nudge (tree mode's).
    #[must_use]
    pub fn decide_with(nudge: &str, blocks_so_far: u32, settled: bool, queued: &[String]) -> Self {
        if settled {
            return Self::Allow;
        }
        if blocks_so_far >= MAX_BLOCKS {
            return Self::Stuck;
        }
        let reason = if queued.is_empty() {
            nudge.to_string()
        } else {
            let mut text = String::from("Messages for you:\n");
            for (i, msg) in queued.iter().enumerate() {
                text.push_str(&format!("\n[{}] {msg}\n", i + 1));
            }
            text.push('\n');
            text.push_str(nudge);
            text
        };
        Self::Block { reason }
    }

    /// The claude `Stop` hook shape: `{"decision":"block","reason":…}` to keep
    /// working, `{}` to let the turn end.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Block { reason } => json!({ "decision": "block", "reason": reason }),
            Self::Allow | Self::Stuck => json!({}),
        }
    }
}

/// Run `<fw> hook <event> [arg]` the way a harness runs its hook, payload on
/// stdin. Returns the block reason, or `None` when the turn may end.
pub fn run_hook(
    fw: &[String],
    event: HookEvent,
    arg: Option<&str>,
    payload: &Value,
) -> io::Result<Option<String>> {
    let (bin, base) = fw
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty fw command"))?;
    let mut child = Command::new(bin)
        .args(base)
        .args(["hook", event.as_str()])
        .args(arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(payload.to_string().as_bytes())?;
    drop(stdin);
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "fw hook {} exited {}",
            event.as_str(),
            out.status
        )));
    }
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    Ok((reply["decision"] == "block")
        .then(|| reply["reason"].as_str().unwrap_or(NUDGE).to_string()))
}

/// The payload a simulated harness sends with its turn end, in claude's
/// `Stop` shape. Its agent answers each prompt with one turn, so each turn
/// end counts one model call.
#[must_use]
pub fn stop_payload(session: &str, blocked_before: bool) -> Value {
    json!({
        "session_id": session,
        "hook_event_name": "Stop",
        "stop_hook_active": blocked_before,
        "calls": 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settled_turn_ends_even_with_messages() {
        assert_eq!(Decision::decide(0, true, &["late".into()]), Decision::Allow);
        assert_eq!(Decision::decide(3, true, &[]), Decision::Allow);
    }

    #[test]
    fn unsettled_turn_blocks_three_times_then_is_stuck() {
        for n in 0..MAX_BLOCKS {
            assert_eq!(
                Decision::decide(n, false, &[]),
                Decision::Block {
                    reason: NUDGE.into()
                }
            );
        }
        assert_eq!(
            Decision::decide(MAX_BLOCKS, false, &["m".into()]),
            Decision::Stuck
        );
    }

    #[test]
    fn queued_messages_ride_in_the_reason_in_order() {
        let Decision::Block { reason } =
            Decision::decide(1, false, &["first".into(), "second".into()])
        else {
            panic!("expected a block");
        };
        let (a, b) = (
            reason.find("[1] first").unwrap(),
            reason.find("[2] second").unwrap(),
        );
        assert!(a < b && reason.ends_with(NUDGE));
    }

    #[test]
    fn wire_shape_is_claude_stop_hook() {
        let block = Decision::Block { reason: "r".into() };
        assert_eq!(
            block.to_json().to_string(),
            r#"{"decision":"block","reason":"r"}"#
        );
        assert_eq!(Decision::Allow.to_json().to_string(), "{}");
        assert_eq!(Decision::Stuck.to_json().to_string(), "{}");
    }

    #[test]
    fn hook_call_parses_event_arg_and_payload() {
        let args = ["failure".to_string(), "rate_limit".to_string()];
        let call = HookCall::parse(&args, r#"{"session_id":"s"}"#).unwrap();
        assert_eq!(call.event, HookEvent::Failure);
        assert_eq!(call.arg.as_deref(), Some("rate_limit"));
        assert_eq!(call.payload["session_id"], "s");
        let bare = HookCall::parse(&["turn-end".to_string()], "").unwrap();
        assert_eq!(
            (bare.event, bare.arg, bare.payload),
            (HookEvent::TurnEnd, None, Value::Null)
        );
        assert!(HookCall::parse(&["nope".to_string()], "").is_err());
        assert!(HookCall::parse(&[], "").is_err());
        for e in HookEvent::ALL {
            assert_eq!(e.as_str().parse::<HookEvent>(), Ok(e));
        }
    }

    #[test]
    fn run_hook_reads_block_and_allow() {
        let sh = |reply: &str| {
            vec![
                "sh".to_string(),
                "-c".into(),
                format!("cat >/dev/null; echo '{reply}'"),
            ]
        };
        let payload = stop_payload("s", false);
        let block = run_hook(
            &sh(r#"{"decision":"block","reason":"go on"}"#),
            HookEvent::TurnEnd,
            None,
            &payload,
        );
        assert_eq!(block.unwrap().as_deref(), Some("go on"));
        assert_eq!(
            run_hook(&sh("{}"), HookEvent::TurnEnd, None, &payload).unwrap(),
            None
        );
        assert!(run_hook(&["false".to_string()], HookEvent::TurnEnd, None, &payload).is_err());
    }
}
