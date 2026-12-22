//! `fw`: the conductor and every verb that talks to it.
//!
//! Worker verbs run inside a crew's pane (`FW_SESSION`, `FW_STATE` set):
//! `brief`, `done`, `need`, `freeze`, `send`, `inbox`, `gate` for open-mode
//! without a conductor, and in tree mode `try` and `run` (`FW_EPOCH` set).
//! Operator verbs: `up`, `plan`, `amend`, `serve`, `status`, `watch`,
//! `events`, `pause`, `resume`, `stop`, `retry`, `doctor`. Internal:
//! `hook`, `exec`, `relay-harness`, `relay`, `stub-harness`.

mod conductor;
mod config;
mod lanes;
mod ops;
mod proto;
mod store;
mod treelane;
mod watch;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use fw_proc::exec::ExecEvent;
use fw_proc::hook::HookEvent;
use fw_proc::relay::{self, Next};
use fw_proc::stub::{self, Script};
use serde_json::{Value, json};

use crate::config::Config;
use crate::proto::{ExecReport, Request, Response, SOCKET, call};

/// How long a crew's verb waits for the conductor (it may be restarting).
const WORKER_PATIENCE: Duration = Duration::from_secs(120);
const OPERATOR_PATIENCE: Duration = Duration::from_secs(3);

