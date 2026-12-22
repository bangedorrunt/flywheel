//! Harness adapters: launch argv, per-slot hook files, failure classes.
//!
//! Every harness reaches the conductor through `<fw> hook <event> [arg]`
//! with its payload on stdin; the session id rides in the pane env as
//! [`crate::hook::SESSION_ENV`], so a hook file serves every task a slot takes.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::hook::{HookCall, HookEvent};
use crate::strings;

/// Why a harness stopped working, from a hook payload or its exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    RateLimit,
    Billing,
    Auth,
    ContextOverflow,
    Server,
    Network,
    /// A crash or an error nothing else names.
    Other,
}

/// One launch of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch<'a> {
    pub session: &'a str,
    pub model: Option<&'a str>,
    /// Resume the session instead of starting it.
    pub resume: bool,
    /// One short ASCII line that points to a file (the brief, or the resume
    /// notes); long text never goes in argv.
    pub first_prompt: &'a str,
    /// Start without the harness's file-editing tools (tree mode: crews
    /// read a checkout and send programs with `fw try`). A shell tool can
    /// still write; no flag stops that, so the brief routes every change
    /// through `fw try`. Relay and stub ignore it.
    pub edits_off: bool,
}

pub trait Harness {
    fn launch_argv(&self, launch: &Launch) -> Vec<String>;

    /// Write this harness's hook files under `<slot>/.fw/`. Harnesses that
    /// run `<fw> hook` themselves (relay, stub) need none.
    fn install_hooks(&self, _slot: &Path, _fw_bin: &Path) -> io::Result<()> {
        Ok(())
    }

    /// Classify a failure from a hook call, else from the exit code. `None`
    /// means no failure: a clean exit, or a hook that reports none.
    fn classify_failure(&self, exit_code: Option<i32>, hook: Option<&HookCall>) -> Option<Failure> {
        let Some(hook) = hook else {
            return (exit_code != Some(0)).then_some(Failure::Other);
        };
        let p = &hook.payload;
        match hook.event {
            // A matcher baked into the hook file (claude) names the kind;
            // otherwise the provider's text does (pi).
            HookEvent::Failure | HookEvent::Retry => Some(classify_text(
                &hook.arg.clone().unwrap_or_else(|| p.to_string()),
            )),
            HookEvent::Compact => (p["trigger"] == "auto" || p["reason"] == "overflow")
                .then_some(Failure::ContextOverflow),
            HookEvent::TurnEnd | HookEvent::SessionEnd | HookEvent::ToolEnd => None,
        }
    }
}

/// Classify a provider error from its text. Status codes count only as whole
/// words; a reset connection is the network, never a rate limit.
#[must_use]
pub fn classify_text(text: &str) -> Failure {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    let code = |codes: &[&str]| codes.iter().any(|c| words.contains(c));
    let any = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    if any(&[
        "context length",
        "context window",
        "context_length",
        "too many tokens",
        "prompt is too long",
    ]) {
        Failure::ContextOverflow
    } else if code(&["429"]) || any(&["rate limit", "rate_limit", "ratelimit", "too many requests"])
    {
        Failure::RateLimit
    } else if code(&["402"])
        || any(&[
            "quota",
            "billing",
            "insufficient",
            "credit balance",
            "payment required",
        ])
    {
        Failure::Billing
    } else if code(&["401"])
        || any(&[
            "unauthorized",
            "authentication",
            "invalid api key",
            "invalid x-api-key",
        ])
    {
        Failure::Auth
    } else if any(&[
        "econnreset",
        "connection reset",
        "econnrefused",
        "enotfound",
        "etimedout",
        "fetch failed",
        "network",
        "socket hang up",
    ]) {
        Failure::Network
    } else if code(&["500", "502", "503", "504", "529"])
        || any(&[
            "server_error",
            "overloaded",
            "internal server error",
            "service unavailable",
            "bad gateway",
        ])
    {
        Failure::Server
    } else {
        Failure::Other
    }
}

fn write_fw_file(slot: &Path, name: &str, text: &str) -> io::Result<()> {
    let dir = slot.join(".fw");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(name), text)
}

fn fw_cmd(fw_bin: &Path, event: HookEvent, arg: Option<&str>) -> String {
    let fw = fw_bin.to_string_lossy();
    let fw = if fw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c))
    {
        fw.into_owned()
    } else {
        format!("'{}'", fw.replace('\'', r"'\''"))
    };
    let arg = arg.map(|a| format!(" {a}")).unwrap_or_default();
    format!("{fw} hook {}{arg}", event.as_str())
}

