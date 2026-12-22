//! The relay: a simulated harness whose "model" is an external agent.
//!
//! The pane runs `fw relay-harness` ([`run_harness`]); the agent calls
//! `fw relay next` ([`next`]) for each prompt and `fw relay end-turn`
//! ([`end_turn`]) when its turn is over. State lives in one directory per
//! session (`<state>/relay/<session>/`); every file is written by rename:
//!
//! - `lock`: the harness holds an exclusive `flock` on it while it lives, so
//!   liveness survives SIGKILL and pid reuse. A second harness is refused.
//! - `prompt`: the next prompt. `next` claims it by renaming it `working`.
//! - `end`: `end-turn` renames `working` to `end`. The harness runs
//!   `<fw> hook turn-end` as a real harness runs its Stop hook; on block it
//!   writes the reason as the next `prompt` (which `end-turn` then claims),
//!   on allow it writes `exited` and exits 0 like a one-shot run.
//!
//! With no live harness, any of these files means the agent's harness died
//! or finished: the agent gets [`Next::Ended`] once and the files are
//! cleared. A live harness with no `working` at `end-turn` is a resumed one,
//! so the old turn also reads as ended. With neither, `next` waits for a
//! harness to start: a resume is a new harness on the same directory; once
//! the conductor holds the session's task finished, none will, and the
//! session reads as ended for good.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::hook::{HookEvent, run_hook, stop_payload};

const POLL: Duration = Duration::from_millis(25);
/// How often an idle `next` asks whether the session's task finished.
const ASK_FINISHED: Duration = Duration::from_millis(500);
const TURN_FILES: [&str; 4] = ["prompt", "working", "end", "exited"];

/// What the agent gets back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Prompt(String),
    /// The harness this agent worked for is gone.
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

/// Clear the turn files; true when there were any.
fn clear(dir: &Path) -> io::Result<bool> {
    let mut any = false;
    for name in TURN_FILES {
        any |= dir.join(name).exists();
        remove(dir, name)?;
    }
    Ok(any)
}

fn try_flock(file: &File, op: libc::c_int) -> bool {
    // SAFETY: flock on a descriptor this function borrows.
    unsafe { libc::flock(file.as_raw_fd(), op | libc::LOCK_NB) == 0 }
}

/// `None` while a harness lives; otherwise a shared lock that keeps a
/// harness from starting (and writing its first prompt) until it drops.
fn idle_guard(dir: &Path) -> io::Result<Option<File>> {
    fs::create_dir_all(dir)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))?;
    Ok(try_flock(&file, libc::LOCK_SH).then_some(file))
}

/// Run the harness side until the hook lets the turn end (returns 0) or the
/// process is killed. `fw` is the `fw` command whose `hook turn-end` decides.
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
    // A driver's probe holds the lock for an instant; a live harness for good.
    let deadline = Instant::now() + Duration::from_secs(1);
    while !try_flock(&lock, libc::LOCK_EX) {
        if Instant::now() > deadline {
            return Err(io::Error::other(format!(
                "a relay harness already runs for {session}"
            )));
        }
        std::thread::sleep(POLL);
    }
    clear(dir)?;
    writeln!(out, "[relay {session}] prompt:\n{first_prompt}")?;
    write_atomic(dir, "prompt", first_prompt)?;
    let mut blocked = false;
    loop {
        while !dir.join("end").exists() {
            std::thread::sleep(POLL);
        }
        if let Some(reason) = run_hook(
            fw,
            HookEvent::TurnEnd,
            None,
            &stop_payload(session, blocked),
        )? {
            writeln!(out, "[relay {session}] turn-end hook blocked:\n{reason}")?;
            blocked = true;
            write_atomic(dir, "prompt", &reason)?;
            remove(dir, "end")?;
        } else {
            writeln!(out, "[relay {session}] turn-end hook allowed; exiting")?;
            write_atomic(dir, "exited", "")?;
            remove(dir, "end")?;
            return Ok(0);
        }
    }
}

/// End the agent's turn and wait for what the turn-end hook decided: the
/// next prompt, or [`Next::Ended`] when the harness exits or is gone.
pub fn end_turn(
    dir: &Path,
    timeout: Option<Duration>,
    finished: impl FnMut() -> bool,
) -> io::Result<Next> {
    if let Some(_idle) = idle_guard(dir)? {
        clear(dir)?;
        return Ok(Next::Ended);
    }
    match fs::rename(dir.join("working"), dir.join("end")) {
        Ok(()) => next(dir, timeout, finished),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Next::Ended),
        Err(e) => Err(e),
    }
}

/// Wait for the next prompt, or for the harness to be gone (also mid-turn,
/// so a killed harness reads as ended). With no harness and nothing left of
/// one, it waits for one to start, unless `finished` says the session's task
/// finished: then none will. `timeout` `None` waits for good.
pub fn next(
    dir: &Path,
    timeout: Option<Duration>,
    mut finished: impl FnMut() -> bool,
) -> io::Result<Next> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut asked: Option<Instant> = None;
    loop {
        if let Some(idle) = idle_guard(dir)? {
            if clear(dir)? {
                return Ok(Next::Ended);
            }
            // Asked without the lock, so a harness may start meanwhile.
            drop(idle);
            if asked.is_none_or(|a| a.elapsed() >= ASK_FINISHED) {
                asked = Some(Instant::now());
                if finished() {
                    return Ok(Next::Ended);
                }
            }
        } else {
            match fs::rename(dir.join("prompt"), dir.join("working")) {
                Ok(()) => return fs::read_to_string(dir.join("working")).map(Next::Prompt),
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                Err(_) => {}
            }
        }
        if deadline.is_some_and(|d| Instant::now() > d) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no prompt yet"));
        }
        std::thread::sleep(POLL);
    }
}
