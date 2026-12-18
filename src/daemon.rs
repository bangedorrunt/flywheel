// SAFETY: no `unsafe` — host supervision shells out to `id -u` / `kill`,
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Default state dir: `$XDG_STATE_HOME/flywheel` else `~/.local/state/flywheel`.
pub fn default_state_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("flywheel");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("flywheel");
    }
    PathBuf::from("flywheel-state")
}

/// The LaunchAgent label / systemd unit name.
pub const DAEMON_LABEL: &str = "dev.flywheel.daemon";

/// The one serve port: `flywheel serve` and every `flywheel daemon` verb
/// default to it, and the generated launchd/systemd unit runs it (bd-zdal).
pub const SERVE_PORT_DEFAULT: u16 = 8787;

pub fn read_pidfile(path: &Path) -> Option<u32> {
    let s = std::fs::read_to_string(path).ok()?;
    s.trim().parse::<u32>().ok()
}

/// Probe whether a TCP address accepts connections (2s budget).
pub fn addr_alive(addr: &str) -> bool {
    let Ok(sa): Result<SocketAddr, _> = addr.parse() else {
        return false;
    };
    TcpStream::connect_timeout(&sa, Duration::from_millis(2000)).is_ok()
}

/// How the daemon is currently supervised / running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonState {
    /// Running under launchd (macOS). Built only inside the macOS branch of
    /// `detect_state`; Linux sees the match arm but never constructs it.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    RunningLaunchd,
    /// Running under systemd (Linux). Constructed only inside the
    /// `cfg(target_os = "linux")` branch of [`detect_state`], so on macOS the
    /// variant is reachable in `match` arms but never built — a platform
    /// difference the lint cannot see.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    RunningSystemd,
    /// Running via pidfile spawn (fallback).
    RunningPidfile(u32),
    /// Address responds but nothing manages it (a stray manual `flywheel serve`).
    RunningUnmanaged,
    Stopped,
}

/// Detect state: launchd (darwin) / systemd (linux) / pidfile + addr probe.
pub fn detect_state(label: &str, pidfile: &Path, addr: &str) -> DaemonState {
    #[cfg(target_os = "macos")]
    {
        let uid = current_uid();
        let out = Command::new("launchctl")
            .args(["print", &format!("gui/{uid}/{label}")])
            .output();
        if let Ok(o) = out
            && o.status.success()
        {
            return DaemonState::RunningLaunchd;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let out = Command::new("systemctl")
            .args(["--user", "is-active", label])
            .output();
        if let Ok(o) = out
            && String::from_utf8_lossy(&o.stdout).trim() == "active"
        {
            return DaemonState::RunningSystemd;
        }
    }
    if let Some(pid) = read_pidfile(pidfile)
        && process_alive(pid)
    {
        return DaemonState::RunningPidfile(pid);
    }
    if addr_alive(addr) {
        return DaemonState::RunningUnmanaged;
    }
    DaemonState::Stopped
}

/// Whether a pid is a live process on this host (`kill -0` shell-out).
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let out = Command::new("kill").args(["-0", &pid.to_string()]).output();
    matches!(out, Ok(o) if o.status.success())
}

/// Parse the first pid from `lsof -t` output (pure — unit-tested).
pub fn first_pid_from_lsof(out: &str) -> Option<u32> {
    out.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .and_then(|l| l.parse::<u32>().ok())
}

/// The pid of the process LISTENING on `addr` (lsof). `None` when the port
/// is free or lsof is unavailable.
pub fn port_holder_pid(addr: &str) -> Option<u32> {
    let port = addr.rsplit(':').next()?;
    let out = Command::new("lsof")
        .args(["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    first_pid_from_lsof(&String::from_utf8_lossy(&out.stdout))
}

/// Wait up to `secs` for the address to accept connections (restart verify).
pub fn wait_addr(addr: &str, secs: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        if addr_alive(addr) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    false
}

/// Current uid via `id -u` (keeps the binary unsafe-free).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn current_uid() -> String {
    let out = Command::new("id").arg("-u").output();
    out.ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "501".to_string())
}

