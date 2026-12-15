//! Live comms matrix for docs/plans/comms-coverage.md S2, S3, S4, S8, S9,
//! S10, S15, S16, S17 (bd-dhx1s, bd-v2csf).
//!
//! One throwaway Rex session holds two opencode crew seats (spawned by the
//! test); a captain shell seat lives in a second throwaway Rex session and is
//! bound by `flywheel arrive`. A third throwaway session holds a shell seat
//! for the busy-pane leg. Everything the test creates (sessions, seats,
//! projects, per-project doorbell supervisor units) is torn down by Drop
//! guards on pass and on failure; the five-suite runner only kills
//! its own project.
//!
//! What each scenario proves:
//! - S2: `crew done` to a busy captain defers, then rings exactly once on
//!   idle; with a background job running in the captain session the wake
//!   still lands exactly once (journal ring or direct type, never both).
//!   Shell panes cannot fabricate OSC 7501 records (rex ignores them), so
//!   busy means a real foreground sleep (non-injectable) and background
//!   means `sleep &` (seat stays at its prompt).
//! - S3: crew-to-crew mail lands through the recipient plugin with no ring,
//!   and rings through the doorbell once the plugin client is killed.
//!   Skipped loudly when opencode is not plugin-switched (same rule as the
//!   delivery witness); the kill leg additionally needs the client's pid
//!   from the delivery receipt and skips loudly without it.
//! - S4: a board @mention rings only the mentioned pin (a steer-channel
//!   post; channel rings ride channel posts, not mail).
//! - S8: a wake to a busy seat is held and delivered exactly once on idle.
//! - S9: mail rings have mail behind them (inbox holds the marker); a
//!   read (`toron next`) receipt rings nobody. Channel rings (S4) ride
//!   channel posts by design and are audited by S4's own assertions.
//! - S10: a second `flywheel add` mints a fresh pin, and a crew `arrive`
//!   leaves the captain alias unchanged.
//! - S15: a mail the recipient self-pulled with `toron next` is never
//!   redelivered as a new plugin event after a client restart (delivery
//!   log shows zero repeats).
//! - S16: an urgent mail preempts a held wake on a busy pane (rings
//!   while busy); the held normal wake still arrives exactly once on idle.
//! - S17: after a client restart the reloaded watcher re-adopts its
//!   stored session binding and delivers the next mail (no reconcile
//!   refusal, no repeat).
//!
//! Every negative check is non-vacuous: the journal must exist and already
//! hold rows for the pin before silence counts.
//!
//! Live carve-out (AGENTS.md): every `#[test]` here is `#[ignore]`d AND gated
//! on `FLYWHEEL_LIVE_E2E=1`. Crews write and compile-check this file; only
//! the captain executes it, via scripts/e2e-live-five.sh (TESTS array) or:
//!
//! ```text
//! FLYWHEEL_LIVE_E2E=1 FLYWHEEL_LIVE_PROJECT=e2e-live-five \
//! FLYWHEEL_BIN=<export>/target/debug/flywheel TORON_BIN=<toron> \
//!   cargo test --test live_comms_matrix -- --ignored --nocapture
//! ```
//!
//! Env it reads (same names as the delivery witness):
//!   FLYWHEEL_LIVE_E2E=1      the gate
//!   FLYWHEEL_LIVE_PROJECT    throwaway base (must start with e2e-); the test
//!                            derives `<base>-matrix` and tears it down itself
//!   FLYWHEEL_BIN / TORON_BIN the CLIs under test (export builds)
//!   FLYWHEEL_LIVE_STATE_DIR  the doorbell state dir (defaults like the rest)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use doorbell_core::EVENTS_ACK_BOUND_US;

const SWEEP_MARGIN: Duration = Duration::from_secs(12);
const SEAT_SETTLE: Duration = Duration::from_secs(240);
const RING_MARGIN: Duration = Duration::from_secs(30);
/// How long a seat gets to open a brief after `crew prompt`; slow models need a minute.
const BRIEF_OPEN_WAIT: Duration = Duration::from_secs(60);

/// Per-run shell pins: toron pins hold one key (ADR-0037), so a hardcoded
/// pin goes unresolvable after its first throwaway project. Minted fresh
/// from attested words (valid CamelCase Adjective+Noun), pid-indexed.
fn fresh_pin(salt: usize) -> String {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as usize)
        .unwrap_or(0);
    fresh_pin_from(seed.wrapping_add(std::process::id() as usize), salt)
}

fn fresh_pin_from(seed: usize, salt: usize) -> String {
    const ADJS: &[&str] = &[
        "Amber", "Gray", "Ivory", "Coral", "Topaz", "Blue", "Russet", "Slate", "Ochre", "Teal",
        "Umber", "Sable", "Cobalt", "Saffron", "Indigo", "Bronze",
    ];
    const NOUNS: &[&str] = &[
        "Harbor", "Bluff", "Ridge", "Gorge", "Dune", "Knoll", "Fjord", "Mesa", "Delta", "Cove",
        "Butte", "Moor", "Heath", "Cairn", "Atoll", "Glen",
    ];
    let pid = seed.wrapping_mul(31).wrapping_add(salt);
    format!(
        "{}{}",
        ADJS[pid % ADJS.len()],
        NOUNS[(pid / ADJS.len()) % NOUNS.len()]
    )
}

/// Whether toron's whois resolves the pin in this project (i.e. the pin
/// is registered here and `contact captain --pin` will accept it).
fn pin_resolves(env: &MatrixEnv, pin: &str) -> bool {
    Command::new(&env.toron_bin)
        .args(["mail", "whois", &env.project, pin])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Mint a registrable shell pin: toron pins hold one key (ADR-0037), so a
/// name another run (or lane) already registered refuses a second key
/// here. Probe whois and skip taken pins instead of assuming a fresh
/// name is free.
fn ensure_fresh_pin(env: &MatrixEnv, start_salt: usize, exclude: &[String]) -> String {
    let mut skipped = Vec::new();
    for salt in start_salt..start_salt + 64 {
        let pin = fresh_pin(salt);
        if exclude.iter().any(|p| p == &pin) {
            continue;
        }
        if pin_resolves(env, &pin) {
            skipped.push(pin);
            continue;
        }
        run_ok(
            Command::new(&env.toron_bin).args([
                "agent",
                "bootstrap",
                "--project",
                &env.project,
                "--as",
                &pin,
            ]),
            "toron agent bootstrap registers the shell pin",
        );
        assert!(
            pin_resolves(env, &pin),
            "freshly bootstrapped pin {pin} still does not resolve"
        );
        return pin;
    }
    panic!("no registrable shell pin after 64 tries; taken: {skipped:?}");
}

// ---------------------------------------------------------------------------
// Small pure helpers (same shape as tests/live_events_delivery.rs).
// ---------------------------------------------------------------------------

fn run_ok(cmd: &mut Command, label: &str) -> Vec<u8> {
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("{label}: failed to execute: {e}"));
    assert!(
        out.status.success(),
        "{label}: exited {}:\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn output_text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn sanitize_seg(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn journal_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Non-vacuous gate: the journal must exist and already hold rows for the
/// pin before any silence assertion counts.
fn journal_lines_checked(path: &Path, pin: &str) -> Vec<String> {
    let lines = journal_lines(path);
    assert!(
        path.is_file() && !lines.is_empty(),
        "doorbell journal {} is missing or empty; negative checks would be vacuous",
        path.display()
    );
    assert!(
        lines.iter().any(|line| line.contains(pin)),
        "doorbell journal {} has no rows for {pin}",
        path.display()
    );
    lines
}

/// Find the doorbell journal currently receiving rows for a pin by scanning
/// the journals dir (bd-dhx1s gate): one project host observes every mapped
/// pin, whatever session its pane lives in, and journals in ITS workspace —
/// so a per-seat workspace path misses out-of-swarm panes entirely. Fails
/// loud after the bound (the pin never observed, or the host never started).
/// (path, byte length, mtime) for every journal file already holding a
/// row for `pin` (bd-0hkqh picker inputs).
fn journal_candidates(dir: &Path, pin: &str) -> Vec<(PathBuf, u64, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("doorbell-journal-") && n.ends_with(".jsonl"))
        })
        .filter(|p| journal_lines(p).iter().any(|line| line.contains(pin)))
        .filter_map(|p| {
            let meta = std::fs::metadata(&p).ok()?;
            Some((p, meta.len(), meta.modified().ok()?))
        })
        .collect()
}

/// bd-0hkqh: pin names repeat across runs in the shared state dir, so a
/// stale journal from a previous run matches the pin instantly and the
/// old lexicographic pick returned it before this run's journal held a
/// row — S8 then waited on a file nothing appends to. Only a file that
/// GREW since the snapshot (or appeared after it) can be this run's
/// journal; newest mtime wins among those.
fn pick_growing_journal(
    candidates: &[(PathBuf, u64, SystemTime)],
    snapshot: &HashMap<PathBuf, u64>,
) -> Option<PathBuf> {
    candidates
        .iter()
        .filter(|(path, len, _)| snapshot.get(path).is_none_or(|old| len > old))
        .max_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)))
        .map(|(path, _, _)| path.clone())
}

fn find_journal_for_pin(state_dir: &Path, pin: &str, timeout: Duration) -> PathBuf {
    let dir = state_dir.join("journals");
    let snapshot: HashMap<PathBuf, u64> = journal_candidates(&dir, pin)
        .into_iter()
        .map(|(path, len, _)| (path, len))
        .collect();
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(path) = pick_growing_journal(&journal_candidates(&dir, pin), &snapshot) {
            return path;
        }
        if Instant::now() >= deadline {
            panic!(
                "no doorbell journal under {} recorded a row for {pin} within {timeout:?}",
                dir.display()
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// A ring is a `Prompt` action addressed to the pin, on ANY journal row.
fn slice_rings_for_pin(
    lines: &[String],
    start_idx: usize,
    pin: &str,
    event_id: Option<&str>,
) -> Vec<String> {
    lines
        .iter()
        .skip(start_idx)
        .filter_map(|line| {
            let doc = serde_json::from_str::<serde_json::Value>(line).ok()?;
            let actions = doc.get("actions")?.as_array()?;
            let claimed = event_id.is_none_or(|wanted| {
                actions.iter().any(|action| {
                    action
                        .get("Audit")
                        .and_then(|a| a.get("detail"))
                        .and_then(|d| d.get("id"))
                        .and_then(serde_json::Value::as_str)
                        == Some(wanted)
                })
            });
            // A Watch row whose prompts were all gated by the budget
            // (`allowed 0, gated > 0`) journals the Prompt but delivers
            // nothing: it is not a ring.
            let effect = doc.pointer("/executed/effect");
            let gated_out = effect.is_some_and(|e| {
                e.get("allowed").and_then(serde_json::Value::as_u64) == Some(0)
                    && e.get("gated")
                        .and_then(serde_json::Value::as_u64)
                        .is_some_and(|g| g > 0)
            });
            let rang = claimed
                && !gated_out
                && actions.iter().any(|action| {
                    action
                        .get("Prompt")
                        .and_then(|p| p.get("pin"))
                        .and_then(serde_json::Value::as_str)
                        == Some(pin)
                });
            rang.then(|| line.clone())
        })
        .collect()
}

/// The event id of the pin's mail with this subject marker, if present.
fn mail_event_id(env: &MatrixEnv, pin: &str, marker: &str) -> Option<String> {
    let out = Command::new(&env.flywheel_bin)
        .args([
            "mail",
            "inbox",
            "--project",
            env.project.as_str(),
            "--as",
            pin,
            "--json",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).ok()?;
    rows.into_iter().find_map(|row| {
        let subject_match = row
            .get("subject")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| s.contains(marker));
        if !subject_match {
            return None;
        }
        row.get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    })
}

/// Brief id from `crew prompt` output (`Brief id: <id>` rides the body).
fn parse_brief_id(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|line| line.split_once("Brief id:"))
        .map(|(_, tail)| tail.trim().to_string())
        .filter(|id| !id.is_empty())
}

// ---------------------------------------------------------------------------
// Env, provisioning, teardown.
// ---------------------------------------------------------------------------

struct MatrixEnv {
    project: String,
    state_dir: PathBuf,
    flywheel_bin: String,
    toron_bin: String,
}

fn matrix_env() -> Option<MatrixEnv> {
    if std::env::var("FLYWHEEL_LIVE_E2E").ok().as_deref() != Some("1") {
        return None;
    }
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let base = var("FLYWHEEL_LIVE_PROJECT")?;
    assert!(
        base.starts_with("e2e-"),
        "FLYWHEEL_LIVE_PROJECT must be a throwaway e2e- name, got {base}"
    );
    let project = format!("{base}-matrix");
    let state_dir = var("FLYWHEEL_LIVE_STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("XDG_STATE_HOME")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(|s| PathBuf::from(s).join("flywheel"))
        })
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".local/state/flywheel"))
        })?;
    Some(MatrixEnv {
        project,
        state_dir,
        // bd-w5tgg: the revision under test, never the flywheel on PATH.
        flywheel_bin: var("FLYWHEEL_BIN")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_flywheel").to_string()),
        toron_bin: var("TORON_BIN").unwrap_or_else(|| "toron".to_string()),
    })
}

fn rex_session(label: &str) -> (String, String) {
    let out = run_ok(
        Command::new("rex").args(["new", label, "--json"]),
        "rex new throwaway session",
    );
    let doc: serde_json::Value = serde_json::from_slice(&out).expect("parse rex new JSON");
    let session = doc
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .expect("rex new session_id")
        .to_string();
    let block = doc
        .get("initial_windows")
        .and_then(serde_json::Value::as_array)
        .and_then(|w| w.first())
        .and_then(|w| w.get("block_ids"))
        .and_then(serde_json::Value::as_array)
        .and_then(|b| b.first())
        .and_then(serde_json::Value::as_str)
        .expect("rex new first block")
        .to_string();
    (session, block)
}

/// Type text into a throwaway pane and press Enter (own panes only).
/// Sessions are addressed by id, never by label: a rename (agent title)
/// makes the creation label unresolvable mid-run.
fn pane_type(session_id: &str, block: &str, text: &str) {
    run_ok(
        Command::new("rex").args(["block", "send", "-s", session_id, "-b", block, text]),
        "rex block send",
    );
    run_ok(
        Command::new("rex").args(["block", "send-key", "-s", session_id, "-b", block, "enter"]),
        "rex block send-key enter",
    );
}

