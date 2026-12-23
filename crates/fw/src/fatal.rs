//! A conductor that dies says why: every fatal error and every panic, in any
//! thread, is written with its context to stderr and to the conductor's own
//! log (`<state>/logs/conductor.log`) before the process exits. A panic in a
//! lane thread ends the process too, since the conductor would otherwise
//! wait for that lane for ever.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static LOG: OnceLock<PathBuf> = OnceLock::new();

/// Where the conductor's log is.
pub fn log_path(state: &Path) -> PathBuf {
    state.join("logs").join("conductor.log")
}

/// Log fatal errors under `state`, and make every panic one.
pub fn install(state: &Path) {
    let _ = LOG.set(log_path(state));
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".into());
        let at = info
            .location()
            .map_or_else(String::new, |l| format!(" at {}:{}", l.file(), l.line()));
        let trace = std::backtrace::Backtrace::force_capture();
        write(&format!(
            "the conductor panicked in thread `{}`{at}: {what}\n{trace}",
            thread.name().unwrap_or("unnamed")
        ));
        std::process::exit(101);
    }));
}

/// Write `text` to stderr and the conductor's log (once [`install`]ed).
/// Either may fail (a full disk); the other is still tried.
pub fn write(text: &str) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let line = format!("fw: [{secs}] {text}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
    if let Some(path) = LOG.get() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::File::options()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// A fatal error: logged with its context, then the process exits.
pub fn exit(code: i32, text: &str) -> ! {
    write(text);
    std::process::exit(code)
}