/// Render the launchd plist (pure — golden-tested). KeepAlive on
/// non-zero exit; logs under the state dir. `working_dir` pins the unit's cwd
/// (cron resolves its project tier and `br` from there).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn plist_xml(
    label: &str,
    binary: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    logs: (&Path, &Path),
    path_env: Option<&str>,
    abandon_process_group: bool,
) -> String {
    let (out_log, err_log) = logs;
    let mut program = format!("\t\t<string>{}</string>\n", binary.display());
    for arg in args {
        program.push_str(&format!("\t\t<string>{arg}</string>\n"));
    }
    let working_dir = working_dir.map_or_else(String::new, |dir| {
        format!(
            "\t<key>WorkingDirectory</key>\n\t<string>{}</string>\n",
            dir.display()
        )
    });
    let path_env = path_env.map_or_else(String::new, |path| {
        format!("\t\t<key>PATH</key>\n\t\t<string>{path}</string>\n")
    });
    let abandon = if abandon_process_group {
        "\t<key>AbandonProcessGroup</key>\n\t<true/>\n"
    } else {
        ""
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
{program}	</array>
	<key>RunAtLoad</key>
	<true/>
{working_dir}	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>5</integer>
{abandon}	<key>StandardOutPath</key>
	<string>{}</string>
	<key>StandardErrorPath</key>
	<string>{}</string>
	<key>EnvironmentVariables</key>
	<dict>
		<key>RUST_LOG</key>
		<string>warn</string>
{path_env}	</dict>
</dict>
</plist>
"#,
        out_log.display(),
        err_log.display(),
    )
}

#[cfg(target_os = "macos")]
fn home_launch_agents() -> anyhow::Result<PathBuf> {
    let home = std::env::var("HOME")
        .map_err(|_| anyhow::anyhow!("HOME unset; cannot locate LaunchAgents"))?;
    Ok(PathBuf::from(home).join("Library").join("LaunchAgents"))
}

#[cfg(target_os = "linux")]
fn home_systemd_user() -> anyhow::Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join("systemd").join("user"));
    }
    let home = std::env::var("HOME")
        .map_err(|_| anyhow::anyhow!("HOME unset; cannot locate systemd user units"))?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("systemd")
        .join("user"))
}

/// `start`: ensure running (install-if-absent on supervised hosts; pidfile
/// spawn on fallback hosts). A start that starts NOTHING must not exit 0 —
/// an unmanaged holder is a hard error naming the pid (toron 2026-08-17
/// lesson: the silent Ok made restart a no-op while a stray serve kept
/// serving the old build).
pub fn start(state: &Path, addr: &str) -> anyhow::Result<()> {
    let pidfile = state.join("flywheel.pid");
    let port: u16 = addr
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("cannot parse port from {addr:?}"))?;

    match detect_state(DAEMON_LABEL, &pidfile, addr) {
        DaemonState::RunningLaunchd | DaemonState::RunningSystemd => {
            println!("{DAEMON_LABEL} already running (supervised)");
            return Ok(());
        }
        DaemonState::RunningPidfile(pid) => {
            println!("{DAEMON_LABEL} already running (pid {pid})");
            return Ok(());
        }
        DaemonState::RunningUnmanaged => {
            let pid = port_holder_pid(addr);
            anyhow::bail!(
                "already serving {addr} (unmanaged pid {}) — stop it first, or \
                 `flywheel daemon restart --force` to replace it",
                pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
            );
        }
        DaemonState::Stopped => {}
    }

    #[cfg(target_os = "macos")]
    {
        let uid = current_uid();
        let out = Command::new("launchctl")
            .args(["kickstart", "-k", &format!("gui/{uid}/{DAEMON_LABEL}")])
            .output();
        if let Ok(o) = out
            && o.status.success()
        {
            if !wait_addr(addr, 10) {
                anyhow::bail!("started {DAEMON_LABEL} but {} never answered", addr);
            }
            println!("started {DAEMON_LABEL} (launchd)");
            return Ok(());
        }
        install(state, port)?;
        let out = Command::new("launchctl")
            .args(["kickstart", "-k", &format!("gui/{uid}/{DAEMON_LABEL}")])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "launchctl kickstart failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        if !wait_addr(addr, 10) {
            anyhow::bail!("started {DAEMON_LABEL} but {addr} never answered");
        }
        println!("started {DAEMON_LABEL} (launchd)");
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let out = Command::new("systemctl")
            .args(["--user", "start", DAEMON_LABEL])
            .output()?;
        if !out.status.success() {
            install(state, port)?;
        }
        let out = Command::new("systemctl")
            .args(["--user", "start", DAEMON_LABEL])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "systemctl start failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        if !wait_addr(addr, 10) {
            anyhow::bail!("started {DAEMON_LABEL} but {addr} never answered");
        }
        println!("started {DAEMON_LABEL} (systemd)");
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        spawn_pidfile(state, port)?;
        if !wait_addr(addr, 10) {
            anyhow::bail!("spawned serve but {addr} never answered");
        }
        println!("started (pidfile {})", state.join("flywheel.pid").display());
        Ok(())
    }
}