/// Run a foreground sleep in a throwaway shell pane: the pane holds wakes
/// while it is busy (not injectable) and idles when the sleep ends. Rex
/// ignores shell-emitted OSC 7501 (verified live: program_status stays
/// empty), so synthetic records are not a way to steer the detector —
/// real process states are. Addressed by session id (see pane_type).
fn pane_busy_sleep(session_id: &str, block: &str, secs: u64) {
    pane_type(session_id, block, &format!("sleep {secs}"));
}

/// Run a background sleep in a throwaway shell pane: the pane stays at its
/// prompt (idle) while the session runs a background job. Addressed by
/// session id (see pane_type).
fn pane_bg_sleep(session_id: &str, block: &str, secs: u64) {
    pane_type(session_id, block, &format!("sleep {secs} &"));
}

/// Detector status for one pane via `flywheel --robot-status`.
fn pane_status(env: &MatrixEnv, pane_id: &str) -> Option<String> {
    let out = Command::new(&env.flywheel_bin)
        .arg("--robot-status")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    doc.get("agents")?
        .as_array()?
        .iter()
        .find(|agent| agent.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane_id))?
        .get("status")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn wait_pane_status(env: &MatrixEnv, pane_id: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = pane_status(env, pane_id)
            && (status == "idle" || status == "done")
        {
            return status;
        }
        if Instant::now() >= deadline {
            panic!("pane {pane_id} never read idle|done within {timeout:?}");
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

struct MatrixWorld {
    env: MatrixEnv,
    crew_a_pin: String,
    crew_b_pin: String,
    capt_pin: String,
    busy_pin: String,
    crew_a_journal: PathBuf,
    crew_b_journal: PathBuf,
    capt_journal: PathBuf,
    busy_journal: PathBuf,
    capt_session: String,
    busy_session: String,
    capt_block: String,
    busy_block: String,
    _teardown: MatrixTeardown,
}

struct MatrixTeardown {
    flywheel_bin: String,
    project: String,
    pins: Vec<String>,
    sessions: Vec<String>,
}

/// The supervisor control binary: launchd on macOS, systemd elsewhere.
fn supervisor_ctl() -> &'static str {
    if cfg!(target_os = "macos") {
        "launchctl"
    } else {
        "systemctl"
    }
}

/// Boot out one per-project doorbell supervisor unit and remove its plist.
/// Every step runs even if an earlier one failed; the returned log names
/// each action. `ctl` is the supervisor binary (a path, so tests can pass a
/// recording shim); `agents_dir` is `~/Library/LaunchAgents` on macOS and
/// `None` on linux (systemd owns the unit file).
fn remove_supervisor_unit(ctl: &str, label: &str, agents_dir: Option<&Path>) -> Vec<String> {
    let mut actions = Vec::new();
    if cfg!(target_os = "macos") {
        let uid = Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let target = format!("gui/{uid}/{label}");
        let ok = Command::new(ctl)
            .args(["bootout", &target])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        actions.push(format!("bootout {target}: {ok}"));
        if let Some(dir) = agents_dir {
            let plist = dir.join(format!("{label}.plist"));
            // A missing plist is already the desired end state.
            let gone = std::fs::remove_file(&plist).is_ok() || !plist.exists();
            actions.push(format!("remove {}: {gone}", plist.display()));
        }
    } else {
        let svc = format!("{label}.service");
        let ok = Command::new(ctl)
            .args(["--user", "disable", "--now", &svc])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        actions.push(format!("systemctl disable --now {svc}: {ok}"));
        // `disable` leaves the unit file flywheel wrote; drop it so the next
        // run cannot start a stale supervisor.
        if let Some(dir) = agents_dir {
            let unit = dir.join(&svc);
            let gone = std::fs::remove_file(&unit).is_ok() || !unit.exists();
            actions.push(format!("remove {}: {gone}", unit.display()));
            let reload = Command::new(ctl)
                .args(["--user", "daemon-reload"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            actions.push(format!("systemctl daemon-reload: {reload}"));
        }
    }
    actions
}

/// The per-project doorbell unit name flywheel installs
/// (`doorbell_supervise::host_label` on macOS, `host_service` on Linux).
fn supervisor_unit_name(project: &str) -> String {
    let slug: String = project
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cfg!(target_os = "macos") {
        format!("dev.flywheel.doorbell.{slug}")
    } else {
        format!("flywheel-doorbell-{slug}")
    }
}

/// The unit file for `unit` in the supervisor dir.
fn supervisor_unit_file(dir: &Path, unit: &str) -> PathBuf {
    if cfg!(target_os = "macos") {
        dir.join(format!("{unit}.plist"))
    } else {
        dir.join(format!("{unit}.service"))
    }
}

/// The dir holding per-project doorbell units: launchd agents on macOS,
/// the systemd user dir flywheel writes on Linux (`doorbell_supervise`).
fn supervisor_agents_dir() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(|h| {
        let home = PathBuf::from(h);
        if cfg!(target_os = "macos") {
            home.join("Library").join("LaunchAgents")
        } else {
            home.join(".config").join("systemd").join("user")
        }
    })
}

/// Raw agent name for a pane from `flywheel --robot-status` (the spawn
/// rename step binds registry rows by naming panes after their mail pins).
fn robot_pane_name(env: &MatrixEnv, pane_id: &str) -> Option<String> {
    let out = Command::new(&env.flywheel_bin)
        .arg("--robot-status")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    doc.get("agents")?
        .as_array()?
        .iter()
        .find(|agent| agent.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane_id))?
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// Whether the per-project doorbell supervisor unit is currently loaded.
fn supervisor_unit_loaded(label: &str) -> bool {
    if cfg!(target_os = "macos") {
        Command::new("launchctl")
            .args(["list", label])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    } else {
        Command::new("systemctl")
            .args(["--user", "is-active", &format!("{label}.service")])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

impl Drop for MatrixTeardown {
    fn drop(&mut self) {
        for pin in &self.pins {
            let _ = Command::new(&self.flywheel_bin)
                .args(["retire", pin, "--project", &self.project, "--force-working"])
                .output();
        }
        for session in &self.sessions {
            let _ = Command::new("rex").args(["kill", session]).output();
        }
        let _ = Command::new(&self.flywheel_bin)
            .args([
                "kill",
                &self.project,
                "--force",
                "--force-working",
                "--reap-crews",
            ])
            .output();
        // The per-project doorbell unit outlives `kill`: boot it out and drop
        // its plist or it keeps observing (and its lockfile blocks the next
        // run's supervisor). Every installed unit goes through
        // remove_supervisor_unit so a failure still removes the plist; a
        // leftover plist is loud, never silent.
        let label = supervisor_unit_name(&self.project);
        let agents = supervisor_agents_dir();
        let actions = remove_supervisor_unit(supervisor_ctl(), &label, agents.as_deref());
        if agents
            .as_deref()
            .is_some_and(|d| supervisor_unit_file(d, &label).exists())
        {
            eprintln!("matrix teardown: supervisor unit file still present: {actions:?}");
        }
    }
}

fn swarm_seats(env: &MatrixEnv) -> Vec<serde_json::Value> {
    let raw = run_ok(
        Command::new(&env.flywheel_bin).args(["swarm", "status", &env.project, "--json"]),
        "flywheel swarm status --json",
    );
    let doc: serde_json::Value = serde_json::from_slice(&raw).expect("parse swarm status JSON");
    doc.get("seats")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn seat_pin_pane(row: &serde_json::Value) -> (String, String) {
    let pin = row["pin"].as_str().expect("seat pin").to_string();
    let pane = row
        .get("pane_id")
        .or_else(|| row.get("pane"))
        .and_then(serde_json::Value::as_str)
        .expect("seat pane")
        .to_string();
    (pin, pane)
}

/// Run and always log the tail: arrive exits 0 while its register/claim
/// steps warn-and-continue, so a silent skip is invisible without this.
fn run_ok_logged(cmd: &mut Command, label: &str, tail_lines: usize) -> Vec<u8> {
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("{label}: failed to execute: {e}"));
    let combined = output_text(&out);
    let tail: Vec<&str> = combined.lines().rev().take(tail_lines).collect();
    eprintln!(
        "--- {label} (exit {}) tail ---\n{}\n--- end ---",
        out.status,
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    );
    assert!(
        out.status.success(),
        "{label}: exited {}:\n{combined}",
        out.status
    );
    out.stdout
}

/// Run, always log the tail of COMBINED output, and return the combined text:
/// spawn warns on stderr ("not ready within 90s", "no mail identity") while
/// exiting 0, so a stdout-only tail hides the reason a seat never shows.
fn run_ok_combined(cmd: &mut Command, label: &str, tail_lines: usize) -> String {
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("{label}: failed to execute: {e}"));
    let combined = output_text(&out);
    let tail: Vec<&str> = combined.lines().rev().take(tail_lines).collect();
    eprintln!(
        "--- {label} (exit {}) tail ---\n{}\n--- end ---",
        out.status,
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    );
    assert!(
        out.status.success(),
        "{label}: exited {}:\n{combined}",
        out.status
    );
    combined
}

/// Raw `swarm status` output without failing: the wait loop needs the JSON
/// even when the command errors, so the timeout panic can print it.
fn swarm_status_raw(env: &MatrixEnv) -> Option<String> {
    let out = Command::new(&env.flywheel_bin)
        .args(["swarm", "status", &env.project, "--json"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Compact one-line summary of EVERY swarm row (pin:harness:status), so a
/// timeout message tells a missing seat from a wrong-harness or busy one.
fn seat_summaries(rows: &[serde_json::Value]) -> Vec<String> {
    rows.iter()
        .map(|s| {
            format!(
                "{}:{}:{}",
                s.get("pin")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?"),
                s.get("harness")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?"),
                s.get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?")
            )
        })
        .collect()
}

/// Swarm seat rows from raw `swarm status --json` output (empty on garbage).
fn swarm_rows(raw: &str) -> Vec<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|doc| {
            doc.get("seats")
                .and_then(serde_json::Value::as_array)
                .cloned()
        })
        .unwrap_or_default()
}

/// Gate 45: rows this run's own spawn created. The project is shared across
/// runs, so a killed run's gone rows can still list; the product retires
/// them at spawn, and this filter keeps the gate from ever depending on
/// that. Pins present before spawn are leftovers, never this run's seats.
/// Rows without a pin are kept (fail open for malformed rows).
fn own_spawn_rows<'a>(
    rows: &'a [serde_json::Value],
    prior_pins: &std::collections::HashSet<String>,
) -> Vec<&'a serde_json::Value> {
    rows.iter()
        .filter(|s| {
            s.get("pin")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|pin| !prior_pins.contains(pin))
        })
        .collect()
}

/// Gate 45: the model every live spawn uses. The captain sets
/// FLYWHEEL_LIVE_MODEL in the gate env (a paid model); default keeps
/// harness-default so nothing changes for other runners. Blank counts as
/// unset.
fn live_model() -> String {
    std::env::var("FLYWHEEL_LIVE_MODEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "harness-default".to_string())
}

/// Pure readiness check over swarm seat rows: at least `want` opencode
/// seats, all idle|done. Returns (ready, per-seat "pin:status" lines for the
/// timeout message, so a missing seat and a busy seat read differently).
fn seats_all_idle(rows: &[serde_json::Value], want: usize) -> (bool, Vec<String>) {
    let oc: Vec<&serde_json::Value> = rows
        .iter()
        .filter(|s| s.get("harness").and_then(serde_json::Value::as_str) == Some("opencode"))
        .collect();
    let states: Vec<String> = oc
        .iter()
        .map(|s| {
            format!(
                "{}:{}",
                s.get("pin")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?"),
                s.get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?")
            )
        })
        .collect();
    let ready = oc.len() >= want
        && oc.iter().all(|s| {
            matches!(
                s.get("status").and_then(serde_json::Value::as_str),
                Some("idle" | "done")
            )
        });
    (ready, states)
}

/// Provision: two opencode crew seats, a shell captain seat in a second
/// session (bound by arrive + captain alias), and a shell busy seat in a
/// third session (bound by arrive). Waits every pane to idle|done.
///
/// The spawn exports FLYWHEEL_TEST_DELIVERY_LOG_DIR so each crew seat's
/// plugin writes a per-seat JSONL delivery log (S15/S17 observability;
/// fleet seats never see this flag).
#[allow(clippy::too_many_lines)]
fn provision(env: MatrixEnv) -> MatrixWorld {
    let tag = format!("matrix-{}", std::process::id());
    let capt_session_label = format!("flywheel-{tag}-capt");
    let busy_session_label = format!("flywheel-{tag}-busy");
    let capt_pin = ensure_fresh_pin(&env, 0, &[]);
    let busy_pin = ensure_fresh_pin(&env, 1000, std::slice::from_ref(&capt_pin));
    let delivery_dir = env.state_dir.join("delivery-logs");
    std::fs::create_dir_all(&delivery_dir).expect("delivery log dir");

    run_ok(
        Command::new(&env.flywheel_bin).args(["init", &env.project]),
        "flywheel init matrix project",
    );

    // The teardown guard exists from HERE, not from the end of provision:
    // arrive/spawn install the per-project doorbell unit immediately, so a
    // panic anywhere below (missing seats, unsettled panes, slow journals)
    // must still boot the unit out. Pins and sessions join as they appear.
    let mut teardown = MatrixTeardown {
        flywheel_bin: env.flywheel_bin.clone(),
        project: env.project.clone(),
        pins: Vec::new(),
        sessions: Vec::new(),
    };

    // Pin the captain alias BEFORE spawning crews: with no alias the first
    // spawned seat becomes captain and swarm status filters it out, so a
    // seat count off swarm status can never reach two (bd-dhx1s gate).
    // Arrive exits 0 while its register/claim steps warn-and-continue, so
    // log the transcript and verify the fold right away.
    let (capt_session, capt_block) = rex_session(&capt_session_label);
    teardown.sessions.push(capt_session.clone());
    eprintln!(
        "pre-arrive captain alias: {:?}",
        toron_alias_quiet(&env, &env.project)
    );
    run_ok_logged(
        Command::new(&env.flywheel_bin)
            .args([
                "arrive",
                &env.project,
                "--captain",
                capt_pin.as_str(),
                "--as",
                capt_pin.as_str(),
                "--skip-preflight",
            ])
            .env("REX_BLOCK", &capt_block)
            .env("AGENT_NAME", capt_pin.as_str()),
        "flywheel arrive binds the captain shell pane",
        15,
    );
    // Verify immediately: arrive exits 0 even when its register/claim steps
    // warn-and-continue, which leaves the alias vacant for the first seat.
    enforce_captain_alias(&env, &capt_pin);

    // Gate 45: the project is shared across runs. Pins already listed are a
    // killed run's leftovers (RusticCitadel-style gone rows), never this
    // spawn's seats — snapshot them now so every wait below counts only
    // this run's fleet.
    let prior_pins: std::collections::HashSet<String> = swarm_status_raw(&env)
        .map(|raw| swarm_rows(&raw))
        .unwrap_or_default()
        .iter()
        .filter(|s| s.get("harness").and_then(serde_json::Value::as_str) == Some("opencode"))
        .filter_map(|s| {
            s.get("pin")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();

    let model = live_model();
    let spawn_combined = run_ok_combined(
        Command::new(&env.flywheel_bin)
            .env("FLYWHEEL_TEST_DELIVERY_LOG_DIR", &delivery_dir)
            .args([
                "spawn",
                &env.project,
                "--kind",
                "opencode=2",
                "--model",
                model.as_str(),
                "--escape",
                "--yes",
            ]),
        "flywheel spawn two opencode crews",
        15,
    );
    let spawn_tail: String = spawn_combined
        .lines()
        .rev()
        .take(15)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");

    // The alias must survive provisioning: swarm status filters the captain
    // pin, so a clobbered alias hides a crew seat and the wait below can
    // never pass. Enforce (reset via the same fold arrive uses) and re-read.
    enforce_captain_alias(&env, &capt_pin);

    // Fail fast when a seat never made the registry: without this the idle
    // wait below burns 240s on a spawn-structure problem while the spawn
    // evidence scrolls away. Any status counts here; idle comes next.
    const SEAT_EXIST: Duration = Duration::from_secs(90);
    let mut last_raw = String::new();
    let exist_deadline = Instant::now() + SEAT_EXIST;
    loop {
        if let Some(raw) = swarm_status_raw(&env) {
            last_raw = raw.clone();
            let rows = swarm_rows(&raw);
            let listed = own_spawn_rows(&rows, &prior_pins)
                .iter()
                .filter(|s| {
                    s.get("harness").and_then(serde_json::Value::as_str) == Some("opencode")
                })
                .count();
            if listed >= 2 {
                break;
            }
        }
        if Instant::now() >= exist_deadline {
            panic!(
                "spawned seats never listed: fewer than 2 opencode rows in swarm status within {SEAT_EXIST:?}; rows: {:?}\nseats JSON: {last_raw}\nspawn tail:\n{spawn_tail}",
                seat_summaries(&swarm_rows(&last_raw)),
            );
        }
        std::thread::sleep(Duration::from_secs(10));
    }

    let deadline = Instant::now() + SEAT_SETTLE;
    let (crew_a_pin, crew_b_pin) = loop {
        if let Some(raw) = swarm_status_raw(&env) {
            last_raw = raw.clone();
            let rows = swarm_rows(&raw);
            let own: Vec<serde_json::Value> = own_spawn_rows(&rows, &prior_pins)
                .into_iter()
                .cloned()
                .collect();
            let (ready, _) = seats_all_idle(&own, 2);
            if ready {
                let oc: Vec<serde_json::Value> = own
                    .into_iter()
                    .filter(|s| {
                        s.get("harness").and_then(serde_json::Value::as_str) == Some("opencode")
                    })
                    .collect();
                let (a_pin, _) = seat_pin_pane(&oc[0]);
                let (b_pin, _) = seat_pin_pane(&oc[1]);
                teardown.pins.extend([a_pin.clone(), b_pin.clone()]);
                break (a_pin, b_pin);
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "two opencode seats never both read idle|done within {SEAT_SETTLE:?}; rows: {:?}\nseats JSON: {last_raw}\nspawn tail:\n{spawn_tail}",
                seat_summaries(&swarm_rows(&last_raw)),
            );
        }
        std::thread::sleep(Duration::from_secs(10));
    };

    let (busy_session, busy_block) = rex_session(&busy_session_label);
    teardown.sessions.push(busy_session.clone());
    run_ok(
        Command::new(&env.flywheel_bin)
            .args([
                "arrive",
                &env.project,
                "--as",
                busy_pin.as_str(),
                "--skip-preflight",
            ])
            .env("REX_BLOCK", &busy_block)
            .env("AGENT_NAME", busy_pin.as_str()),
        "flywheel arrive binds the busy shell pane",
    );

    // Journals are discovered by content, not derived from each pane's
    // workspace: one project host observes every mapped pin and journals in
    // its own workspace file. First observation of a foreign shell pane can
    // take minutes (host boot plus full plane scan), so allow a wide bound.
    const DISCOVER_TIMEOUT: Duration = Duration::from_secs(480);
    let crew_a_journal = find_journal_for_pin(&env.state_dir, &crew_a_pin, DISCOVER_TIMEOUT);
    let crew_b_journal = find_journal_for_pin(&env.state_dir, &crew_b_pin, DISCOVER_TIMEOUT);
    let capt_journal = find_journal_for_pin(&env.state_dir, &capt_pin, DISCOVER_TIMEOUT);
    let busy_journal = find_journal_for_pin(&env.state_dir, &busy_pin, DISCOVER_TIMEOUT);
    wait_pane_status(&env, &capt_block, Duration::from_secs(120));
    wait_pane_status(&env, &busy_block, Duration::from_secs(120));

    teardown.pins.extend([capt_pin.clone(), busy_pin.clone()]);
    MatrixWorld {
        env,
        crew_a_pin,
        crew_b_pin,
        crew_a_journal,
        crew_b_journal,
        capt_journal,
        busy_journal,
        capt_pin,
        busy_pin,
        capt_session,
        capt_block,
        busy_session,
        busy_block,
        _teardown: teardown,
    }
}

/// A dispatched brief, found by its marker whether or not the seat already
/// closed it.
struct Dispatched {
    id: String,
    closed_by_seat: bool,
}

/// Dispatch a brief to a crew pin and find it in the inbox by its marker.
/// The brief asks the seat to leave it open, because the matrix sends the
/// `crew done` itself; a seat that closes it anyway is reported, not missed.
fn crew_prompt(env: &MatrixEnv, sender: &str, pin: &str, marker: &str) -> Dispatched {
    let prompt = format!(
        "{marker} — read-only matrix probe: reply \"seen {marker}\" in your pane and stop. \
         Do not run flywheel crew done for this brief; the captain closes it."
    );
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "crew",
            "prompt",
            "--project",
            &env.project,
            "--as",
            sender,
            pin,
            &prompt,
        ]),
        "flywheel crew prompt",
    );
    let deadline = Instant::now() + BRIEF_OPEN_WAIT;
    loop {
        let out = run_ok(
            Command::new(&env.flywheel_bin).args([
                "crew",
                "inbox",
                "--project",
                &env.project,
                "--pin",
                pin,
                "--json",
            ]),
            "flywheel crew inbox --json",
        );
        let doc: serde_json::Value = serde_json::from_slice(&out).expect("parse crew inbox JSON");
        let found = doc
            .get("briefs")
            .and_then(serde_json::Value::as_array)
            .and_then(|rows| {
                rows.iter().rev().find(|row| {
                    row.get("subject")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|s| s.starts_with(marker))
                })
            })
            .and_then(|row| {
                let id = row.get("id")?.as_str()?.to_string();
                let closed = row
                    .get("closed")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                Some(Dispatched {
                    id,
                    closed_by_seat: closed,
                })
            });
        if let Some(brief) = found {
            return brief;
        }
        if Instant::now() >= deadline {
            panic!("no brief for {pin} marked {marker} within {BRIEF_OPEN_WAIT:?} of crew prompt");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// The open brief id for a step that must send `crew done` itself.
fn crew_prompt_open(env: &MatrixEnv, sender: &str, pin: &str, marker: &str, step: &str) -> String {
    let brief = crew_prompt(env, sender, pin, marker);
    assert!(
        !brief.closed_by_seat,
        "{step}: seat {pin} closed brief {} itself despite the leave-open instruction",
        brief.id
    );
    brief.id
}

fn crew_done_logged(env: &MatrixEnv, brief: &str, pin: &str, receipt: &str) -> String {
    let out = run_ok_logged(
        Command::new(&env.flywheel_bin).args([
            "crew",
            "done",
            brief,
            "--receipt",
            receipt,
            "--project",
            &env.project,
            "--as",
            pin,
        ]),
        "flywheel crew done",
        15,
    );
    String::from_utf8_lossy(&out).into_owned()
}

/// Screen text of one of our own throwaway panes (read-only). REX_BLOCK
/// scopes the read across sessions; panes are ours, never anyone else's.
/// The session is addressed by id: labels can be renamed mid-run.
fn pane_screen(session_id: &str, block: &str) -> String {
    let out = Command::new("rex")
        .args(["capture"])
        .env("REX_SESSION", session_id)
        .env("REX_BLOCK", block)
        .output()
        .expect("rex capture");
    assert!(
        out.status.success(),
        "rex capture failed: {}",
        output_text(&out)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// New rings for the pin after `start_idx`, polled until at least one lands.
fn wait_new_rings(journal: &Path, pin: &str, start_idx: usize, timeout: Duration) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let lines = journal_lines_checked(journal, pin);
        let rings = slice_rings_for_pin(&lines, start_idx, pin, None);
        if !rings.is_empty() {
            return rings;
        }
        if Instant::now() >= deadline {
            // bd-0hkqh: on failure print what the wait actually saw —
            // file, start index, and every Prompt row for the pin from
            // the top — so a wrong-file or wrong-index miss is visible
            // in the panic instead of a bare timeout.
            let all_prompts = slice_rings_for_pin(&lines, 0, pin, None);
            panic!(
                "no ring for {pin} within {timeout:?} (journal non-vacuous): \
                 journal={} start_idx={start_idx} lines={} prompt_rows_from_0={:?}",
                journal.display(),
                lines.len(),
                all_prompts.iter().take(3).collect::<Vec<_>>()
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod journal_picker_tests {
    use super::{PathBuf, SystemTime, pick_growing_journal};
    use std::collections::HashMap;
    use std::time::Duration;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn a_stale_static_journal_is_never_picked() {
        let stale = PathBuf::from("doorbell-journal-session:old.jsonl");
        let snapshot = HashMap::from([(stale.clone(), 100)]);
        let candidates = vec![(stale, 100, at(10))];
        assert_eq!(pick_growing_journal(&candidates, &snapshot), None);
    }

    #[test]
    fn a_growing_journal_wins_over_a_stale_one() {
        let stale = PathBuf::from("doorbell-journal-session:old.jsonl");
        let live = PathBuf::from("doorbell-journal-session:new.jsonl");
        let snapshot = HashMap::from([(stale.clone(), 100), (live.clone(), 50)]);
        let candidates = vec![(stale, 100, at(10)), (live.clone(), 80, at(20))];
        assert_eq!(pick_growing_journal(&candidates, &snapshot), Some(live));
    }

    #[test]
    fn a_journal_appearing_after_the_snapshot_is_picked() {
        let live = PathBuf::from("doorbell-journal-session:new.jsonl");
        let snapshot = HashMap::new();
        let candidates = vec![(live.clone(), 10, at(30))];
        assert_eq!(pick_growing_journal(&candidates, &snapshot), Some(live));
    }
}

fn assert_still(count: usize, journal: &Path, pin: &str, start_idx: usize, label: &str) {
    std::thread::sleep(RING_MARGIN);
    let now = slice_rings_for_pin(&journal_lines_checked(journal, pin), start_idx, pin, None);
    assert_eq!(
        now.len(),
        count,
        "{label}: ring count moved {count} -> {}: {now:?}",
        now.len()
    );
}

// ---------------------------------------------------------------------------
// S2: crew done rings the captain exactly once (plain, then with a
// background job record on the captain pane).
// ---------------------------------------------------------------------------

fn s2_crew_done_wakes_captain_once(world: &MatrixWorld) {
    // S2a: the incident shape. The captain is busy when crew done runs, so
    // the wake must defer; when the pane goes idle the deferred wake must
    // ring exactly once (never silently, never twice).
    let env = &world.env;
    let capt = world.capt_pin.as_str();
    assert_eq!(
        captain_alias(env),
        capt,
        "S2: crew done must wake the shell captain, not whoever holds the alias"
    );
    // A foreground sleep is genuinely busy but never injectable, so crew
    // done must defer instead of typing; when the sleep ends the deferred
    // wake must ring exactly once.
    pane_busy_sleep(&world.capt_session, &world.capt_block, 150);
    let capt_busy_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let capt_status =
            pane_status(env, &world.capt_block).unwrap_or_else(|| "unknown".to_string());
        if capt_status != "idle" && capt_status != "done" {
            break;
        }
        if Instant::now() >= capt_busy_deadline {
            panic!("S2: the captain never left idle|done after sleep started");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let marker = format!("matrix-s2-{}", std::process::id());
    let brief = crew_prompt_open(env, capt, &world.crew_a_pin, &marker, "S2");
    let start = journal_lines_checked(&world.capt_journal, capt).len();
    let done_out = crew_done_logged(env, &brief, &world.crew_a_pin, &format!("{marker} proof"));
    assert!(
        done_out.contains("captain busy"),
        "S2: the busy captain must defer the wake, crew done said: {done_out}"
    );
    std::thread::sleep(RING_MARGIN);
    let held = slice_rings_for_pin(
        &journal_lines_checked(&world.capt_journal, capt),
        start,
        capt,
        None,
    );
    assert!(
        held.is_empty(),
        "S2: the wake to a busy captain must be held, not rung: {held:?}"
    );
    // The sleep ends on its own; the shell prompt returns and the deferred
    // wake must ring exactly once.
    let rings = wait_new_rings(&world.capt_journal, capt, start, Duration::from_secs(300));
    assert_eq!(
        rings.len(),
        1,
        "S2: the deferred wake must ring exactly once on idle: {rings:?}"
    );
    assert_still(1, &world.capt_journal, capt, start, "S2");
}

fn s2_background_job_still_rings_once(world: &MatrixWorld) {
    // A background sleep runs in the captain session while the seat pane
    // stays at its prompt: the wake must land exactly once. Either the
    // doorbell rings a deferred wake (journal Prompt) or the direct type
    // lands on the pane (screen shows a new [wake] line) — never both,
    // never neither.
    let env = &world.env;
    let capt = world.capt_pin.as_str();
    pane_bg_sleep(&world.capt_session, &world.capt_block, 900);
    let status = wait_pane_status(env, &world.capt_block, Duration::from_secs(120));
    assert!(
        status == "idle" || status == "done",
        "S2b: captain with a background job must read idle|done, got {status}"
    );
    let marker = format!("matrix-s2b-{}", std::process::id());
    let screen_before = pane_screen(&world.capt_session, &world.capt_block);
    let start = journal_lines_checked(&world.capt_journal, capt).len();
    let brief = crew_prompt(env, capt, &world.crew_a_pin, &marker);
    if !brief.closed_by_seat {
        crew_done_logged(
            env,
            &brief.id,
            &world.crew_a_pin,
            &format!("{marker} proof"),
        );
    }
    let deadline = Instant::now() + Duration::from_secs(90);
    let rings = loop {
        let rings = slice_rings_for_pin(
            &journal_lines_checked(&world.capt_journal, capt),
            start,
            capt,
            None,
        );
        if !rings.is_empty() || Instant::now() >= deadline {
            break rings;
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    if rings.len() == 1 {
        assert_still(1, &world.capt_journal, capt, start, "S2b");
        return;
    }
    assert!(
        rings.is_empty(),
        "S2b: at most one deferred ring for one wake: {rings:?}"
    );
    let screen_after = pane_screen(&world.capt_session, &world.capt_block);
    let before = screen_before.matches("[wake]").count();
    let after = screen_after.matches("[wake]").count();
    assert!(
        after > before,
        "S2b: with no deferred ring, the direct type must have landed on the pane"
    );
}

// ---------------------------------------------------------------------------
// S4: board @mention rings only the mentioned pin.
// ---------------------------------------------------------------------------

fn toron_jobs_for(env: &MatrixEnv, pin: &str) -> Vec<serde_json::Value> {
    let out = run_ok(
        Command::new(&env.toron_bin).args([
            "job",
            "list",
            "--project",
            &env.project,
            "--assignee",
            pin,
            "--json",
        ]),
        "toron job list --assignee",
    );
    let doc: serde_json::Value = serde_json::from_slice(&out).expect("parse job list JSON");
    if let Some(rows) = doc.as_array() {
        return rows.clone();
    }
    if let Some(rows) = doc.get("jobs").and_then(serde_json::Value::as_array) {
        return rows.clone();
    }
    panic!("unexpected toron job list shape: {doc}");
}

fn s4_mention_wakes_only_named(world: &MatrixWorld) {
    let env = &world.env;
    let capt = world.capt_pin.as_str();
    let channel = format!("steer-matrix-s4-{}", std::process::id());
    run_ok(
        Command::new(&env.toron_bin).args([
            "channel",
            "create",
            &channel,
            "--name",
            &channel,
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
        ]),
        "toron channel create",
    );
    for pin in [&world.crew_a_pin, capt] {
        run_ok(
            Command::new(&env.toron_bin).args([
                "channel",
                "join",
                &channel,
                "--project",
                &env.project,
                "--as",
                pin,
                "--if-missing",
            ]),
            "toron channel join",
        );
    }
    let marker = format!("matrix-s4-{}", std::process::id());
    let capt_start = journal_lines_checked(&world.capt_journal, capt).len();
    let a_start = journal_lines_checked(&world.crew_a_journal, &world.crew_a_pin).len();
    run_ok(
        Command::new(&env.toron_bin).args([
            "channel",
            "post",
            &channel,
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
            "--body",
            &format!("@{capt} {marker}"),
            "--mention",
            capt,
        ]),
        "toron channel post --mention",
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if !toron_jobs_for(env, capt).is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            panic!("S4: no job for {capt} within 60s of the mention");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let rings = wait_new_rings(
        &world.capt_journal,
        capt,
        capt_start,
        Duration::from_secs(120),
    );
    assert_eq!(
        rings.len(),
        1,
        "S4: the mention must ring the named pin exactly once: {rings:?}"
    );
    let a_rings = slice_rings_for_pin(
        &journal_lines_checked(&world.crew_a_journal, &world.crew_a_pin),
        a_start,
        &world.crew_a_pin,
        None,
    );
    assert!(
        a_rings.is_empty(),
        "S4: the poster must not ring for its own mention: {a_rings:?}"
    );
    assert_still(1, &world.capt_journal, capt, capt_start, "S4");
}

// ---------------------------------------------------------------------------
// S8: a wake to a busy seat is held, then delivered exactly once on idle.
// ---------------------------------------------------------------------------

fn s8_busy_held_idle_rings_once(world: &MatrixWorld) {
    let env = &world.env;
    let busy = world.busy_pin.as_str();
    // A foreground sleep is genuinely busy but never injectable; the wake
    // must wait for the shell prompt, then ring exactly once.
    pane_busy_sleep(&world.busy_session, &world.busy_block, 150);
    let busy_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let busy_status =
            pane_status(env, &world.busy_block).unwrap_or_else(|| "unknown".to_string());
        if busy_status != "idle" && busy_status != "done" {
            break;
        }
        if Instant::now() >= busy_deadline {
            panic!("S8: the busy seat never left idle|done within 60s of sleep");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let marker = format!("matrix-s8-{}", std::process::id());
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "send",
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
            "--to",
            busy,
            "--subject",
            &marker,
            "--body",
            &marker,
        ]),
        "flywheel mail send to busy seat",
    );
    let start = journal_lines_checked(&world.busy_journal, busy).len();
    std::thread::sleep(RING_MARGIN);
    let held = slice_rings_for_pin(
        &journal_lines_checked(&world.busy_journal, busy),
        start,
        busy,
        None,
    );
    assert!(
        held.is_empty(),
        "S8: the wake to a busy seat must be held: {held:?}"
    );
    assert_eq!(
        wait_pane_status(env, &world.busy_block, Duration::from_secs(240)),
        "idle",
        "S8: the busy seat must read idle after the sleep ends"
    );
    let rings = wait_new_rings(&world.busy_journal, busy, start, Duration::from_secs(120));
    assert_eq!(
        rings.len(),
        1,
        "S8: the held wake must ring exactly once on idle: {rings:?}"
    );
    assert_still(1, &world.busy_journal, busy, start, "S8");
}

// ---------------------------------------------------------------------------
// S10: a second add mints a fresh pin; a crew arrive keeps the alias.
// ---------------------------------------------------------------------------

/// Non-failing alias read for diagnostics (None when unset/unparseable).
fn toron_alias_quiet(env: &MatrixEnv, project: &str) -> Option<String> {
    let out = Command::new(&env.toron_bin)
        .args(["contact", "captain", "--project", project, "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    if let Some(pin) = doc.as_str() {
        return Some(pin.to_string());
    }
    doc.get("captain")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn captain_alias(env: &MatrixEnv) -> String {
    let out = Command::new(&env.toron_bin)
        .args(["contact", "captain", "--project", &env.project, "--json"])
        .output()
        .expect("toron contact captain");
    let text = output_text(&out);
    assert!(out.status.success(), "toron contact captain failed: {text}");
    let doc: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or(serde_json::Value::Null);
    if let Some(pin) = doc.as_str() {
        return pin.to_string();
    }
    for key in ["captain", "pin", "alias"] {
        if let Some(pin) = doc.get(key).and_then(serde_json::Value::as_str) {
            return pin.to_string();
        }
    }
    panic!("S10: cannot read the captain alias from: {text}");
}

/// The alias is load-bearing: swarm status filters the captain pin and crew
/// done wakes whoever holds it. Verify it names the shell captain; repair
/// it through the same fold arrive uses when something else took it.
/// Registration is guaranteed at mint time (ensure_fresh_pin), so a contact
/// failure here is a real defect, not a missing identity.
fn enforce_captain_alias(env: &MatrixEnv, pin: &str) {
    if toron_alias_quiet(env, &env.project).as_deref() == Some(pin) {
        return;
    }
    run_ok(
        Command::new(&env.toron_bin).args([
            "contact",
            "captain",
            "--project",
            &env.project,
            "--pin",
            pin,
        ]),
        "toron contact captain resets the alias",
    );
    assert_eq!(
        toron_alias_quiet(env, &env.project).as_deref(),
        Some(pin),
        "the captain alias will not stick to {pin}"
    );
}

fn s10_add_mints_fresh_pin_and_arrive_keeps_alias(world: &MatrixWorld) {
    let env = &world.env;
    let capt = world.capt_pin.as_str();
    let model = live_model();
    let before: std::collections::BTreeSet<String> = swarm_seats(env)
        .iter()
        .filter_map(|s| s.get("pin").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .collect();
    assert_eq!(
        captain_alias(env),
        capt,
        "S10: the captain alias must name the shell captain before add"
    );
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "add",
            "--kind",
            "opencode=1",
            &env.project,
            "--model",
            model.as_str(),
        ]),
        "flywheel add a third crew seat",
    );
    let deadline = Instant::now() + SEAT_SETTLE;
    let fresh = loop {
        let after: std::collections::BTreeSet<String> = swarm_seats(env)
            .iter()
            .filter_map(|s| s.get("pin").and_then(serde_json::Value::as_str))
            .map(str::to_string)
            .collect();
        if let Some(pin) = after.difference(&before).next() {
            break pin.clone();
        }
        if Instant::now() >= deadline {
            panic!("S10: flywheel add minted no fresh pin within {SEAT_SETTLE:?}");
        }
        std::thread::sleep(Duration::from_secs(10));
    };
    assert_ne!(fresh, world.crew_a_pin, "S10: the added pin must be fresh");
    assert_ne!(fresh, world.crew_b_pin, "S10: the added pin must be fresh");

    let alias_before = captain_alias(env);
    assert_eq!(
        alias_before, capt,
        "S10: the captain alias must name the shell captain before arrive"
    );
    let crew_b_block = swarm_seats(env)
        .into_iter()
        .find_map(|s| {
            (s.get("pin").and_then(serde_json::Value::as_str) == Some(world.crew_b_pin.as_str()))
                .then(|| seat_pin_pane(&s).1)
        })
        .expect("S10: crew B pane for the arrive");
    run_ok(
        Command::new(&env.flywheel_bin)
            .args([
                "arrive",
                &env.project,
                "--as",
                &world.crew_b_pin,
                "--skip-preflight",
            ])
            .env("REX_BLOCK", &crew_b_block)
            .env("AGENT_NAME", &world.crew_b_pin),
        "flywheel arrive as the crew pin",
    );
    assert_eq!(
        captain_alias(env),
        capt,
        "S10: a crew arrive must leave the captain alias unchanged"
    );
}

// ---------------------------------------------------------------------------
// S3: crew-to-crew mail lands through the recipient plugin with no ring,
// then rings through the doorbell once the plugin client is killed.
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Deserialize)]
struct MatrixHarnessRow {
    canonical: String,
    #[serde(default)]
    events_client_mode: String,
    plugin_kind: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct MatrixDeliveryReceipt {
    pid: Option<u64>,
    cursor: Option<String>,
}

/// bd-llwf3: the gate (`scripts/e2e-live.sh --five`) sets this to `1`.
/// Under it a skipped check fails the gate instead of passing silently;
/// outside it the loud skip stays.
fn live_require_all_value(value: Option<&str>) -> bool {
    value == Some("1")
}

fn live_require_all() -> bool {
    live_require_all_value(std::env::var("FLYWHEEL_LIVE_REQUIRE_ALL").ok().as_deref())
}

fn skip_decision(reason: &str, require_all: bool) {
    if require_all {
        panic!("{reason}");
    }
    eprintln!("skipped: {reason}");
}

fn skip_or_fail(reason: &str) {
    skip_decision(reason, live_require_all());
}

fn opencode_plugin_kind(env: &MatrixEnv) -> Option<String> {
    let out = Command::new(&env.flywheel_bin)
        .args(["__events-harness-specs", "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    doc.get("harnesses")?
        .as_array()?
        .iter()
        .filter_map(|row| serde_json::from_value::<MatrixHarnessRow>(row.clone()).ok())
        .find(|row| row.canonical == "opencode" && row.events_client_mode == "plugin")
        .and_then(|row| row.plugin_kind)
}

/// A load-marker pid is a live plugin host only while the OS still has
/// the process. `kill -0` never signals; it only asks. A dead pid with a
/// live ppid used to pass as "the launcher may still restart it", but a
/// rex pane shell is not a launcher, so a dead seat passed every check on
/// disk state (bd-0jaqn: S15's kill left crew_b dead and S17 waited on a
/// stale receipt). Callers keep waiting for a live host instead.
fn pid_alive(pid: u64) -> bool {
    // A pid is a positive pid_t. procps `kill` reads 4294967295 as -1, and
    // `kill -0 -1` asks about every process, so an out-of-range pid would
    // read as alive on Linux.
    if pid == 0 || pid > i32::MAX as u64 {
        return false;
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn wait_plugin_connected(env: &MatrixEnv, plugin_kind: &str, seat_dir: &Path, pin: &str) {
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut last_pid: Option<u64> = None;
    loop {
        let out = Command::new(&env.flywheel_bin)
            .args([
                "__events-verify-delivery",
                "--plugin",
                plugin_kind,
                "--seat-dir",
            ])
            .arg(seat_dir)
            .output()
            .expect("run __events-verify-delivery for readiness");
        if out.status.success() {
            if let Ok(receipt) = serde_json::from_slice::<MatrixDeliveryReceipt>(&out.stdout)
                && receipt.pid.is_some_and(pid_alive)
            {
                return;
            }
            last_pid = serde_json::from_slice::<MatrixDeliveryReceipt>(&out.stdout)
                .ok()
                .and_then(|receipt| receipt.pid);
        }
        if Instant::now() >= deadline {
            panic!(
                "S3: seat {pin} never connected a LIVE {plugin_kind} plugin (last marker pid {last_pid:?} dead or absent)"
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn wait_positive_delivery(
    env: &MatrixEnv,
    plugin_kind: &str,
    seat_dir: &Path,
) -> MatrixDeliveryReceipt {
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut last_pid: Option<u64> = None;
    loop {
        let out = Command::new(&env.flywheel_bin)
            .args([
                "__events-verify-delivery",
                "--plugin",
                plugin_kind,
                "--seat-dir",
            ])
            .arg(seat_dir)
            .arg("--require-cursor")
            .output()
            .expect("run __events-verify-delivery");
        if out.status.success()
            && let Ok(receipt) = serde_json::from_slice::<MatrixDeliveryReceipt>(&out.stdout)
        {
            if receipt.pid.is_some_and(pid_alive) {
                return receipt;
            }
            last_pid = receipt.pid;
        }
        if Instant::now() >= deadline {
            panic!(
                "S3: never recorded positive delivery from a LIVE {plugin_kind} client in {} (last marker pid {last_pid:?} dead or absent)",
                seat_dir.display(),
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// State the S3 delivery half hands to its kill leg.
struct S3Delivery {
    start: usize,
    marker: String,
    pid: Option<u64>,
}

/// S3 delivery half: crew-to-crew mail lands through the plugin, and the
/// doorbell stays silent while the plugin delivers. `None` = the fleet has no
/// plugin (loud skip). The kill leg needs this delivery.
fn s3_crew_to_crew_mail(world: &MatrixWorld) -> Option<S3Delivery> {
    let env = &world.env;
    let Some(plugin_kind) = opencode_plugin_kind(env) else {
        skip_or_fail("S3 skipped: opencode is not plugin-switched in this fleet");
        return None;
    };
    let seat_dir = env
        .state_dir
        .join("mcp-events")
        .join(sanitize_seg(&env.project))
        .join(sanitize_seg(&world.crew_b_pin));
    wait_plugin_connected(env, &plugin_kind, &seat_dir, &world.crew_b_pin);

    let marker = format!("matrix-s3-{}", std::process::id());
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "send",
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
            "--to",
            &world.crew_b_pin,
            "--subject",
            &marker,
            "--body",
            &marker,
        ]),
        "flywheel mail send crew A -> crew B",
    );
    let receipt = wait_positive_delivery(env, &plugin_kind, &seat_dir);
    assert!(
        receipt.cursor.is_some(),
        "S3: missing cursor in the positive delivery receipt"
    );
    let start = journal_lines_checked(&world.crew_b_journal, &world.crew_b_pin).len();
    std::thread::sleep(Duration::from_micros(EVENTS_ACK_BOUND_US) + SWEEP_MARGIN);
    let early = slice_rings_for_pin(
        &journal_lines_checked(&world.crew_b_journal, &world.crew_b_pin),
        start,
        &world.crew_b_pin,
        None,
    );
    assert!(
        early.is_empty(),
        "S3: the doorbell must stay silent while the plugin delivers: {early:?}"
    );

    Some(S3Delivery {
        start,
        marker,
        pid: receipt.pid.filter(|&p| p > 0),
    })
}

/// Every pid that can deliver for this seat (bd-leli6): the delivery
/// receipt pid (the plugin host at receipt time), the load marker's pid
/// (the opencode server that runs the plugin now), and the marker's ppid
/// (the TUI, parent of the server in its OWN process group). Live layout
/// on this host: `opencode --standalone` (TUI) -> child `opencode serve
/// --stdio` in a separate process group; the marker is written by the
/// server (`pid`, `ppid` fields). Stopping only the receipt pid left a
/// delivered mail2 in the log (gate c9b42514, S3-kill): the pause set
/// above covers a stale receipt, a restarted server, and the TUI side.
fn delivery_pids(receipt_pid: u64, marker_json: &str) -> Vec<u64> {
    let mut pids: Vec<u64> = Vec::new();
    let mut push = |p: u64| {
        if p > 0 && !pids.contains(&p) {
            pids.push(p);
        }
    };
    push(receipt_pid);
    if let Ok(marker) = serde_json::from_str::<serde_json::Value>(marker_json) {
        for key in ["pid", "ppid"] {
            if let Some(p) = marker.get(key).and_then(serde_json::Value::as_u64) {
                push(p);
            }
        }
    }
    pids
}

/// Resume paused delivery processes on every exit path, including a panic.
struct Paused(Vec<u64>);

impl Drop for Paused {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = Command::new("kill")
                .args(["-CONT", &pid.to_string()])
                .status();
        }
    }
}

/// S3 kill leg: pause the plugin client, mail again, and the doorbell fallback
/// rings exactly once. Needs the delivery above; the collector blocks it when
/// that failed.
fn s3_kill_leg(world: &MatrixWorld, delivery: Option<&S3Delivery>) {
    let env = &world.env;
    let Some(delivery) = delivery else {
        return;
    };
    let Some(pid) = delivery.pid else {
        skip_or_fail("S3 kill leg skipped: delivery receipt carries no client pid");
        return;
    };
    let start = delivery.start;
    // Pause the seat instead of killing it: SIGKILL takes the pane and the
    // fallback has nothing to ring. A stopped seat cannot deliver the
    // mail; its pane stays live for the doorbell to ring. The guard
    // resumes it on every exit path. Stop EVERY pid that can deliver
    // (bd-leli6): the receipt pid alone did not stop delivery — the
    // plugin host is the opencode server child in its own process group,
    // with the TUI as its parent, and the receipt can be stale.
    let seat_dir = env
        .state_dir
        .join("mcp-events")
        .join(sanitize_seg(&env.project))
        .join(sanitize_seg(&world.crew_b_pin));
    let marker_json =
        std::fs::read_to_string(seat_dir.join("state/load-marker.json")).unwrap_or_default();
    let pids = delivery_pids(pid, &marker_json);
    assert!(!pids.is_empty(), "S3: no delivery pids to pause");
    for p in &pids {
        let status = Command::new("kill")
            .args(["-STOP", &p.to_string()])
            .status()
            .expect("pause the plugin client");
        assert!(status.success(), "S3: kill -STOP {p} failed");
    }
    let _paused = Paused(pids.clone());

    let marker2 = format!("{}-2", delivery.marker);
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "send",
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
            "--to",
            &world.crew_b_pin,
            "--subject",
            &marker2,
            "--body",
            &marker2,
        ]),
        "flywheel mail send crew A -> crew B after pause",
    );
    // bd-leli6: prove the pause bit before judging the doorbell. If the
    // plugin still delivered mail2, the leg's premise is broken, not the
    // doorbell (which rightly stays silent for a delivered mail).
    let log = crew_delivery_log(env, &world.crew_b_pin);
    let grace = Instant::now() + Duration::from_secs(15);
    let mut mail2_id: Option<String> = None;
    loop {
        if mail2_id.is_none() {
            mail2_id = mail_event_id(env, &world.crew_b_pin, &marker2);
        }
        if let Some(id) = &mail2_id
            && read_event_ids(&log).iter().any(|seen| seen == id)
        {
            panic!(
                "S3: pause did not stop delivery: mail2 {id} is in the delivery log despite STOP {pids:?}"
            );
        }
        if Instant::now() >= grace {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(
        mail2_id.is_some(),
        "S3: mail2 id never appeared in the inbox after send"
    );

    let deadline = Instant::now() + Duration::from_micros(EVENTS_ACK_BOUND_US) + SWEEP_MARGIN;
    loop {
        let rings = slice_rings_for_pin(
            &journal_lines_checked(&world.crew_b_journal, &world.crew_b_pin),
            start,
            &world.crew_b_pin,
            None,
        );
        if !rings.is_empty() {
            assert_eq!(
                rings.len(),
                1,
                "S3: the fallback must ring exactly once: {rings:?}"
            );
            assert_still(1, &world.crew_b_journal, &world.crew_b_pin, start, "S3");
            return;
        }
        if Instant::now() >= deadline {
            panic!("S3: the doorbell never rang the fallback ring within ack bound + sweep");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

// ---------------------------------------------------------------------------
// S9: mail rings have mail behind them; read/ack receipts ring nobody.
// (Channel rings ride channel posts by design; S4 audits those.)
// ---------------------------------------------------------------------------

fn s9_rings_have_mail_and_receipts_silent(world: &MatrixWorld) {
    let env = &world.env;
    let capt = world.capt_pin.as_str();
    let busy = world.busy_pin.as_str();
    // The S8 mail subject is ours, so the match is exact: the held ring
    // below rode on this mail. (Done mails ride the S2 rings; their
    // subjects belong to the dispatch path, so here we pin the inbox
    // non-empty rather than guessing them.)
    let s8_marker = format!("matrix-s8-{}", std::process::id());
    assert!(
        mail_event_id(env, busy, &s8_marker).is_some(),
        "S9: the S8 mail is missing behind its ring"
    );
    let out = run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "inbox",
            "--project",
            &env.project,
            "--as",
            capt,
            "--json",
        ]),
        "flywheel mail inbox for the captain",
    );
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&out).expect("parse captain inbox JSON");
    assert!(
        !rows.is_empty(),
        "S9: the captain inbox is empty, yet S2 rang twice"
    );
    let marker = format!("matrix-s9-{}", std::process::id());
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "send",
            "--project",
            &env.project,
            "--as",
            &world.crew_b_pin,
            "--to",
            &world.crew_a_pin,
            "--subject",
            &marker,
            "--body",
            &marker,
        ]),
        "flywheel mail send for the read-receipt leg",
    );
    assert!(
        mail_event_id(env, &world.crew_a_pin, &marker).is_some(),
        "S9: the receipt-test mail never landed"
    );
    run_ok(
        Command::new(&env.toron_bin).args([
            "next",
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
        ]),
        "toron next reads the mail",
    );
    let start = journal_lines_checked(&world.crew_a_journal, &world.crew_a_pin).len();
    std::thread::sleep(Duration::from_micros(EVENTS_ACK_BOUND_US) + SWEEP_MARGIN);
    let rings = slice_rings_for_pin(
        &journal_lines_checked(&world.crew_a_journal, &world.crew_a_pin),
        start,
        &world.crew_a_pin,
        None,
    );
    assert!(
        rings.is_empty(),
        "S9: a read receipt must ring nobody: {rings:?}"
    );
}

// ---------------------------------------------------------------------------
// S15: a self-pull is never redelivered as a new plugin event after a
// client restart (bd-v2csf). The recipient consumes the mail with
// `toron next`, the plugin client is killed, and the delivery log must
// show zero repeats after the restart.
// ---------------------------------------------------------------------------

/// Delivery-log event ids for one seat (MCP_EVENTS_DELIVERY_LOG JSONL,
// written because provision exports FLYWHEEL_TEST_DELIVERY_LOG_DIR).
fn read_event_ids(path: &Path) -> Vec<String> {
    read_delivery_rows(path)
        .into_iter()
        .map(|row| row.event_id)
        .collect()
}

/// One test delivery-log row: the observation id the seat recorded plus
/// the cursor it carried (None when the source gave none). Rows without
/// an id read as absent, never as delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeliveryRow {
    event_id: String,
    cursor: Option<String>,
}

fn read_delivery_rows(path: &Path) -> Vec<DeliveryRow> {
    journal_lines(path)
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|doc| {
            let event_id = doc
                .get("event_id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)?;
            let cursor = doc
                .get("cursor")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            Some(DeliveryRow { event_id, cursor })
        })
        .collect()
}

/// Pure S17 verdict over the rows appended after `before`, read twice with
/// a settle between: no new row means the reloaded watcher delivered
/// nothing; the same event id twice means a repeat; growth between the two
/// reads means a late repeat. A same-burst pair (toron bd-crt8o dup-feed)
/// passes with a note: per-mail identity needs a mail id in the rows, which
/// only toron bd-crt8o (or an adapter mid field) can provide.
#[derive(Debug, Clone, PartialEq, Eq)]
enum S17Verdict {
    NotDelivered { before: usize, after: usize },
    Repeated { detail: String },
    Delivered { rows: Vec<DeliveryRow> },
}

fn s17_verdict(before: usize, settled: &[DeliveryRow], again: &[DeliveryRow]) -> S17Verdict {
    let new_settled: Vec<&DeliveryRow> = settled.iter().skip(before).collect();
    if new_settled.is_empty() {
        return S17Verdict::NotDelivered {
            before,
            after: settled.len(),
        };
    }
    let mut seen = std::collections::BTreeSet::new();
    for row in &new_settled {
        if !seen.insert(row.event_id.as_str()) {
            return S17Verdict::Repeated {
                detail: format!("event {} delivered twice in one burst", row.event_id),
            };
        }
    }
    let settled_ids: std::collections::BTreeSet<&str> = new_settled
        .iter()
        .map(|row| row.event_id.as_str())
        .collect();
    let extra: Vec<&str> = again
        .iter()
        .skip(before)
        .map(|row| row.event_id.as_str())
        .filter(|id| !settled_ids.contains(id))
        .collect();
    if !extra.is_empty() {
        return S17Verdict::Repeated {
            detail: format!("late repeat after settling: {}", extra.join(",")),
        };
    }
    S17Verdict::Delivered {
        rows: new_settled.into_iter().cloned().collect(),
    }
}

/// Wait until the seat's delivery log grows past `before` rows (this
/// mail's own delivery landing after the send), or panic naming it not
/// delivered. A bare positive receipt cannot do this: it matches any
/// older delivery (bd-0jaqn: it matched an S15 receipt while the S17
/// mail never arrived).
fn wait_delivery_growth(
    log: &Path,
    before: usize,
    timeout: Duration,
    label: &str,
) -> Vec<DeliveryRow> {
    let deadline = Instant::now() + timeout;
    loop {
        let rows = read_delivery_rows(log);
        if rows.len() > before {
            return rows;
        }
        if Instant::now() >= deadline {
            panic!(
                "{label}: the reloaded watcher recorded no new delivery within {timeout:?} (not delivered: before={before} rows, still {after})",
                after = rows.len(),
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn crew_plugin_seat_dir(env: &MatrixEnv, pin: &str) -> PathBuf {
    env.state_dir
        .join("mcp-events")
        .join(sanitize_seg(&env.project))
        .join(sanitize_seg(pin))
}

fn crew_delivery_log(env: &MatrixEnv, pin: &str) -> PathBuf {
    env.state_dir.join("delivery-logs").join(format!(
        "{}-{}.jsonl",
        sanitize_seg(&env.project),
        sanitize_seg(pin)
    ))
}

/// True once the pin's pull cursor covers the event (`toron next`
/// consumed it; `toron inbox cursor --json` carries `cursor_ids`).
/// (rex session label, block) holding this pin's pane, via robot-status.
fn seat_session_block(env: &MatrixEnv, pin: &str) -> Option<(String, String)> {
    let out = Command::new(&env.flywheel_bin)
        .arg("--robot-status")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    find_seat_pane(&String::from_utf8_lossy(&out.stdout), pin)
}

/// Pure: session label + block for the agent named `pin` in robot-status
/// JSON (workspaces carry the label, their agents the pane).
fn find_seat_pane(robot_status: &str, pin: &str) -> Option<(String, String)> {
    let doc: serde_json::Value = serde_json::from_str(robot_status).ok()?;
    let workspaces = doc.get("workspaces")?.as_array()?;
    for workspace in workspaces {
        let Some(agents) = workspace.get("agents").and_then(|a| a.as_array()) else {
            continue;
        };
        for agent in agents {
            if agent.get("name").and_then(|n| n.as_str()) != Some(pin) {
                continue;
            }
            let (Some(label), Some(pane)) = (
                workspace.get("label").and_then(|l| l.as_str()),
                agent.get("pane_id").and_then(|p| p.as_str()),
            ) else {
                continue;
            };
            return Some((label.to_string(), pane.to_string()));
        }
    }
    None
}

/// Bring a kill -KILLed opencode seat back through the product path:
/// `flywheel crew control <project> <pin> relaunch` runs outside the seat
/// pane, so it works when the stale harness TUI still owns the seat's
/// foreground (typing `seat resume` into that TUI box would never execute:
/// the relaunch door exits the TUI with its own quit key first, then runs
/// the recorded session launch in the same pane). Panics with the exact
/// error (including the pane screen tail) when relaunch cannot do it.
fn seat_resume_after_kill(
    env: &MatrixEnv,
    plugin_kind: &str,
    seat_dir: &Path,
    pin: &str,
    killed_pid: u64,
) {
    let out = Command::new(&env.flywheel_bin)
        .args(["crew", "control", &env.project, pin, "relaunch"])
        .output()
        .unwrap_or_else(|e| panic!("S15: crew control relaunch for {pin} failed to run: {e}"));
    // Always log what the relaunch door said: gate 38 exited 0 while typing
    // nothing (quit banner up, shell not back), and the log then showed
    // neither its reasoning nor its exit code.
    println!(
        "S15: crew control relaunch for {pin} exited {}{}--- stdout ---\n{}--- stderr ---\n{}",
        out.status,
        if out.status.success() {
            " "
        } else {
            " (FAILED) "
        },
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    if !out.status.success() {
        panic!("S15: crew control relaunch cannot do it on rex for {pin} (relaunch output above).");
    }
    if wait_fresh_plugin(
        env,
        plugin_kind,
        seat_dir,
        killed_pid,
        Duration::from_secs(180),
    ) {
        return;
    }
    let full = seat_session_block(env, pin)
        .map(|(session, block)| pane_screen(&session, &block))
        .unwrap_or_else(|| "(no pane in robot-status for this pin)".to_string());
    let tail: Vec<&str> = full.lines().rev().take(15).collect();
    panic!(
        "S15: crew control relaunch for {pin} produced no live plugin (pane screen tail:\n{}\n--- full seat scrollback (the resumed harness's own error, if any, prints above its quit banner) ---\n{})",
        tail.into_iter().rev().collect::<Vec<_>>().join("\n"),
        full,
    );
}

/// True once verify-delivery reports a pid that is neither the killed one
/// nor dead: the resumed seat's plugin host is alive and delivering.
fn wait_fresh_plugin(
    env: &MatrixEnv,
    plugin_kind: &str,
    seat_dir: &Path,
    killed_pid: u64,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let out = Command::new(&env.flywheel_bin)
            .args([
                "__events-verify-delivery",
                "--plugin",
                plugin_kind,
                "--seat-dir",
            ])
            .arg(seat_dir)
            .arg("--require-cursor")
            .output();
        if let Ok(out) = out
            && out.status.success()
            && let Ok(receipt) = serde_json::from_slice::<MatrixDeliveryReceipt>(&out.stdout)
            && receipt.pid.is_some_and(|p| p != killed_pid && pid_alive(p))
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn cursor_covers(env: &MatrixEnv, pin: &str, event_id: &str) -> bool {
    let out = Command::new(&env.toron_bin)
        .args([
            "inbox",
            "cursor",
            "--project",
            &env.project,
            "--as",
            pin,
            "--json",
        ])
        .output();
    let Ok(out) = out else { return false };
    if !out.status.success() {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&out.stdout))
        .ok()
        .and_then(|doc| doc.get("cursor_ids").cloned())
        .and_then(|ids| ids.as_array().cloned())
        .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(event_id)))
}

fn s15_self_pull_never_redelivered(world: &MatrixWorld) {
    let env = &world.env;
    let Some(plugin_kind) = opencode_plugin_kind(env) else {
        skip_or_fail("S15 skipped: opencode is not plugin-switched in this fleet");
        return;
    };
    let seat_dir = crew_plugin_seat_dir(env, &world.crew_b_pin);
    wait_plugin_connected(env, &plugin_kind, &seat_dir, &world.crew_b_pin);
    let log = crew_delivery_log(env, &world.crew_b_pin);

    let marker = format!("matrix-s15-{}", std::process::id());
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "send",
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
            "--to",
            &world.crew_b_pin,
            "--subject",
            &marker,
            "--body",
            &marker,
        ]),
        "flywheel mail send for the self-pull leg",
    );
    let receipt = wait_positive_delivery(env, &plugin_kind, &seat_dir);
    assert!(
        receipt.cursor.is_some(),
        "S15: missing cursor in the positive delivery receipt"
    );
    let pre_kill = read_event_ids(&log).len();
    assert!(
        pre_kill > 0,
        "S15: no delivery rows before the kill, so a repeat after restart would be vacuous"
    );

    let event_id = mail_event_id(env, &world.crew_b_pin, &marker)
        .expect("S15: the s15 mail never landed in the recipient inbox");
    run_ok(
        Command::new(&env.toron_bin).args([
            "next",
            "--project",
            &env.project,
            "--as",
            &world.crew_b_pin,
        ]),
        "toron next self-pulls the mail",
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if cursor_covers(env, &world.crew_b_pin, &event_id) {
            break;
        }
        if Instant::now() >= deadline {
            panic!("S15: the pull cursor never covered the self-pulled mail");
        }
        std::thread::sleep(Duration::from_secs(1));
    }

    let Some(pid) = receipt.pid.filter(|&p| p > 0) else {
        skip_or_fail("S15 kill leg skipped: delivery receipt carries no client pid");
        return;
    };
    let status = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .expect("kill the plugin client");
    assert!(status.success(), "S15: kill -KILL {pid} failed");

    // The kill destroyed the in-process seat server with the plugin: bring
    // the seat back through the product path so the restart below tests a
    // genuine reload + session re-adopt (bd-0jaqn), instead of passing on
    // the dead seat's disk state.
    seat_resume_after_kill(env, &plugin_kind, &seat_dir, &world.crew_b_pin, pid);
    let restarted = wait_positive_delivery(env, &plugin_kind, &seat_dir);
    assert!(
        restarted.pid.is_some_and(|p| p != pid),
        "S15: the restart must run under a fresh plugin pid, not the killed one"
    );
    let delivered = read_event_ids(&log);
    let replay_raw = run_ok(
        Command::new(&env.flywheel_bin)
            .args([
                "__events-verify-delivery",
                "--plugin",
                &plugin_kind,
                "--seat-dir",
            ])
            .arg(&seat_dir)
            .args([
                "--expected",
                &delivered.join(","),
                "--pre-kill",
                &delivered
                    .iter()
                    .take(pre_kill)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(","),
                "--delivery-log",
            ])
            .arg(&log),
        "verify zero repeats after client restart",
    );
    let replay: serde_json::Value =
        serde_json::from_slice(&replay_raw).expect("replay receipt JSON");
    let repeats = replay["repeats"].as_u64().expect("repeats in receipt");
    assert_eq!(
        repeats, 0,
        "S15: the self-pull redelivered after restart ({repeats}): {replay}"
    );
    // A restart replay can land after the check above: the log must stay
    // put, or S17's `before` would inherit someone else's mail.
    std::thread::sleep(Duration::from_secs(30));
    let settled = read_event_ids(&log);
    assert_eq!(
        settled, delivered,
        "S15: a restart replay redelivered after the check: {settled:?} vs {delivered:?}"
    );
}

// ---------------------------------------------------------------------------
// S16: an urgent mail preempts a held wake on a busy pane (bd-v2csf). The
// fold's busy inject gate lets urgent through while a normal wake stays
// held; on idle the held normal wake arrives exactly once.
// ---------------------------------------------------------------------------

fn s16_urgent_preempts_held_wake(world: &MatrixWorld) {
    let env = &world.env;
    let busy = world.busy_pin.as_str();
    pane_busy_sleep(&world.busy_session, &world.busy_block, 300);
    let busy_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let busy_status =
            pane_status(env, &world.busy_block).unwrap_or_else(|| "unknown".to_string());
        if busy_status != "idle" && busy_status != "done" {
            break;
        }
        if Instant::now() >= busy_deadline {
            panic!("S16: the busy seat never left idle|done after sleep started");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let marker = format!("matrix-s16-{}", std::process::id());
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "send",
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
            "--to",
            busy,
            "--subject",
            &marker,
            "--body",
            &marker,
        ]),
        "flywheel mail send normal to busy seat",
    );
    let start = journal_lines_checked(&world.busy_journal, busy).len();
    std::thread::sleep(RING_MARGIN);
    let held = slice_rings_for_pin(
        &journal_lines_checked(&world.busy_journal, busy),
        start,
        busy,
        None,
    );
    assert!(
        held.is_empty(),
        "S16: the normal wake to a busy seat must be held: {held:?}"
    );
    let urgent_marker = format!("{marker}-urgent");
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "send",
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
            "--to",
            busy,
            "--subject",
            &urgent_marker,
            "--body",
            &urgent_marker,
            "--importance",
            "urgent",
        ]),
        "flywheel mail send urgent to busy seat",
    );
    let rings = wait_new_rings(
        &world.busy_journal,
        busy,
        start,
        Duration::from_micros(EVENTS_ACK_BOUND_US) + SWEEP_MARGIN,
    );
    assert_eq!(
        rings.len(),
        1,
        "S16: the urgent wake must preempt the held normal wake: {rings:?}"
    );
    assert_eq!(
        wait_pane_status(env, &world.busy_block, Duration::from_secs(300)),
        "idle",
        "S16: the busy seat must read idle after the sleep ends"
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let rings = slice_rings_for_pin(
            &journal_lines_checked(&world.busy_journal, busy),
            start,
            busy,
            None,
        );
        if rings.len() >= 2 {
            break;
        }
        if Instant::now() >= deadline {
            panic!("S16: the held normal wake never arrived after idle: {rings:?}");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    assert_still(2, &world.busy_journal, busy, start, "S16");
}

// ---------------------------------------------------------------------------
// S17: a same-project plugin reload re-adopts the bound session (bd-v2csf).
// After the S15 restart the reloaded watcher must resume delivery under
// its stored session binding instead of failing reconcile, so one more
// addressed mail delivers with a cursor and no repeat.
// ---------------------------------------------------------------------------

fn s17_reload_reads_bound_session(world: &MatrixWorld) {
    let env = &world.env;
    let Some(plugin_kind) = opencode_plugin_kind(env) else {
        skip_or_fail("S17 skipped: opencode is not plugin-switched in this fleet");
        return;
    };
    let seat_dir = crew_plugin_seat_dir(env, &world.crew_b_pin);
    wait_plugin_connected(env, &plugin_kind, &seat_dir, &world.crew_b_pin);
    let log = crew_delivery_log(env, &world.crew_b_pin);
    let before = read_delivery_rows(&log).len();
    assert!(
        before > 0,
        "S17: no delivery rows yet, so resumed delivery after reload would be vacuous (S15 must run first)"
    );

    let marker = format!("matrix-s17-{}", std::process::id());
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "mail",
            "send",
            "--project",
            &env.project,
            "--as",
            &world.crew_a_pin,
            "--to",
            &world.crew_b_pin,
            "--subject",
            &marker,
            "--body",
            &marker,
        ]),
        "flywheel mail send after the reload",
    );
    // The marker mail must reach the inbox first: a missing inbox row is
    // a send-side loss, not a watcher miss.
    let inbox_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if mail_event_id(env, &world.crew_b_pin, &marker).is_some() {
            break;
        }
        if Instant::now() >= inbox_deadline {
            panic!(
                "S17: the s17 mail {marker} never reached the recipient inbox (not delivered: send-side loss?)"
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    // Wait for THIS mail's delivery (log growth past `before`), not for
    // any positive receipt: the old wait matched an S15 receipt while the
    // S17 mail never arrived (bd-0jaqn).
    let _growth = wait_delivery_growth(&log, before, Duration::from_secs(90), "S17");
    // Settle twice: the dup-feed lands its burst within milliseconds, but a
    // real repeat lands later. Growth between the reads is the repeat.
    std::thread::sleep(Duration::from_secs(30));
    let settled = read_delivery_rows(&log);
    std::thread::sleep(Duration::from_secs(30));
    let again = read_delivery_rows(&log);
    match s17_verdict(before, &settled, &again) {
        S17Verdict::NotDelivered { before, after } => {
            panic!(
                "S17: the reloaded watcher recorded no new delivery (not delivered: before={before}, after={after})"
            );
        }
        S17Verdict::Repeated { detail } => {
            panic!("S17: the new mail was delivered twice ({detail}), want exactly once");
        }
        S17Verdict::Delivered { rows } => {
            for row in &rows {
                assert!(
                    row.cursor.as_deref().is_some_and(|c| !c.is_empty()),
                    "S17: the reloaded watcher delivered without a cursor (reconcile refused the bound session?): {row:?}"
                );
            }
            if rows.len() > 1 {
                eprintln!(
                    "S17 note: {} delivery rows for 1 mail (toron bd-crt8o dup-feed pending)",
                    rows.len()
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// S18: the arrive binding survives a re-spawn, and crew done still wakes
// the captain afterwards (bd-8hyom: spawn used to wipe arrive-bound rows).
// ---------------------------------------------------------------------------

fn s18_respawn_keeps_arrive_binding_and_crew_done_still_wakes(world: &MatrixWorld) {
    let env = &world.env;
    let capt = world.capt_pin.as_str();
    // A re-spawn into the live swarm joins instead of forking a second one
    // (bd-fw-stale-workspace-panes-hgp); the arrive-bound captain row must
    // survive the join.
    let model = live_model();
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "spawn",
            &env.project,
            "--kind",
            "opencode=1",
            "--model",
            model.as_str(),
            "--escape",
            "--yes",
            "--join",
        ]),
        "flywheel spawn --join a live swarm for S18",
    );
    // The join must not steal a binding: the captain's foreign-session pane
    // still carries the captain pin.
    let rename_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match robot_pane_name(env, &world.capt_block) {
            Some(name) => assert_eq!(
                name, capt,
                "S18: re-spawn stole the captain binding: pane {} now named {name}",
                world.capt_block
            ),
            None if Instant::now() >= rename_deadline => panic!(
                "S18: captain pane {} vanished from the plane after re-spawn",
                world.capt_block
            ),
            None => std::thread::sleep(Duration::from_secs(5)),
        }
        if robot_pane_name(env, &world.capt_block).as_deref() == Some(capt) {
            break;
        }
    }
    // Crew done must still reach the captain: no fallen-back mail line, and
    // the wake lands exactly once (journal ring) or types directly (screen).
    let marker = format!("matrix-s18-{}", std::process::id());
    let brief = crew_prompt_open(env, capt, &world.crew_a_pin, &marker, "S18");
    let screen_before = pane_screen(&world.capt_session, &world.capt_block);
    let start = journal_lines_checked(&world.capt_journal, capt).len();
    let done_out = crew_done_logged(env, &brief, &world.crew_a_pin, &format!("{marker} proof"));
    assert!(
        !done_out.contains("no live pane route"),
        "S18: crew done lost the captain route after re-spawn: {done_out}"
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    let rings = loop {
        let rings = slice_rings_for_pin(
            &journal_lines_checked(&world.capt_journal, capt),
            start,
            capt,
            None,
        );
        if !rings.is_empty() || Instant::now() >= deadline {
            break rings;
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    if rings.len() == 1 {
        assert_still(1, &world.capt_journal, capt, start, "S18");
        return;
    }
    assert!(
        rings.is_empty(),
        "S18: at most one ring for one wake: {rings:?}"
    );
    let screen_after = pane_screen(&world.capt_session, &world.capt_block);
    let before = screen_before.matches(&marker).count() + screen_before.matches("[wake]").count();
    let after = screen_after.matches(&marker).count() + screen_after.matches("[wake]").count();
    assert!(
        after > before,
        "S18: with no journal ring, the wake must have typed on the pane"
    );
}

// ---------------------------------------------------------------------------
// S19: send to a pin bound in another Rex session lands (bd-js04e: the
// resolver used to drop registry-registered foreign panes before matching).
// ---------------------------------------------------------------------------

fn s19_send_to_foreign_session_pin_lands(world: &MatrixWorld) {
    let env = &world.env;
    let capt = world.capt_pin.as_str();
    // Pre-fix this failed with "{pin} has no pane in this workspace".
    let marker = format!("matrix-s19-{}", std::process::id());
    let screen_before = pane_screen(&world.capt_session, &world.capt_block);
    let start = journal_lines_checked(&world.capt_journal, capt).len();
    run_ok(
        Command::new(&env.flywheel_bin).args([
            "send",
            &env.project,
            "--to",
            capt,
            &format!("{marker} route probe, no action needed"),
        ]),
        "flywheel send to the foreign-session captain",
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    let rings = loop {
        let rings = slice_rings_for_pin(
            &journal_lines_checked(&world.capt_journal, capt),
            start,
            capt,
            None,
        );
        if !rings.is_empty() || Instant::now() >= deadline {
            break rings;
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    if rings.len() == 1 {
        assert_still(1, &world.capt_journal, capt, start, "S19");
        return;
    }
    assert!(
        rings.is_empty(),
        "S19: at most one ring for one wake: {rings:?}"
    );
    let screen_after = pane_screen(&world.capt_session, &world.capt_block);
    let before = screen_before.matches(&marker).count() + screen_before.matches("[wake]").count();
    let after = screen_after.matches(&marker).count() + screen_after.matches("[wake]").count();
    assert!(
        after > before,
        "S19: with no journal ring, the send must have typed on the pane"
    );
}

// ---------------------------------------------------------------------------
// S20: after teardown and after flywheel kill, no dev.flywheel.doorbell unit
// for the test project is loaded or on disk (bd-sv1ti). Runs last: it tears
// the world down through the same path Drop uses (which reruns cleanly).
// ---------------------------------------------------------------------------

fn s20_teardown_removes_the_doorbell_unit(world: &MatrixWorld) {
    // Kill the swarm, then remove the per-project unit the same way
    // MatrixTeardown::drop does (Drop reruns the full teardown at test end;
    // retire/rex-kill ride along there). Mirrors Drop: keep in sync.
    run_ok(
        Command::new(&world.env.flywheel_bin).args([
            "kill",
            &world.env.project,
            "--force",
            "--force-working",
            "--reap-crews",
        ]),
        "flywheel kill for S20",
    );
    let label = supervisor_unit_name(&world.env.project);
    let agents = supervisor_agents_dir();
    let _ = remove_supervisor_unit(supervisor_ctl(), &label, agents.as_deref());
    assert!(
        !supervisor_unit_loaded(&label),
        "S20: supervisor unit {label} still loaded after teardown"
    );
    if let Some(dir) = supervisor_agents_dir() {
        let plist = supervisor_unit_file(&dir, &label);
        assert!(
            !plist.exists(),
            "S20: supervisor plist still on disk after teardown: {}",
            plist.display()
        );
    }
}

// ---------------------------------------------------------------------------
// The live leg: provision once, run S2, S4, S8, S16, S10, S15, S17, S3, then audit S9.
// (S15 and S3 both kill the plugin client, so they run late and S3 runs
// last before the audit: the fallback leg leaves the client dead. S9 audits
// every ring, so it runs last.)
// ---------------------------------------------------------------------------

/// One scenario's outcome in a collected matrix run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MatrixFailure {
    scenario: &'static str,
    message: String,
    /// The prerequisite that failed first; `None` for a fresh failure.
    blocked_by: Option<&'static str>,
}

impl MatrixFailure {
    fn describe(&self) -> String {
        match self.blocked_by {
            Some(dep) => format!("{}: blocked by {dep}", self.scenario),
            None => format!("{}: {}", self.scenario, self.message),
        }
    }
}

/// Runs every scenario even after one fails, so one gate reports all
/// failures. A scenario whose prerequisite is unavailable is recorded as
/// blocked, never as a fresh failure (and a blocked scenario blocks its own
/// dependents in turn).
#[derive(Default)]
struct MatrixCollector {
    failures: Vec<MatrixFailure>,
}

impl MatrixCollector {
    fn run(&mut self, scenario: &'static str, needs: &[&'static str], f: impl FnOnce()) {
        if let Some(dep) = needs.iter().find(|dep| self.unavailable(dep)) {
            self.failures.push(MatrixFailure {
                scenario,
                message: String::new(),
                blocked_by: Some(dep),
            });
            return;
        }
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            self.failures.push(MatrixFailure {
                scenario,
                message: panic_message(payload),
                blocked_by: None,
            });
        }
    }

    /// A scenario that failed or was itself blocked cannot carry a dependent.
    fn unavailable(&self, scenario: &str) -> bool {
        self.failures.iter().any(|f| f.scenario == scenario)
    }

    /// The one report the run ends on, or `None` when everything ran clean.
    fn report(&self) -> Option<String> {
        if self.failures.is_empty() {
            return None;
        }
        Some(
            self.failures
                .iter()
                .map(|f| format!("- {}", f.describe()))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    fn finish(self) {
        if let Some(report) = self.report() {
            panic!(
                "live comms matrix: {} scenario failure(s):\n{report}",
                self.failures.len()
            );
        }
    }
}

/// The message a caught panic carried, for the collected report.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_string();
    }
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    "non-string panic".to_string()
}

#[test]
#[ignore = "gated live: FLYWHEEL_LIVE_E2E=1, run only via scripts/e2e-live-five.sh"]
fn live_comms_matrix_s2_through_s10() {
    let Some(env) = matrix_env() else {
        eprintln!("live_comms_matrix skipped: set FLYWHEEL_LIVE_E2E=1 and FLYWHEEL_LIVE_PROJECT");
        return;
    };
    let world = provision(env);
    // Every scenario runs; the dependencies below say which ones a failure
    // makes moot. Keep this table next to the order it describes.
    let mut c = MatrixCollector::default();
    c.run("S2", &[], || s2_crew_done_wakes_captain_once(&world));
    c.run("S2b", &["S2"], || {
        s2_background_job_still_rings_once(&world)
    });
    c.run("S4", &[], || s4_mention_wakes_only_named(&world));
    c.run("S8", &[], || s8_busy_held_idle_rings_once(&world));
    c.run("S16", &["S8"], || s16_urgent_preempts_held_wake(&world));
    c.run("S10", &[], || {
        s10_add_mints_fresh_pin_and_arrive_keeps_alias(&world)
    });
    c.run("S15", &[], || s15_self_pull_never_redelivered(&world));
    c.run("S17", &["S15"], || s17_reload_reads_bound_session(&world));
    let mut s3: Option<S3Delivery> = None;
    c.run("S3", &[], || s3 = s3_crew_to_crew_mail(&world));
    c.run("S3-kill", &["S3"], || s3_kill_leg(&world, s3.as_ref()));
    c.run("S18", &["S10"], || {
        s18_respawn_keeps_arrive_binding_and_crew_done_still_wakes(&world)
    });
    c.run("S19", &["S18"], || {
        s19_send_to_foreign_session_pin_lands(&world)
    });
    c.run("S9", &["S2", "S8"], || {
        s9_rings_have_mail_and_receipts_silent(&world)
    });
    c.run("S20", &[], || {
        s20_teardown_removes_the_doorbell_unit(&world)
    });
    c.finish();
}

#[cfg(test)]
mod matrix_unit_tests {
    use super::{
        DeliveryRow, MatrixCollector, S17Verdict, find_journal_for_pin, find_seat_pane, live_model,
        live_require_all_value, own_spawn_rows, parse_brief_id, pid_alive, read_delivery_rows,
        remove_supervisor_unit, s17_verdict, seat_summaries, seats_all_idle, skip_decision,
        slice_rings_for_pin, supervisor_unit_file, supervisor_unit_name, swarm_rows,
        wait_delivery_growth,
    };
    use std::time::Duration;

    const RING_ROW: &str = r#"{"actions":[{"Audit":{"detail":{"id":"evt-1"},"kind":"deferred_ack_expired"}},{"Prompt":{"line":"[wake] hello","pin":"GrayBluff"}}],"executed":{"stage":"sweep"},"msg":{"rt_kind":"Sweep"}}"#;
    const OTHER_ROW: &str = r#"{"actions":[{"Prompt":{"line":"[wake] hello","pin":"OtherPin"}}],"executed":{"stage":"sweep"},"msg":{"rt_kind":"Sweep"}}"#;

    /// bd-leli6: the pause set is receipt pid + marker pid (the opencode
    /// server that runs the plugin) + marker ppid (the TUI, its own
    /// process group). Stopping only the receipt pid left delivery alive.
    #[test]
    fn delivery_pids_cover_receipt_marker_and_parent() {
        let marker = r#"{"pid":38957,"ppid":38954}"#;
        assert_eq!(super::delivery_pids(38957, marker), vec![38957, 38954]);
        assert_eq!(
            super::delivery_pids(1111, marker),
            vec![1111, 38957, 38954],
            "a stale receipt pid must not drop the live marker pids"
        );
        assert_eq!(super::delivery_pids(38957, "not json"), vec![38957]);
        assert_eq!(super::delivery_pids(0, marker), vec![38957, 38954]);
    }

    /// bd-llwf3: only the exact gate value requires every check.
    #[test]
    fn require_all_reads_only_the_gate_value() {
        assert!(live_require_all_value(Some("1")));
        assert!(!live_require_all_value(Some("0")));
        assert!(!live_require_all_value(Some("")));
        assert!(!live_require_all_value(Some("true")));
        assert!(!live_require_all_value(None));
    }

    /// bd-llwf3: under REQUIRE_ALL a skip is a failure with the same reason.
    #[test]
    #[should_panic(expected = "S3 skipped: opencode is not plugin-switched in this fleet")]
    fn a_required_skip_panics_with_its_reason() {
        skip_decision(
            "S3 skipped: opencode is not plugin-switched in this fleet",
            true,
        );
    }

    /// bd-llwf3: outside the gate the loud skip stays a print, not a panic.
    #[test]
    fn an_unrequired_skip_only_prints() {
        skip_decision(
            "S3 skipped: opencode is not plugin-switched in this fleet",
            false,
        );
    }

    #[test]
    fn brief_id_parses_from_prompt_output() {
        assert_eq!(
            parse_brief_id("queued\nBrief id: GrayBluff-1796287008086568\nreply thus"),
            Some("GrayBluff-1796287008086568".to_string())
        );
        assert_eq!(parse_brief_id("no brief here"), None);
        assert_eq!(parse_brief_id("Brief id:   \n"), None);
    }

    fn row(pin: &str, status: &str) -> serde_json::Value {
        serde_json::json!({"pin": pin, "harness": "opencode", "status": status})
    }

    /// Gate 45 (RED without own_spawn_rows): a killed run's gone rows list
    /// beside this run's seats — only pins absent before spawn count.
    #[test]
    fn own_spawn_excludes_pre_existing_pins() {
        let rows = vec![
            row("RusticCitadel", "gone"),
            row("CreamCarp", "idle"),
            row("YellowMaple", "idle"),
        ];
        let prior: std::collections::HashSet<String> =
            ["RusticCitadel".to_string()].into_iter().collect();
        let own: Vec<String> = own_spawn_rows(&rows, &prior)
            .iter()
            .map(|s| s["pin"].as_str().unwrap_or("?").to_string())
            .collect();
        assert_eq!(
            own,
            vec!["CreamCarp".to_string(), "YellowMaple".to_string()]
        );
        let empty_prior: std::collections::HashSet<String> = Default::default();
        assert_eq!(own_spawn_rows(&rows, &empty_prior).len(), 3);
    }

    /// Gate 45: the live-model knob defaults to harness-default and honors
    /// a non-blank FLYWHEEL_LIVE_MODEL.
    #[test]
    fn live_model_defaults_and_honors_env() {
        unsafe { std::env::remove_var("FLYWHEEL_LIVE_MODEL") };
        assert_eq!(live_model(), "harness-default");
        unsafe { std::env::set_var("FLYWHEEL_LIVE_MODEL", " ") };
        assert_eq!(live_model(), "harness-default", "blank counts as unset");
        unsafe {
            std::env::set_var(
                "FLYWHEEL_LIVE_MODEL",
                "opencode-go/muse-spark-1.3-contributor",
            )
        };
        assert_eq!(live_model(), "opencode-go/muse-spark-1.3-contributor");
        unsafe { std::env::remove_var("FLYWHEEL_LIVE_MODEL") };
    }

    #[test]
    fn idle_check_needs_two_idle_seats_and_names_them() {
        let both_idle = vec![row("A", "idle"), row("B", "done")];
        let (ready, states) = seats_all_idle(&both_idle, 2);
        assert!(ready);
        assert_eq!(states, vec!["A:idle".to_string(), "B:done".to_string()]);

        let one_busy = vec![row("A", "idle"), row("B", "working")];
        let (ready, states) = seats_all_idle(&one_busy, 2);
        assert!(!ready);
        assert_eq!(
            states.len(),
            2,
            "a busy seat must still be listed: {states:?}"
        );

        let one_missing = vec![row("A", "idle")];
        let (ready, states) = seats_all_idle(&one_missing, 2);
        assert!(!ready, "a missing seat must not read ready");
        assert_eq!(states, vec!["A:idle".to_string()]);
    }

    #[test]
    fn summaries_name_every_row_and_rows_parse_from_swarm_json() {
        let rows = vec![
            serde_json::json!({"pin": "A", "harness": "opencode", "status": "idle"}),
            serde_json::json!({"pin": "B", "harness": "shell", "status": "working"}),
            serde_json::json!({"pin": "C"}),
        ];
        assert_eq!(
            seat_summaries(&rows),
            vec![
                "A:opencode:idle".to_string(),
                "B:shell:working".to_string(),
                "C:?:?".to_string(),
            ]
        );
        let raw = r#"{"schema":"flywheel-seats.v1","seats":[{"pin":"A"}]}"#;
        assert_eq!(swarm_rows(raw).len(), 1);
        assert!(swarm_rows("not json").is_empty());
        assert!(swarm_rows(r#"{"seats":null}"#).is_empty());
    }

    #[test]
    fn fresh_pins_are_valid_two_word_camel_names() {
        use super::fresh_pin;
        let mut seen = std::collections::BTreeSet::new();
        for salt in [0usize, 1, 7, 36, 37] {
            let pin = fresh_pin(salt);
            assert!(
                pin.chars().all(|c| c.is_ascii_alphabetic()),
                "pin must be alpha-only: {pin}"
            );
            assert_eq!(
                pin.chars().filter(|c| c.is_ascii_uppercase()).count(),
                2,
                "pin must be exactly two CamelCase words: {pin}"
            );
            seen.insert(pin);
        }
        assert!(seen.len() > 1, "salts must vary the pin");
    }

    #[test]
    fn ring_slices_attribute_to_the_named_pin() {
        let rows = vec![RING_ROW.to_string(), OTHER_ROW.to_string()];
        assert_eq!(slice_rings_for_pin(&rows, 0, "GrayBluff", None).len(), 1);
        assert_eq!(slice_rings_for_pin(&rows, 1, "GrayBluff", None).len(), 0);
        assert!(slice_rings_for_pin(&rows, 0, "Nobody", None).is_empty());
        assert_eq!(
            slice_rings_for_pin(&rows, 0, "GrayBluff", Some("evt-1")).len(),
            1
        );
        assert!(slice_rings_for_pin(&rows, 0, "GrayBluff", Some("other")).is_empty());
    }

    #[test]
    fn journal_discovery_finds_the_pin_row_file() {
        let tmp = tempfile::tempdir().expect("temp state dir");
        let dir = tmp.path().join("journals");
        std::fs::create_dir_all(&dir).expect("journals dir");
        std::fs::write(dir.join("doorbell-journal-session:y.jsonl"), "{}\n")
            .expect("write journal");
        std::fs::write(dir.join("not-a-journal.txt"), "GrayBluff\n").expect("write other");
        // bd-0hkqh: only a journal that grows after the lookup starts is this
        // run's, so the pin row lands once the lookup is waiting.
        let writer = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                std::fs::write(
                    dir.join("doorbell-journal-session:x.jsonl"),
                    "{\"actions\":[],\"msg\":{\"pin\":\"GrayBluff\"}}\n",
                )
                .expect("write journal");
            })
        };
        let found = find_journal_for_pin(tmp.path(), "GrayBluff", Duration::from_secs(5));
        writer.join().expect("journal writer");
        assert_eq!(
            found.file_name().and_then(|n| n.to_str()),
            Some("doorbell-journal-session:x.jsonl")
        );
        assert!(
            std::panic::catch_unwind(|| find_journal_for_pin(
                tmp.path(),
                "Nobody",
                Duration::from_millis(50)
            ))
            .is_err()
        );
    }

    /// bd-sv1ti: the suite must boot out and remove every doorbell unit it
    /// installs, on pass and on failure. The fake `launchctl` records its
    /// args instead of touching launchd; the plist lives in a temp dir.
    #[test]
    fn teardown_boots_out_and_removes_the_installed_unit() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let bin = tmp.path().join("bin");
        let agents = tmp.path().join("agents");
        std::fs::create_dir_all(&bin).expect("bin dir");
        std::fs::create_dir_all(&agents).expect("agents dir");
        let seen = tmp.path().join("ctl-args");
        std::fs::write(
            bin.join("launchctl"),
            format!("#!/bin/sh\necho \"$@\" >> {}\n", seen.display()),
        )
        .expect("shim");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(bin.join("launchctl"))
                .expect("shim meta")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(bin.join("launchctl"), perms).expect("shim +x");
        }
        let label = supervisor_unit_name("e2e-red");
        let label = label.as_str();
        let unit_file = supervisor_unit_file(&agents, label);
        std::fs::write(&unit_file, "<plist/>").expect("plant unit file");

        let actions = remove_supervisor_unit(
            bin.join("launchctl").to_str().unwrap(),
            label,
            Some(&agents),
        );

        assert!(
            !unit_file.exists(),
            "the installed unit file must be removed"
        );
        let calls = std::fs::read_to_string(&seen).unwrap_or_default();
        assert!(
            calls.contains(label),
            "the supervisor must be booted out before removal: {calls:?} / {actions:?}"
        );
        assert!(
            actions.iter().any(|a| a.contains(label)),
            "the action log must name the unit: {actions:?}"
        );
    }

    /// bd-0jaqn S17 honesty: the verdict names not-delivered vs
    /// delivered-twice, and the helpers read the seat's own delivery rows
    /// (a bare positive receipt matches any older delivery).
    #[test]
    fn s17_delivery_rows_read_event_id_and_cursor() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let log = tmp.path().join("proj-pin.jsonl");
        std::fs::write(
            &log,
            concat!(
                "{\"ts\":\"2026-12-08T03:08:23.208Z\",\"watch\":\"mail-addressed-normal\",\"name\":\"mail.addressed\",\"event_id\":\"aabb\",\"cursor\":\"16240\"}\n",
                "{\"ts\":\"2026-12-08T03:08:27.065Z\",\"watch\":\"mail-addressed-normal\",\"name\":\"mail.addressed\",\"event_id\":\"ccdd\",\"cursor\":null}\n",
                "{\"no_id\":true}\n",
                "not json\n",
                "{\"event_id\":\"  \",\"cursor\":\"9\"}\n",
            ),
        )
        .expect("write log");
        assert_eq!(
            read_delivery_rows(&log),
            vec![
                DeliveryRow {
                    event_id: "aabb".to_string(),
                    cursor: Some("16240".to_string()),
                },
                DeliveryRow {
                    event_id: "ccdd".to_string(),
                    cursor: None,
                },
            ]
        );
        assert!(
            read_delivery_rows(&tmp.path().join("missing.jsonl")).is_empty(),
            "a missing log reads as no deliveries, never as delivered"
        );
    }

    #[test]
    fn s17_verdict_names_not_delivered_vs_repeats() {
        let row = |id: &str| DeliveryRow {
            event_id: id.to_string(),
            cursor: Some("7".to_string()),
        };
        assert_eq!(
            s17_verdict(2, &[row("a"), row("b")], &[row("a"), row("b")]),
            S17Verdict::NotDelivered {
                before: 2,
                after: 2
            }
        );
        assert_eq!(
            s17_verdict(
                2,
                &[row("a"), row("b"), row("c")],
                &[row("a"), row("b"), row("c")]
            ),
            S17Verdict::Delivered {
                rows: vec![row("c")]
            }
        );
        // A burst pair (toron bd-crt8o dup-feed) passes; a same-id repeat fails.
        assert_eq!(
            s17_verdict(
                2,
                &[row("a"), row("b"), row("c"), row("d")],
                &[row("a"), row("b"), row("c"), row("d")]
            ),
            S17Verdict::Delivered {
                rows: vec![row("c"), row("d")]
            }
        );
        assert!(
            matches!(
                s17_verdict(
                    2,
                    &[row("a"), row("b"), row("c"), row("c")],
                    &[row("a"), row("b"), row("c"), row("c")]
                ),
                S17Verdict::Repeated { .. }
            ),
            "the same event id twice is a repeat, dup-feed or not"
        );
        assert!(
            matches!(
                s17_verdict(
                    2,
                    &[row("a"), row("b"), row("c")],
                    &[row("a"), row("b"), row("c"), row("d")]
                ),
                S17Verdict::Repeated { .. }
            ),
            "growth between the settled reads is a late repeat"
        );
    }

    #[test]
    fn s17_pid_liveness_is_current_process_alive_and_absurd_pid_dead() {
        assert!(
            pid_alive(u64::from(std::process::id())),
            "the test's own pid is alive"
        );
        assert!(!pid_alive(u32::MAX as u64), "an unallocatable pid is dead");
    }

    #[test]
    fn s17_seat_pane_resolves_session_and_block_from_robot_status() {
        let doc = serde_json::json!({
            "workspaces": [
                {
                    "workspace_id": "ws-1",
                    "label": "flywheel-e2e-live-five-matrix-1",
                    "agents": [
                        {"name": "RoseCompass", "pane_id": "block:aaa", "status": "idle"},
                        {"name": "SwiftCompass", "pane_id": "block:bbb", "status": "idle"},
                    ],
                },
                {
                    "workspace_id": "ws-2",
                    "label": "other",
                    "agents": [{"name": "Ghost", "pane_id": "block:ggg", "status": "idle"}],
                },
            ],
            "agents": [],
        });
        assert_eq!(
            find_seat_pane(&doc.to_string(), "SwiftCompass"),
            Some((
                "flywheel-e2e-live-five-matrix-1".to_string(),
                "block:bbb".to_string()
            ))
        );
        assert_eq!(find_seat_pane(&doc.to_string(), "Nobody"), None);
        assert_eq!(find_seat_pane("not json", "SwiftCompass"), None);
    }

    #[test]
    fn s17_wait_returns_on_growth_and_fails_fast_when_still() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let log = tmp.path().join("grown.jsonl");
        std::fs::write(&log, "{\"event_id\":\"a\",\"cursor\":\"1\"}\n").expect("write log");
        let rows = wait_delivery_growth(&log, 0, Duration::from_secs(90), "S17");
        assert_eq!(rows.len(), 1);
        let result = std::panic::catch_unwind(|| {
            wait_delivery_growth(&log, 5, Duration::from_millis(0), "S17")
        });
        let err = result.expect_err("no growth must panic, never pass vacuously");
        let msg = err
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        assert!(
            msg.contains("not delivered"),
            "the timeout must say not delivered: {msg:?}"
        );
    }

    #[test]
    fn drop_guard_runs_unit_cleanup() {
        // Wiring proof: MatrixTeardown::drop must funnel through
        // remove_supervisor_unit, or a future edit can silently re-leak units.
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/live_comms_matrix.rs"
        ))
        .expect("own source");
        let start = src.find("impl Drop for MatrixTeardown").expect("Drop impl");
        let end = src[start..]
            .find("\n}\n")
            .map(|i| start + i)
            .unwrap_or(src.len());
        assert!(
            src[start..end].contains("remove_supervisor_unit"),
            "Drop must call remove_supervisor_unit"
        );
    }

    /// A failure in the middle is recorded, and the later independent
    /// scenarios still run.
    #[test]
    fn a_mid_run_failure_still_runs_independent_scenarios() {
        let mut c = MatrixCollector::default();
        let mut ran = Vec::new();
        c.run("A", &[], || ran.push("A"));
        c.run("B", &[], || panic!("boom"));
        c.run("C", &[], || ran.push("C"));
        assert_eq!(ran, vec!["A", "C"], "C is independent of B");
        assert!(c.unavailable("B"));
        assert!(!c.unavailable("C"));
        let report = c.report().expect("one failure");
        assert!(report.contains("B: boom"), "{report}");
    }

    /// A scenario whose prerequisite failed is blocked, and a chain of
    /// dependents is blocked too - never reported as fresh failures.
    #[test]
    fn a_dependent_scenario_is_blocked_not_failed() {
        let mut c = MatrixCollector::default();
        let mut ran = Vec::new();
        c.run("A", &[], || panic!("boom"));
        c.run("B", &["A"], || ran.push("B"));
        c.run("C", &["B"], || ran.push("C"));
        assert!(ran.is_empty(), "B is blocked by A, C by B");
        assert_eq!(c.failures.len(), 3);
        assert_eq!(c.failures[1].blocked_by, Some("A"));
        assert_eq!(c.failures[2].blocked_by, Some("B"));
    }

    /// An all-green run reports nothing.
    #[test]
    fn an_all_green_run_passes() {
        let mut c = MatrixCollector::default();
        c.run("A", &[], || {});
        c.run("B", &["A"], || {});
        assert!(c.report().is_none());
    }
}
