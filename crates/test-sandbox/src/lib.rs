//! One sandbox for every test that starts a flywheel/toron/doorbell process or
//! touches the supervisor.
//!
//! Contract (AGENTS.md "Test sandbox"): a temp HOME plus every XDG dir and
//! TORON_DATA_DIR, the operator's live routing env scrubbed, deny-shims for
//! `launchctl`/`systemctl` first on PATH, and a Drop that asserts no shim was
//! reached. A test that MEANS to exercise the shim opts in with
//! [`TestSandbox::allow_supervisor_calls`].
//!
//! Two shapes, because tests spawn in two ways:
//! * [`TestSandbox::command`] — a child process, `.env_clear()`ed and rebuilt
//!   from the sandbox only (a stray live var cannot reach it).
//! * [`TestSandbox::scope`] — an in-process test that shells out itself; the
//!   process env is swapped under a global lock and restored on drop.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

/// The operator's live routing env: never inherited by a sandboxed child.
pub const SCRUBBED: &[&str] = &[
    "TORON_MCP_URL",
    "TORON_URL",
    "REX_SERVER",
    "REX_SESSION",
    "REX_BLOCK",
    "HC_SOCKET_PATH",
    "HC_TERMINAL_ID",
    "AGENT_NAME",
    "FLYWHEEL_OPENCODE_API_URL",
    "OPENCODE_SERVER_PASSWORD",
];

const SUPERVISOR_SHIMS: [&str; 2] = ["launchctl", "systemctl"];

pub struct TestSandbox {
    dir: tempfile::TempDir,
    allow_supervisor: AtomicBool,
}

