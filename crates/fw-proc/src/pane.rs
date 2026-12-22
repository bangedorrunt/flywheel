//! Pane backends. A pane gets argv at open, then only status reads, focus
//! and close: nothing is ever typed into one. A [`PaneRef`] is plain data, so
//! the conductor stores it and re-adopts the pane after a restart.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::strings;

/// A pane, as stored by the conductor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum PaneRef {
    Tmux { session: String, pane: String },
    Rex { session: String, block: String },
    Headless { pid: u32 },
}

/// What a pane's program is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneStatus {
    /// The program runs (`pid` when the backend reports one).
    Running { pid: Option<u32> },
    /// The program ended; the pane stays readable. tmux may omit the code
    /// now and then; the `fw exec` report is the authority.
    Exited { code: Option<i32> },
    /// No such pane.
    Gone,
}

pub trait PaneBackend {
    /// Open a pane named `name` running `argv` in `cwd` with `env` added.
    fn open(
        &self,
        name: &str,
        cwd: &Path,
        argv: &[String],
        env: &[(String, String)],
    ) -> io::Result<PaneRef>;
    fn status(&self, pane: &PaneRef) -> io::Result<PaneStatus>;
    fn close(&self, pane: &PaneRef) -> io::Result<()>;
    fn focus(&self, pane: &PaneRef) -> io::Result<()>;

    fn alive(&self, pane: &PaneRef) -> io::Result<bool> {
        Ok(matches!(self.status(pane)?, PaneStatus::Running { .. }))
    }
}

fn wrong_backend(pane: &PaneRef) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("not this backend's pane: {pane:?}"),
    )
}

fn utf8(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other("path is not UTF-8"))
}

/// `env K=V… argv…`: env rides in argv, so no shell ever parses it.
fn with_env(argv: &[String], env: &[(String, String)]) -> Vec<String> {
    let mut out = vec!["env".to_string()];
    out.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
    out.extend(argv.iter().cloned());
    out
}

fn run(bin: &Path, args: &[String]) -> io::Result<String> {
    let out = Command::new(bin).args(args).stdin(Stdio::null()).output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(io::Error::other(format!(
            "{} {}: {}",
            bin.display(),
            args.join(" "),
            err.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// tmux, the rex stand-in: one session per conductor state dir, one window
/// per pane, `remain-on-exit` so a finished crew stays readable.
#[derive(Debug, Clone)]
pub struct Tmux {
    pub session: String,
}

/// The one session for a conductor state dir: `fw-<FNV-1a of the path>`,
/// stable across restarts and builds, so live panes are re-adopted.
fn state_session(state: &Path) -> String {
    let hash = state
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(*b)).wrapping_mul(0x0100_0193)
        });
    format!("fw-{hash:08x}")
}

impl Tmux {
    #[must_use]
    pub fn for_state_dir(state: &Path) -> Self {
        Self {
            session: state_session(state),
        }
    }

    /// The session's window names; none when it does not exist.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let target = format!("={}", self.session);
        Self::tmux(&["list-windows", "-t", &target, "-F", "#{window_name}"])
            .map(|out| out.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn tmux(args: &[&str]) -> io::Result<String> {
        run(Path::new("tmux"), &strings(args))
    }

    fn pane_of<'a>(&self, pane: &'a PaneRef) -> io::Result<&'a str> {
        match pane {
            PaneRef::Tmux { session, pane } if *session == self.session => Ok(pane),
            other => Err(wrong_backend(other)),
        }
    }
}

/// tmux ends a command at an argument ending in `;`; `\;` keeps it literal.
fn tmux_literal(arg: String) -> String {
    match arg.strip_suffix(';') {
        Some(head) => format!("{head}\\;"),
        None => arg,
    }
}

