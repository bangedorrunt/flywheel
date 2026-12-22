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

impl Tmux {
    /// The one session for a conductor state dir: `fw-<FNV-1a of the path>`,
    /// stable across restarts and builds, so live panes are re-adopted.
    #[must_use]
    pub fn for_state_dir(state: &Path) -> Self {
        let hash = state
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .fold(0x811c_9dc5_u32, |h, b| {
                (h ^ u32::from(*b)).wrapping_mul(0x0100_0193)
            });
        Self {
            session: format!("fw-{hash:08x}"),
        }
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

/// rex, the real pane plane: `rex run --keep-open` blocks. Untestable on this
/// cloud; the argv and the reply parsing are unit-tested.
#[derive(Debug, Clone)]
pub struct Rex {
    pub bin: PathBuf,
    pub session: String,
}

const SHELLS: [&str; 6] = ["sh", "bash", "zsh", "fish", "dash", "nu"];

impl Rex {
    fn open_args(
        &self,
        name: &str,
        cwd: &str,
        argv: &[String],
        env: &[(String, String)],
    ) -> Vec<String> {
        let s = &self.session;
        let mut args = strings(&[
            "run",
            "-s",
            s,
            "--label",
            name,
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
}

/// The block id `rex run --json` printed.
fn rex_block_id(v: &Value) -> Option<String> {
    v["block_ids"][0]
        .as_str()
        .or_else(|| v["block_id"].as_str())
        .map(str::to_string)
}

/// A `process` reply: a non-shell program in front means it runs.
fn rex_status(v: &Value) -> PaneStatus {
    match v["foreground"]["name"].as_str() {
        Some(name) if !name.is_empty() && !SHELLS.contains(&name) => PaneStatus::Running {
            pid: v["foreground"]["pid"]
                .as_u64()
                .and_then(|p| u32::try_from(p).ok()),
        },
        _ => PaneStatus::Exited {
            code: v["exit_code"].as_i64().and_then(|c| i32::try_from(c).ok()),
        },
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
        let out = run(&self.bin, &self.open_args(name, utf8(cwd)?, argv, env))?;
        let block = serde_json::from_str(&out)
            .ok()
            .as_ref()
            .and_then(rex_block_id)
            .ok_or_else(|| io::Error::other(format!("rex run printed no block id: {out}")))?;
        Ok(PaneRef::Rex {
            session: self.session.clone(),
            block,
        })
    }

    fn status(&self, pane: &PaneRef) -> io::Result<PaneStatus> {
        Ok(
            match run(&self.bin, &self.process_args(self.block_of(pane)?)) {
                Ok(out) => rex_status(&serde_json::from_str(&out).unwrap_or(Value::Null)),
                Err(_) => PaneStatus::Gone,
            },
        )
    }

    fn close(&self, pane: &PaneRef) -> io::Result<()> {
        run(
            &self.bin,
            &self.api_args("block.close", self.block_of(pane)?),
        )
        .map(drop)
    }

    fn focus(&self, pane: &PaneRef) -> io::Result<()> {
        run(
            &self.bin,
            &self.api_args("block.focus", self.block_of(pane)?),
        )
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

    #[test]
    fn rex_argv() {
        let rex = Rex {
            bin: "rex".into(),
            session: "fw".into(),
        };
        let env = [("FW_SESSION".to_string(), "u1".to_string())];
        assert_eq!(
            rex.open_args(
                "slot-1",
                "/w/s1",
                &strings(&["fw", "exec", "--task", "a"]),
                &env
            ),
            strings(&[
                "run",
                "-s",
                "fw",
                "--label",
                "slot-1",
                "--keep-open",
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
            rex.process_args("b7"),
            strings(&["block", "call", "-s", "fw", "-b", "b7", "process"])
        );
        assert_eq!(
            rex.api_args("block.close", "b7"),
            strings(&[
                "api",
                "call",
                "-s",
                "fw",
                "block.close",
                r#"{"block_id":"b7"}"#
            ])
        );
    }

    #[test]
    fn rex_replies() {
        assert_eq!(
            rex_block_id(&json!({"block_ids": ["b1"]})),
            Some("b1".into())
        );
        assert_eq!(rex_block_id(&json!({"block_id": "b2"})), Some("b2".into()));
        assert_eq!(rex_block_id(&json!({})), None);
        assert_eq!(
            rex_status(&json!({"foreground": {"name": "claude", "pid": 9}})),
            PaneStatus::Running { pid: Some(9) }
        );
        assert_eq!(
            rex_status(&json!({"foreground": {"name": "zsh"}})),
            PaneStatus::Exited { code: None }
        );
        assert_eq!(
            rex_status(&json!({"exit_code": 3})),
            PaneStatus::Exited { code: Some(3) }
        );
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
    fn tmux_session_per_state_dir() {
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
