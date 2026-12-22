//! The supervisor behind `fw exec --task T --session S -- <argv>`: runs the
//! harness in its own process group, reports start and exit, and forwards
//! the signals a pane or the conductor sends. [`stop`] ends a group.

use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// What the supervisor reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecEvent {
    /// The harness started; `pid` is also its process group id.
    Started { pid: u32 },
    /// The harness ended, with an exit code or the signal that killed it.
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
}

/// The group signals are forwarded to; 0 when no harness runs.
static CHILD_GROUP: AtomicI32 = AtomicI32::new(0);

const FORWARDED: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT];

extern "C" fn forward(sig: libc::c_int) {
    let group = CHILD_GROUP.load(Ordering::SeqCst);
    // SAFETY: kill, signal and raise are async-signal-safe.
    unsafe {
        if group > 0 {
            libc::kill(-group, sig);
        } else {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
}

/// Hand the terminal on stdin, if any, to process group `pgid`.
///
/// # Safety
/// Async-signal-safe; callable between fork and exec.
unsafe fn give_terminal(pgid: libc::pid_t) {
    // SAFETY: plain syscalls on fd 0.
    unsafe {
        if libc::isatty(0) == 1 {
            libc::signal(libc::SIGTTOU, libc::SIG_IGN);
            libc::tcsetpgrp(0, pgid);
            libc::signal(libc::SIGTTOU, libc::SIG_DFL);
        }
    }
}

/// Run `argv` in `cwd` with `env` added, in a new process group that holds
/// the terminal while it runs (so a TUI harness reads its keys). Calls
/// `report` with [`ExecEvent::Started`] then [`ExecEvent::Exited`] and
/// returns the exit event.
pub fn supervise(
    argv: &[String],
    cwd: Option<&Path>,
    env: &[(String, String)],
    mut report: impl FnMut(ExecEvent),
) -> io::Result<ExecEvent> {
    let (bin, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "fw exec needs a command"))?;
    let mut cmd = Command::new(bin);
    cmd.args(args).envs(env.iter().cloned());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            give_terminal(libc::getpid());
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let pid = child.id();
    CHILD_GROUP.store(pid as i32, Ordering::SeqCst);
    for sig in FORWARDED {
        // SAFETY: the handler only calls async-signal-safe functions.
        unsafe { libc::signal(sig, forward as *const () as libc::sighandler_t) };
    }
    report(ExecEvent::Started { pid });
    let status = child.wait();
    CHILD_GROUP.store(0, Ordering::SeqCst);
    // SAFETY: takes the terminal back for this process's own group.
    unsafe { give_terminal(libc::getpgrp()) };
    let status = status?;
    let exited = ExecEvent::Exited {
        code: status.code(),
        signal: status.signal(),
    };
    report(exited);
    Ok(exited)
}

/// True while `pid` (or a group, as a negative number) can be signalled.
#[must_use]
pub fn pid_alive(pid: u32) -> bool {
    signal(pid as i32, 0) == 0
}

fn signal(target: i32, sig: libc::c_int) -> i32 {
    // SAFETY: a plain signal to a pid or group the caller owns.
    unsafe { libc::kill(target, sig) }
}

/// End a process group: SIGTERM, then SIGKILL if any member is left after
/// `grace`. A group that is already gone is not an error.
pub fn stop(pgid: u32, grace: Duration) -> io::Result<()> {
    if pgid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal group 0 or 1",
        ));
    }
    let group = -(pgid as i32);
    if signal(group, libc::SIGTERM) != 0 {
        let err = io::Error::last_os_error();
        return if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(err)
        };
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if signal(group, 0) != 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    signal(group, libc::SIGKILL);
    Ok(())
}