/// `[bin, <edits off flags>, <session flags>, --model M, prompt]`.
fn tui_argv(bin: &str, edits_off: &[&str], session_flags: &[&str], l: &Launch) -> Vec<String> {
    let mut out = strings(&[bin]);
    if l.edits_off {
        out.extend(strings(edits_off));
    }
    out.extend(strings(session_flags));
    if let Some(model) = l.model {
        out.extend(strings(&["--model", model]));
    }
    out.push(l.first_prompt.to_string());
    out
}

/// Claude Code: `--session-id` / `--resume`, hooks from `--settings`.
#[derive(Debug, Clone)]
pub struct Claude {
    pub bin: String,
}

pub const CLAUDE_SETTINGS: &str = ".fw/claude-settings.json";

/// Claude's file-editing tools, denied when edits are off. Its option is
/// variadic: a following option ends it, so it goes before the session flags.
pub const CLAUDE_EDITS_OFF: [&str; 2] = ["--disallowedTools", "Edit,Write,MultiEdit,NotebookEdit"];

/// Claude `StopFailure` matchers; each one calls `fw hook failure <matcher>`.
pub const CLAUDE_FAILURE_MATCHERS: [&str; 4] = [
    "rate_limit",
    "billing_error",
    "authentication_failed",
    "server_error",
];

impl Claude {
    #[must_use]
    pub fn settings(fw_bin: &Path) -> Value {
        let entry = |matcher: &str, event: HookEvent, arg: Option<&str>| {
            let command = fw_cmd(fw_bin, event, arg);
            json!({ "matcher": matcher, "hooks": [{ "type": "command", "command": command }] })
        };
        let failures: Vec<Value> = CLAUDE_FAILURE_MATCHERS
            .iter()
            .map(|m| entry(m, HookEvent::Failure, Some(m)))
            .collect();
        json!({ "hooks": {
            "Stop": [entry("", HookEvent::TurnEnd, None)],
            "StopFailure": failures,
            "PreCompact": [entry("", HookEvent::Compact, None)],
            "SessionEnd": [entry("", HookEvent::SessionEnd, None)],
            "PostToolUse": [entry("", HookEvent::ToolEnd, None)],
        }})
    }
}

impl Harness for Claude {
    fn launch_argv(&self, l: &Launch) -> Vec<String> {
        let flag = if l.resume { "--resume" } else { "--session-id" };
        tui_argv(
            &self.bin,
            &CLAUDE_EDITS_OFF,
            &[flag, l.session, "--settings", CLAUDE_SETTINGS],
            l,
        )
    }

    fn install_hooks(&self, slot: &Path, fw_bin: &Path) -> io::Result<()> {
        let text = serde_json::to_string_pretty(&Self::settings(fw_bin))? + "\n";
        write_fw_file(slot, "claude-settings.json", &text)
    }
}

/// pi: `--session-id` for start and resume, hooks from an `-e` extension.
#[derive(Debug, Clone)]
pub struct Pi {
    pub bin: String,
}

pub const PI_EXTENSION: &str = ".fw/pi-hooks.ts";

/// pi's file-editing tools (`edit`, `write`), excluded when edits are off;
/// read, bash, grep, find and ls stay.
pub const PI_EDITS_OFF: [&str; 2] = ["--exclude-tools", "edit,write"];

/// pi events and the `fw hook` event each one calls.
pub const PI_EVENTS: [(&str, HookEvent); 5] = [
    ("agent_settled", HookEvent::TurnEnd),
    ("aborted", HookEvent::Failure),
    ("session_before_compact", HookEvent::Compact),
    ("auto_retry_start", HookEvent::Retry),
    ("tool_execution_end", HookEvent::ToolEnd),
];

impl Pi {
    #[must_use]
    pub fn extension(fw_bin: &Path) -> String {
        let fw = serde_json::to_string(&fw_bin.to_string_lossy()).expect("a string serializes");
        let mut out = format!(
            "// Generated by fw: hands pi's turn ends and failures to `fw hook`.\n\
             import {{spawnSync}} from 'node:child_process';\n\
             import type {{ExtensionAPI}} from '@earendil-works/pi-coding-agent';\n\n\
             const FW = {fw};\n\n\
             function hook(event: string, payload: unknown): {{decision?: string; reason?: string}} {{\n\
             \x20 const run = spawnSync(FW, ['hook', event], {{input: JSON.stringify(payload ?? null), encoding: 'utf8', timeout: 30000}});\n\
             \x20 try {{ return JSON.parse(run.stdout || '{{}}'); }} catch {{ return {{}}; }}\n\
             }}\n\n\
             export default function (pi: ExtensionAPI) {{\n"
        );
        for (pi_event, event) in PI_EVENTS {
            let event = event.as_str();
            if event == HookEvent::TurnEnd.as_str() {
                let _ = write!(
                    out,
                    "  pi.on('{pi_event}', (event) => {{\n\
                     \x20   const reply = hook('{event}', event);\n\
                     \x20   if (reply.decision === 'block' && reply.reason) {{\n\
                     \x20     pi.sendMessage({{customType: 'fw', display: true, content: reply.reason}}, {{triggerTurn: true, deliverAs: 'followUp'}});\n\
                     \x20   }}\n\
                     \x20 }});\n"
                );
            } else {
                let _ = writeln!(
                    out,
                    "  pi.on('{pi_event}', (event) => {{ hook('{event}', event); }});"
                );
            }
        }
        out.push_str("}\n");
        out
    }
}