impl PaneBackend for Tmux {
    fn open(
        &self,
        name: &str,
        cwd: &Path,
        argv: &[String],
        env: &[(String, String)],
    ) -> io::Result<PaneRef> {
        let s = &self.session;
        let window = format!("={s}:={name}");
        let exists = Self::tmux(&["has-session", "-t", &format!("={s}")]).is_ok();
        // The slot's previous crew stayed readable until now; it is set aside
        // and killed once the new window keeps the session alive.
        let old = format!("{name}~");
        if exists {
            let _ = Self::tmux(&["rename-window", "-t", &window, &old]);
        }
        let mut args = if exists {
            strings(&["new-window", "-d", "-t", &format!("={s}:")])
        } else {
            strings(&["new-session", "-d", "-s", s])
        };
        args.extend(strings(&[
            "-n",
            name,
            "-c",
            utf8(cwd)?,
            "-P",
            "-F",
            "#{pane_id}",
            "--",
        ]));
        args.extend(with_env(argv, env).into_iter().map(tmux_literal));
        // One command list: the option is set before a program that exits at
        // once can be reaped.
        args.extend(strings(&[
            ";",
            "set-option",
            "-w",
            "-t",
            &window,
            "remain-on-exit",
            "on",
        ]));
        let pane = run(Path::new("tmux"), &args)?.trim().to_string();
        if exists {
            let _ = Self::tmux(&["kill-window", "-t", &format!("={s}:={old}")]);
        }
        Ok(PaneRef::Tmux {
            session: s.clone(),
            pane,
        })
    }

    fn status(&self, pane: &PaneRef) -> io::Result<PaneStatus> {
        let id = self.pane_of(pane)?;
        let fmt = "#{pane_id} #{pane_pid} #{pane_dead} #{pane_dead_status}";
        let target = format!("={}", self.session);
        Ok(
            match Self::tmux(&["list-panes", "-s", "-t", &target, "-F", fmt]) {
                Ok(list) => parse_tmux_status(&list, id),
                Err(_) => PaneStatus::Gone,
            },
        )
    }

    fn close(&self, pane: &PaneRef) -> io::Result<()> {
        let id = self.pane_of(pane)?;
        match self.status(pane)? {
            PaneStatus::Gone => Ok(()),
            _ => Self::tmux(&["kill-pane", "-t", id]).map(drop),
        }
    }

    fn focus(&self, pane: &PaneRef) -> io::Result<()> {
        Self::tmux(&["select-window", "-t", self.pane_of(pane)?]).map(drop)
    }
}

fn parse_tmux_status(list: &str, id: &str) -> PaneStatus {
    let Some(line) = list.lines().find(|l| l.split(' ').next() == Some(id)) else {
        return PaneStatus::Gone;
    };
    let f: Vec<&str> = line.split(' ').collect();
    if f.get(2) == Some(&"1") {
        PaneStatus::Exited {
            code: f.get(3).and_then(|c| c.parse().ok()),
        }
    } else {
        PaneStatus::Running {
            pid: f.get(1).and_then(|p| p.parse().ok()),
        }
    }
}

/// rex, the real pane plane: one session per conductor state dir, one
/// `--keep-open` block per pane, so a finished crew stays readable until its
/// slot takes the next launch.
#[derive(Debug, Clone)]
pub struct Rex {
    pub bin: PathBuf,
    pub session: String,
}

/// The oldest rex control API this backend was tested on (rex
/// 1.1.0-preview.2); `open` refuses an older server.
pub const REX_MIN_API: u64 = 64;

impl Rex {
    /// The `rex` on PATH, in the state dir's session.
    #[must_use]
    pub fn for_state_dir(state: &Path) -> Self {
        Self {
            bin: "rex".into(),
            session: state_session(state),
        }
    }

    fn rex(&self, args: &[String]) -> io::Result<String> {
        run(&self.bin, args)
    }

    /// The server's control API revision. Never starts a server: a missing
    /// one is an error.
    pub fn api_revision(&self) -> io::Result<u64> {
        let out = self.rex(&strings(&[
            "--autostart=false",
            "api",
            "call",
            "server.status",
        ]))?;
        json(&out)?["api_revision"]
            .as_u64()
            .ok_or_else(|| io::Error::other(format!("rex server.status has no revision: {out}")))
    }