/// Write + bootstrap the LaunchAgent / user unit. Idempotent.
pub fn install(state: &Path, port: u16) -> anyhow::Result<()> {
    install_unit(
        state,
        &UnitSpec {
            label: DAEMON_LABEL,
            args: vec!["serve".into(), "--port".into(), port.to_string()],
            working_dir: None,
            stem: "serve",
            abandon_process_group: false,
        },
    )
}

/// One supervised process: its launchd label / systemd unit name, argv, cwd,
/// and log stem under the state dir.
struct UnitSpec<'a> {
    label: &'a str,
    args: Vec<String>,
    working_dir: Option<&'a Path>,
    stem: &'a str,
    /// Children outlive a restart of the unit: launchd must not kill the
    /// process group, and systemd kills only the main process.
    abandon_process_group: bool,
}

/// Write + bootstrap one unit. Idempotent: the old unit is booted out first so
/// an edited argv/cwd takes effect.
fn install_unit(state: &Path, spec: &UnitSpec<'_>) -> anyhow::Result<()> {
    let label = spec.label;
    let binary = std::env::current_exe()?;
    std::fs::create_dir_all(state)?;
    #[cfg(target_os = "macos")]
    let out_log = state.join(format!("{}.out.log", spec.stem));
    #[cfg(target_os = "macos")]
    let err_log = state.join(format!("{}.err.log", spec.stem));
    #[cfg(target_os = "macos")]
    {
        let uid = current_uid();
        let agents = home_launch_agents()?;
        std::fs::create_dir_all(&agents)?;
        let plist = agents.join(format!("{label}.plist"));
        std::fs::write(
            &plist,
            plist_xml(
                label,
                &binary,
                &spec.args,
                spec.working_dir,
                (&out_log, &err_log),
                std::env::var("PATH").ok().as_deref(),
                spec.abandon_process_group,
            ),
        )?;
        replace_unit(
            &LaunchctlBoot {
                uid,
                plist: plist.clone(),
            },
            label,
        )?;
        println!("installed + started {label} (plist {})", plist.display());
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let units = home_systemd_user()?;
        std::fs::create_dir_all(&units)?;
        let unit = units.join(format!("{label}.service"));
        let working_dir = spec.working_dir.map_or_else(String::new, |dir| {
            format!("WorkingDirectory={}\n", dir.display())
        });
        let path_env = std::env::var("PATH")
            .map(|path| format!("Environment=PATH={path}\n"))
            .unwrap_or_default();
        let kill_mode = if spec.abandon_process_group {
            "KillMode=process\n"
        } else {
            ""
        };
        std::fs::write(
            &unit,
            format!(
                "[Unit]\nDescription=flywheel {} host\n\n[Service]\n{working_dir}{path_env}{kill_mode}ExecStart={} {}\nRestart=on-failure\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n",
                spec.stem,
                binary.display(),
                spec.args.join(" ")
            ),
        )?;
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output();
        let out = Command::new("systemctl")
            .args(["--user", "enable", "--now", label])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "systemctl enable --now failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        println!("installed + started {label} (unit {})", unit.display());
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (state, spec, binary);
        anyhow::bail!(
            "daemon install: unsupported host — use `flywheel daemon start` (pidfile mode)"
        )
    }
}

/// The launchctl steps of a unit replacement, behind a port so the wait and
/// retry logic is tested with a fake.
#[cfg(target_os = "macos")]
trait UnitBootPort {
    fn bootout(&self, label: &str);
    /// Whether the service is still in the launchd domain.
    fn loaded(&self, label: &str) -> bool;
    /// `Err` carries launchctl's stderr.
    fn bootstrap(&self) -> Result<(), String>;
    fn pause(&self, ms: u64);
}

#[cfg(target_os = "macos")]
const SERVICE_LEAVE_WAIT_MS: u64 = 15_000;
#[cfg(target_os = "macos")]
const SERVICE_LEAVE_STEP_MS: u64 = 250;
#[cfg(target_os = "macos")]
const BOOTSTRAP_RETRY_PAUSE_MS: u64 = 1_000;
#[cfg(target_os = "macos")]
const BOOTSTRAP_RETRIES: u32 = 2;