#[derive(Parser)]
#[command(
    name = "fw",
    about = "The fw conductor: plans run on crews in slots, gated and merged by code"
)]
struct Cli {
    /// fw.toml (default: the nearest one at or above the current folder).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// The conductor's state folder (default: FW_STATE, else from fw.toml).
    #[arg(long, global = true)]
    state: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print this session's brief.
    Brief,
    /// End the task with a typed result: inline JSON, `-` for stdin, or a file.
    Done {
        #[arg(long)]
        json: Option<String>,
    },
    /// `decision <contract> "<q>"`, `review ["<what>"]` or `help "<what>"`: ends the turn and waits.
    Need {
        kind: String,
        args: Vec<String>,
    },
    /// Freeze a contract this task gives at its current commit.
    Freeze {
        contract: String,
    },
    /// Queue a message for a task (or `captain`, `you`); `--now` interrupts its turn.
    /// `--seen <seq>`: the log sequence you read (from a notice, `fw status
    /// --json` or `fw events`); refused if the task changed after it.
    Send {
        to: String,
        text: String,
        #[arg(long)]
        now: bool,
        #[arg(long)]
        seen: Option<u64>,
    },
    /// Read the messages for this session (or yours).
    Inbox,
    /// Change a running task's verify, path claim or budget from its next
    /// gate on (the captain or you); the whole plan is checked again first.
    Amend {
        task: String,
        #[arg(long)]
        verify: Option<String>,
        #[arg(long, num_args = 1..)]
        touches: Vec<String>,
        #[arg(long)]
        budget: Option<u8>,
        /// The log sequence you read; refused if the task changed after it.
        #[arg(long)]
        seen: Option<u64>,
    },
    /// Run the light gate here, without a conductor (open-mode).
    Gate {
        #[arg(long, default_value = "main")]
        base: String,
        #[arg(long)]
        verify: Option<String>,
    },
    /// Tree mode: send a program of edits (text or JSON, from FILE or `-`
    /// for stdin) and wait for its answer: `landed`, or what is wrong.
    Try {
        #[arg(default_value = "-")]
        file: String,
        /// Model calls you made so far, for the run's records.
        #[arg(long)]
        calls: Option<u64>,
    },
    /// Tree mode: run a command on main plus your program (and the edits in
    /// FILE or `-`), without landing; prints its exit and output.
    Run {
        cmd: String,
        file: Option<String>,
    },
    /// Start the conductor and the tmux or rex session: lead, watch and one pane per slot.
    Up,
    /// Check a Weave plan and add it to the run.
    Plan {
        file: PathBuf,
    },
    /// Run the conductor in the foreground.
    Serve,
    Status {
        #[arg(long)]
        json: bool,
    },
    /// The watch pane: needs first, then running crews, then done today.
    Watch,
    /// The event log from sequence `--from` on, one JSON line per entry
    /// (`{"seq", "ts", "entry"}`); `--follow` streams new entries as they
    /// are written.
    Events {
        #[arg(long, default_value_t = 1)]
        from: u64,
        #[arg(long)]
        follow: bool,
    },
    /// Leave a task's process alone until `resume`.
    Pause {
        task: String,
    },
    Resume {
        task: String,
    },
    /// Stop the conductor; crews keep running and are adopted by the next one.
    Stop,
    /// Re-run the gates, reviews and proof that are waiting, and the batch
    /// proof held after an infrastructure failure.
    Retry {
        /// The log sequence you read; refused if what waits changed after it.
        #[arg(long)]
        seen: Option<u64>,
    },
    Doctor,
    /// Move the conductor's clock forward by this many seconds.
    #[command(hide = true)]
    Clock {
        #[arg(long)]
        advance: u64,
    },
    #[command(hide = true)]
    Hook {
        event: String,
        arg: Option<String>,
    },
    #[command(hide = true)]
    Exec {
        #[arg(long)]
        task: String,
        #[arg(long)]
        session: String,
        #[arg(long)]
        launch: u64,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    #[command(hide = true)]
    RelayHarness {
        #[arg(long)]
        session: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// The relay driver's side: `next` (a prompt, or `[ended]` with exit 3
    /// when the harness died or the session's task finished) and `end-turn` (the next prompt, or `[ended]`
    /// with exit 0 once the harness ended).
    #[command(hide = true)]
    Relay {
        #[command(subcommand)]
        cmd: RelayCmd,
    },
    #[command(hide = true)]
    StubHarness {
        #[arg(long)]
        session: String,
        #[arg(long)]
        script: PathBuf,
        #[arg(long)]
        prompt: String,
    },
}

#[derive(Subcommand)]
enum RelayCmd {
    Next {
        #[arg(long)]
        session: String,
        #[arg(long)]
        timeout: Option<u64>,
    },
    EndTurn {
        #[arg(long)]
        session: String,
        #[arg(long)]
        timeout: Option<u64>,
    },
}

impl Cli {
    fn config_path(&self) -> Result<PathBuf, String> {
        match &self.config {
            Some(p) => Ok(p.clone()),
            None => {
                let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
                Config::find(&cwd).ok_or_else(|| format!("no {} found", config::FILE))
            }
        }
    }

    fn load(&self) -> Result<Config, String> {
        Config::load(&self.config_path()?)
    }

    fn state(&self) -> Result<PathBuf, String> {
        if let Some(s) = &self.state {
            return Ok(s.clone());
        }
        if let Ok(s) = std::env::var("FW_STATE") {
            return Ok(s.into());
        }
        Ok(self.load()?.state)
    }

    fn sock(&self) -> Result<PathBuf, String> {
        Ok(self.state()?.join(SOCKET))
    }
}

fn session() -> Result<String, String> {
    std::env::var(fw_proc::hook::SESSION_ENV)
        .map_err(|_| "this verb runs inside a crew's pane (FW_SESSION is not set)".to_string())
}

fn fw_bin() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| e.to_string())
}

/// Send and fail on a refusal; returns the answer's data.
fn ask(sock: &Path, req: &Request, patience: Duration) -> Result<Value, String> {
    let Response { ok, error, data } = call(sock, req, patience)?;
    if ok {
        Ok(data)
    } else {
        Err(error.unwrap_or_else(|| "refused".into()))
    }
}

/// Whether the conductor holds `session` as the build session of a task
/// that merged, is done or blocked: no harness will start for it again.
/// False when the conductor cannot say.
fn task_finished(sock: &Path, session: &str) -> bool {
    let Ok(status) = ask(sock, &Request::Status, Duration::from_millis(200)) else {
        return false;
    };
    status["tasks"].as_array().is_some_and(|tasks| {
        tasks.iter().any(|t| {
            t["session"] == session
                && matches!(t["phase"].as_str(), Some("Merged" | "Done" | "Blocked"))
        })
    })
}

/// A program's text from a file, or stdin for `-`.
fn read_text(arg: &str) -> Result<String, String> {
    if arg == "-" {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| e.to_string())?;
        return Ok(s);
    }
    std::fs::read_to_string(arg).map_err(|e| format!("{arg}: {e}"))
}