    /// The session's blocks as (block id, label); none when it does not exist.
    pub fn blocks(&self) -> io::Result<Vec<(String, String)>> {
        let out = match self.rex(&strings(&["block", "ls", "-s", &self.session, "--json"])) {
            Ok(out) => out,
            Err(e) if not_found(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(rex_blocks(&json(&out)?))
    }

    /// Close the finished blocks labelled `name` other than `keep`: a slot's
    /// previous crew, once the slot takes its next launch. A live block is
    /// never closed.
    fn close_finished(&self, name: &str, keep: &str) -> io::Result<()> {
        for (block, label) in self.blocks()? {
            if label != name || block == keep {
                continue;
            }
            let pane = PaneRef::Rex {
                session: self.session.clone(),
                block,
            };
            if matches!(self.status(&pane), Ok(PaneStatus::Exited { .. })) {
                self.close(&pane)?;
            }
        }
        Ok(())
    }

    /// `rex run` into the existing session; the block does not take focus.
    fn run_args(
        &self,
        name: &str,
        cwd: &str,
        argv: &[String],
        env: &[(String, String)],
    ) -> Vec<String> {
        let mut args = strings(&[
            "run",
            "-s",
            &self.session,
            "--label",
            name,
            "--keep-open",
            "--focus=false",
            "--json",
            "-c",
            cwd,
            "--",
        ]);
        args.extend(with_env(argv, env));
        args
    }

    /// `rex new`: the session's first block is the pane itself.
    fn new_args(&self, cwd: &str, argv: &[String], env: &[(String, String)]) -> Vec<String> {
        let mut args = strings(&[
            "new",
            &self.session,
            "--keep-open",
            "--json",
            "-c",
            cwd,
            "--",
        ]);
        args.extend(with_env(argv, env));
        args
    }

    fn process_args(&self, block: &str) -> Vec<String> {
        strings(&["block", "call", "-s", &self.session, "-b", block, "process"])
    }

    fn api_args(&self, method: &str, block: &str) -> Vec<String> {
        let body = serde_json::json!({ "block_id": block }).to_string();
        strings(&["api", "call", "-s", &self.session, method, &body])
    }

    fn block_of<'a>(&self, pane: &'a PaneRef) -> io::Result<&'a str> {
        match pane {
            PaneRef::Rex { session, block } if *session == self.session => Ok(block),
            other => Err(wrong_backend(other)),
        }
    }

    fn check_api(&self) -> io::Result<()> {
        match self.api_revision()? {
            r if r >= REX_MIN_API => Ok(()),
            r => Err(io::Error::other(format!(
                "rex API revision {r}; fw needs {REX_MIN_API} or later"
            ))),
        }
    }

