//! A seat resumed in a new pane keeps its conversation and its wakes.
//!
//! Each harness reopens a session its own way (`harness_registry::SessionResume`).
//! `flywheel resume <pin>` re-binds the seat to the pane it runs in and starts
//! the harness there with the seat's env and the resume flag.

use anyhow::{Result, anyhow, bail};

use crate::harness_registry::{SessionResume, canonical, deprecated_for, session_resume};

/// Recorded ids may carry a harness prefix (`agy:<conversation>`).
pub(crate) fn bare_id(recorded: &str) -> &str {
    recorded.split_once(':').map_or(recorded, |(_, id)| id)
}

/// One row of `opencode session list --format json`. Unknown fields are
/// ignored so a newer CLI that adds columns keeps parsing.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct OpencodeSession {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub directory: Option<String>,
}

/// List this project's opencode sessions: `opencode session list` scopes to
/// the project of its cwd, so run it in the seat's directory. A missing CLI
/// or an unparseable listing is a loud refusal, never an empty guess.
pub fn list_opencode_sessions(project_dir: &std::path::Path) -> Result<Vec<OpencodeSession>> {
    let out = std::process::Command::new("opencode")
        .args(["session", "list", "--format", "json"])
        .current_dir(project_dir)
        .output()
        .map_err(|e| anyhow!("seat resume: cannot list opencode sessions ({e:#}); bind one explicitly with flywheel seat adopt --session <id>"))?;
    if !out.status.success() {
        bail!(
            "seat resume: `opencode session list` failed ({}); bind one explicitly with flywheel seat adopt --session <id>",
            String::from_utf8_lossy(&out.stderr).trim(),
        );
    }
    serde_json::from_slice::<Vec<OpencodeSession>>(&out.stdout).map_err(|e| {
        anyhow!("seat resume: cannot parse `opencode session list` output ({e:#}); bind one explicitly with flywheel seat adopt --session <id>")
    })
}

/// The pane's working directory and title, when the plane still reports a
/// live pane for the seat. After a server restart the pane drops to a shell
/// but keeps both, which is what re-identifies the seat's session.
pub fn pane_cwd_title(
    backend: &dyn crate::backend::MultiplexerBackend,
    pane: &str,
) -> (Option<String>, Option<String>) {
    let panes = backend.pane_list(None).unwrap_or_default();
    panes
        .iter()
        .find(|p| p.pane_id == pane)
        .map(|p| {
            (
                p.foreground_cwd.clone().or_else(|| p.cwd.clone()),
                p.terminal_title.clone().or_else(|| p.title.clone()),
            )
        })
        .unwrap_or((None, None))
}

/// Ensure the setup carries a session id, discovering it from the harness
/// when the registry never recorded one (pre-hook seats). Only opencode
/// sessions are discoverable; anything else fails loud with the exact
/// command to run. A discovered id is persisted into the setup (keyed by
/// pin, so the next launch skips discovery) and recorded on the registry
/// row best-effort for hook parity.
pub fn ensure_harness_session(
    cfg: &crate::Config,
    backend: Option<&dyn crate::backend::MultiplexerBackend>,
    pane: Option<&str>,
    project_slug: &str,
    pin: &str,
    setup: &mut crate::seat_setup::SeatSetup,
) -> Result<()> {
    if setup
        .harness_session
        .as_deref()
        .is_some_and(|s| !s.is_empty())
    {
        return Ok(());
    }
    if crate::harness_registry::canonical(&setup.harness) != "opencode" {
        bail!(
            "seat {pin} recorded no session id and only opencode sessions are discoverable; bind one explicitly: flywheel seat adopt {pin} --session <id>"
        );
    }
    let (pane_cwd, pane_title) = backend
        .zip(pane)
        .map(|(b, p)| pane_cwd_title(b, p))
        .unwrap_or((None, None));
    let project_dir = pane_cwd
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| crate::project_dir(cfg, project_slug));
    let sessions = list_opencode_sessions(&project_dir)?;
    let id = match_opencode_session(
        &sessions,
        &project_dir.to_string_lossy(),
        pane_title.as_deref(),
        pin,
        pane,
    )?;
    crate::state::record_harness_session(project_slug, pin, &id);
    setup.harness_session = Some(id);
    crate::seat_setup::persist(&crate::config::state_dir(), setup)?;
    Ok(())
}

