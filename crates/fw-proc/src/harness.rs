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
    /// The session to start or resume: fw's id, which most harnesses take as
    /// their own. A harness that names its own sessions (opencode) starts
    /// without one and resumes the id its hooks reported
    /// ([`Harness::own_session`]).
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

    /// The harness's own session id, for a harness that names its sessions
    /// and reports the id in its hook payloads; it is what a resume takes.
    /// `None` for harnesses that take fw's id.
    fn own_session(&self, _hook: &HookCall) -> Option<String> {
        None
    }

    /// True when a resume needs [`Harness::own_session`]'s id.
    fn names_own_session(&self) -> bool {
        false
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
    } else if code(&["429"])
        || any(&[
            "rate limit",
            "rate_limit",
            "ratelimit",
            "too many requests",
            "usage limit",
            "usage exceeded",
            "limit reached",
        ])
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

/// opencode: its TUI in the pane, hooks from a plugin that a config file
/// (`OPENCODE_CONFIG`, set in argv through `env`) loads. opencode names its
/// own sessions (`ses_…`) and takes no id from the caller, so a new launch
/// starts without one and the plugin's payloads report it; a resume passes
/// it to `--session`. A new session's first prompt goes in with `--prompt`,
/// which the TUI submits; the TUI drops `--prompt` with `--session`, so a
/// resume's prompt rides in `FW_PROMPT` (and its model in `FW_MODEL`) and
/// the plugin sends it once the session is open. `opencode run` is no
/// alternative: it exits when the session goes idle, before a blocked turn
/// end can go on.
#[derive(Debug, Clone)]
pub struct Opencode {
    pub bin: String,
}

pub const OPENCODE_CONFIG: &str = ".fw/opencode.json";
/// The same config with the editing tools off (tree mode).
pub const OPENCODE_CONFIG_EDITS_OFF: &str = ".fw/opencode-edits-off.json";
pub const OPENCODE_PLUGIN: &str = ".fw/opencode-fw.ts";
/// A resume's session, prompt and model, for the plugin to send.
pub const OPENCODE_RESUME_ENV: &str = "FW_RESUME";
pub const OPENCODE_PROMPT_ENV: &str = "FW_PROMPT";
pub const OPENCODE_MODEL_ENV: &str = "FW_MODEL";
/// Inline config opencode merges over `OPENCODE_CONFIG`.
pub const OPENCODE_CONTENT_ENV: &str = "OPENCODE_CONFIG_CONTENT";
/// The tools a crew keeps besides `edit`: reading, searching, the shell,
/// subagents and its todo list.
pub const OPENCODE_TOOLS: [&str; 8] = [
    "bash",
    "read",
    "glob",
    "grep",
    "list",
    "lsp",
    "task",
    "todowrite",
];

impl Opencode {
    /// The config a launch points `OPENCODE_CONFIG` at: the plugin, no
    /// self-update mid-task, and permissions under which nothing ever waits
    /// for a person. Every tool is denied (opencode then drops it: `question`,
    /// `skill`, the web tools, plan mode; a repeated call, `doom_loop`, is
    /// refused rather than asked about) except the ones a crew works with;
    /// with edits off `edit` stays denied (no edit, write or patch tool; bash
    /// stays). Folders outside the session's are refused, but for the folder
    /// that holds its repo and the sibling repos beside it (`cwd`'s parent).
    #[must_use]
    pub fn config(edits_off: bool, cwd: &Path) -> Value {
        let plugin = format!("./{}", OPENCODE_PLUGIN.trim_start_matches(".fw/"));
        let siblings = cwd.parent().unwrap_or(cwd).join("*");
        let mut permission = serde_json::Map::new();
        permission.insert("*".into(), json!("deny"));
        for tool in OPENCODE_TOOLS {
            permission.insert(tool.into(), json!("allow"));
        }
        permission.insert(
            "edit".into(),
            json!(if edits_off { "deny" } else { "allow" }),
        );
        let mut outside = serde_json::Map::new();
        outside.insert("*".into(), json!("deny"));
        outside.insert(siblings.to_string_lossy().into(), json!("allow"));
        permission.insert("external_directory".into(), outside.into());
        json!({
            "$schema": "https://opencode.ai/config.json",
            "autoupdate": false,
            "plugin": [plugin],
            "permission": permission,
        })
    }