    fn session_exists(&self) -> io::Result<bool> {
        match self.rex(&strings(&["session", "inspect", &self.session, "--json"])) {
            Ok(_) => Ok(true),
            Err(e) if not_found(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

fn json(out: &str) -> io::Result<Value> {
    serde_json::from_str(out).map_err(|e| io::Error::other(format!("rex reply {out:?}: {e}")))
}

/// rex exits 3 for every error; a missing session or block says "not found".
fn not_found(e: &io::Error) -> bool {
    e.to_string().contains("not found")
}

/// The block id in a `rex run --json` or `rex new --json` reply.
fn rex_block_id(v: &Value) -> Option<String> {
    v["block_ids"][0]
        .as_str()
        .or_else(|| v["initial_windows"][0]["block_ids"][0].as_str())
        .map(str::to_string)
}

/// (block id, label) of each block in a `rex block ls --json` reply.
fn rex_blocks(v: &Value) -> Vec<(String, String)> {
    v["blocks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| {
            Some((
                b["block_id"].as_str()?.to_string(),
                b["label"].as_str().unwrap_or_default().to_string(),
            ))
        })
        .collect()
}

/// A terminal block's `process` reply: `last_exit` is null while the command
/// runs (`child` is its process) and `{exit_code, error?}` once it ended. A
/// signal death reports exit code -1, read as no code.
fn rex_status(v: &Value) -> io::Result<PaneStatus> {
    match v.get("last_exit") {
        Some(Value::Null) => Ok(PaneStatus::Running {
            pid: v["child"]["pid"]
                .as_u64()
                .and_then(|p| u32::try_from(p).ok()),
        }),
        Some(exit) if exit.is_object() => Ok(PaneStatus::Exited {
            code: exit["exit_code"]
                .as_i64()
                .and_then(|c| i32::try_from(c).ok())
                .filter(|c| *c >= 0),
        }),
        _ => Err(io::Error::other(format!(
            "unexpected rex process reply: {v}"
        ))),
    }
}

impl PaneBackend for Rex {
    fn open(
        &self,
        name: &str,
        cwd: &Path,
        argv: &[String],
        env: &[(String, String)],
    ) -> io::Result<PaneRef> {
        self.check_api()?;
        let cwd = utf8(cwd)?;
        let fresh = !self.session_exists()?;
        let args = if fresh {
            self.new_args(cwd, argv, env)
        } else {
            self.run_args(name, cwd, argv, env)
        };
        let out = self.rex(&args)?;
        let block = rex_block_id(&json(&out)?)
            .ok_or_else(|| io::Error::other(format!("rex printed no block id: {out}")))?;
        if fresh {
            self.rex(&strings(&[
                "block",
                "rename",
                "-s",
                &self.session,
                &block,
                name,
            ]))?;
        } else {
            // The crew runs either way; a block left over is only clutter.
            let _ = self.close_finished(name, &block);
        }
        Ok(PaneRef::Rex {
            session: self.session.clone(),
            block,
        })
    }

    fn status(&self, pane: &PaneRef) -> io::Result<PaneStatus> {
        match self.rex(&self.process_args(self.block_of(pane)?)) {
            Ok(out) => rex_status(&json(&out)?),
            Err(e) if not_found(&e) => Ok(PaneStatus::Gone),
            Err(e) => Err(e),
        }
    }

    fn close(&self, pane: &PaneRef) -> io::Result<()> {
        match self.rex(&self.api_args("block.close", self.block_of(pane)?)) {
            Err(e) if !not_found(&e) => Err(e),
            _ => Ok(()),
        }
    }

    fn focus(&self, pane: &PaneRef) -> io::Result<()> {
        self.rex(&self.api_args("session.focus_block", self.block_of(pane)?))
            .map(drop)
    }
}

/// Plain child processes in their own process group, output to
/// `<log_dir>/<name>.log`. For tests and for a conductor with no multiplexer.
#[derive(Debug, Default)]
pub struct Headless {
    pub log_dir: PathBuf,
    exited: Mutex<HashMap<u32, Option<i32>>>,
}

impl Headless {
    #[must_use]
    pub fn new(log_dir: impl Into<PathBuf>) -> Self {
        Self {
            log_dir: log_dir.into(),
            exited: Mutex::default(),
        }
    }

    fn pid_of(pane: &PaneRef) -> io::Result<u32> {
        match pane {
            PaneRef::Headless { pid } => Ok(*pid),
            other => Err(wrong_backend(other)),
        }
    }
}

impl PaneBackend for Headless {
    fn open(
        &self,
        name: &str,
        cwd: &Path,
        argv: &[String],
        env: &[(String, String)],
    ) -> io::Result<PaneRef> {
        let (bin, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty argv"))?;
        std::fs::create_dir_all(&self.log_dir)?;
        let log = File::create(self.log_dir.join(format!("{name}.log")))?;
        let child = Command::new(bin)
            .args(args)
            .current_dir(cwd)
            .envs(env.iter().cloned())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0)
            .spawn()?;
        Ok(PaneRef::Headless { pid: child.id() })
    }

    /// Reaps its own children; a pid from before a restart is only probed.
    fn status(&self, pane: &PaneRef) -> io::Result<PaneStatus> {
        let pid = Self::pid_of(pane)?;
        let mut exited = self.exited.lock().expect("headless lock");
        if let Some(code) = exited.get(&pid) {
            return Ok(PaneStatus::Exited { code: *code });
        }
        let mut raw = 0;
        // SAFETY: a plain syscall on a pid; no memory is shared.
        let reaped = unsafe { libc::waitpid(pid as i32, &mut raw, libc::WNOHANG) };
        if reaped == pid as i32 {
            let code = libc::WIFEXITED(raw).then(|| libc::WEXITSTATUS(raw));
            exited.insert(pid, code);
            return Ok(PaneStatus::Exited { code });
        }
        Ok(if reaped == 0 || crate::exec::pid_alive(pid) {
            PaneStatus::Running { pid: Some(pid) }
        } else {
            PaneStatus::Gone
        })
    }

    fn close(&self, pane: &PaneRef) -> io::Result<()> {
        crate::exec::stop(Self::pid_of(pane)?, Duration::from_millis(500))?;
        self.status(pane).map(drop)
    }

    fn focus(&self, pane: &PaneRef) -> io::Result<()> {
        Self::pid_of(pane).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rex() -> Rex {
        Rex {
            bin: "rex".into(),
            session: "fw".into(),
        }
    }

    #[test]
    fn rex_argv() {
        let rex = rex();
        let env = [("FW_SESSION".to_string(), "u1".to_string())];
        let argv = strings(&["fw", "exec", "--task", "a"]);
        assert_eq!(
            rex.run_args("slot-1", "/w/s1", &argv, &env),
            strings(&[
                "run",
                "-s",
                "fw",
                "--label",
                "slot-1",
                "--keep-open",
                "--focus=false",
                "--json",
                "-c",
                "/w/s1",
                "--",
                "env",
                "FW_SESSION=u1",
                "fw",
                "exec",
                "--task",
                "a"
            ])
        );
        assert_eq!(
            rex.new_args("/w/s1", &argv, &[]),
            strings(&[
                "new",
                "fw",
                "--keep-open",
                "--json",
                "-c",
                "/w/s1",
                "--",
                "env",
                "fw",
                "exec",
                "--task",
                "a"
            ])
        );
        assert_eq!(
            rex.process_args("b7"),
            strings(&["block", "call", "-s", "fw", "-b", "b7", "process"])
        );
        assert_eq!(
            rex.api_args("session.focus_block", "b7"),
            strings(&[
                "api",
                "call",
                "-s",
                "fw",
                "session.focus_block",
                r#"{"block_id":"b7"}"#
            ])
        );
    }

    /// Replies captured from rex 1.1.0-preview.2 (API revision 64).
    fn fixture(name: &str) -> Value {
        let path = format!(
            "{}/tests/fixtures/rex/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn rex_replies() {
        assert_eq!(
            rex_block_id(&fixture("run")).as_deref(),
            Some("block:01a29d86-255b-7d94-9ccc-85b6f42b921a")
        );
        assert_eq!(
            rex_block_id(&fixture("new")).as_deref(),
            Some("block:01a29d86-253b-7f4d-a145-d14eec0e9850")
        );
        assert_eq!(rex_block_id(&json!({})), None);
        assert_eq!(
            rex_blocks(&fixture("block-ls")),
            [
                ("block:01a29db7-3a5f-795e-bf41-31452a00b27c", "shell"),
                ("block:01a29db7-3a7d-764a-b786-fa159fa59c3e", "slot-1"),
            ]
            .map(|(b, l)| (b.to_string(), l.to_string()))
        );
        assert!(rex_blocks(&json!({})).is_empty());
        assert_eq!(fixture("server-status")["api_revision"], REX_MIN_API);
        // A `bash -c` script runs with bash itself as the child.
        assert_eq!(
            rex_status(&fixture("process-running-bash")).unwrap(),
            PaneStatus::Running { pid: Some(1053) }
        );
        assert_eq!(
            rex_status(&fixture("process-exited-7")).unwrap(),
            PaneStatus::Exited { code: Some(7) }
        );
        assert_eq!(
            rex_status(&fixture("process-exited-0")).unwrap(),
            PaneStatus::Exited { code: Some(0) }
        );
        assert_eq!(
            rex_status(&fixture("process-killed")).unwrap(),
            PaneStatus::Exited { code: None }
        );
        assert_eq!(
            rex_status(&json!({"last_exit": null})).unwrap(),
            PaneStatus::Running { pid: None }
        );
        assert!(rex_status(&json!({"exit_code": 3})).is_err());
    }

    #[test]
    fn tmux_status_parse_and_literal_semicolons() {
        let list = "%1 100 0 \n%2 200 1 7\n";
        assert_eq!(
            parse_tmux_status(list, "%1"),
            PaneStatus::Running { pid: Some(100) }
        );
        assert_eq!(
            parse_tmux_status(list, "%2"),
            PaneStatus::Exited { code: Some(7) }
        );
        assert_eq!(parse_tmux_status(list, "%3"), PaneStatus::Gone);
        assert_eq!(tmux_literal("a;".into()), "a\\;");
        assert_eq!(tmux_literal("a;b".into()), "a;b");
    }

    #[test]
    fn one_session_per_state_dir() {
        let a = Tmux::for_state_dir(Path::new("/w/state"));
        assert_eq!(
            a.session,
            Tmux::for_state_dir(Path::new("/w/state")).session
        );
        assert_ne!(
            a.session,
            Tmux::for_state_dir(Path::new("/w/other")).session
        );
        assert_eq!(Tmux::for_state_dir(Path::new("")).session, "fw-811c9dc5");
        assert_eq!(Rex::for_state_dir(Path::new("/w/state")).session, a.session);
    }

    #[test]
    fn pane_ref_round_trips() {
        let p = PaneRef::Tmux {
            session: "fw-x".into(),
            pane: "%4".into(),
        };
        let text = serde_json::to_string(&p).unwrap();
        assert_eq!(text, r#"{"backend":"tmux","session":"fw-x","pane":"%4"}"#);
        assert_eq!(serde_json::from_str::<PaneRef>(&text).unwrap(), p);
    }
}