/// Pick the seat's session out of an opencode session listing: same working
/// directory as the seat, and the pane title when one is still known.
/// Exactly one match reopens it; zero or many fail loud with the exact
/// command to run instead of guessing — a wrong guess resumes someone
/// else's conversation.
pub fn match_opencode_session(
    sessions: &[OpencodeSession],
    directory: &str,
    title: Option<&str>,
    pin: &str,
    pane: Option<&str>,
) -> Result<String> {
    fn norm(dir: &str) -> String {
        dir.trim_end_matches('/').to_string()
    }
    let want_dir = norm(directory);
    let mut cands: Vec<&OpencodeSession> = sessions
        .iter()
        .filter(|s| s.directory.as_deref().map(norm).as_deref() == Some(want_dir.as_str()))
        .collect();
    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        let titled: Vec<&OpencodeSession> = cands
            .iter()
            .filter(|s| s.title.as_deref() == Some(t))
            .copied()
            .collect();
        if !titled.is_empty() {
            cands = titled;
        }
    }
    match cands.as_slice() {
        [one] => Ok(one.id.clone()),
        _ => {
            let listed = cands
                .iter()
                .map(|s| format!("{} ({})", s.id, s.title.as_deref().unwrap_or("untitled")))
                .collect::<Vec<_>>()
                .join(", ");
            let pane_flag = pane
                .filter(|p| !p.is_empty())
                .map(|p| format!(" --pane {p}"))
                .unwrap_or_default();
            bail!(
                "seat {pin} recorded no session id and {} opencode session(s) match {}{}: {}; bind one explicitly: flywheel seat adopt {pin}{} --session <id>",
                cands.len(),
                directory,
                title.map(|t| format!(" titled {t:?}")).unwrap_or_default(),
                if listed.is_empty() {
                    "none".to_string()
                } else {
                    listed
                },
                pane_flag,
            )
        }
    }
}

/// The argv that reopens a seat's session, from what the registry recorded.
pub fn resume_args(harness: &str, recorded: Option<&str>) -> Result<Vec<String>> {
    let recorded = recorded.map(str::trim).filter(|s| !s.is_empty());
    let mut args = match session_resume(harness) {
        SessionResume::ChosenId { resume, .. } | SessionResume::RecordedId { resume } => {
            let id = recorded.ok_or_else(|| {
                anyhow!(
                    "resume: this {harness} seat recorded no session id, so it cannot reopen it \
                     (seats spawned before resume support, or an agy seat whose hook never ran)"
                )
            })?;
            vec![resume.to_string(), bare_id(id).to_string()]
        }
        SessionResume::SeatDirContinue { flag } => vec![flag.to_string()],
        SessionResume::Unsupported => {
            bail!("resume: harness {harness} cannot reopen a seat session")
        }
    };
    // Gate 39: the resume must rebuild the private-server launch spawn uses.
    // Without it the TUI attaches to the background service — no session, no
    // seat plugin — and exits at once with the quit banner.
    if let Some(flag) = crate::harness_registry::standalone_arg(harness) {
        args.insert(0, flag.to_string());
    }
    Ok(args)
}

/// What the relaunch door sees in the seat pane before running the
/// recorded session again (bd-0jaqn S15).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum RelaunchForeground {
    /// A shell prompt (or anything unrecognised): typing the resume
    /// launch command runs it, same as always.
    Shell,
    /// The harness's own TUI owns the keystrokes: typing the resume
    /// command would land in the TUI's input box and never execute.
    HarnessTui,
}

/// Classify the seat pane's foreground from a screen capture. A recognised
/// harness input box means the TUI is in front — including the stale,
/// reconnecting opencode TUI whose server is dead. Anything else reads as
/// a shell, which is today's behaviour (type and run).
pub fn relaunch_foreground(harness: &str, screen_tail: &str) -> RelaunchForeground {
    if crate::pane_screen::input_box_content(harness, screen_tail).is_some() {
        RelaunchForeground::HarnessTui
    } else {
        RelaunchForeground::Shell
    }
}

/// The harness's own TUI exit key sequence for a relaunch (bd-0jaqn S15):
/// opencode binds Ctrl+C to quit. Anything else is a loud refusal, never
/// a guessed keypress and never a kill of a process the test did not start.
pub fn harness_exit_keys(harness: &str) -> Option<&'static [&'static str]> {
    match crate::harness_registry::canonical(harness).as_str() {
        "opencode" => Some(&["ctrl+c"]),
        _ => None,
    }
}

/// What the plane reports for the pane's foreground program (bd-0jaqn
/// gate 40): a seat pane's root process is the seat command itself, so an
/// unrecognised foreground means no live shell to type into — never a shell.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum PaneLiveness {
    /// The harness binary owns the foreground: the TUI is alive.
    Owned,
    /// A shell (or another known program) owns the foreground.
    Released,
    /// The probe ran but the foreground is unrecognised: the pane is dead
    /// or foreign. Typing there lands in the void.
    Unknown,
    /// This backend has no liveness probe: the screen frame decides.
    Unprobed,
}

/// The relaunch door's next move, from the screen frame plus the plane's
/// foreground report — never from the screen text alone (gate 40: Ctrl+C
/// ends the pane's only process, and the quit banner it leaves behind
/// reads Shell while nothing can read keystrokes).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum RelaunchStep {
    /// Type the resume into the pane: a live shell owns it.
    Retype,
    /// The pane is dead or foreign: start the seat in a fresh pane.
    Respawn,
    /// TUI chrome in front (or legacy backend): the harness's own quit key.
    ExitKeys,
    /// The harness is dying under its banner: settle and re-read.
    Wait,
}