impl Harness for Pi {
    fn launch_argv(&self, l: &Launch) -> Vec<String> {
        tui_argv(
            &self.bin,
            &PI_EDITS_OFF,
            &["--session-id", l.session, "-e", PI_EXTENSION],
            l,
        )
    }

    fn install_hooks(&self, slot: &Path, fw_bin: &Path) -> io::Result<()> {
        write_fw_file(slot, "pi-hooks.ts", &Self::extension(fw_bin))
    }
}

/// The simulated harness: `<fw> relay-harness --session S --prompt P`,
/// driven by an external agent through `fw relay next` / `fw relay end-turn`
/// (see [`crate::relay`]). A resume is a new process on the same session.
#[derive(Debug, Clone)]
pub struct Relay {
    pub fw_bin: PathBuf,
}

impl Harness for Relay {
    fn launch_argv(&self, l: &Launch) -> Vec<String> {
        let fw = self.fw_bin.to_string_lossy();
        let mut out = strings(&[
            &fw,
            "relay-harness",
            "--session",
            l.session,
            "--prompt",
            l.first_prompt,
        ]);
        if let Some(model) = l.model {
            out.extend(strings(&["--model", model]));
        }
        out
    }
}

/// The scripted harness for tests: `<fw> stub-harness --session S --script F
/// --prompt P` (see [`crate::stub`]). It reports a cap the way claude does.
#[derive(Debug, Clone)]
pub struct Stub {
    pub fw_bin: PathBuf,
    pub script: PathBuf,
}