#[cfg(target_os = "macos")]
const BOOTOUT_REISSUE_MS: u64 = 2_000;

#[cfg(target_os = "macos")]
fn wait_until_gone(port: &dyn UnitBootPort, label: &str) {
    let mut waited = 0;
    while waited < SERVICE_LEAVE_WAIT_MS && port.loaded(label) {
        port.pause(SERVICE_LEAVE_STEP_MS);
        waited += SERVICE_LEAVE_STEP_MS;
        if waited % BOOTOUT_REISSUE_MS == 0 {
            port.bootout(label);
        }
    }
}

/// Boot the old service out, wait up to 15 s for it to leave the domain, then
/// bootstrap. A still-exiting service answers `Bootstrap failed: 5`; that
/// error gets up to two more waits and retries; a loaded service then counts as installed. An already loaded unit counts as
/// installed.
#[cfg(target_os = "macos")]
fn replace_unit(port: &dyn UnitBootPort, label: &str) -> anyhow::Result<()> {
    port.bootout(label);
    wait_until_gone(port, label);
    let busy = |result: &Result<(), String>| {
        result
            .as_ref()
            .is_err_and(|e| e.contains("Bootstrap failed: 5"))
    };
    let mut result = port.bootstrap();
    for _ in 0..BOOTSTRAP_RETRIES {
        if !busy(&result) {
            break;
        }
        wait_until_gone(port, label);
        port.pause(BOOTSTRAP_RETRY_PAUSE_MS);
        result = port.bootstrap();
    }
    if busy(&result) && port.loaded(label) {
        eprintln!("flywheel: {label} bootstrap answered error 5 but the service is loaded");
        return Ok(());
    }
    match result {
        Ok(()) => Ok(()),
        Err(stderr) if stderr.contains("already") || stderr.contains("Bootstrap failed: 17") => {
            Ok(())
        }
        Err(stderr) => anyhow::bail!("launchctl bootstrap failed: {stderr}"),
    }
}

#[cfg(target_os = "macos")]
struct LaunchctlBoot {
    uid: String,
    plist: PathBuf,
}

#[cfg(target_os = "macos")]
impl UnitBootPort for LaunchctlBoot {
    fn bootout(&self, label: &str) {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{}/{label}", self.uid)])
            .output();
    }

    fn loaded(&self, label: &str) -> bool {
        match Command::new("launchctl")
            .args(["print", &format!("gui/{}/{label}", self.uid)])
            .output()
        {
            Ok(out) => {
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                out.status.success() && !text.contains("Could not find service")
            }
            Err(_) => false,
        }
    }

    fn bootstrap(&self) -> Result<(), String> {
        let out = Command::new("launchctl")
            .args([
                "bootstrap",
                &format!("gui/{}", self.uid),
                self.plist.to_str().unwrap_or_default(),
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned())
        }
    }