    /// The plugin: `session.idle` is the turn end, `session.error` a
    /// failure, a `session.status` of `retry` a retry,
    /// `experimental.session.compacting` a compaction and
    /// `tool.execute.after` a tool end. It reports only the root session (a
    /// `task` subagent's child sessions are skipped), and a turn that failed
    /// reports its failure, not a turn end (opencode goes idle more than
    /// once after an error; the next busy clears it). A turn end or failure
    /// carries what the root session spent since the last one: its tokens
    /// (input counts the whole prompt each call read, cached or not), and
    /// its model calls (`calls`: one per finished assistant message,
    /// which opencode writes for each step of a turn). A blocked turn end
    /// goes on with the reason as the next user message, on the turn's agent
    /// and model. On a resume it sends the resume prompt, once per process.
    #[must_use]
    pub fn plugin(fw_bin: &Path) -> String {
        let fw = serde_json::to_string(&fw_bin.to_string_lossy()).expect("a string serializes");
        format!(
            r#"// Generated by fw: hands opencode's turn ends and failures to `fw hook`.
import {{spawn}} from 'node:child_process';
import type {{Plugin}} from '@opencode-ai/plugin';

const FW = {fw};

type Reply = {{decision?: string; reason?: string}};

function hook(event: string, payload: unknown): Promise<Reply> {{
  return new Promise((resolve) => {{
    const child = spawn(FW, ['hook', event], {{stdio: ['pipe', 'pipe', 'ignore']}});
    let out = '';
    child.stdout.on('data', (chunk) => {{ out += chunk; }});
    child.on('error', () => resolve({{}}));
    child.on('close', () => {{ try {{ resolve(JSON.parse(out || '{{}}')); }} catch {{ resolve({{}}); }} }});
    child.stdin.on('error', () => {{}});
    child.stdin.end(JSON.stringify(payload ?? null));
  }});
}}

function resetAt(error: any): number | undefined {{
  const headers = error?.data?.responseHeaders ?? {{}};
  const after = headers['retry-after'] ?? headers['Retry-After'];
  if (after === undefined) return undefined;
  const secs = Number.parseFloat(after);
  if (!Number.isNaN(secs)) return Date.now() + Math.ceil(secs * 1000);
  const at = Date.parse(after);
  return Number.isNaN(at) ? undefined : at;
}}

export const FwHooks: Plugin = async ({{client}}) => {{
  const resume = process.env.{resume_env};
  const prompt = process.env.{prompt_env};
  const once = globalThis as {{fwResumed?: boolean}};
  if (resume && prompt && !once.fwResumed) {{
    once.fwResumed = true;
    const m = process.env.{model_env} ?? '';
    const at = m.indexOf('/');
    const model = at > 0 ? {{providerID: m.slice(0, at), modelID: m.slice(at + 1)}} : undefined;
    setTimeout(() => {{
      client.session.promptAsync({{path: {{id: resume}}, body: {{model, parts: [{{type: 'text', text: prompt}}]}}}});
    }}, 0);
  }}
  const children = new Set<string>();
  const failed = new Set<string>();
  const counted = new Set<string>();
  const turns = new Map<string, {{agent?: string; model?: {{providerID: string; modelID: string}}}}>();
  const spent = new Map<string, {{tokens_in: number; tokens_out: number; calls: number}}>();
  const root = (id?: string): id is string => !!id && !children.has(id);
  const used = (id: string) => {{
    const t = spent.get(id) ?? {{tokens_in: 0, tokens_out: 0, calls: 0}};
    spent.delete(id);
    return t;
  }};
  return {{
    'chat.message': async (input) => {{
      const turn = turns.get(input.sessionID) ?? {{}};
      turns.set(input.sessionID, {{agent: input.agent ?? turn.agent, model: input.model ?? turn.model}});
    }},
    'tool.execute.after': async (input) => {{
      if (root(input.sessionID)) await hook('{tool_end}', {{sessionID: input.sessionID, tool_name: input.tool}});
    }},
    'experimental.session.compacting': async (input) => {{
      if (root(input.sessionID)) await hook('{compact}', {{sessionID: input.sessionID}});
    }},
    event: async ({{event}}) => {{
      const p: any = event.properties;
      switch (event.type) {{
        case 'session.created':
          if (p.info.parentID) children.add(p.info.id);
          return;
        case 'message.updated': {{
          const m = p.info;
          if (m.role !== 'assistant' || !m.time?.completed || counted.has(m.id) || !root(m.sessionID)) return;
          counted.add(m.id);
          const t = spent.get(m.sessionID) ?? {{tokens_in: 0, tokens_out: 0, calls: 0}};
          t.tokens_in += (m.tokens?.input ?? 0) + (m.tokens?.cache?.read ?? 0) + (m.tokens?.cache?.write ?? 0);
          t.tokens_out += (m.tokens?.output ?? 0) + (m.tokens?.reasoning ?? 0);
          t.calls += 1;
          spent.set(m.sessionID, t);
          return;
        }}
        case 'session.status':
          if (p.status.type === 'busy') failed.delete(p.sessionID);
          if (p.status.type === 'retry' && root(p.sessionID)) await hook('{retry}', {{sessionID: p.sessionID, ...p.status}});
          return;
        case 'session.error':
          if (!root(p.sessionID)) return;
          failed.add(p.sessionID);
          await hook('{failure}', {{sessionID: p.sessionID, error: p.error, reset_at: resetAt(p.error), ...used(p.sessionID)}});
          return;
        case 'session.idle': {{
          const id = p.sessionID;
          if (!root(id) || failed.has(id)) return;
          const reply = await hook('{turn_end}', {{sessionID: id, ...used(id)}});
          if (reply.decision === 'block' && reply.reason) {{
            const turn = turns.get(id) ?? {{}};
            await client.session.promptAsync({{path: {{id}}, body: {{agent: turn.agent, model: turn.model, parts: [{{type: 'text', text: reply.reason}}]}}}});
          }}
          return;
        }}
      }}
    }},
  }};
}};
"#,
            tool_end = HookEvent::ToolEnd.as_str(),
            compact = HookEvent::Compact.as_str(),
            retry = HookEvent::Retry.as_str(),
            failure = HookEvent::Failure.as_str(),
            turn_end = HookEvent::TurnEnd.as_str(),
            resume_env = OPENCODE_RESUME_ENV,
            prompt_env = OPENCODE_PROMPT_ENV,
            model_env = OPENCODE_MODEL_ENV,
        )
    }
}