/// The edits of a program, or what is malformed in it.
fn program(text: &str) -> Result<Vec<fw_core::tree::Edit>, String> {
    fw_git::program::parse(text)
        .map(|edits| edits.into_iter().map(treelane::from_git).collect())
        .map_err(|bad| format!("nothing applied:\n{}", bad.join("\n")))
}

/// The launch this session runs as, in tree mode.
fn epoch() -> Result<u64, String> {
    std::env::var(treelane::EPOCH_ENV)
        .ok()
        .and_then(|e| e.parse().ok())
        .ok_or_else(|| {
            format!(
                "this verb runs in a tree-mode crew's pane ({} is not set)",
                treelane::EPOCH_ENV
            )
        })
}

fn read_json(arg: Option<&str>) -> Result<Value, String> {
    let text = match arg {
        None => return Ok(json!({})),
        Some("-") => {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .map_err(|e| e.to_string())?;
            s
        }
        Some(t) if t.trim_start().starts_with(['{', '[']) => t.to_string(),
        Some(path) => std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?,
    };
    serde_json::from_str(&text).map_err(|e| format!("--json: {e}"))
}

fn print(v: &Value) {
    match v {
        Value::String(s) => println!("{s}"),
        Value::Null => {}
        other => println!("{}", serde_json::to_string_pretty(other).expect("json")),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(&cli) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("fw: {e}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: &Cli) -> Result<u8, String> {
    match &cli.cmd {
        Cmd::Brief => {
            print(&ask(
                &cli.sock()?,
                &Request::Brief {
                    session: session()?,
                },
                WORKER_PATIENCE,
            )?);
        }
        Cmd::Done { json } => {
            let result = read_json(json.as_deref())?;
            let req = Request::Done {
                session: session()?,
                result,
            };
            ask(&cli.sock()?, &req, WORKER_PATIENCE)?;
            println!("Done recorded; the conductor gates your work now.");
        }
        Cmd::Need { kind, args } => {
            let (contract, text) = match kind.as_str() {
                "decision" => (
                    args.first().cloned(),
                    args.get(1..).unwrap_or_default().join(" "),
                ),
                _ => (None, args.join(" ")),
            };
            let req = Request::Need {
                session: session()?,
                kind: kind.clone(),
                contract,
                text,
            };
            ask(&cli.sock()?, &req, WORKER_PATIENCE)?;
            println!("Need recorded; end your turn now. The answer resumes you.");
        }
        Cmd::Freeze { contract } => {
            let req = Request::Freeze {
                session: session()?,
                contract: contract.clone(),
            };
            ask(&cli.sock()?, &req, WORKER_PATIENCE)?;
            println!("Contract `{contract}` frozen.");
        }
        Cmd::Send {
            to,
            text,
            now,
            seen,
        } => {
            let req = Request::Send {
                session: session().ok(),
                to: to.clone(),
                text: text.clone(),
                now: *now,
                seen: *seen,
            };
            ask(&cli.sock()?, &req, WORKER_PATIENCE)?;
        }
        Cmd::Inbox => {
            let msgs = ask(
                &cli.sock()?,
                &Request::Inbox {
                    session: session().ok(),
                },
                WORKER_PATIENCE,
            )?;
            for m in msgs.as_array().into_iter().flatten() {
                println!(
                    "[{}] from {}:\n{}\n",
                    m["id"],
                    m["from"].as_str().unwrap_or(""),
                    m["body"].as_str().unwrap_or("")
                );
            }
        }
        Cmd::Amend {
            task,
            verify,
            touches,
            budget,
            seen,
        } => {
            let req = Request::Amend {
                session: session().ok(),
                task: task.clone(),
                verify: verify.clone(),
                touches: (!touches.is_empty()).then(|| touches.clone()),
                budget: *budget,
                seen: *seen,
            };
            ask(&cli.sock()?, &req, OPERATOR_PATIENCE)?;
            println!("Task `{task}` amended; its session hears at its next turn boundary.");
        }
        Cmd::Gate { base, verify } => {
            return ops::open_gate(cli.load().ok(), base, verify.as_deref());
        }
        Cmd::Try { file, calls } => {
            let edits = match program(&read_text(file)?) {
                Ok(e) => e,
                Err(bad) => {
                    println!("{bad}");
                    return Ok(1);
                }
            };
            let seq = u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|e| e.to_string())?
                    .as_nanos(),
            )
            .unwrap_or(u64::MAX);
            let req = Request::Try {
                session: session()?,
                epoch: epoch()?,
                seq,
                edits,
                calls: *calls,
            };
            let answer = ask(&cli.sock()?, &req, WORKER_PATIENCE)?;
            println!("{}", answer["text"].as_str().unwrap_or(""));
            return Ok(u8::from(answer["answer"] != "landed"));
        }
        Cmd::Run { cmd, file } => {
            let edits = match file.as_deref().map(read_text).transpose()? {
                Some(text) => program(&text)?,
                None => Vec::new(),
            };
            let req = Request::Run {
                session: session()?,
                epoch: epoch()?,
                cmd: cmd.clone(),
                edits,
            };
            let out = ask(&cli.sock()?, &req, WORKER_PATIENCE)?;
            let exit = out["exit"].as_i64();
            match exit {
                Some(code) => println!("[exit {code}]"),
                None => println!("[did not run]"),
            }
            println!("{}", out["output"].as_str().unwrap_or(""));
            return Ok(u8::from(exit != Some(0)));
        }
        Cmd::Up => return ops::up(&cli.config_path()?, &fw_bin()?),
        Cmd::Plan { file } => {
            let text =
                std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
            let cfg = cli.load().ok();
            let goals = ops::check_plan(&text, file, cfg.as_ref())?;
            let data = ask(
                &cli.sock()?,
                &Request::Plan { text, goals },
                OPERATOR_PATIENCE,
            )?;
            println!("Plan added: {}", data["added"]);
        }
        Cmd::Serve => conductor::run(cli.load()?)?,
        Cmd::Status { json } => {
            let data = ask(&cli.sock()?, &Request::Status, OPERATOR_PATIENCE)?;
            if *json {
                println!("{data}");
            } else {
                ops::print_status(&data);
            }
        }
        Cmd::Watch => watch::run(&cli.sock()?)?,
        Cmd::Events { from, follow } => events(&cli.state()?, *from, *follow)?,
        Cmd::Pause { task } => {
            ask(
                &cli.sock()?,
                &Request::Pause { task: task.clone() },
                OPERATOR_PATIENCE,
            )?;
        }
        Cmd::Resume { task } => {
            ask(
                &cli.sock()?,
                &Request::Resume { task: task.clone() },
                OPERATOR_PATIENCE,
            )?;
        }
        Cmd::Stop => {
            let sock = cli.sock()?;
            if !sock.exists() {
                return Err(format!("no conductor at {}", sock.display()));
            }
            match ask(&sock, &Request::Stop, OPERATOR_PATIENCE) {
                // It may exit before its answer is written: gone is stopped.
                Err(_) if !sock.exists() => {}
                other => drop(other?),
            }
        }
        Cmd::Retry { seen } => {
            ask(
                &cli.sock()?,
                &Request::Retry { seen: *seen },
                OPERATOR_PATIENCE,
            )?;
        }
        Cmd::Clock { advance } => {
            let req = Request::Clock {
                advance_ms: advance * 1000,
            };
            ask(&cli.sock()?, &req, OPERATOR_PATIENCE)?;
        }
        Cmd::Doctor => return Ok(ops::doctor(cli)),
        Cmd::Hook { event, arg } => {
            let mut input = String::new();
            let _ = std::io::stdin().read_to_string(&mut input);
            // A tool end runs after every tool call and decides nothing yet:
            // it never holds the crew up across a conductor restart.
            let patience = if event == HookEvent::ToolEnd.as_str() {
                OPERATOR_PATIENCE
            } else {
                WORKER_PATIENCE
            };
            let reply = match (session(), cli.sock()) {
                (Ok(session), Ok(sock)) => {
                    let req = Request::Hook {
                        session,
                        event: event.clone(),
                        arg: arg.clone(),
                        payload: serde_json::from_str(&input).unwrap_or(Value::Null),
                    };
                    ask(&sock, &req, patience).unwrap_or_else(|_| json!({}))
                }
                _ => json!({}),
            };
            println!("{reply}");
        }
        Cmd::Exec {
            task: _,
            session,
            launch,
            argv,
        } => return exec(&cli.sock()?, session, *launch, argv),
        Cmd::RelayHarness {
            session,
            prompt,
            model: _,
        } => {
            let dir = cli.state()?.join("relay").join(session);
            let fw = vec![fw_bin()?.display().to_string()];
            let code = relay::run_harness(&dir, session, prompt, &fw, &mut std::io::stdout())
                .map_err(|e| e.to_string())?;
            return Ok(u8::try_from(code).unwrap_or(1));
        }
        Cmd::Relay { cmd } => {
            let (session, timeout, end) = match cmd {
                RelayCmd::Next { session, timeout } => (session, timeout, false),
                RelayCmd::EndTurn { session, timeout } => (session, timeout, true),
            };
            let dir = cli.state()?.join("relay").join(session);
            let timeout = timeout.map(Duration::from_secs);
            let sock = cli.sock()?;
            let finished = || task_finished(&sock, session);
            let next = if end {
                relay::end_turn(&dir, timeout, finished)
            } else {
                relay::next(&dir, timeout, finished)
            }
            .map_err(|e| e.to_string())?;
            match next {
                Next::Prompt(p) => println!("{p}"),
                // The turn ended and the harness with it: a normal end of
                // `end-turn`; `next` found no harness to work for.
                Next::Ended => {
                    println!("[ended]");
                    return Ok(if end { 0 } else { 3 });
                }
            }
        }
        Cmd::StubHarness {
            session,
            script,
            prompt,
        } => {
            let text = std::fs::read_to_string(script)
                .map_err(|e| format!("{}: {e}", script.display()))?;
            let script: Script =
                serde_json::from_str(&text).map_err(|e| format!("{}: {e}", script.display()))?;
            let dir = cli.state()?.join("stub");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            let fw = vec![fw_bin()?.display().to_string()];
            let pos = dir.join(format!("{session}.pos"));
            let code = stub::run(
                &script,
                session,
                prompt,
                &fw,
                &cwd,
                &pos,
                &mut std::io::stdout(),
            )
            .map_err(|e| e.to_string())?;
            return Ok(u8::try_from(code).unwrap_or(1));
        }
    }
    Ok(0)
}