    fn pause(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// The cron host's unit: `flywheel cron start` as its own supervised process.
/// Not folded into `serve` on purpose. `serve` is the HTTP/wake surface and
/// dies on a bind conflict or a handler panic; cron owns ticks. Separate
/// units keep one failure from stopping the other, and each restarts at boot
/// (`RunAtLoad`).
pub const CRON_LABEL: &str = "dev.flywheel.cron";

/// Install + start the cron host. `working_dir` becomes the unit's cwd, so the
/// project tier (`<project>/.flywheel/crons`) and `br create` resolve exactly
/// as an interactive `flywheel cron start` from that directory does.
pub fn start_cron(state: &Path, working_dir: &Path, project: Option<&str>) -> anyhow::Result<()> {
    if cron_running() {
        println!("{CRON_LABEL} already running (supervised)");
        return Ok(());
    }
    let mut args = vec!["cron".to_string(), "start".to_string()];
    if let Some(project) = project {
        args.push("--project".to_string());
        args.push(project.to_string());
    }
    install_unit(
        state,
        &UnitSpec {
            label: CRON_LABEL,
            args,
            working_dir: Some(working_dir),
            stem: "cron",
            abandon_process_group: false,
        },
    )
}

/// Stop the cron host. Idempotent.
pub fn stop_cron() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let uid = current_uid();
        let out = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{CRON_LABEL}")])
            .output()?;
        if out.status.success() {
            println!("stopped {CRON_LABEL} (launchd)");
        } else {
            println!("{CRON_LABEL} not running");
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let out = Command::new("systemctl")
            .args(["--user", "stop", CRON_LABEL])
            .output()?;
        if out.status.success() {
            println!("stopped {CRON_LABEL} (systemd)");
        } else {
            println!("{CRON_LABEL} not running");
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        anyhow::bail!("no supervisor on this host; run `flywheel cron start` in the foreground")
    }
}

/// Whether the cron unit is loaded and running.
pub fn cron_running() -> bool {
    #[cfg(target_os = "macos")]
    {
        let uid = current_uid();
        Command::new("launchctl")
            .args(["print", &format!("gui/{uid}/{CRON_LABEL}")])
            .output()
            .is_ok_and(|out| {
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .any(|line| line.trim() == "state = running")
            })
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", CRON_LABEL])
            .output()
            .is_ok_and(|out| out.status.success())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// Print the cron host's supervision state (a stopped host is why ticks stop).
pub fn status_cron() {
    if cron_running() {
        println!("cron: running (supervised {CRON_LABEL})");
    } else {
        println!("cron: stopped — `flywheel daemon start` installs {CRON_LABEL}");
    }
}

/// Detached pidfile spawn (fallback hosts): logs to the state dir.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn spawn_pidfile(state: &Path, port: u16) -> anyhow::Result<()> {
    let binary = std::env::current_exe()?;
    let out = std::fs::File::create(state.join("serve.out.log"))?;
    let err = std::fs::File::create(state.join("serve.err.log"))?;
    let child = Command::new(binary)
        .args(["serve", "--port", &port.to_string()])
        .stdout(out)
        .stderr(err)
        .spawn()?;
    std::fs::write(state.join("flywheel.pid"), child.id().to_string())?;
    Ok(())
}

/// `stop`: bootout/systemctl stop/pidfile SIGTERM. Idempotent. An unmanaged
/// port holder is refused unless `force`.
pub fn stop(state: &Path, addr: &str, force: bool) -> anyhow::Result<()> {
    let pidfile = state.join("flywheel.pid");
    // Linux stops through systemd; these inputs only drive the macOS and
    // generic fallback branches. Mark them used here so -D warnings is clean.
    #[cfg(not(target_os = "macos"))]
    let _ = (addr, force, &pidfile);
    #[cfg(target_os = "macos")]
    {
        let uid = current_uid();
        let out = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{DAEMON_LABEL}")])
            .output();
        if let Ok(o) = out
            && o.status.success()
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while addr_alive(addr) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            if !addr_alive(addr) {
                println!("stopped {DAEMON_LABEL} (launchd)");
                return Ok(());
            }
        }
        if let Some(pid) = read_pidfile(&pidfile)
            && process_alive(pid)
        {
            let _ = Command::new("kill").arg(pid.to_string()).output();
            println!("stopped (pid {pid})");
            return Ok(());
        }
        if addr_alive(addr) {
            let pid = port_holder_pid(addr);
            if force && let Some(p) = pid {
                let _ = Command::new("kill").arg(p.to_string()).output();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while addr_alive(addr) && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                if addr_alive(addr) {
                    anyhow::bail!(
                        "unmanaged pid {p} still holds {addr} after SIGTERM — kill it manually"
                    );
                }
                println!("stopped unmanaged instance (pid {p})");
                return Ok(());
            }
            anyhow::bail!(
                "not managed (launchd/pidfile) but {addr} responds (unmanaged pid {}) — \
                 refusing to kill it; `flywheel daemon stop --force` to replace it",
                pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
            );
        }
        println!("not running");
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let out = Command::new("systemctl")
            .args(["--user", "stop", DAEMON_LABEL])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "systemctl stop failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        println!("stopped {DAEMON_LABEL} (systemd)");
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        if let Some(pid) = read_pidfile(&pidfile)
            && process_alive(pid)
        {
            let _ = Command::new("kill").arg(pid.to_string()).output();
            println!("stopped (pid {pid})");
            return Ok(());
        }
        println!("not running");
        Ok(())
    }
}

/// `status`: print the detection result.
pub fn status(state: &Path, addr: &str) {
    let pidfile = state.join("flywheel.pid");
    match detect_state(DAEMON_LABEL, &pidfile, addr) {
        DaemonState::RunningLaunchd => println!("running (launchd {DAEMON_LABEL})"),
        DaemonState::RunningSystemd => println!("running (systemd {DAEMON_LABEL})"),
        DaemonState::RunningPidfile(pid) => println!("running (pidfile {pid})"),
        DaemonState::RunningUnmanaged => {
            let pid = port_holder_pid(addr);
            println!(
                "running (unmanaged instance on {addr}, pid {})",
                pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
            );
        }
        DaemonState::Stopped => println!("stopped"),
    }
}

/// `restart`: stop, then start, then VERIFY the new daemon actually serves
/// the address (stop+start alone can report success while a stray instance
/// keeps serving the old build — toron 2026-08-17 lesson).
pub fn restart(state: &Path, addr: &str, force: bool) -> anyhow::Result<()> {
    stop(state, addr, force)?;
    if addr_alive(addr) {
        let pid = port_holder_pid(addr);
        anyhow::bail!(
            "{addr} still responds after stop (unmanaged pid {}) — `flywheel daemon restart --force`",
            pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
        );
    }
    start(state, addr)?;
    Ok(())
}

/// Parked-run capability probe (bd-flywheel-probe-qjay — step 1 of the
/// vendor removal): open a scratch run on the durable engine store, park
/// it, and verify the wake fires via `drain_due`. A run that can park and
/// wake is the health signal — not a vendor `/health` endpoint.
///
/// Opens flywheel's own store (`crate::store`) on a fresh connection,
/// failing closed: a missing/unwritable dir or DB reads as DOWN, never as
/// silent success. The scratch run is cancelled best-effort afterwards; its
/// journal rows stay within the scope's retention bound.
pub fn durable_capability_probe() -> anyhow::Result<()> {
    let state_dir = crate::config::state_dir();
    durable_capability_probe_at(&state_dir, &crate::store::path(&state_dir))
}

pub(crate) fn durable_capability_probe_at(data_dir: &Path, db: &Path) -> anyhow::Result<()> {
    use toron_core::index::durable_engine::ToronEngineStore;
    use toron_core::index::schema;
    use toron_core::journal::{JournalDb, ToronJournal};
    use toron_core::kernel::{DurableEngine, EngineMsg, OurEngine};

    std::fs::create_dir_all(data_dir).map_err(|e| {
        anyhow::anyhow!(
            "probe: cannot create engine store dir {}: {e}",
            data_dir.display()
        )
    })?;
    let db_str = db.to_string_lossy().into_owned();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("probe runtime: {e}"))?;
    rt.block_on(async move {
        let pool = schema::connect(&db_str)
            .await
            .map_err(|e| anyhow::anyhow!("probe: cannot open engine store {db_str}: {e}"))?;
        schema::migrate(&pool)
            .await
            .map_err(|e| anyhow::anyhow!("probe: cannot migrate engine store {db_str}: {e}"))?;
        let handle = tokio::runtime::Handle::current();
        let store = ToronEngineStore::spawn(pool.clone(), &handle);
        let journal = ToronJournal::spawn(JournalDb::new(pool, "probe", 64), &handle);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
            .map_err(|e| anyhow::anyhow!("probe: system clock: {e}"))?;
        let run_id = format!("probe-capability-{}-{now_ms}", std::process::id());
        tokio::task::spawn_blocking(move || {
            let mut engine = OurEngine::with_journal(store, journal);
            engine
                .start(&run_id, now_ms)
                .map_err(|e| anyhow::anyhow!("probe: engine start: {e}"))?;
            let until_ms = now_ms.saturating_add(5_000);
            engine
                .park_until(&run_id, until_ms, 0, now_ms, None)
                .map_err(|e| anyhow::anyhow!("probe: engine park: {e}"))?;
            let wakes = engine
                .drain_due(until_ms)
                .map_err(|e| anyhow::anyhow!("probe: drain_due: {e}"))?;
            if !wakes
                .iter()
                .any(|w| matches!(w, EngineMsg::Woke { key, .. } if key == &run_id))
            {
                return Err(anyhow::anyhow!("probe: parked run produced no wake"));
            }
            let _ = engine.cancel(&run_id, until_ms);
            Ok::<(), anyhow::Error>(())
        })
        .await
        .map_err(|e| anyhow::anyhow!("probe task: {e}"))?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cron host's unit carries its own argv and cwd: `cron start` (plus
    /// `--project` when detected) in the project directory, so a supervised
    /// host resolves the project tier instead of launching at `/`.
    #[test]
    fn cron_unit_plist_pins_argv_and_working_dir() {
        let xml = plist_xml(
            CRON_LABEL,
            Path::new("/opt/bin/flywheel"),
            &[
                "cron".to_string(),
                "start".to_string(),
                "--project".to_string(),
                "flywheel".to_string(),
            ],
            Some(Path::new("/work/flywheel")),
            (
                Path::new("/state/cron.out.log"),
                Path::new("/state/cron.err.log"),
            ),
            Some("/opt/homebrew/bin:/usr/bin:/bin"),
            false,
        );
        assert!(xml.contains("<string>cron</string>"));
        assert!(xml.contains("<string>--project</string>"));
        assert!(xml.contains("<string>flywheel</string>"));
        assert!(xml.contains("<key>WorkingDirectory</key>\n\t<string>/work/flywheel</string>"));
        assert!(
            xml.contains("<key>RunAtLoad</key>\n\t<true/>"),
            "a reboot must bring the host back"
        );
        assert!(xml.contains("<key>SuccessfulExit</key>\n\t\t<false/>"));
        let serve = plist_xml(
            DAEMON_LABEL,
            Path::new("/opt/bin/flywheel"),
            &[
                "serve".to_string(),
                "--port".to_string(),
                "8787".to_string(),
            ],
            None,
            (
                Path::new("/state/serve.out.log"),
                Path::new("/state/serve.err.log"),
            ),
            Some("/opt/homebrew/bin:/usr/bin:/bin"),
            false,
        );
        assert!(serve.contains("<string>serve</string>"));
        assert!(!serve.contains("WorkingDirectory"));
        assert!(xml.contains("<key>PATH</key>"));
        assert!(xml.contains("/opt/homebrew/bin"));
    }

    /// bd-flywheel-probe-qjay: the probe parks a scratch run and drains its
    /// wake against a temp store — no server, no daemon, no live paths.
    #[test]
    fn capability_probe_park_and_wake() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("fw-probe-{}-{nanos}", std::process::id()));
        let db = dir.join("probe.sqlite");
        durable_capability_probe_at(&dir, &db).expect("scratch store parks and wakes");
        durable_capability_probe_at(&dir, &db).expect("probe reruns green");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The probe fails closed: a path that cannot host a store reads as
    /// DOWN, never as silent success.
    #[test]
    fn capability_probe_refuses_a_broken_path() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let file =
            std::env::temp_dir().join(format!("fw-probe-file-{}-{nanos}", std::process::id()));
        std::fs::write(&file, "not a dir").unwrap();
        let db = file.join("probe.sqlite");
        assert!(
            durable_capability_probe_at(&file, &db).is_err(),
            "a file where the store dir belongs must fail"
        );
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn pidfile_parses_trimmed_u32() {
        let dir = std::env::temp_dir().join(format!("fw-daemon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("test.pid");
        std::fs::write(&p, " 12345\n").unwrap();
        assert_eq!(read_pidfile(&p), Some(12345));
        std::fs::write(&p, "garbage").unwrap();
        assert_eq!(read_pidfile(&p), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lsof_output_first_pid() {
        assert_eq!(first_pid_from_lsof("123\n456\n"), Some(123));
        assert_eq!(first_pid_from_lsof("\n\n789"), Some(789));
        assert_eq!(first_pid_from_lsof(""), None);
        assert_eq!(first_pid_from_lsof("abc"), None);
    }

    #[test]
    fn dead_port_is_not_alive() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        assert!(!addr_alive(&format!("127.0.0.1:{port}")));
    }

    #[test]
    fn plist_contains_binary_and_port_and_keepalive() {
        let xml = plist_xml(
            "dev.flywheel.daemon",
            Path::new("/usr/local/bin/flywheel"),
            &[
                "serve".to_string(),
                "--port".to_string(),
                SERVE_PORT_DEFAULT.to_string(),
            ],
            None,
            (Path::new("/tmp/out.log"), Path::new("/tmp/err.log")),
            None,
            false,
        );
        assert!(xml.contains("/usr/local/bin/flywheel"));
        assert!(xml.contains("<string>serve</string>"));
        assert!(xml.contains(&format!("<string>{SERVE_PORT_DEFAULT}</string>")));
        assert!(xml.contains("SuccessfulExit"));
        assert!(xml.contains("RunAtLoad"));
    }

    #[cfg(target_os = "macos")]
    struct FakeBoot {
        log: std::cell::RefCell<Vec<String>>,
        polls_until_gone: std::cell::Cell<u32>,
        bootstraps: std::cell::RefCell<Vec<Result<(), String>>>,
    }

    #[cfg(target_os = "macos")]
    impl FakeBoot {
        fn new(polls_until_gone: u32, bootstraps: Vec<Result<(), String>>) -> Self {
            Self {
                log: Default::default(),
                polls_until_gone: std::cell::Cell::new(polls_until_gone),
                bootstraps: std::cell::RefCell::new(bootstraps),
            }
        }
        fn events(&self) -> Vec<String> {
            self.log.borrow().clone()
        }
    }

    #[cfg(target_os = "macos")]
    impl UnitBootPort for FakeBoot {
        fn bootout(&self, label: &str) {
            self.log.borrow_mut().push(format!("bootout {label}"));
        }
        fn loaded(&self, _label: &str) -> bool {
            let left = self.polls_until_gone.get();
            self.log.borrow_mut().push("print".into());
            if left == 0 {
                return false;
            }
            self.polls_until_gone.set(left - 1);
            true
        }
        fn bootstrap(&self) -> Result<(), String> {
            self.log.borrow_mut().push("bootstrap".into());
            self.bootstraps.borrow_mut().remove(0)
        }
        fn pause(&self, ms: u64) {
            self.log.borrow_mut().push(format!("pause {ms}"));
        }
    }

    #[cfg(target_os = "macos")]
    const BOOTSTRAP_5: &str = "Bootstrap failed: 5: Input/output error";

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_unit_bootstraps_only_after_the_old_service_left_the_domain() {
        let port = FakeBoot::new(3, vec![Ok(())]);
        replace_unit(&port, "dev.x").expect("replaced");
        let events = port.events();
        let boot = events
            .iter()
            .position(|e| e == "bootstrap")
            .expect("bootstrap");
        assert_eq!(
            events[..boot].iter().filter(|e| *e == "print").count(),
            4,
            "{events:?}"
        );
        assert_eq!(events[0], "bootout dev.x");
        assert_eq!(events.iter().filter(|e| *e == "bootstrap").count(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_unit_retries_one_bootstrap_error_5() {
        let port = FakeBoot::new(0, vec![Err(BOOTSTRAP_5.into()), Ok(())]);
        replace_unit(&port, "dev.x").expect("retry succeeds");
        let events = port.events();
        assert_eq!(
            events.iter().filter(|e| *e == "bootstrap").count(),
            2,
            "{events:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_unit_gives_up_after_two_retries() {
        let errs = || vec![Err(BOOTSTRAP_5.to_string()); 3];
        let port = FakeBoot::new(0, errs());
        let err = replace_unit(&port, "dev.x").expect_err("a third error 5 fails");
        assert!(err.to_string().contains("Bootstrap failed: 5"), "{err:#}");
        let events = port.events();
        assert_eq!(
            events.iter().filter(|e| *e == "bootstrap").count(),
            3,
            "{events:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_unit_accepts_error_5_when_the_service_is_loaded_anyway() {
        let port = FakeBoot::new(u32::MAX, vec![Err(BOOTSTRAP_5.to_string()); 3]);
        replace_unit(&port, "dev.x").expect("loaded service counts as installed");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_unit_boots_out_again_while_the_old_service_lingers() {
        let port = FakeBoot::new(u32::MAX, vec![Ok(())]);
        replace_unit(&port, "dev.x").expect("bootstraps anyway");
        let bootouts = port
            .events()
            .iter()
            .filter(|e| e.starts_with("bootout"))
            .count();
        assert!(
            bootouts >= 4,
            "a rejected first bootout is retried, got {bootouts}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_unit_does_not_retry_other_errors_and_accepts_already_loaded() {
        let port = FakeBoot::new(0, vec![Err("Bootstrap failed: 17: File exists".into())]);
        replace_unit(&port, "dev.x").expect("already loaded is fine");
        let port = FakeBoot::new(0, vec![Err("Bootstrap failed: 113: no".into())]);
        replace_unit(&port, "dev.x").expect_err("other error fails");
        let events = port.events();
        assert_eq!(
            events.iter().filter(|e| *e == "bootstrap").count(),
            1,
            "{events:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_unit_waits_at_most_fifteen_seconds_for_the_old_service() {
        let port = FakeBoot::new(u32::MAX, vec![Ok(())]);
        replace_unit(&port, "dev.x").expect("bootstraps anyway");
        let paused: u64 = port
            .events()
            .iter()
            .filter_map(|e| e.strip_prefix("pause ")?.parse::<u64>().ok())
            .sum();
        assert!((15_000..=15_250).contains(&paused), "paused {paused} ms");
    }

    #[test]
    fn pid_zero_is_never_alive() {
        assert!(!process_alive(0));
    }
}