/// Classify an opencode failure or retry payload: a retry names its reason,
/// an error its kind (`APIError` with status, body and `isRetryable`,
/// `ContextOverflowError`, `ProviderAuthError`, …). Its free tier's
/// "Free usage exceeded" (`FreeUsageLimitError`) and a Go plan's usage limit
/// are rate limits: the conductor waits or reroutes, no attempt is charged.
#[must_use]
pub fn classify_opencode(p: &Value) -> Failure {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    if matches!(
        p["action"]["reason"].as_str(),
        Some("free_tier_limit" | "account_rate_limit")
    ) {
        return Failure::RateLimit;
    }
    let (error, data) = (&p["error"], &p["error"]["data"]);
    match error["name"].as_str() {
        Some("ContextOverflowError") => Failure::ContextOverflow,
        Some("ProviderAuthError") => Failure::Auth,
        Some("APIError") => {
            let body = format!("{} {}", text(&data["message"]), text(&data["responseBody"]));
            if body.contains("FreeUsageLimitError") || body.contains("GoUsageLimitError") {
                return Failure::RateLimit;
            }
            match (classify_text(&body), data["statusCode"].as_u64()) {
                (Failure::Other, Some(429)) => Failure::RateLimit,
                (Failure::Other, Some(402)) => Failure::Billing,
                (Failure::Other, Some(401 | 403)) => Failure::Auth,
                (Failure::Other, Some(500..=599)) => Failure::Server,
                (Failure::Other, _) if data["isRetryable"] == true => Failure::Server,
                (kind, _) => kind,
            }
        }
        _ => match data["message"].as_str().or(p["message"].as_str()) {
            Some(message) => classify_text(message),
            None => classify_text(&p.to_string()),
        },
    }
}

