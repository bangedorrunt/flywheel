use std::collections::BTreeMap;

use doorbell_core::{AckExpiredMsg, DoorbellAction, DoorbellModel, DoorbellMsg, WakeKind, tick};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tear_host::{Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World, serve_tests};

const OWNED: [&str; 2] = ["BlueRidge", "SaffronRidge"];
const STRANGER: &str = "GreyOtter";
const EVENTS_DOOR: &str = "BlueRidge";
const MAILS: u8 = 3;
const START_SECS: u64 = 1_800_000_000;

fn npub(pin: &str) -> String {
    let byte = match pin {
        "BlueRidge" => "b1",
        "SaffronRidge" => "5a",
        _ => "0e",
    };
    byte.repeat(32)
}

fn hex(tag: &str, mail: u8) -> String {
    format!("{tag}{mail:02x}")
        .repeat(16)
        .chars()
        .take(64)
        .collect()
}

fn mid(mail: u8) -> String {
    hex("4d", mail)
}

fn created_us(mail: u8) -> i64 {
    ((START_SECS + u64::from(mail)) * 1_000_000) as i64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Act {
    Watch {
        mail: u8,
        pin: String,
    },
    Hint {
        mail: u8,
        pin: String,
    },
    Inbox {
        mail: u8,
        pin: String,
    },
    Status {
        pin: String,
        status: String,
    },
    Refuse {
        pin: String,
        line: String,
        event_id: Option<String>,
    },
    Cursor {
        pin: String,
        covers: Option<u8>,
    },
    Sweep {
        secs: u64,
    },
    AckTick,
    /// bd-fkwqk: host feeds one ack-expired wake (clock + cursor answer
    /// or its timeout, plugin log read) into the reducer.
    AckExpired {
        mail: u8,
        pin: String,
        answered: bool,
        covers: Option<u8>,
        plugin_delivered: bool,
    },
}

struct Doorbell {
    model: DoorbellModel,
    now_secs: u64,
    forget_rung: bool,
}

impl Doorbell {
    fn new() -> Self {
        let mut model = DoorbellModel {
            project: "flywheel".into(),
            ..Default::default()
        };
        for pin in OWNED {
            model.index.insert_pin(pin.into(), Some(npub(pin)));
            model.statuses.insert(pin.into(), "idle".into());
        }
        model.events_door_pins.insert(EVENTS_DOOR.into());
        Self {
            model,
            now_secs: START_SECS + 10,
            forget_rung: false,
        }
    }

    fn msg(&self, act: &Act) -> DoorbellMsg {
        let now_us = self.now_secs * 1_000_000;
        match act {
            Act::Watch { mail, pin } => DoorbellMsg::WatchNdjson {
                line: json!({
                    "kind": 9, "id": hex("77", *mail), "pubkey": "c".repeat(64), "content": "mail",
                    "created_at": START_SECS + u64::from(*mail),
                    "tags": [["p", npub(pin)], ["t", "flywheel"], ["toron-kind", "mail-delivered"],
                             ["importance", "normal"], ["mid", mid(*mail)],
                             ["ts_ms", (created_us(*mail) / 1000).to_string()]],
                })
                .to_string(),
            },
            Act::Hint { mail, pin } => DoorbellMsg::EventsHint {
                event_id: hex("e5", *mail),
                pin: pin.clone(),
                line: format!("[wake] new mail for {pin}. Read it with: toron next"),
                mid: Some(mid(*mail)),
            },
            Act::Inbox { mail, pin } => DoorbellMsg::InboxRows {
                pin: pin.clone(),
                rows: vec![json!({
                    "id": mid(*mail), "importance": "normal", "subject": format!("m{mail}"),
                    "created_ts_us": created_us(*mail), "tags": [["mid", mid(*mail)]],
                })],
            },
            Act::Status { pin, status } => DoorbellMsg::PlaneStatus {
                pin: pin.clone(),
                status: status.clone(),
                now_us,
            },
            Act::Refuse {
                pin,
                line,
                event_id,
            } => DoorbellMsg::PromptRefused {
                pin: pin.clone(),
                line: line.clone(),
                event_id: event_id.clone(),
            },
            Act::Cursor { pin, covers } => DoorbellMsg::ToronCursor {
                pin: pin.clone(),
                cursor_us: Some(covers.map_or(created_us(0) - 1_000_000, created_us)),
                cursor_ids: covers.map(mid).into_iter().collect(),
                read_at_secs: self.now_secs,
            },
            Act::Sweep { .. } => DoorbellMsg::Sweep { now_us },
            Act::AckTick => DoorbellMsg::AckSlaTick { now: self.now_secs },
            Act::AckExpired {
                mail,
                pin,
                answered,
                covers,
                plugin_delivered,
            } => DoorbellMsg::AckExpired(Box::new(AckExpiredMsg {
                pin: pin.clone(),
                key: mid(*mail),
                event_id: Some(hex("e5", *mail)),
                mid: Some(mid(*mail)),
                line: format!("[wake] new mail for {pin}. Read it with: toron next"),
                created_us: Some(created_us(*mail)),
                age_us: (now_us as i64).saturating_sub(created_us(*mail)),
                clock_source: "created_us".into(),
                reason: if *answered {
                    "fresh-cursor-unread".into()
                } else {
                    "cursor-answer-timeout".into()
                },
                answered: *answered,
                cursor_us: if *answered {
                    Some(covers.map_or(created_us(0) - 1_000_000, created_us))
                } else {
                    None
                },
                cursor_ids: if *answered {
                    covers.map(mid).into_iter().collect()
                } else {
                    Vec::new()
                },
                plugin_delivered: *plugin_delivered,
                has_pane: true,
                thread: None,
                kind: WakeKind::AtIdle,
            })),
        }
    }

    fn apply(&mut self, act: &Act) -> Vec<DoorbellAction> {
        if let Act::Sweep { secs } = act {
            self.now_secs += secs;
        }
        let msg = self.msg(act);
        let (mut next, actions) = tick(&self.model, &msg);
        if self.forget_rung {
            next.rung.clear();
        }
        self.model = next;
        actions
    }
}

struct DoorbellHost;

impl Host for DoorbellHost {
    type App = Doorbell;
    type Action = Act;
    type Reply = Vec<DoorbellAction>;
    type Snap = Value;

    fn open(&self, ctx: &HostCtx) -> Result<Doorbell, Failure> {
        let mut app = Doorbell::new();
        app.forget_rung = ctx.bug.as_deref() == Some("forget-rung");
        Ok(app)
    }

    fn act(
        &self,
        app: &mut Doorbell,
        action: Act,
        _ctx: &HostCtx,
    ) -> Result<Vec<DoorbellAction>, Failure> {
        Ok(app.apply(&action))
    }

    fn observe(&self, app: &Doorbell, _ctx: &HostCtx) -> Option<Value> {
        Some(
            json!({ "now_secs": app.now_secs, "rung": app.model.rung, "statuses": app.model.statuses }),
        )
    }
}

/// What the doorbell cannot tell us: which mails each pin was sent, the
/// status the test last reported, and each pin's prompts still unrefused.
#[derive(Clone, Debug, Default, Serialize)]
struct Seen {
    mails: BTreeMap<String, Vec<u8>>,
    status: BTreeMap<String, String>,
    prompts: BTreeMap<String, u32>,
    refusals: BTreeMap<String, u32>,
    last_prompt: BTreeMap<String, (String, Option<String>)>,
    /// (pin, mail) pairs the no-stranded-wake check already judged.
    checked_unknown: std::collections::BTreeSet<(String, u8)>,
}

struct RingOnce;

impl Test for RingOnce {
    type State = Seen;
    type Action = Act;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "doorbell-ring-once".to_owned(),
            description: Some(
                "one mail arriving by watch, events hint and inbox rings a pin at most once"
                    .to_owned(),
            ),
            max_steps: Some(24),
            bug: Some("forget-rung".to_owned()),
            services: None,
            hosts: vec!["doorbell".to_owned()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("doorbell", DoorbellHost)
    }

    fn state(&self) -> Seen {
        let mut seen = Seen::default();
        for pin in OWNED {
            seen.status.insert(pin.into(), "idle".into());
        }
        seen
    }

    fn choices(&self, w: &World<'_, Seen>) -> Vec<Choice<Act>> {
        let mut out = Vec::new();
        for mail in 0..MAILS {
            for pin in OWNED.iter().chain([&STRANGER]) {
                let pin = (*pin).to_owned();
                out.push(
                    Choice::exact(Act::Watch {
                        mail,
                        pin: pin.clone(),
                    })
                    .weight(2),
                );
                out.push(
                    Choice::exact(Act::Hint {
                        mail,
                        pin: pin.clone(),
                    })
                    .weight(2),
                );
                out.push(Choice::exact(Act::Inbox { mail, pin }));
            }
        }
        for pin in OWNED {
            for status in ["idle", "working", "blocked", "unknown"] {
                out.push(Choice::exact(Act::Status {
                    pin: pin.into(),
                    status: status.into(),
                }));
            }
            for covers in [None, Some(0), Some(1), Some(2)] {
                out.push(Choice::exact(Act::Cursor {
                    pin: pin.into(),
                    covers,
                }));
            }
            // bd-fkwqk: ack-expiry reaches the reducer for mails this pin
            // was actually sent — the answer-timeout shape (S3-kill),
            // an unread fresh answer, a covering fresh answer, and the
            // plugin-already-delivered drop.
            if let Some(sent) = w.state.mails.get(pin) {
                for mail in sent.clone() {
                    let base = |answered, covers, plugin_delivered| Act::AckExpired {
                        mail,
                        pin: pin.to_owned(),
                        answered,
                        covers,
                        plugin_delivered,
                    };
                    out.push(Choice::exact(base(false, None, false)).weight(2));
                    out.push(Choice::exact(base(true, None, false)));
                    out.push(Choice::exact(base(true, Some(mail), false)));
                    out.push(Choice::exact(base(false, None, true)));
                }
            }
            if let Some((line, event_id)) = w.state.last_prompt.get(pin) {
                out.push(Choice::exact(Act::Refuse {
                    pin: pin.into(),
                    line: line.clone(),
                    event_id: event_id.clone(),
                }));
            }
        }
        for secs in [1, 4, 31] {
            out.push(Choice::exact(Act::Sweep { secs }).weight(2));
        }
        out.push(Choice::exact(Act::AckTick));
        out
    }

    fn act(&self, w: &mut World<'_, Seen>, action: Act) -> Result<(), Failure> {
        match &action {
            Act::Watch { mail, pin } | Act::Hint { mail, pin } | Act::Inbox { mail, pin } => {
                let mails = w.state.mails.entry(pin.clone()).or_default();
                if !mails.contains(mail) {
                    mails.push(*mail);
                }
            }
            Act::Status { pin, status } => {
                w.state.status.insert(pin.clone(), status.clone());
            }
            Act::Refuse { pin, .. } => {
                w.state.last_prompt.remove(pin);
                *w.state.refusals.entry(pin.clone()).or_default() += 1;
                // The core PromptRefused arm records the pane working;
                // mirror it so Seen status never diverges from the model.
                w.state.status.insert(pin.clone(), "working".into());
            }
            _ => {}
        }
        w.send("doorbell", action);
        Ok(())
    }

    fn reply(&self, w: &mut World<'_, Seen>, sent: &Sent, reply: Value) -> Result<(), Failure> {
        let actions: Vec<DoorbellAction> = serde_json::from_value(reply).map_err(|e| {
            Failure::assert("reply-shape", format!("doorbell reply is not actions: {e}"))
        })?;
        let refused_pin = match serde_json::from_value::<Act>(sent.action.clone()) {
            Ok(Act::Refuse { pin, .. }) => Some(pin),
            _ => None,
        };
        // proof32 no-stranded-wake: an AckExpired timeout for a mail whose
        // pin status was never reported (Seen "unknown") must settle in
        // this reply — ring, or an audit naming why it settled instead
        // (already rung / read / claimed). Silence = stranded.
        if let Ok(Act::AckExpired {
            mail,
            pin,
            answered: false,
            plugin_delivered: false,
            ..
        }) = serde_json::from_value::<Act>(sent.action.clone())
            && w.state.status.get(&pin).map(String::as_str) == Some("unknown")
            && w.state.checked_unknown.insert((pin.clone(), mail))
        {
            let settled = actions.iter().any(|a| {
                matches!(a, DoorbellAction::Prompt { .. })
                    || matches!(a, DoorbellAction::Audit { kind, .. }
                        if matches!(kind.as_str(),
                            "deferred_ack_expired_dropped"
                            | "deferred_ack_expired_read"
                            | "deferred_ack_expired_claimed"))
            });
            if !settled {
                return Err(Failure::assert(
                    "no-stranded-wake",
                    format!(
                        "ack expiry timed out for {pin} mail {mail} with unknown status and neither rang nor settled: {actions:?}"
                    ),
                ));
            }
        }
        for action in actions {
            let DoorbellAction::Prompt {
                pin,
                line,
                event_id,
            } = action
            else {
                continue;
            };
            if !OWNED.contains(&pin.as_str()) {
                return Err(Failure::assert(
                    "prompt-owned",
                    format!("prompted {pin}, which this doorbell does not own"),
                ));
            }
            let status = w.state.status.get(&pin).cloned().unwrap_or_default();
            // Unknown status may prompt (proof32: never strand on an
            // unreported status); known busy statuses may not.
            if status != "idle"
                && status != "unknown"
                && refused_pin.as_deref() != Some(pin.as_str())
            {
                return Err(Failure::assert(
                    "no-prompt-busy",
                    format!("prompted {pin} while it is {status}"),
                ));
            }
            let prompts = w.state.prompts.entry(pin.clone()).or_default();
            *prompts += 1;
            let sent_mails = w.state.mails.get(&pin).map_or(0, Vec::len) as u32;
            let refusals = w.state.refusals.get(&pin).copied().unwrap_or(0);
            if *prompts > sent_mails + refusals {
                return Err(Failure::assert(
                    "ring-once",
                    format!(
                        "{pin} got {prompts} prompts for {sent_mails} mails and {refusals} refusals"
                    ),
                ));
            }
            w.state.last_prompt.insert(pin, (line, event_id));
        }
        Ok(())
    }
}

fn main() {
    if let Err(err) = serve_tests(vec![Box::new(RingOnce)]) {
        eprintln!("doorbell-tear: {err}");
        std::process::exit(1);
    }
}