/// The relaunch decision: screen frame plus the plane's foreground report.
/// A live shell is the only state typing can reach; a dead frame that reads
/// Shell (gate 40's quit banner) respawns instead of typing into the void.
pub fn relaunch_step(foreground: RelaunchForeground, liveness: PaneLiveness) -> RelaunchStep {
    use PaneLiveness::*;
    use RelaunchForeground as Fg;
    use RelaunchStep::*;
    match (foreground, liveness) {
        // A live shell owns the pane even if the pixels lag: typing executes.
        (_, Released) => Retype,
        // No probe on this backend: the screen frame decides, as before.
        (Fg::Shell, Unprobed) => Retype,
        (Fg::HarnessTui, Unprobed) => ExitKeys,
        // No recognised program in front: the pane's root process is gone.
        // Typing lands in the void — start fresh instead.
        (_, Unknown) => Respawn,
        // The harness process is still alive: quit it, or let the exit land.
        (Fg::HarnessTui, Owned) => ExitKeys,
        (Fg::Shell, Owned) => Wait,
    }
}

/// One line for a harness that has been replaced, or `None`.
pub fn deprecation_notice(harness: &str) -> Option<String> {
    deprecated_for(harness).map(|new| {
        format!(
            "flywheel: harness {} is deprecated; use {new} instead",
            canonical(harness)
        )
    })
}

/// `flywheel resume <pin>`: run inside the pane that should hold the seat.
pub fn cmd_resume(cfg: &crate::Config, pin: &str, dry_run: bool) -> Result<()> {
    let pane = std::env::var("REX_BLOCK")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "resume: run this inside the Rex pane that should hold {pin} (REX_BLOCK is unset)"
            )
        })?;
    let (stem, seat, archived) = match crate::state::find_seat_by_pin(pin) {
        Some((project, seat)) => (project, seat, false),
        None => crate::state::find_resumable_by_pin(pin)
            .map(|(project, seat)| (project, seat, true))
            .ok_or_else(|| anyhow!("resume: no live or resumable seat for {pin}"))?,
    };
    let harness = seat
        .harness
        .clone()
        .ok_or_else(|| anyhow!("resume: seat {pin} recorded no harness"))?;
    if let Some(line) = deprecation_notice(&harness) {
        eprintln!("{line}");
    }
    // One value for every launch path (bd-0jaqn): load the seat setup (or
    // derive-and-persist it for a pre-setup seat) and launch only from it.
    // `stem` is the registry lookup key only — never the events identity.
    let state_dir = crate::config::state_dir();
    let edge = crate::seat_setup::gather_edge(&harness, &state_dir);
    let mut setup = crate::seat_setup::setup_for_pin(
        &state_dir,
        &crate::state::effective_registry_root(),
        &stem,
        &seat,
        None,
        &edge,
    )?;
    // Same discovery as relaunch: a seat the hook never recorded re-identifies
    // its session instead of dying on "recorded no session id".
    ensure_harness_session(
        cfg,
        None,
        Some(pane.as_str()),
        &setup.project_slug.clone(),
        seat.mail_identity.as_deref().unwrap_or(pin),
        &mut setup,
    )?;
    let build = resume_launch_build(
        cfg,
        &crate::events_tokens::ToronTokenCli {
            bin: std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string()),
        },
        &setup,
    )?;
    if dry_run {
        println!(
            "project: {}\npane: {pane}\ncommand: {}",
            setup.project_slug, build.command
        );
        return Ok(());
    }
    if archived {
        crate::state::restore_resumable(&stem, pin)?;
    }
    crate::cmd::swarm::seat_adopt(&stem, Some(pin), &pane, None)?;
    exec_shell(&build.command)
}

/// The resume launch construction from the seat setup (bd-0jaqn): the
/// recorded session argv, the seat's env with its recorded model pin, the
/// pinned plugin, the events wiring, one command string. Every field comes
/// from the setup — no caller passes project, session or identity piecemeal.
pub(crate) struct ResumeBuild {
    pub command: String,
    /// The interpreted pane env (tokens minted, configs written). The launch
    /// itself needs only the command string; the relaunch/resume needle tests
    /// assert the wiring through this map.
    #[cfg_attr(not(test), allow(dead_code))]
    pub env: std::collections::BTreeMap<String, String>,
}

pub(crate) fn resume_launch_build<C: crate::events_tokens::TokenCli>(
    cfg: &crate::Config,
    cli: &C,
    setup: &crate::seat_setup::SeatSetup,
) -> Result<ResumeBuild> {
    let mut env = crate::pane::pane_env_for_launch(
        cfg,
        setup.mail_identity.as_deref(),
        setup.env_model_pin.as_deref(),
    )?;
    let now_us = chrono::Utc::now().timestamp_micros();
    crate::cmd::spawn::prepare_seat_events(cli, &setup.spec(), now_us, &mut env);
    let command = crate::pane::rex_env_command(
        &env,
        &setup.harness,
        crate::seat_setup::SeatLaunch::resume(setup),
    );
    Ok(ResumeBuild { command, env })
}

/// Which resumable seats `--all` can bring back, and why it skips the rest.
pub fn resume_all_plan(rows: &[crate::state::SpawnEntry]) -> (Vec<String>, Vec<(String, String)>) {
    let mut ready = Vec::new();
    let mut skipped = Vec::new();
    for row in rows {
        let Some(pin) = row.mail_identity.clone() else {
            continue;
        };
        if pin.is_empty()
            || !pin
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            skipped.push((pin, "pin is not a plain name".to_string()));
            continue;
        }
        let Some(harness) = row.harness.as_deref() else {
            skipped.push((pin, "no harness recorded".to_string()));
            continue;
        };
        match resume_args(harness, row.harness_session.as_deref()) {
            Ok(_) => ready.push(pin),
            Err(e) => skipped.push((pin, format!("{e:#}"))),
        }
    }
    (ready, skipped)
}