impl Harness for Opencode {
    fn launch_argv(&self, l: &Launch) -> Vec<String> {
        let cfg = if l.edits_off {
            OPENCODE_CONFIG_EDITS_OFF
        } else {
            OPENCODE_CONFIG
        };
        let mut out = vec!["env".to_string(), format!("OPENCODE_CONFIG={cfg}")];
        // Session titles use the "small model", which opencode would pick
        // itself from the provider's list: pin it to the crew's own.
        out.extend(
            l.model
                .map(|m| format!("{OPENCODE_CONTENT_ENV}={}", json!({ "small_model": m }))),
        );
        if l.resume {
            out.push(format!("{OPENCODE_RESUME_ENV}={}", l.session));
            out.push(format!("{OPENCODE_PROMPT_ENV}={}", l.first_prompt));
            out.extend(l.model.map(|m| format!("{OPENCODE_MODEL_ENV}={m}")));
        }
        out.push(self.bin.clone());
        if l.resume {
            out.extend(strings(&["--session", l.session]));
        }
        if let Some(model) = l.model {
            out.extend(strings(&["--model", model]));
        }
        if !l.resume {
            out.extend(strings(&["--prompt", l.first_prompt]));
        }
        out
    }

    fn install_hooks(&self, slot: &Path, fw_bin: &Path) -> io::Result<()> {
        // opencode compares the real paths of the folders it reads.
        let cwd = slot.canonicalize()?;
        for (path, edits_off) in [(OPENCODE_CONFIG, false), (OPENCODE_CONFIG_EDITS_OFF, true)] {
            let text = serde_json::to_string_pretty(&Self::config(edits_off, &cwd))? + "\n";
            write_fw_file(slot, path.trim_start_matches(".fw/"), &text)?;
        }
        write_fw_file(
            slot,
            OPENCODE_PLUGIN.trim_start_matches(".fw/"),
            &Self::plugin(fw_bin),
        )
    }

    fn classify_failure(&self, exit_code: Option<i32>, hook: Option<&HookCall>) -> Option<Failure> {
        match hook {
            Some(h) if matches!(h.event, HookEvent::Failure | HookEvent::Retry) => {
                Some(classify_opencode(&h.payload))
            }
            // opencode compacts by itself only when the context is full.
            Some(h) if h.event == HookEvent::Compact => Some(Failure::ContextOverflow),
            Some(_) => None,
            None => (exit_code != Some(0)).then_some(Failure::Other),
        }
    }

    fn own_session(&self, hook: &HookCall) -> Option<String> {
        hook.payload["sessionID"]
            .as_str()
            .filter(|id| id.starts_with("ses_"))
            .map(str::to_string)
    }