/// How often `fw events --follow` looks for new entries.
const FOLLOW_POLL: Duration = Duration::from_millis(100);

/// `fw events`: read the log straight from the store, beside the conductor.
/// A reader that goes away (a closed pipe) ends it quietly.
fn events(state: &Path, from: u64, follow: bool) -> Result<(), String> {
    use std::io::Write;
    let db = state.join("fw.db");
    let store = store::Store::open_read(&db).map_err(|e| format!("{}: {e}", db.display()))?;
    let mut after = from.saturating_sub(1);
    let mut out = std::io::stdout().lock();
    loop {
        for (seq, ts, entry) in store.raw_since(after).map_err(|e| e.to_string())? {
            if writeln!(out, r#"{{"seq":{seq},"ts":{ts},"entry":{entry}}}"#).is_err() {
                return Ok(());
            }
            after = seq;
        }
        if out.flush().is_err() || !follow {
            return Ok(());
        }
        std::thread::sleep(FOLLOW_POLL);
    }
}

/// `fw exec`: run the harness, reporting its start and exit to the conductor
/// (retried across a conductor restart). Exits as the harness did.
fn exec(sock: &Path, session: &str, launch: u64, argv: &[String]) -> Result<u8, String> {
    let report = |report: ExecReport| {
        let req = Request::Exec {
            session: session.to_string(),
            launch,
            report,
        };
        let _ = call(sock, &req, Duration::from_secs(600));
    };
    let ended = fw_proc::exec::supervise(argv, None, &[], |e| {
        report(match e {
            ExecEvent::Started { pid } => ExecReport::Started { pid },
            ExecEvent::Exited { code, signal } => ExecReport::Exited { code, signal },
        });
    })
    .map_err(|e| e.to_string())?;
    Ok(match ended {
        ExecEvent::Exited { code: Some(c), .. } => u8::try_from(c).unwrap_or(1),
        ExecEvent::Exited {
            signal: Some(s), ..
        } => u8::try_from(128 + s).unwrap_or(1),
        _ => 1,
    })
}