/// `flywheel seat resume --all`: one new pane per lost seat in the fleet
/// workspace, each running `flywheel seat resume <pin>`.
pub fn cmd_resume_all(cfg: &crate::Config, project: &str, dry_run: bool) -> Result<()> {
    let backend = crate::backend::factory::multiplexer_backend(cfg)?;
    crate::pane::reap_dead_registry_rows_on(project, &*backend);
    let (ready, skipped) = resume_all_plan(&crate::state::load_resumable(project));
    for (pin, why) in &skipped {
        eprintln!("seat resume --all: skip {pin}: {why}");
    }
    if ready.is_empty() {
        println!("seat resume --all: no resumable seats for {project}");
        return Ok(());
    }
    let label = crate::swarm_label(project);
    let meta = crate::state::load_spawn_meta(project);
    let ws = backend
        .workspace_list()?
        .into_iter()
        .find(|ws| ws.label == label || meta.as_deref() == Some(ws.label.as_str()))
        .ok_or_else(|| {
            anyhow!("seat resume --all: no live fleet workspace for {project} (label {label})")
        })?;
    let mut prev = backend
        .pane_list(Some(&ws.workspace_id))?
        .first()
        .map(|p| p.pane_id.clone())
        .ok_or_else(|| {
            anyhow!(
                "seat resume --all: workspace {} has no pane",
                ws.workspace_id
            )
        })?;
    let dir = crate::utf8_path(&crate::project_dir(cfg, project), "project dir")?;
    for pin in ready {
        let command = format!("flywheel seat resume {pin}");
        if dry_run {
            println!("{pin}: new pane in {} runs: {command}", ws.workspace_id);
            continue;
        }
        let pane = backend.pane_split(&prev, "down", Some(&dir))?.pane_id;
        crate::pane::wait_rex_shell_ready(
            &*backend,
            &pane,
            &pin,
            &pane,
            std::time::Duration::from_secs(15),
        )?;
        backend.pane_run(&pane, &command)?;
        println!("{pin}: resuming in {pane}");
        prev = pane;
    }
    Ok(())
}

#[cfg(unix)]
fn exec_shell(command: &str) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .exec();
    Err(anyhow!("resume: cannot start the harness: {err}"))
}