impl TestSandbox {
    #[must_use]
    pub fn new() -> Self {
        let dir = tempfile::TempDir::new().expect("sandbox temp dir");
        for sub in [
            "home", "config", "state", "data", "toron", "bin", "src", "cargo",
        ] {
            std::fs::create_dir_all(dir.path().join(sub)).expect("sandbox dir");
        }
        std::fs::write(dir.path().join("src/Cargo.toml"), "").expect("dummy Cargo.toml");
        let log = dir.path().join("shim.log");
        for tool in SUPERVISOR_SHIMS {
            let path = dir.path().join("bin").join(tool);
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\necho \"{tool} $*\" >> \"{}\"\nexit 1\n",
                    log.display()
                ),
            )
            .expect("shim");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .expect("shim mode");
            }
        }
        Self {
            dir,
            allow_supervisor: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// The deny-shim dir, first on every PATH this sandbox hands out. A test
    /// may drop its own fake tools here (they shadow the real ones).
    #[must_use]
    pub fn bin_dir(&self) -> PathBuf {
        self.root().join("bin")
    }

    /// `<shims>:<inherited PATH>` for an in-process test that shells out.
    #[must_use]
    pub fn path_env(&self) -> String {
        format!(
            "{}:{}",
            self.bin_dir().display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    #[must_use]
    pub fn shim_log(&self) -> String {
        std::fs::read_to_string(self.root().join("shim.log")).unwrap_or_default()
    }

    /// Opt out of the Drop assertion: this test WANTS the deny-shim to run.
    pub fn allow_supervisor_calls(&self) {
        self.allow_supervisor.store(true, Ordering::SeqCst);
    }

    /// A child process with nothing inherited: `.env_clear()` plus the sandbox.
    #[must_use]
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("PATH", self.bin_dir())
            .env("HOME", self.root().join("home"))
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("XDG_STATE_HOME", self.root().join("state"))
            .env("XDG_DATA_HOME", self.root().join("data"))
            .env("XDG_RUNTIME_DIR", self.root().join("state"))
            .env("TORON_DATA_DIR", self.root().join("toron"))
            .env("TORON_MCP_DATA_DIR", self.root().join("toron"))
            .env("FLYWHEEL_TEST_SANDBOX", "1")
            .env("FLYWHEEL_LAUNCHCTL", "off")
            .env("FLYWHEEL_SOURCE", self.root().join("src"))
            .env("CARGO_INSTALL_ROOT", self.root().join("cargo"));
        cmd
    }

    /// Start `toron serve` (found on the inherited PATH) over `data_dir`, on a
    /// free loopback port, and wait until it answers.
    #[must_use]
    pub fn serve_toron(&self, data_dir: &Path) -> ToronServe {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .expect("free port");
        let key = self.root().join("toron/operator.key");
        let made = self
            .command("toron")
            .env("PATH", self.path_env())
            .args(["key", "generate", "--quiet", "--out"])
            .arg(&key)
            .output()
            .expect("run toron key generate (toron must be on PATH)");
        assert!(
            made.status.success(),
            "toron key generate: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        let child = self
            .command("toron")
            .env("PATH", self.path_env())
            .env("TORON_MCP_DATA_DIR", data_dir)
            .env("TORON_OPERATOR_KEY", &key)
            .env("RUST_LOG", "error")
            .args(["serve", "--mcp-http", &format!("127.0.0.1:{port}")])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn toron serve");
        let serve = ToronServe {
            child,
            url: format!("http://127.0.0.1:{port}/mcp"),
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "toron serve did not listen on :{port}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        serve
    }

    /// Swap the process env for an in-process test; restored on drop.
    #[must_use]
    pub fn scope(&self) -> SandboxScope {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut saved: Vec<(String, Option<OsString>)> = Vec::new();
        let mut set = |key: &str, value: OsString| {
            saved.push((key.to_string(), std::env::var_os(key)));
            unsafe { std::env::set_var(key, value) };
        };
        set("PATH", self.path_env().into());
        set("HOME", self.root().join("home").into());
        set("XDG_CONFIG_HOME", self.root().join("config").into());
        set("XDG_STATE_HOME", self.root().join("state").into());
        set("XDG_DATA_HOME", self.root().join("data").into());
        set("XDG_RUNTIME_DIR", self.root().join("state").into());
        set("TORON_DATA_DIR", self.root().join("toron").into());
        set("TORON_MCP_DATA_DIR", self.root().join("toron").into());
        set("FLYWHEEL_TEST_SANDBOX", "1".into());
        set("FLYWHEEL_LAUNCHCTL", "off".into());
        for key in SCRUBBED {
            saved.push(((*key).to_string(), std::env::var_os(key)));
            unsafe { std::env::remove_var(key) };
        }
        // Proof-only plugin settings must never reach an in-process test;
        // `command()` already clears env for spawned children.
        for (key, value) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("FLYWHEEL_PLUGIN_") {
                saved.push((key.to_string_lossy().into_owned(), Some(value)));
                unsafe { std::env::remove_var(&key) };
            }
        }
        SandboxScope {
            saved,
            _lock: guard,
        }
    }
}

impl Default for TestSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TestSandbox {
    fn drop(&mut self) {
        let log = self.shim_log();
        assert!(
            self.allow_supervisor.load(Ordering::SeqCst) || log.is_empty(),
            "a sandboxed test reached the real supervisor (deny-shim log: {log}); \
             the live launchctl/systemctl must never run from a test"
        );
    }
}

/// A `toron serve` inside the sandbox: the store flywheel's mail goes
/// through (toron serve is the only writer of its store). Killed on drop.
pub struct ToronServe {
    child: std::process::Child,
    /// The MCP address to hand children as `TORON_MCP_URL`.
    pub url: String,
}

impl Drop for ToronServe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct SandboxScope {
    saved: Vec<(String, Option<OsString>)>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for SandboxScope {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..).rev() {
            match value {
                Some(v) => unsafe { std::env::set_var(&key, v) },
                None => unsafe { std::env::remove_var(&key) },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn scope_drops_plugin_proof_env() {
        let sandbox = super::TestSandbox::new();
        unsafe {
            std::env::set_var("FLYWHEEL_PLUGIN_PREBUILT", "/proof/only/prebuilt");
        }
        let scope = sandbox.scope();
        assert!(
            std::env::var_os("FLYWHEEL_PLUGIN_PREBUILT").is_none(),
            "a sandboxed test must not inherit the proof's prebuilt root"
        );
        drop(scope);
        assert_eq!(
            std::env::var_os("FLYWHEEL_PLUGIN_PREBUILT").as_deref(),
            Some(std::ffi::OsStr::new("/proof/only/prebuilt"))
        );
        unsafe {
            std::env::remove_var("FLYWHEEL_PLUGIN_PREBUILT");
        }
    }
}