impl Harness for Stub {
    fn launch_argv(&self, l: &Launch) -> Vec<String> {
        let (fw, script) = (self.fw_bin.to_string_lossy(), self.script.to_string_lossy());
        strings(&[
            &fw,
            "stub-harness",
            "--session",
            l.session,
            "--script",
            &script,
            "--prompt",
            l.first_prompt,
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0b9f6c1e-1111-4222-8333-444455556666";
    const PROMPT: &str = crate::brief::FIRST_PROMPT;

    fn launch(resume: bool) -> Launch<'static> {
        Launch {
            session: ID,
            model: Some("opus"),
            resume,
            first_prompt: PROMPT,
            edits_off: false,
        }
    }

    fn call(event: HookEvent, arg: Option<&str>, payload: Value) -> HookCall {
        HookCall {
            event,
            arg: arg.map(str::to_string),
            payload,
        }
    }

    #[test]
    fn argv_for_every_harness() {
        let c = Claude {
            bin: "claude".into(),
        };
        let tail = ["--settings", CLAUDE_SETTINGS, "--model", "opus", PROMPT];
        let mut want = vec!["claude", "--session-id", ID];
        want.extend(tail);
        assert_eq!(c.launch_argv(&launch(false)), strings(&want));
        want[1] = "--resume";
        assert_eq!(c.launch_argv(&launch(true)), strings(&want));
        assert_eq!(
            Pi { bin: "pi".into() }.launch_argv(&launch(true)),
            strings(&[
                "pi",
                "--session-id",
                ID,
                "-e",
                PI_EXTENSION,
                "--model",
                "opus",
                PROMPT
            ])
        );
        let fw = PathBuf::from("/opt/fw");
        assert_eq!(
            Relay { fw_bin: fw.clone() }.launch_argv(&launch(false)),
            strings(&[
                "/opt/fw",
                "relay-harness",
                "--session",
                ID,
                "--prompt",
                PROMPT,
                "--model",
                "opus"
            ])
        );
        assert_eq!(
            Stub {
                fw_bin: fw,
                script: "/s/x.json".into()
            }
            .launch_argv(&launch(false)),
            strings(&[
                "/opt/fw",
                "stub-harness",
                "--session",
                ID,
                "--script",
                "/s/x.json",
                "--prompt",
                PROMPT
            ])
        );
    }

    #[test]
    fn edits_off_denies_the_editing_tools() {
        let off = Launch {
            edits_off: true,
            ..launch(false)
        };
        assert_eq!(
            Claude {
                bin: "claude".into()
            }
            .launch_argv(&off),
            strings(&[
                "claude",
                "--disallowedTools",
                "Edit,Write,MultiEdit,NotebookEdit",
                "--session-id",
                ID,
                "--settings",
                CLAUDE_SETTINGS,
                "--model",
                "opus",
                PROMPT
            ])
        );
        assert_eq!(
            Pi { bin: "pi".into() }.launch_argv(&off),
            strings(&[
                "pi",
                "--exclude-tools",
                "edit,write",
                "--session-id",
                ID,
                "-e",
                PI_EXTENSION,
                "--model",
                "opus",
                PROMPT
            ])
        );
        let fw = PathBuf::from("/opt/fw");
        let relay = Relay { fw_bin: fw };
        assert_eq!(relay.launch_argv(&off), relay.launch_argv(&launch(false)));
    }

    #[test]
    fn classifies_claude_matchers_compaction_and_exit() {
        let c = Claude {
            bin: "claude".into(),
        };
        let fail = |arg| {
            c.classify_failure(
                None,
                Some(&call(HookEvent::Failure, Some(arg), Value::Null)),
            )
        };
        assert_eq!(fail("rate_limit"), Some(Failure::RateLimit));
        assert_eq!(fail("billing_error"), Some(Failure::Billing));
        assert_eq!(fail("authentication_failed"), Some(Failure::Auth));
        assert_eq!(fail("server_error"), Some(Failure::Server));
        let compact = |p| c.classify_failure(None, Some(&call(HookEvent::Compact, None, p)));
        assert_eq!(
            compact(json!({"trigger": "auto"})),
            Some(Failure::ContextOverflow)
        );
        assert_eq!(compact(json!({"trigger": "manual"})), None);
        assert_eq!(
            c.classify_failure(Some(1), Some(&call(HookEvent::TurnEnd, None, Value::Null))),
            None
        );
        assert_eq!(c.classify_failure(Some(0), None), None);
        assert_eq!(c.classify_failure(Some(1), None), Some(Failure::Other));
        assert_eq!(c.classify_failure(None, None), Some(Failure::Other));
    }

    #[test]
    fn classifies_pi_provider_text() {
        let p = Pi { bin: "pi".into() };
        let retry = |text: &str| {
            p.classify_failure(
                None,
                Some(&call(
                    HookEvent::Retry,
                    None,
                    json!({ "errorMessage": text }),
                )),
            )
        };
        assert_eq!(retry("429 Too Many Requests"), Some(Failure::RateLimit));
        assert_eq!(retry("read ECONNRESET"), Some(Failure::Network));
        assert_eq!(retry("Connection reset by peer"), Some(Failure::Network));
        assert_eq!(
            retry("This model's maximum context length is 128000"),
            Some(Failure::ContextOverflow)
        );
        assert_eq!(retry("insufficient_quota"), Some(Failure::Billing));
        assert_eq!(retry("401 Unauthorized"), Some(Failure::Auth));
        assert_eq!(retry("503 Service Unavailable"), Some(Failure::Server));
        assert_eq!(retry("request 14290 failed"), Some(Failure::Other));
        let overflow = call(HookEvent::Compact, None, json!({"reason": "overflow"}));
        assert_eq!(
            p.classify_failure(None, Some(&overflow)),
            Some(Failure::ContextOverflow)
        );
    }

    #[test]
    fn hook_commands_quote_odd_paths() {
        assert_eq!(
            fw_cmd(Path::new("/opt/fw"), HookEvent::TurnEnd, None),
            "/opt/fw hook turn-end"
        );
        assert_eq!(
            fw_cmd(
                Path::new("/my dir/it's/fw"),
                HookEvent::Failure,
                Some("rate_limit")
            ),
            r"'/my dir/it'\''s/fw' hook failure rate_limit"
        );
    }

    #[test]
    fn hook_files_match_golden() {
        let slot = tempfile::tempdir().unwrap();
        let fw = Path::new("/opt/fw");
        Claude {
            bin: "claude".into(),
        }
        .install_hooks(slot.path(), fw)
        .unwrap();
        Pi { bin: "pi".into() }
            .install_hooks(slot.path(), fw)
            .unwrap();
        Relay { fw_bin: fw.into() }
            .install_hooks(slot.path(), fw)
            .unwrap();
        let read =
            |name: &str| std::fs::read_to_string(slot.path().join(".fw").join(name)).unwrap();
        assert_eq!(
            read("claude-settings.json"),
            include_str!("../tests/golden/claude-settings.json")
        );
        assert_eq!(
            read("pi-hooks.ts"),
            include_str!("../tests/golden/pi-hooks.ts")
        );
        assert_eq!(
            std::fs::read_dir(slot.path().join(".fw")).unwrap().count(),
            2
        );
    }
}