    fn names_own_session(&self) -> bool {
        true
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
    fn opencode_argv_starts_fresh_and_resumes_its_own_id() {
        let o = Opencode {
            bin: "opencode".into(),
        };
        let mut fresh = launch(false);
        fresh.model = Some("opencode/deepseek-v4.1-flash-free");
        assert_eq!(
            o.launch_argv(&fresh),
            strings(&[
                "env",
                "OPENCODE_CONFIG=.fw/opencode.json",
                r#"OPENCODE_CONFIG_CONTENT={"small_model":"opencode/deepseek-v4.1-flash-free"}"#,
                "opencode",
                "--model",
                "opencode/deepseek-v4.1-flash-free",
                "--prompt",
                PROMPT
            ])
        );
        let resume = Launch {
            session: "ses_3f1c9a2b7ffeA1b2C3d4E5f6G7",
            resume: true,
            edits_off: true,
            model: None,
            ..launch(true)
        };
        assert_eq!(
            o.launch_argv(&resume),
            strings(&[
                "env",
                "OPENCODE_CONFIG=.fw/opencode-edits-off.json",
                "FW_RESUME=ses_3f1c9a2b7ffeA1b2C3d4E5f6G7",
                &format!("FW_PROMPT={PROMPT}"),
                "opencode",
                "--session",
                "ses_3f1c9a2b7ffeA1b2C3d4E5f6G7",
            ])
        );
        let with_model = Launch {
            model: Some("opencode/glm-5.3-flash-free"),
            edits_off: false,
            ..resume
        };
        assert_eq!(
            o.launch_argv(&with_model),
            strings(&[
                "env",
                "OPENCODE_CONFIG=.fw/opencode.json",
                r#"OPENCODE_CONFIG_CONTENT={"small_model":"opencode/glm-5.3-flash-free"}"#,
                "FW_RESUME=ses_3f1c9a2b7ffeA1b2C3d4E5f6G7",
                &format!("FW_PROMPT={PROMPT}"),
                "FW_MODEL=opencode/glm-5.3-flash-free",
                "opencode",
                "--session",
                "ses_3f1c9a2b7ffeA1b2C3d4E5f6G7",
                "--model",
                "opencode/glm-5.3-flash-free",
            ])
        );
        assert!(o.names_own_session());
        let own = |payload| o.own_session(&call(HookEvent::TurnEnd, None, payload));
        assert_eq!(
            own(json!({"sessionID": "ses_3f1c9a2b7ffeA1b2C3d4E5f6G7"})).as_deref(),
            Some("ses_3f1c9a2b7ffeA1b2C3d4E5f6G7")
        );
        assert_eq!(own(json!({"sessionID": ID})), None);
        assert_eq!(own(Value::Null), None);
        let claude = Claude {
            bin: "claude".into(),
        };
        assert!(!claude.names_own_session());
        assert_eq!(
            claude.own_session(&call(
                HookEvent::TurnEnd,
                None,
                json!({"sessionID": "ses_x"})
            )),
            None
        );
    }

    #[test]
    fn classifies_opencode_failures() {
        let o = Opencode {
            bin: "opencode".into(),
        };
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("../tests/fixtures/opencode/failures.json")).unwrap();
        for case in &cases {
            let event: HookEvent = case["event"].as_str().unwrap().parse().unwrap();
            let got = o.classify_failure(None, Some(&call(event, None, case["payload"].clone())));
            assert_eq!(
                format!("{got:?}"),
                format!("Some({})", case["want"].as_str().unwrap()),
                "{}",
                case["note"]
            );
        }
        let compact = call(HookEvent::Compact, None, json!({"sessionID": "ses_x"}));
        assert_eq!(
            o.classify_failure(None, Some(&compact)),
            Some(Failure::ContextOverflow)
        );
        let turn = call(HookEvent::TurnEnd, None, json!({"sessionID": "ses_x"}));
        assert_eq!(o.classify_failure(Some(1), Some(&turn)), None);
        assert_eq!(o.classify_failure(Some(0), None), None);
        assert_eq!(o.classify_failure(Some(1), None), Some(Failure::Other));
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
        assert_eq!(retry("Free usage limit reached"), Some(Failure::RateLimit));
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
        Opencode {
            bin: "opencode".into(),
        }
        .install_hooks(slot.path(), fw)
        .unwrap();
        Relay { fw_bin: fw.into() }
            .install_hooks(slot.path(), fw)
            .unwrap();
        // The folder beside the slot is the one outside folder allowed.
        let parent = slot.path().canonicalize().unwrap();
        let parent = parent.parent().unwrap().to_string_lossy().into_owned();
        let read = |name: &str| {
            std::fs::read_to_string(slot.path().join(".fw").join(name))
                .unwrap()
                .replace(&parent, "<parent>")
        };
        assert_eq!(
            read("claude-settings.json"),
            include_str!("../tests/golden/claude-settings.json")
        );
        assert_eq!(
            read("pi-hooks.ts"),
            include_str!("../tests/golden/pi-hooks.ts")
        );
        assert_eq!(
            read("opencode.json"),
            include_str!("../tests/golden/opencode.json")
        );
        assert_eq!(
            read("opencode-edits-off.json"),
            include_str!("../tests/golden/opencode-edits-off.json")
        );
        assert_eq!(
            read("opencode-fw.ts"),
            include_str!("../tests/golden/opencode-fw.ts")
        );
        assert_eq!(
            std::fs::read_dir(slot.path().join(".fw")).unwrap().count(),
            5
        );
    }
}
