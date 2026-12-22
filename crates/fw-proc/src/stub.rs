//! The scripted harness for fault tests. A script is a list of turns; each
//! runs shell commands in the slot, then one action, through the same `fw`
//! verbs and turn-end hook a real crew uses. The turn reached is saved, so a
//! resumed stub carries on where the killed one stopped. A turn's commands
//! see the prompt that started it in `FW_PROMPT`: the launch prompt for the
//! first turn of every launch (a resume too), then the hook's block reason. With `linger`, the stub acts as an interactive harness: once
//! the hook lets a turn end it waits at its prompt until it is ended.
//!
//! ```json
//! {"turns": [
//!   {"run": ["echo x > a.txt", "git add a.txt", "git commit -qm a"], "then": "end"},
//!   {"then": {"done": {"summary": "added a"}}},
//!   {"then": {"need": {"kind": "decision", "contract": "store_api", "text": "which store?"}}},
//!   {"then": {"exit": 3}}, {"then": "cap"}, {"then": "hang"},
//!   {"then": {"try": "@@ src/lib.rs\n<<<<\nold\n====\nnew\n>>>>\n"}},
//!   {"then": {"run": {"cmd": "cargo test", "program": null}}}
//! ]}
//! ```
//!
//! In tree mode `try` sends a program with `fw try -` and `run` tries a
//! command with `fw run`; their answers print and never fail the turn.
//!
//! ```json
//! ```

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::hook::{HookEvent, run_hook, stop_payload};

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Script {
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub linger: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Turn {
    #[serde(default)]
    pub run: Vec<String>,
    #[serde(default)]
    pub then: Action,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// `fw done --json <value>`, then the turn ends.
    Done(Value),
    /// `fw need <kind> [contract] <text>`, then the turn ends.
    Need {
        kind: String,
        #[serde(default)]
        contract: Option<String>,
        text: String,
    },
    /// The process exits with this code (a crash), no hook.
    Exit(i32),
    /// A usage cap: `fw hook failure rate_limit`, then exit 1.
    Cap,
    /// Never ends the turn.
    Hang,
    /// Tree mode: `fw try -` with this program (the answer is printed).
    Try(String),
    /// Tree mode: `fw run <cmd> [-]`, more edits on stdin when given.
    Run {
        cmd: String,
        #[serde(default)]
        program: Option<String>,
    },
    /// The turn ends with no result.
    #[default]
    End,
}

/// Run `cmd` in `cwd` with `FW_PROMPT` set, copy its output to `out`, fail
/// on a non-zero exit.
fn sh(cmd: &[String], cwd: &Path, prompt: &str, out: &mut impl Write) -> io::Result<()> {
    let (bin, args) = cmd
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
    let res = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .env("FW_PROMPT", prompt)
        .output()?;
    out.write_all(&res.stdout)?;
    out.write_all(&res.stderr)?;
    if !res.status.success() {
        return Err(io::Error::other(format!(
            "`{}` exited {}",
            cmd.join(" "),
            res.status
        )));
    }
    Ok(())
}

/// Run `cmd` in `cwd` with `input` on stdin; copy its output to `out` and
/// return its exit code (a program's answer, not a failure).
fn answer(cmd: &[String], cwd: &Path, input: &str, out: &mut impl Write) -> io::Result<i32> {
    let (bin, args) = cmd
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
    let mut child = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())?;
    let res = child.wait_with_output()?;
    out.write_all(&res.stdout)?;
    out.write_all(&res.stderr)?;
    Ok(res.status.code().unwrap_or(-1))
}

/// Run `script` from the turn saved in `pos_file`, the first turn on the
/// launch prompt `first`, until the turn-end hook lets a turn end (exit 0),
/// the script runs out (exit 0) or an action ends the process. `fw` is the
/// `fw` command. Returns the exit code.
pub fn run(
    script: &Script,
    session: &str,
    first: &str,
    fw: &[String],
    cwd: &Path,
    pos_file: &Path,
    out: &mut impl Write,
) -> io::Result<i32> {
    let mut pos: usize = std::fs::read_to_string(pos_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let verb = |args: &[&str]| -> Vec<String> {
        fw.iter()
            .cloned()
            .chain(args.iter().map(|a| (*a).to_string()))
            .collect()
    };
    let mut blocked = false;
    let mut prompt = first.to_string();
    while let Some(turn) = script.turns.get(pos) {
        pos += 1;
        std::fs::write(pos_file, pos.to_string())?;
        writeln!(out, "[stub {session}] turn {pos}")?;
        for cmd in &turn.run {
            sh(&["sh".into(), "-c".into(), cmd.clone()], cwd, &prompt, out)?;
        }
        match &turn.then {
            Action::Exit(code) => return Ok(*code),
            Action::Hang => idle(),
            Action::Cap => {
                let payload = json!({ "session_id": session, "error": "rate_limit" });
                run_hook(fw, HookEvent::Failure, Some("rate_limit"), &payload)?;
                return Ok(1);
            }
            Action::Done(value) => sh(
                &verb(&["done", "--json", &value.to_string()]),
                cwd,
                &prompt,
                out,
            )?,
            Action::Need {
                kind,
                contract,
                text,
            } => {
                let mut args = vec!["need", kind.as_str()];
                args.extend(contract.as_deref());
                args.push(text);
                sh(&verb(&args), cwd, &prompt, out)?;
            }
            Action::Try(program) => {
                let code = answer(&verb(&["try", "-"]), cwd, program, out)?;
                writeln!(out, "[stub {session}] try exited {code}")?;
            }
            Action::Run { cmd, program } => {
                let mut args = vec!["run", cmd.as_str()];
                if program.is_some() {
                    args.push("-");
                }
                let input = program.as_deref().unwrap_or("");
                let code = answer(&verb(&args), cwd, input, out)?;
                writeln!(out, "[stub {session}] run exited {code}")?;
            }
            Action::End => {}
        }
        match run_hook(
            fw,
            HookEvent::TurnEnd,
            None,
            &stop_payload(session, blocked),
        )? {
            Some(reason) => {
                writeln!(out, "[stub {session}] blocked: {reason}")?;
                blocked = true;
                prompt = reason;
            }
            None if script.linger => idle(),
            None => return Ok(0),
        }
    }
    Ok(0)
}

/// Wait until ended.
fn idle() -> ! {
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
