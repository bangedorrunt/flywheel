//! The relay: a simulated harness whose "model" is an external agent.
//!
//! The pane runs `fw relay-harness` ([`run_harness`]); the agent calls
//! `fw relay next` ([`next`]) for each prompt and `fw relay end-turn`
//! ([`end_turn`]) when its turn is over. Protocol, in one directory per
//! session (`<state>/relay/<session>/`), every file written by rename:
//!
//! - `lock`: the harness holds an exclusive `flock` on it while it lives, so
//!   liveness survives SIGKILL and pid reuse. A second harness for the same
//!   session is refused.
//! - `prompt`: a prompt waiting for the agent. `next` claims it by renaming
//!   it to `working` and prints it.
//! - `end`: the agent's end-turn request. The harness then removes `working`,
//!   runs `<fw> hook turn-end` exactly as a real harness runs its Stop hook,
//!   and either writes the block reason as the next `prompt` (which
//!   `end-turn` claims and prints) or exits 0 like a one-shot `-p` run.
//!
//! A harness that is gone, killed or finished, reads as [`Next::Ended`]. A
//! resume starts a new harness on the same directory with a new prompt.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::hook::{HookEvent, run_hook, stop_payload};

const POLL: Duration = Duration::from_millis(25);

/// What the agent gets back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Prompt(String),
    /// No harness runs for this session.
    Ended,
}

fn write_atomic(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    fs::write(&tmp, text)?;
    fs::rename(tmp, dir.join(name))
}

fn remove(dir: &Path, name: &str) -> io::Result<()> {
    match fs::remove_file(dir.join(name)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn try_flock(file: &File, op: libc::c_int) -> bool {
    // SAFETY: flock on a descriptor this function borrows.
    unsafe { libc::flock(file.as_raw_fd(), op | libc::LOCK_NB) == 0 }
}

/// `Some(true)` while a harness holds the lock, `Some(false)` once one has
/// and let go, `None` before any harness started here.
fn harness_live(dir: &Path) -> io::Result<Option<bool>> {
    match File::open(dir.join("lock")) {
        Ok(file) => Ok(Some(!try_flock(&file, libc::LOCK_SH))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Run the harness side until the hook lets the turn end (returns the exit
/// code, 0) or the process is killed. `fw` is the `fw` command whose
/// `hook turn-end` decides each turn end.
pub fn run_harness(
    dir: &Path,
    session: &str,
    first_prompt: &str,
    fw: &[String],
    out: &mut impl Write,
) -> io::Result<i32> {
    fs::create_dir_all(dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))?;
    // A driver's probe holds the lock for an instant; a live harness holds it for good.
    let deadline = Instant::now() + Duration::from_secs(1);
    while !try_flock(&lock, libc::LOCK_EX) {
        if Instant::now() > deadline {
            return Err(io::Error::other(format!(
                "a relay harness already runs for session {session}"
            )));
        }
        std::thread::sleep(POLL);
    }
    for stale in ["prompt", "working", "end"] {
        remove(dir, stale)?;
    }
    writeln!(out, "[relay {session}] prompt:\n{first_prompt}")?;
    write_atomic(dir, "prompt", first_prompt)?;
    let mut blocked = false;
    loop {
        while !dir.join("end").exists() {
            std::thread::sleep(POLL);
        }
        remove(dir, "end")?;
        remove(dir, "working")?;
        match run_hook(
            fw,
            HookEvent::TurnEnd,
            None,
            &stop_payload(session, blocked),
        )? {
            Some(reason) => {
                writeln!(out, "[relay {session}] turn-end hook blocked:\n{reason}")?;
                blocked = true;
                write_atomic(dir, "prompt", &reason)?;
            }
            None => {
                writeln!(out, "[relay {session}] turn-end hook allowed; exiting")?;
                drop(lock);
                return Ok(0);
            }
        }
    }
}

/// End the agent's turn and wait for what the turn-end hook decided: the
/// next prompt, or [`Next::Ended`] when the harness exits.
pub fn end_turn(dir: &Path, timeout: Option<Duration>) -> io::Result<Next> {
    if harness_live(dir)? != Some(true) {
        return Ok(Next::Ended);
    }
    if !dir.join("working").exists() {
        return Err(io::Error::other(
            "no turn in progress: run `fw relay next` first",
        ));
    }
    write_atomic(dir, "end", "")?;
    next(dir, timeout)
}

/// Wait for the next prompt, or for the harness to be gone. Before any
/// harness started here it waits for one. `timeout` `None` waits for good.
pub fn next(dir: &Path, timeout: Option<Duration>) -> io::Result<Next> {
    let deadline = timeout.map(|t| Instant::now() + t);
    loop {
        match harness_live(dir)? {
            Some(false) => return Ok(Next::Ended),
            Some(true) => match fs::rename(dir.join("prompt"), dir.join("working")) {
                Ok(()) => return fs::read_to_string(dir.join("working")).map(Next::Prompt),
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                Err(_) => {}
            },
            None => {}
        }
        if deadline.is_some_and(|d| Instant::now() > d) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no prompt yet"));
        }
        std::thread::sleep(POLL);
    }
}