#[cfg(not(unix))]
fn exec_shell(_command: &str) -> Result<()> {
    bail!("resume: needs a unix shell")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_supported_harness_reopens_its_own_way() {
        assert_eq!(
            resume_args("claude", Some("0b6e3c2a-1f4d-4c55-9a51-2a6d2f0e7c11")).unwrap(),
            ["--resume", "0b6e3c2a-1f4d-4c55-9a51-2a6d2f0e7c11"]
        );
        assert_eq!(
            resume_args("opencode", Some("ses-1-2-3")).unwrap(),
            ["--standalone", "--session", "ses-1-2-3"],
            "gate 39: the resume must rebuild the private server, like spawn"
        );
        assert_eq!(resume_args("pi", None).unwrap(), ["--continue"]);
        assert_eq!(
            resume_args("agy", Some("agy:conv-42")).unwrap(),
            ["--conversation", "conv-42"],
            "the hook's harness prefix is stripped"
        );
    }

    #[test]
    fn a_missing_id_or_harness_without_resume_is_a_typed_refusal() {
        assert!(resume_args("claude", None).is_err());
        assert!(resume_args("opencode", Some("  ")).is_err());
        assert!(resume_args("antigravity", None).is_err());
        assert!(resume_args("gemini", Some("x")).is_err());
        assert!(resume_args("codex", Some("x")).is_err());
    }

    fn opencode_row(id: &str, title: &str, directory: &str) -> OpencodeSession {
        OpencodeSession {
            id: id.to_string(),
            title: Some(title.to_string()),
            directory: Some(directory.to_string()),
        }
    }

    #[test]
    fn session_discovery_matches_cwd_and_title_exactly_once() {
        let sessions = vec![
            opencode_row("ses-old", "Old work", "/proj"),
            opencode_row("ses-new", "Current work", "/proj"),
            opencode_row("ses-else", "Current work", "/other"),
        ];
        // Directory alone is ambiguous here; with the title it is unique.
        assert!(match_opencode_session(&sessions, "/proj", None, "QuietLantern", None).is_err());
        assert_eq!(
            match_opencode_session(
                &sessions,
                "/proj",
                Some("Current work"),
                "QuietLantern",
                None
            )
            .expect("unique match"),
            "ses-new"
        );
        // A title that matches nothing falls back to the directory set,
        // which is still ambiguous here — and fails loud, not guessed.
        assert!(
            match_opencode_session(&sessions, "/proj", Some("Gone"), "QuietLantern", None).is_err()
        );
        // A lone session in the directory needs no title.
        let solo = vec![opencode_row("ses-only", "Whatever", "/solo")];
        assert_eq!(
            match_opencode_session(&solo, "/solo", None, "QuietLantern", None).expect("solo"),
            "ses-only"
        );
        // No session in the directory: the error names the adopt command.
        let err = match_opencode_session(&solo, "/missing", None, "QuietLantern", Some("block:1"))
            .expect_err("nothing matches");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("flywheel seat adopt QuietLantern --pane block:1 --session"),
            "{msg}"
        );
    }

    #[test]
    fn claude_resume_keeps_the_seat_plugin() {
        // Derive is the one place full launch argv is assembled: the resume
        // argv is the session kernel plus the seat's plugin and crew card.
        let setup = resume_setup("claude", Some("sid"));
        assert_eq!(&setup.argv_resume[..2], ["--resume", "sid"]);
        assert!(
            setup.argv_resume.iter().any(|a| a == "--plugin-dir"),
            "{:?}",
            setup.argv_resume
        );
        let pi = resume_setup("pi", None);
        assert_eq!(pi.argv_resume[0], "--continue", "{:?}", pi.argv_resume);
        assert_eq!(
            resume_setup("opencode", Some("ses")).argv_resume,
            ["--standalone", "--session", "ses"],
            "gate 39: without its own server the resumed TUI attaches to the background service and exits"
        );
    }

    /// Gate 39: spawn gives every opencode seat a private server
    /// (`--standalone`); the resume must rebuild the same topology, not
    /// attach the TUI to the background service (which has neither the
    /// session nor the seat's plugin config, so the TUI exits at once with
    /// the quit banner).
    #[test]
    fn opencode_resume_rebuilds_its_private_server() {
        for harness in ["opencode", "oc"] {
            let args = resume_args(harness, Some("ses-9")).unwrap();
            assert_eq!(
                args[0], "--standalone",
                "{harness} resume needs its own server"
            );
            assert_eq!(&args[1..], ["--session", "ses-9"]);
        }
        // Other harnesses are untouched: no invented server flag.
        assert_eq!(resume_args("claude", Some("sid")).unwrap()[0], "--resume");
        assert_eq!(resume_args("pi", None).unwrap()[0], "--continue");
    }

    #[test]
    fn derive_resume_argv_with_card_is_deterministic() {
        // Same assertions through derive: plugin and card ride the resume
        // argv exactly once, in kernel order.
        let card = std::path::Path::new("/fake/crew-card.md");
        let claude = resume_setup_with_card("claude", Some("sid"), Some(card));
        assert_eq!(
            &claude.argv_resume[claude.argv_resume.len() - 2..],
            ["--append-system-prompt-file", "/fake/crew-card.md"]
        );
        let claude_none = resume_setup_with_card("claude", Some("sid"), None);
        assert!(
            !claude_none
                .argv_resume
                .iter()
                .any(|a| a == "--append-system-prompt-file")
        );
        assert_eq!(
            resume_setup_with_card("pi", None, Some(card)).argv_resume,
            ["--continue", "--append-system-prompt", "/fake/crew-card.md"]
        );
        assert_eq!(
            resume_setup_with_card("pi", None, None).argv_resume,
            ["--continue"]
        );
        assert_eq!(
            resume_setup_with_card("opencode", Some("ses"), Some(card)).argv_resume,
            ["--standalone", "--session", "ses"],
            "gate 39: the full launch rebuilds the private server too"
        );
    }

    /// Test-only derive: hermetic edge, resume mode, no disk or env reads.
    fn resume_setup(harness: &str, session: Option<&str>) -> crate::seat_setup::SeatSetup {
        resume_setup_with_card(harness, session, None)
    }

    fn resume_setup_with_card(
        harness: &str,
        session: Option<&str>,
        card: Option<&std::path::Path>,
    ) -> crate::seat_setup::SeatSetup {
        use crate::seat_setup::{EdgeSnapshot, SeatInputs, SeatMode};
        let edge = EdgeSnapshot {
            state_dir: std::path::PathBuf::from("/tmp/flywheel-resume-test"),
            data_home: std::path::PathBuf::from("/tmp/flywheel-resume-test/data"),
            toron_mcp_url: "http://127.0.0.1:18080/mcp".to_string(),
            opencode_plugin_package: "file:///tmp/flywheel-resume-test/plugin".to_string(),
            pi_operator_settings: None,
            card_path: card.map(std::path::Path::to_path_buf),
            delivery_log: None,
        };
        crate::seat_setup::derive(&SeatInputs {
            project_slug: "seatproj".to_string(),
            pin: "PinB".to_string(),
            harness: harness.to_string(),
            mode: SeatMode::Resume,
            harness_session: session.map(str::to_string),
            env_model_pin: None,
            mail_identity: Some("PinB".to_string()),
            plan_args: vec![],
            has_peer_prime: false,
            workspace: None,
            edge,
        })
        .expect("test setup derives")
    }

    fn row(pin: &str, harness: Option<&str>, session: Option<&str>) -> crate::state::SpawnEntry {
        crate::state::SpawnEntry {
            pane_id: "block:gone".to_string(),
            name: format!("crew-{pin}"),
            profile: None,
            harness: harness.map(str::to_string),
            model: None,
            model_pin: None,
            effort: None,
            mode: None,
            skills_digest: None,
            mail_identity: Some(pin.to_string()),
            skills_injected: false,
            incarnation: 1,
            harness_session: session.map(str::to_string),
        }
    }

    struct FakeMint;
    impl crate::events_tokens::TokenCli for FakeMint {
        fn mint(&self, pin: &str, _project: &str, _ttl: u64) -> Result<String, String> {
            Ok(format!("tok-{pin}"))
        }
        fn revoke(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
    }

    struct RestoreEnv {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }
    impl RestoreEnv {
        fn set(key: &'static str, value: &std::path::Path) -> Self {
            let prev = std::env::var_os(key);
            unsafe { std::env::set_var(key, value) };
            Self { key, prev }
        }
    }
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(v) => unsafe { std::env::set_var(self.key, v) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    fn hermetic_launch_dirs(
        tag: &str,
    ) -> (std::path::PathBuf, crate::state::RegistryRootOverrideGuard) {
        let root = std::env::temp_dir().join(format!(
            "flywheel-resume-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(root.join("seatproj")).expect("ws dir");
        std::fs::create_dir_all(root.join("home")).expect("home dir");
        let guard = crate::state::set_registry_root_override(root.clone());
        (root, guard)
    }

    /// bd-0jaqn needle (RED on main): `seat resume` builds the relaunch from
    /// the registry lookup, which returns the file STEM — but the events
    /// wiring (token path, state dir, watch project, delivery log) must use
    /// the spawn-time SLUG (gate-41 class, resume path never fixed). Fails
    /// today because the stem strands the seat on phantom dirs.
    #[test]
    fn resume_build_uses_spawn_slug_not_registry_stem() {
        let _g = crate::config::lock_env();
        let state = crate::config::state_dir();
        let (root, _override) = hermetic_launch_dirs("slug");
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", root.join("home")) };
        let _data = RestoreEnv::set("XDG_DATA_HOME", &root.join("data"));
        let _url = RestoreEnv::set(
            "TORON_MCP_URL",
            std::path::Path::new("http://127.0.0.1:18080/mcp"),
        );

        let mut row_b = crate::state::SpawnEntry::profiled(
            "block:old-b",
            "flywheel-seatproj-oc2",
            "coder",
            "opencode",
            Some("PinB".to_string()),
        );
        row_b.harness_session = Some("ses-b-1".to_string());
        crate::state::save_spawn_registry("seatproj", &[row_b.clone()]).expect("seed registry");

        // Exactly what cmd_resume passes today: the lookup's stem.
        let (stem, seat) = crate::state::find_seat_by_pin("PinB").expect("PinB row");
        assert_ne!(
            stem, "seatproj",
            "fixture must reproduce the stem/slug split"
        );
        // The setup resolves the slug off the stem; the relaunch builds from it.
        let edge = crate::seat_setup::gather_edge("opencode", &state);
        let setup = crate::seat_setup::setup_for_pin(&state, &root, &stem, &seat, None, &edge)
            .expect("setup resolves the slug");
        assert_eq!(setup.project_slug, "seatproj", "the setup names the slug");
        let cfg = crate::config::Config::default();
        let build = resume_launch_build(&cfg, &FakeMint, &setup).expect("resume build");

        let doc: serde_json::Value = serde_json::from_str(&build.env["OPENCODE_CONFIG_CONTENT"])
            .expect("valid plugin config");
        let options = &doc["plugins"].as_array().expect("plugins array")[0]["options"];
        let seat_state = state
            .join("mcp-events")
            .join("seatproj")
            .join("PinB")
            .join("state");
        assert_eq!(
            options["stateDir"].as_str(),
            Some(seat_state.to_str().expect("utf8")),
            "the plugin state dir is the seat's own under the slug, not the stem: {:?}",
            options["stateDir"]
        );
        for watch in options["watches"].as_array().expect("watches") {
            assert_eq!(
                watch["arguments"]["project"].as_str(),
                Some("seatproj"),
                "watches subscribe to the spawn-time project: {watch}"
            );
        }
        assert!(
            !build.command.contains(&stem.replace('-', "_").replace(
                |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
                "_"
            )),
            "no stem-derived segment leaks into the launch: {}",
            build.command
        );
        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// bd-0jaqn needle (RED on main): relaunch/resume pass `None` for the env
    /// model pin, so a relaunched seat loses its spawn-time pin. The setup
    /// carries the pin; the build must apply it.
    #[test]
    fn resume_build_applies_recorded_env_model_pin() {
        let _g = crate::config::lock_env();
        let state = crate::config::state_dir();
        let (root, _override) = hermetic_launch_dirs("modelpin");
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", root.join("home")) };
        let _data = RestoreEnv::set("XDG_DATA_HOME", &root.join("data"));
        let _url = RestoreEnv::set(
            "TORON_MCP_URL",
            std::path::Path::new("http://127.0.0.1:18080/mcp"),
        );

        let mut row_b = crate::state::SpawnEntry::profiled(
            "block:old-b",
            "flywheel-seatproj-oc2",
            "coder",
            "opencode",
            Some("PinB".to_string()),
        );
        row_b.harness_session = Some("ses-b-1".to_string());
        row_b.model_pin = Some("openai/gpt-5.2".to_string());
        crate::state::save_spawn_registry("seatproj", &[row_b]).expect("seed registry");
        let (stem, seat) = crate::state::find_seat_by_pin("PinB").expect("PinB row");

        // Pre-setup seat: the recorded model pin rides the legacy setup into
        // the pane env.
        let edge = crate::seat_setup::gather_edge("opencode", &state);
        let setup = crate::seat_setup::setup_for_pin(&state, &root, &stem, &seat, None, &edge)
            .expect("setup resolves the slug");
        let cfg = crate::config::Config::default();
        let build = resume_launch_build(&cfg, &FakeMint, &setup).expect("resume build");
        // Today the build passes None for env_model_pin: no model key is
        // applied. The setup conversion must carry the recorded pin.
        let doc: serde_json::Value = serde_json::from_str(&build.env["OPENCODE_CONFIG_CONTENT"])
            .expect("valid plugin config");
        assert_eq!(
            doc.get("model").and_then(serde_json::Value::as_str),
            Some("openai/gpt-5.2"),
            "the recorded env model pin rides the pane env: {doc}"
        );
        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// bd-0jaqn follow-up: an added seat relaunches and resumes from its
    /// sidecar. cmd_add derives the setup, persists it, and records the
    /// minted session — so relaunch/resume load instead of re-deriving a
    /// legacy entry. Without the recorded session (main's add), opencode has
    /// no id to reopen and the build fails.
    #[test]
    fn added_seat_relaunches_and_resumes_from_its_sidecar() {
        let _g = crate::config::lock_env();
        let state = crate::config::state_dir();
        let (root, _override) = hermetic_launch_dirs("added");
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", root.join("home")) };
        let _data = RestoreEnv::set("XDG_DATA_HOME", &root.join("data"));
        let _url = RestoreEnv::set(
            "TORON_MCP_URL",
            std::path::Path::new("http://127.0.0.1:18080/mcp"),
        );

        // The add path derives a Spawn setup (plan argv + minted session) the
        // way cmd_add does, and persists it before recording the row.
        let edge = crate::seat_setup::gather_edge("opencode", &state);
        let setup = crate::seat_setup::derive(&crate::seat_setup::SeatInputs {
            project_slug: "seatproj".to_string(),
            pin: "PinAdd".to_string(),
            harness: "opencode".to_string(),
            mode: crate::seat_setup::SeatMode::Spawn,
            harness_session: Some("ses-add-1".to_string()),
            env_model_pin: None,
            mail_identity: Some("PinAdd".to_string()),
            plan_args: vec!["--agent".to_string(), "build".to_string()],
            has_peer_prime: true,
            workspace: Some(crate::swarm_label("seatproj")),
            edge,
        })
        .expect("add setup derives");
        crate::seat_setup::persist(&state, &setup).expect("persist add setup");
        let cfg = crate::config::Config {
            workspace_root: Some(root.to_string_lossy().into_owned()),
            ..Default::default()
        };
        crate::cmd::spawn::record_added_seat(
            &cfg,
            "seatproj",
            "flywheel-seatproj-oc1",
            "block:added",
            "opencode",
            Some("PinAdd"),
            crate::cmd::spawn::AddedSeatModel {
                reg: None,
                ask: None,
                harness_session: setup.harness_session.as_deref(),
            },
        );

        // Relaunch/resume resolve the slug off the stem and launch from the sidecar.
        let (stem, seat) = crate::state::find_seat_by_pin("PinAdd").expect("added row");
        assert_ne!(
            stem, "seatproj",
            "fixture must reproduce the stem/slug split"
        );
        let edge = crate::seat_setup::gather_edge("opencode", &state);
        let loaded = crate::seat_setup::setup_for_pin(&state, &root, &stem, &seat, None, &edge)
            .expect("relaunch loads the sidecar");
        assert_eq!(loaded.project_slug, "seatproj");
        assert_eq!(
            loaded.harness_session.as_deref(),
            Some("ses-add-1"),
            "the recorded session rides the sidecar"
        );
        let build = resume_launch_build(&crate::config::Config::default(), &FakeMint, &loaded)
            .expect("resume build");
        assert!(
            build.command.contains("ses-add-1"),
            "the recorded session reopens: {}",
            build.command
        );
        assert!(
            build.command.contains("seatproj"),
            "the slug rides the command, never the stem: {}",
            build.command
        );
        let doc: serde_json::Value = serde_json::from_str(&build.env["OPENCODE_CONFIG_CONTENT"])
            .expect("valid plugin config");
        let options = &doc["plugins"].as_array().expect("plugins array")[0]["options"];
        assert_eq!(
            options["servers"]["toron"]["tokenFile"].as_str(),
            Some(
                crate::events_tokens::token_path(&state, "seatproj", "PinAdd")
                    .to_str()
                    .expect("utf8")
            ),
            "the token file is the seat's own"
        );
        for watch in options["watches"].as_array().expect("watches") {
            assert!(
                watch["arguments"]["project"].as_str() == Some("seatproj"),
                "watches subscribe to the spawn-time project: {watch}"
            );
        }
        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_all_brings_back_only_seats_that_can_reopen() {
        let rows = [
            row("AmberOwl", Some("claude"), Some("sid")),
            row("BlueFox", Some("pi"), None),
            row("CoralJay", Some("claude"), None),
            row("DuskElk", None, Some("sid")),
            row("bad pin;rm", Some("pi"), None),
        ];
        let (ready, skipped) = resume_all_plan(&rows);
        assert_eq!(ready, ["AmberOwl", "BlueFox"]);
        let names: Vec<&str> = skipped.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, ["CoralJay", "DuskElk", "bad pin;rm"]);
    }

    #[test]
    fn gemini_is_removed_not_deprecated() {
        // Retired, not deprecated: no soft notice, resume fails closed, and
        // the add/spawn doors refuse up front pointing at agy (bd-xswbw).
        assert_eq!(deprecation_notice("gm"), None);
        assert_eq!(deprecation_notice("gemini"), None);
        assert_eq!(deprecation_notice("agy"), None);
        assert_eq!(deprecation_notice("claude"), None);
        assert!(resume_args("gemini", Some("x")).is_err());
        assert_eq!(
            crate::harness_registry::retired("gemini"),
            Some(crate::harness_registry::Retired::ReplacedBy("agy"))
        );
    }

    /// bd-0jaqn S15: a killed plugin host leaves the opencode TUI showing
    /// "Connection lost… Reconnecting…". The pane foreground is still the
    /// harness (not a shell), so typing the resume command lands in the
    /// TUI's input box and never executes. The relaunch door must exit
    /// the TUI first instead of typing into it.
    #[test]
    fn relaunch_detects_a_stale_tui_in_front() {
        let tail = std::fs::read_to_string(format!(
            "{}/tests/fixtures/pane-screens/opencode/reconnecting-stale-tui.txt",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("reconnecting fixture");
        assert_eq!(
            relaunch_foreground("opencode", &tail),
            RelaunchForeground::HarnessTui,
            "a TUI box plus reconnect banner means the harness owns the pane"
        );
        assert_eq!(
            relaunch_foreground("opencode", "home $ opencode --session x\n"),
            RelaunchForeground::Shell,
            "a bare shell has no TUI chrome: relaunch straight into it"
        );
    }

    #[test]
    fn relaunch_foreground_is_unknown_harness_blind_but_shell_shaped() {
        // Unknown harness: no frame to recognise, so the door proceeds as
        // for a shell (same as today) instead of guessing exit keys.
        assert_eq!(
            relaunch_foreground("mystery-harness", "home $ ok\n"),
            RelaunchForeground::Shell
        );
    }

    /// bd-0jaqn: opencode's own TUI binds Ctrl+C to quit. Anything else
    /// (notably a kill of the TUI process) is out of scope for relaunch:
    /// unknown harnesses fail loud instead of guessing.
    #[test]
    fn harness_exit_keys_opencode_is_ctrl_c() {
        assert_eq!(harness_exit_keys("opencode"), Some(&["ctrl+c"][..]));
        assert_eq!(harness_exit_keys("oc"), Some(&["ctrl+c"][..]));
        assert_eq!(harness_exit_keys("pi"), None);
        assert_eq!(harness_exit_keys("claude"), None);
        assert_eq!(harness_exit_keys("mystery"), None);
    }

    /// bd-0jaqn gate 38: Ctrl+C printed opencode's quit banner (logo plus
    /// "Session / Continue" lines, no input box), and the relaunch typed the
    /// resume into the void behind it — the shell was not back yet, so the
    /// pane sat on the banner forever and no plugin ever came live. The
    /// banner reads Shell (no TUI chrome), which is exactly the trap: the
    /// screen alone cannot tell the shell is back. Typing additionally needs
    /// the plane to report the harness gone (see relaunch_step test).
    #[test]
    fn relaunch_foreground_reads_the_quit_banner_as_shell() {
        let tail = std::fs::read_to_string(format!(
            "{}/tests/fixtures/pane-screens/opencode/quit-banner-no-prompt.txt",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("quit banner fixture");
        assert_eq!(
            relaunch_foreground("opencode", &tail),
            RelaunchForeground::Shell,
            "the quit banner has no input box: screen-only logic calls it shell-ready"
        );
    }

    /// Gate 40: after Ctrl+C the pane's root process (sh -c opencode) is
    /// gone, so the banner is a dead frame and typing lands in the void —
    /// even though the screen reads Shell. The step decides from the
    /// plane's foreground report, not pixels alone.
    #[test]
    fn relaunch_step_decides_from_plane_facts_not_pixels() {
        use PaneLiveness::*;
        use RelaunchStep::*;
        // A live shell owns the pane even if the pixels lag behind it.
        assert_eq!(relaunch_step(RelaunchForeground::Shell, Released), Retype);
        assert_eq!(
            relaunch_step(RelaunchForeground::HarnessTui, Released),
            Retype
        );
        // No probe on this backend: the screen frame decides, as before.
        assert_eq!(relaunch_step(RelaunchForeground::Shell, Unprobed), Retype);
        assert_eq!(
            relaunch_step(RelaunchForeground::HarnessTui, Unprobed),
            ExitKeys
        );
        // Dead or foreign pane (gate 40): never type into the void.
        assert_eq!(relaunch_step(RelaunchForeground::Shell, Unknown), Respawn);
        assert_eq!(
            relaunch_step(RelaunchForeground::HarnessTui, Unknown),
            Respawn
        );
        // Live harness: quit it first, or let the exit land.
        assert_eq!(
            relaunch_step(RelaunchForeground::HarnessTui, Owned),
            ExitKeys
        );
        assert_eq!(relaunch_step(RelaunchForeground::Shell, Owned), Wait);
    }
}
