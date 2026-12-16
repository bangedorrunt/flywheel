//! `flywheel crew` subcommand types (split from `main.rs`, bd-qbi8).

use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use serde_json::{Value, json};
use std::process::Command;

use crate::config::Config;
use crate::hc::Client;
use crate::output::print_json;
use crate::state::EventKind;
use std::time::Duration;

/// ADR-0010 D7 crew plane: workflow preview + lifecycle verbs.
#[derive(Subcommand, Debug)]
pub(crate) enum CrewCmd {
    /// Preview the auto-crew a workflow would spawn (crew: auto)
    Preview {
        /// workflow name (built-in or catalog)
        name: String,
    },
    /// Lifecycle verbs for a spawned agent pane. NO arbitrary-text entry
    /// point: interrupt|exit|relaunch are the whole surface (ADR-0010 D7).
    Control {
        project: String,
        /// the pane target (hc agent name, kind short, or pane id)
        pin: String,
        #[command(subcommand)]
        verb: ControlVerbCmd,
    },
    /// High-level dispatch: gift-wrap the prompt into toron mail, stamp it on
    /// the mail log, and deliver a compliant wake line into the target pane.
    Prompt {
        /// target agent pin / pane identity
        pin: String,
        /// task prompt body (stamped on the mail log)
        prompt: String,
        /// project slug
        #[arg(long)]
        project: String,
        /// sender identity (mail `--as`)
        #[arg(long = "as")]
        r#as: Option<String>,
        /// mark the dispatch urgent (mail importance + urgent wake line)
        #[arg(long)]
        urgent: bool,
        /// the work-ledger bead this prompt is about. Rides `corr`, so a later
        /// prompt for the SAME bead supersedes the queued one (bd-0uzrq.11).
        #[arg(long)]
        bead: Option<String>,
    },
    /// The crew's structured reply: closes the brief, wakes the captain once
    /// (deferred if the captain is busy), and is safe to replay (bd-0uzrq.4).
    Done {
        /// the brief id the dispatch carried (`Brief id: <id>`)
        brief: String,
        /// free-text proof (kept, but untyped — prefer --receipt-json)
        #[arg(long)]
        receipt: Option<String>,
        /// typed flywheel-crew-receipt.v1 file, or `-` for stdin
        #[arg(long)]
        receipt_json: Option<String>,
        /// project slug
        #[arg(long)]
        project: String,
        /// report as this pin (`--as`)
        #[arg(long = "as")]
        r#as: Option<String>,
    },
    /// Land every bead in a brief's typed receipt via `ship land` (bd-bi0mv).
    Land {
        /// the brief id whose typed receipt names the beads
        brief: String,
        /// the green proof receipt passed to `ship land --receipt`
        #[arg(long)]
        proof_receipt: std::path::PathBuf,
        /// project slug for the reservation release
        #[arg(long)]
        project: Option<String>,
        /// agent pin releasing reservations (`--as`)
        #[arg(long = "as")]
        r#as: Option<String>,
    },
    /// Open briefs per pin, with their age. A silent crew is a row here.
    Inbox {
        /// project slug
        #[arg(long)]
        project: String,
        /// only briefs with no reply yet
        #[arg(long)]
        open: bool,
        /// one crew's outstanding briefs
        #[arg(long)]
        pin: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Relaunch every seat whose pane dropped to a shell (e.g. after a rex
    /// server restart) with its recorded session. Live harnesses are never
    /// touched; panes with no seat row are reported and skipped.
    ResumeAll {
        /// project slug
        project: String,
        /// print the plan without typing or respawning
        #[arg(long)]
        dry_run: bool,
    },
}

/// The three control verbs (postconditions asserted in src/control.rs).
#[derive(Subcommand, Debug)]
pub(crate) enum ControlVerbCmd {
    /// Cancel the current tool call (Escape only — kill-style keys stay off
    /// this plane). Confirmed only when the composer is provably empty.
    Interrupt,
    /// Stop the agent pane. Reservations + dirty files preserved.
    Exit,
    /// Journaled relaunch: checkpoint the spawn record, stop, launch the
    /// same pin with an incarnation token; rollback on launch failure.
    Relaunch,
}

/// `flywheel crew` — preview + lifecycle control plane. Preview mirrors the
/// `workflow crew <name>` report; control has NO arbitrary-text entry point
/// (interrupt|exit|relaunch are the whole surface).
pub(crate) fn cmd_crew(cfg: &Config, cmd: &CrewCmd) -> Result<()> {
    match cmd {
        CrewCmd::Preview { name } => {
            let project_root = crate::project_dir(cfg, "flywheel");
            let all = crate::workflow_catalog::all_workflows_merged(Some(&project_root))?;
            let picked = crate::workflow_catalog::pick_workflow(&all, name.as_str())
                .map_err(|e| anyhow!("{e}"))?;
            let wf = &picked.0;
            let resolve = |sub: &str| all.get(sub).map(|(w, _)| w.clone());
            let packed = crate::packed_from_flag(cfg, wf, &resolve, None, None)?;
            let members: Vec<Value> = packed
                .members
                .iter()
                .map(|(role, count)| json!({ "role": role, "count": count }))
                .collect();
            if members.is_empty() {
                println!("workflow {name} has no crew (crew omitted or no profile refs)");
                return Ok(());
            }
            print_json(&json!({
                "workflow": name,
                "crew": members,
                "budget": packed.budget,
                "cap": packed.cap,
                "unique": packed.unique,
                "aliases": packed.aliases,
                "announce": packed.announce(name),
            }));
            Ok(())
        }
        CrewCmd::Control { project, pin, verb } => cmd_crew_control(cfg, project, pin, verb),
        CrewCmd::Prompt {
            pin,
            prompt,
            project,
            r#as,
            urgent,
            bead,
        } => cmd_crew_prompt(
            cfg,
            project,
            pin,
            prompt,
            r#as.as_deref(),
            *urgent,
            bead.as_deref(),
        ),
        CrewCmd::Done {
            brief,
            receipt,
            receipt_json,
            project,
            r#as,
        } => cmd_crew_done(
            cfg,
            project,
            brief,
            receipt.as_deref(),
            receipt_json.as_deref(),
            r#as.as_deref(),
        ),
        CrewCmd::Land {
            brief,
            proof_receipt,
            project,
            r#as,
        } => cmd_crew_land(
            cfg,
            brief,
            proof_receipt,
            project.as_deref(),
            r#as.as_deref(),
        ),
        CrewCmd::Inbox {
            project,
            open,
            pin,
            json,
        } => cmd_crew_inbox(cfg, project, *open, pin.as_deref(), *json),
        CrewCmd::ResumeAll { project, dry_run } => cmd_crew_resume_all(cfg, project, *dry_run),
    }
}

/// The rex arm: resolve through the selected plane. `exit` is real
/// (`pane_close`); the key-injection verbs are hc-only today and must say so
/// with the working alternative, never a false "no swarm".
fn cmd_crew_control_rex(
    cfg: &Config,
    project: &str,
    pin: &str,
    verb: &ControlVerbCmd,
) -> Result<()> {
    let backend = crate::backend::factory::multiplexer_backend(cfg)?;
    let ws_id = crate::find_workspace_dyn(&*backend, project)?;
    let targets = crate::resolve_agents_dyn(&*backend, &ws_id, project, pin)?;
    if targets.len() != 1 {
        bail!(
            "crew control targets ONE pane — '{pin}' resolved {} ({}); name one pin",
            targets.len(),
            targets
                .iter()
                .filter_map(|a| a.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let a = &targets[0];
    let name = a.name.clone().unwrap_or_else(|| a.pane_id.clone());
    match *verb {
        ControlVerbCmd::Exit => {
            backend
                .pane_close(&a.pane_id)
                .map_err(|e| anyhow!("pane.close for {name} ({}): {e}", a.pane_id))?;
            println!(
                "exited {name} ({}) — reservations + dirty files preserved",
                a.pane_id
            );
            crate::log(
                project,
                EventKind::Interrupt,
                json!({ "to": pin, "verb": "exit", "pane": a.pane_id, "plane": "crew-control" }),
            );
        }
        ControlVerbCmd::Interrupt => bail!(
            "crew control interrupt needs hc key injection; on rex cancel the tool call with              `rex send-key {pane} escape` (pane {name})",
            pane = a.pane_id,
            name = name
        ),
        ControlVerbCmd::Relaunch => relaunch_seat_on_rex(cfg, project, pin, &a.pane_id, &name)?,
    }
    Ok(())
}

/// How many times relaunch sends the harness quit key before giving up: the
/// first press quits a clean TUI, the second covers confirm dialogs and
/// non-empty-box variants. Anything still showing TUI chrome afterwards is
/// a typed failure, never a blind type.
const RELAUNCH_EXIT_ATTEMPTS: u32 = 2;
/// Settle time after each quit keypress so the TUI teardown (or dialog)
/// renders before the next screen read.
const RELAUNCH_EXIT_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);
/// Upper bound on decide-loop iterations: up to two exit-key sends, settle
/// waits while the harness dies, then the terminal action (retype into a
/// live shell, respawn into a fresh pane, or fail loud). Gate 40: a dead
/// pane's quit banner reads Shell forever, so the loop must end in a fresh
/// pane or a loud refusal — never in typing into the void.
const RELAUNCH_DECIDE_ATTEMPTS: u32 = 8;

/// bd-0jaqn S15: relaunch on rex when the seat pane's foreground may be a
/// stale harness TUI instead of a shell. Typing the resume launch into a
/// TUI box never executes, so detect the TUI frame first, exit it with the
/// harness's own quit key, wait for the shell to come back, then run the
/// recorded session launch in the same pane (same construction as `seat
/// resume`). A pane that is already a shell skips the exit and relaunches
/// straight away. Never kills: a TUI we cannot exit stays a loud typed
/// failure with the screen tail attached.
#[allow(clippy::too_many_lines)]
fn relaunch_seat_on_rex(
    cfg: &Config,
    project: &str,
    pin: &str,
    pane: &str,
    name: &str,
) -> Result<()> {
    let backend = crate::backend::factory::multiplexer_backend(cfg)?;
    // Same seat record lookup as `seat resume`: live seats first, then the
    // resumable shelf (a kill -KILLed seat keeps its row; only the client
    // process is gone).
    let (seat_project, seat, archived) = match crate::state::find_seat_by_pin(pin) {
        Some((project, seat)) => (project, seat, false),
        None => crate::state::find_resumable_by_pin(pin)
            .map(|(project, seat)| (project, seat, true))
            .ok_or_else(|| anyhow!("relaunch: no live or resumable seat for {pin}"))?,
    };
    let harness = seat
        .harness
        .clone()
        .ok_or_else(|| anyhow!("relaunch: seat {pin} recorded no harness"))?;
    let mut screen = capture_pane_text(&*backend, pane).map_err(|e| {
        anyhow!("relaunch: cannot read pane {pane} for {pin}; refusing to type blind ({e:#})")
    })?;
    if archived {
        crate::state::restore_resumable(&seat_project, pin)?;
    }
    // One value for every launch path (bd-0jaqn): load the seat setup (or
    // derive-and-persist it for a pre-setup seat) and launch only from it.
    // `project` is the CLI slug — the spawn-time identity the setup carries.
    // `seat_project` is only the registry file stem (lookup key only).
    let state_dir = crate::config::state_dir();
    let edge = crate::seat_setup::gather_edge(&harness, &state_dir);
    let mut setup = crate::seat_setup::setup_for_pin(
        &state_dir,
        &crate::state::effective_registry_root(),
        &seat_project,
        &seat,
        Some(project),
        &edge,
    )?;
    // A seat the hook never recorded a session for re-identifies its session
    // from the harness instead of dying on "recorded no session id".
    crate::seat_resume::ensure_harness_session(
        cfg,
        Some(&*backend),
        Some(pane),
        &setup.project_slug.clone(),
        seat.mail_identity.as_deref().unwrap_or(pin),
        &mut setup,
    )?;
    let build = crate::seat_resume::resume_launch_build(
        cfg,
        &crate::events_tokens::ToronTokenCli {
            bin: std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string()),
        },
        &setup,
    )?;
    let command = build.command;
    // Decide loop (bd-0jaqn S15, gates 37-40): each iteration re-reads the
    // screen frame plus the plane's foreground report and acts on the pair.
    // A live shell takes the typed resume; a TUI takes its own quit key; a
    // dead pane (gate 40: sh -c exits with opencode, leaving the quit banner
    // as a dead frame) gets a fresh pane instead of keystrokes into the
    // void. Bounded: no branch loops forever.
    let mut keys_sent = 0u32;
    for _ in 0..RELAUNCH_DECIDE_ATTEMPTS {
        let foreground = crate::seat_resume::relaunch_foreground(&harness, &screen);
        let liveness = probe_pane_liveness(&*backend, pane, &harness, pin);
        match crate::seat_resume::relaunch_step(foreground, liveness) {
            crate::seat_resume::RelaunchStep::Retype => {
                if keys_sent > 0 {
                    println!("relaunched {name}: exited stale {harness} TUI first");
                }
                type_resume_into_shell(
                    &*backend,
                    &RetypeSpec {
                        project,
                        stem: &seat_project,
                        pin,
                        pane,
                        name,
                        harness: &harness,
                        op: "crew-control relaunch",
                    },
                    &command,
                )?;
                return Ok(());
            }
            crate::seat_resume::RelaunchStep::Respawn => {
                if keys_sent > 0 {
                    println!("relaunched {name}: exited stale {harness} TUI first");
                }
                return respawn_seat_in_fresh_shell(
                    &*backend,
                    cfg,
                    project,
                    &seat_project,
                    &seat,
                    pin,
                    pane,
                    name,
                    &command,
                );
            }
            crate::seat_resume::RelaunchStep::ExitKeys => {
                if keys_sent >= RELAUNCH_EXIT_ATTEMPTS {
                    bail!(
                        "relaunch: {harness} TUI still owns pane {pane} for {pin} after its own exit keys; refusing to type into it (screen tail:\n{screen})"
                    );
                }
                let keys = crate::seat_resume::harness_exit_keys(&harness).ok_or_else(|| {
                    anyhow!(
                        "relaunch: a {harness} TUI owns pane {pane} for {pin} and I know no exit key for {harness}; refusing to type the resume into it (exit the TUI first)"
                    )
                })?;
                backend.agent_send_keys(pane, keys).map_err(|e| {
                    anyhow!("relaunch: cannot send exit keys to pane {pane} for {pin}: {e:#}")
                })?;
                keys_sent += 1;
            }
            crate::seat_resume::RelaunchStep::Wait => {
                eprintln!(
                    "relaunch: {pin} not ready on pane {pane} (screen {foreground:?}, plane {liveness:?}); settling before re-reading"
                );
            }
        }
        std::thread::sleep(RELAUNCH_EXIT_SETTLE);
        screen = capture_pane_text(&*backend, pane)
            .map_err(|e| anyhow!("relaunch: lost pane {pane} for {pin} while settling ({e:#})"))?;
    }
    bail!(
        "relaunch: {pin} never became ready on pane {pane} (screen tail:\n{screen}); refusing to type blind"
    );
}

/// Type the recorded resume command into a shelled pane: rebind the seat
/// row, run the command, report. Shared by single-seat relaunch (the Retype
/// arm) and crew resume-all, so both report identically.
/// What a typed resume needs besides the command itself: identity,
/// placement, and the reporting labels.
struct RetypeSpec<'a> {
    project: &'a str,
    stem: &'a str,
    pin: &'a str,
    pane: &'a str,
    name: &'a str,
    harness: &'a str,
    op: &'a str,
}

fn type_resume_into_shell(
    backend: &dyn crate::backend::MultiplexerBackend,
    spec: &RetypeSpec,
    command: &str,
) -> Result<()> {
    crate::cmd::swarm::seat_adopt(spec.stem, Some(spec.pin), spec.pane, None)?;
    backend.pane_run(spec.pane, command).with_context(|| {
        format!(
            "relaunch: pane_run failed for {} ({})",
            spec.name, spec.pane
        )
    })?;
    println!(
        "relaunched {} ({}) with its recorded {} session",
        spec.name, spec.pane, spec.harness
    );
    crate::log(
        spec.project,
        EventKind::Respawn,
        json!({ "op": spec.op, "name": spec.name, "pane_id": spec.pane, "harness": spec.harness }),
    );
    Ok(())
}

/// `flywheel crew resume-all`: after a plane restart drops every pane to a
/// shell, bring back each seat whose pane is still live but shell-owned, in
/// place, with its recorded session. Live harnesses are never touched;
/// seats with no live pane, no recorded session, or an ambiguous target
/// are reported and skipped. A workspace with no live panes at all is not
/// an error — those seats need fresh panes (`flywheel seat resume --all`).
pub(crate) fn cmd_crew_resume_all(cfg: &Config, project: &str, dry_run: bool) -> Result<()> {
    let backend = crate::backend::factory::multiplexer_backend(cfg)?;
    let ws_id = match crate::find_workspace_dyn(&*backend, project) {
        Ok(ws) => ws,
        Err(e) => {
            println!("crew resume-all: {e:#}");
            println!(
                "crew resume-all: seats with no live pane need fresh panes: flywheel seat resume --all --project {project}"
            );
            return Ok(());
        }
    };
    let registry = crate::state::load_spawn_registry(project);
    let pins: Vec<String> = registry
        .iter()
        .filter_map(|e| e.mail_identity.clone())
        .filter(|p| !p.trim().is_empty())
        .collect();
    if pins.is_empty() {
        println!("crew resume-all: no seats registered for {project}");
        return Ok(());
    }
    let mut observed = Vec::new();
    for pin in &pins {
        let agents = match crate::resolve_agents_dyn(&*backend, &ws_id, project, pin) {
            Ok(targets) if targets.len() == 1 => targets,
            Ok(targets) => {
                println!(
                    "crew resume-all: skip {pin}: resolved {} live panes, need exactly one",
                    targets.len()
                );
                continue;
            }
            Err(e) => {
                println!("crew resume-all: skip {pin}: {e:#}");
                continue;
            }
        };
        let pane = agents[0].pane_id.clone();
        let entry = registry
            .iter()
            .find(|e| e.mail_identity.as_deref() == Some(pin.as_str()))
            .cloned();
        let harness = entry
            .as_ref()
            .and_then(|e| e.harness.clone())
            .unwrap_or_default();
        let screen = match capture_pane_text(&*backend, &pane) {
            Ok(s) => s,
            Err(e) => {
                println!("crew resume-all: skip {pin}: cannot read pane {pane} ({e:#})");
                continue;
            }
        };
        observed.push(ResumeSeat {
            pin: pin.clone(),
            pane: pane.clone(),
            session: entry.as_ref().and_then(|e| e.harness_session.clone()),
            foreground: crate::seat_resume::relaunch_foreground(&harness, &screen),
            liveness: probe_pane_liveness(&*backend, &pane, &harness, pin),
        });
    }
    let state_dir = crate::config::state_dir();
    for action in resume_all_plan(observed) {
        match action {
            ResumeAllAction::Retype {
                pin,
                pane,
                session: _,
            } => {
                let entry = registry
                    .iter()
                    .find(|e| e.mail_identity.as_deref() == Some(pin.as_str()));
                let Some(entry) = entry else {
                    println!("crew resume-all: skip {pin}: seat left the registry mid-sweep");
                    continue;
                };
                if dry_run {
                    println!("crew resume-all: {pin} on {pane} would resume its recorded session");
                    continue;
                }
                let edge = crate::seat_setup::gather_edge(
                    entry.harness.as_deref().unwrap_or(""),
                    &state_dir,
                );
                let mut setup = match crate::seat_setup::setup_for_pin(
                    &state_dir,
                    &crate::state::effective_registry_root(),
                    &crate::state::spawn_registry_key(project),
                    entry,
                    Some(project),
                    &edge,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        println!("crew resume-all: skip {pin}: cannot build launch setup ({e:#})");
                        continue;
                    }
                };
                if let Err(e) = crate::seat_resume::ensure_harness_session(
                    cfg,
                    Some(&*backend),
                    Some(pane.as_str()),
                    &setup.project_slug.clone(),
                    entry.mail_identity.as_deref().unwrap_or(&entry.name),
                    &mut setup,
                ) {
                    println!("crew resume-all: skip {pin}: {e:#}");
                    continue;
                }
                let build = match crate::seat_resume::resume_launch_build(
                    cfg,
                    &crate::events_tokens::ToronTokenCli {
                        bin: std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string()),
                    },
                    &setup,
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        println!(
                            "crew resume-all: skip {pin}: cannot build relaunch command ({e:#})"
                        );
                        continue;
                    }
                };
                if let Err(e) = type_resume_into_shell(
                    &*backend,
                    &RetypeSpec {
                        project,
                        stem: &crate::state::spawn_registry_key(project),
                        pin: &pin,
                        pane: &pane,
                        name: &entry.name,
                        harness: &setup.harness,
                        op: "crew resume-all",
                    },
                    &build.command,
                ) {
                    println!("crew resume-all: {pin} failed: {e:#}");
                }
            }
            ResumeAllAction::Skip { pin, why } => {
                println!("crew resume-all: skip {pin}: {why}");
            }
        }
    }
    Ok(())
}

/// One seat's resume-all input: identity, placement, harness, and what the
/// plane reports for the pane right now. A server restart drops panes to a
/// shell while blocks (and their screen frames) survive; that is exactly
/// the state this struct captures for the planner below.
#[derive(Debug, Clone)]
pub(crate) struct ResumeSeat {
    pub pin: String,
    pub pane: String,
    pub session: Option<String>,
    pub foreground: crate::seat_resume::RelaunchForeground,
    pub liveness: crate::seat_resume::PaneLiveness,
}

/// One seat's resume-all decision: retype the recorded resume into the
/// shelled pane, or leave it alone with the reason reported.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ResumeAllAction {
    Retype {
        pin: String,
        pane: String,
        session: String,
    },
    Skip {
        pin: String,
        why: String,
    },
}

/// Pure plan for `flywheel crew resume-all`: every seat whose pane dropped
/// to a shell comes back with its recorded session; live harnesses are
/// never touched, and a seat with no recorded session is a loud skip, not
/// a guessed resume. The shell test is the same decide rule single-seat
/// relaunch uses (`RelaunchStep::Retype`), so the two doors cannot drift.
pub(crate) fn resume_all_plan(seats: Vec<ResumeSeat>) -> Vec<ResumeAllAction> {
    seats
        .into_iter()
        .map(|s| {
            let dropped = matches!(
                crate::seat_resume::relaunch_step(s.foreground, s.liveness),
                crate::seat_resume::RelaunchStep::Retype
            );
            match (dropped, s.session.filter(|id| !id.trim().is_empty())) {
                (true, Some(session)) => ResumeAllAction::Retype {
                    pin: s.pin,
                    pane: s.pane,
                    session,
                },
                (true, None) => ResumeAllAction::Skip {
                    pin: s.pin.clone(),
                    why: format!(
                        "seat {} dropped to a shell with no recorded session id; bind one explicitly: flywheel seat adopt {} --pane {} --session <id>",
                        s.pin, s.pin, s.pane,
                    ),
                },
                (false, _) => ResumeAllAction::Skip {
                    pin: s.pin,
                    why: "pane is not a dropped shell; left alone".to_string(),
                },
            }
        })
        .collect()
}

/// Read the pane's foreground program through the plane (bd-0jaqn gate 40):
/// a seat pane's root process is the seat command itself, so after Ctrl+C
/// the pane is dead and keeps its last frame — typing there lands in the
/// void. `Owned` means the harness is alive; `Released` means a shell (or
/// another known program) owns the pane; `Unknown` means no recognised
/// program in front (dead or foreign pane — never type blind); `Unprobed`
/// means this backend has no liveness probe, so the screen decides.
fn probe_pane_liveness(
    backend: &dyn crate::backend::MultiplexerBackend,
    pane: &str,
    harness: &str,
    pin: &str,
) -> crate::seat_resume::PaneLiveness {
    use crate::seat_resume::PaneLiveness;
    match backend.agent_alive(pane, &crate::harness_registry::canonical(harness)) {
        Ok(Some(true)) => PaneLiveness::Owned,
        Ok(Some(false)) => PaneLiveness::Released,
        Ok(None) => {
            eprintln!(
                "relaunch: liveness probe for {pin} found no known program in front of pane {pane}; treating the pane as dead rather than shell-ready"
            );
            PaneLiveness::Unknown
        }
        Err(e) if e.code() == &toron_plane::backend::error::BackendErrorCode::Unsupported => {
            PaneLiveness::Unprobed
        }
        Err(e) => {
            eprintln!(
                "relaunch: liveness probe for {pin} failed ({e:#}); treating the pane as dead rather than typing blind"
            );
            PaneLiveness::Unknown
        }
    }
}

/// Start the seat's recorded launch in a fresh shell pane and rebind the pin
/// to it (bd-0jaqn gate 40): the dead pane's root process is gone — its last
/// frame is all that remains — so typing there lands in the void. The fresh
/// pane is a real login shell (verified shell-ready before typing), so the
/// same resume command runs there. The dead pane is renamed away (it may
/// keep the seat's old label) and then closed.
#[allow(clippy::too_many_arguments)]
fn respawn_seat_in_fresh_shell(
    backend: &dyn crate::backend::MultiplexerBackend,
    cfg: &Config,
    project: &str,
    seat_project: &str,
    seat: &crate::state::SpawnEntry,
    pin: &str,
    dead_pane: &str,
    name: &str,
    command: &str,
) -> Result<()> {
    let harness = seat.harness.as_deref().unwrap_or("unknown");
    // Anchor the split to the dead pane so the replacement lands in place.
    // `project` is the CLI slug (the real workspace dir); the registry stem
    // is not a resolvable project path.
    let dir = crate::utf8_path(&crate::project_dir(cfg, project), "project dir")?;
    let split = backend.pane_split(dead_pane, "down", Some(&dir)).map_err(|e| {
        anyhow!("relaunch: cannot split a fresh pane off dead pane {dead_pane} for {pin} ({e:#}); refusing to type into the void")
    })?;
    crate::pane::wait_rex_shell_ready(
        backend,
        &split.pane_id,
        name,
        &split.pane_id,
        std::time::Duration::from_secs(15),
    )
    .with_context(|| {
        format!(
            "relaunch: fresh pane {} for {pin} never became a shell; refusing to type blind",
            split.pane_id
        )
    })?;
    backend
        .pane_run(&split.pane_id, command)
        .with_context(|| format!("relaunch: pane_run failed for {name} ({})", split.pane_id))?;
    crate::cmd::swarm::seat_adopt(seat_project, Some(pin), &split.pane_id, None)?;
    // The dead pane may keep the seat's pin label: rename it away first so
    // later `crew control <pin>` resolves to the fresh pane, then close it.
    // Both renames are fail-closed (an ambiguous pane set must not stand);
    // the close itself is best-effort hygiene after the rebind.
    if let Err(e) = backend.agent_rename(dead_pane, Some(&format!("superseded-{pin}"))) {
        bail!(
            "relaunch: new seat for {pin} runs in {} but the dead pane {dead_pane} keeps its name ({e:#}); refusing to leave two panes for one pin",
            split.pane_id
        );
    }
    if let Err(e) = backend.agent_rename(&split.pane_id, Some(pin)) {
        bail!(
            "relaunch: new seat for {pin} runs in {} but it cannot take the pin name ({e:#})",
            split.pane_id
        );
    }
    crate::bind_pane_mail_identity(
        cfg,
        project,
        name,
        &split.pane_id,
        seat.mail_identity.as_deref(),
    );
    if let Ok(mail) = crate::backend::mail_backend(cfg)
        && let Some(key) = crate::project_dir(cfg, project).to_str()
        && let Err(e) = crate::backend::run_mail(mail.clear_pane_identity(key, dead_pane))
    {
        eprintln!("relaunch: warn: mail clear_pane_identity failed for {dead_pane}: {e}");
    }
    if let Err(e) = backend.pane_close(dead_pane) {
        eprintln!(
            "relaunch: warn: dead pane {dead_pane} for {pin} would not close ({e:#}); it no longer owns the pin"
        );
    }
    println!(
        "relaunched {name} in a fresh pane ({}) with its recorded {harness} session; retired dead pane {dead_pane}",
        split.pane_id
    );
    crate::log(
        project,
        EventKind::Respawn,
        json!({ "op": "crew-control relaunch", "name": name, "pane_id": split.pane_id, "harness": harness, "retired_pane": dead_pane }),
    );
    Ok(())
}

/// Read one screen tail from the plane; `None`/error text never counts as a
/// shell, so a failed capture fails the relaunch closed instead of typing
/// into an unseen pane.
fn capture_pane_text(
    backend: &dyn crate::backend::MultiplexerBackend,
    pane: &str,
) -> Result<String> {
    let reply = backend
        .agent_read(pane, "screen", 120)
        .map_err(|e| anyhow!("{e:#}"))?;
    reply
        .get("text")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("capture returned no screen text"))
}

/// Marker-prefixed relaunch prime: the worker's handler template tells
/// control-plane prompts from captain payloads by the U+2063 + FLYWHEEL_OP:
/// prefix (byte-checked round-trip in src/control.rs tests).
fn relaunch_prime_line(name: &str, pin: Option<&str>, token: &str) -> String {
    crate::control::op_prompt(&format!(
        "CREW CONTROL relaunch: pane for {name} was recreated by the control plane \
         (incarnation {token}). Re-anchor to your current task and re-ack the \
         doorbell; your mail identity is {}.",
        pin.unwrap_or(name)
    ))
}

fn cmd_crew_control(cfg: &Config, project: &str, pin: &str, verb: &ControlVerbCmd) -> Result<()> {
    // ADR-0045: the pane plane is rex-first. The hc client below cannot see a
    // rex workspace, so the door answered "no flywheel swarm" while the panes
    // were live. Resolve through the same door `status` trusts.
    if crate::pane::rex_door_selected(cfg) {
        return cmd_crew_control_rex(cfg, project, pin, verb);
    }
    let mut c = Client::connect(Some(&cfg.socket_path()))?;
    let ws_id = crate::find_workspace(&mut c, project)?;
    let targets = crate::resolve_agents(&mut c, &ws_id, project, pin)?;
    if targets.len() != 1 {
        bail!(
            "crew control targets ONE pane — '{pin}' resolved {} ({}); name one pin",
            targets.len(),
            targets
                .iter()
                .filter_map(|a| a.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let a = &targets[0];
    let name = a
        .name
        .clone()
        .unwrap_or_else(|| crate::agent_target(a).to_string());
    match *verb {
        ControlVerbCmd::Interrupt => {
            let status = crate::hc::parse_agent_status(a.agent_status.as_str())
                .unwrap_or(crate::hc::AgentStatus::Unknown);
            let plan = crate::control::interrupt_plan(status);
            c.agent_send_keys(crate::agent_target(a), plan.keys)?;
            let verdict = if plan.confirmed {
                "confirmed (composer provably empty)"
            } else {
                "UNCONFIRMED (agent was working — re-check the pane)"
            };
            println!("interrupted {name} — cancel {verdict}");
            crate::log(
                project,
                EventKind::Interrupt,
                json!({ "to": pin, "keys": plan.keys, "confirmed": plan.confirmed, "plane": "crew-control" }),
            );
        }
        ControlVerbCmd::Exit => {
            c.terminal_kill(&a.pane_id)
                .map(|_| ())
                .with_context(|| format!("terminal.kill for {name} ({})", a.pane_id))?;
            let _ = c.terminal_rm(&a.pane_id);
            println!(
                "exited {name} ({}) — reservations + dirty files preserved",
                a.pane_id
            );
            crate::log(
                project,
                EventKind::State,
                json!({ "op": "crew-control exit", "name": name, "pane_id": a.pane_id }),
            );
        }
        ControlVerbCmd::Relaunch => {
            let registry = crate::state::load_spawn_registry(project);
            let old = registry
                .iter()
                .find(|e| e.name == name || e.pane_id == a.pane_id)
                .cloned()
                .ok_or_else(|| anyhow!("{name} ({}) not in the spawn registry — relaunch reconstructs the launch from the registry profile row", a.pane_id))?;
            let catalog = crate::profile::ProfileCatalog::load()?;
            let profile = old.profile.as_ref().ok_or_else(|| anyhow!(
                "{name} has no profile row — crew-control relaunch reconstructs launch args from the profile; re-spawn instead (flywheel spawn {project})"
            ))?;
            let p = catalog
                .get(profile)
                .ok_or_else(|| anyhow!("unknown profile '{profile}' (flywheel profile list)"))?;
            let kind = old.harness.clone().unwrap_or_else(|| p.harness.clone());
            // bd-0jaqn gate 45: relaunch from the seat's recorded setup
            // (private server + recorded session + plugin/card args),
            // never bare profile argv. Legacy seats derive + persist.
            let setup = crate::seat_setup::setup_for_pin(
                &crate::config::state_dir(),
                &crate::state::effective_registry_root(),
                &crate::state::spawn_registry_key(project),
                &old,
                Some(project),
                &crate::seat_setup::gather_edge(&kind, &crate::config::state_dir()),
            )?;
            let plan = crate::profile_launch_plan(&kind, p, None)?;

            crate::control::save_relaunch_journal(project, &old)?;
            c.terminal_kill(&a.pane_id)
                .map(|_| ())
                .with_context(|| format!("stop old terminal for {name} ({})", a.pane_id))?;
            let _ = c.terminal_rm(&a.pane_id);

            let panes = c.pane_list()?;
            let root = panes
                .first()
                .ok_or_else(|| anyhow!("workspace {ws_id} has no panes"))?;
            let mail_identity = old.mail_identity.clone();
            let mut pane_env = crate::hc::plane_launch_env(cfg, mail_identity.as_deref());
            if let Some(m) = &plan.env_model_pin {
                crate::hc::apply_opencode_model_pin(&mut pane_env, m)?;
            }
            let dir = crate::project_dir(cfg, project);
            let new_pane = crate::hc::pane_split(
                &c,
                &root.pane_id,
                "down",
                Some(&crate::utf8_path(&dir, "workspace dir")?),
                Some(&pane_env),
            )?;
            let pane_id = new_pane.pane_id.clone();
            let shell_ready = crate::hc::wait_shell_prompt(&c, &pane_id, Duration::from_secs(15));
            if !shell_ready {
                eprintln!(
                    "flywheel: warn: shell for {name} ({pane_id}) did not render a prompt \
                     within 15s — the launch command may be mangled by the booting shell"
                );
            }
            let launch = crate::start_agent_with_retry(
                &mut c,
                &name,
                &kind,
                &pane_id,
                crate::seat_setup::SeatLaunch::resume(&setup),
            );
            match crate::control::relaunch_decide(launch.is_ok()) {
                crate::control::RelaunchAction::Commit => {
                    let _ = launch.with_context(|| format!("launch {name} ({kind})"))?;
                    let _ = crate::hc::wait_agent_foreground(
                        &c,
                        &pane_id,
                        &kind,
                        &name,
                        Duration::from_secs(15),
                    );
                    let mut entries = crate::state::load_spawn_registry(project);
                    if let Some(e) = entries
                        .iter_mut()
                        .find(|e| e.name == name || e.pane_id == old.pane_id)
                    {
                        e.pane_id = pane_id.clone();
                        e.incarnation += 1;
                    }
                    crate::state::save_spawn_registry(project, &entries)?;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let token = crate::control::incarnation_token(&old, now);
                    crate::prime_line_via_send_text(
                        &mut c,
                        &pane_id,
                        &relaunch_prime_line(&name, mail_identity.as_deref(), &token),
                    );
                    crate::control::clear_relaunch_journal(project)?;
                    println!(
                        "relaunched {name} → {pane_id} (incarnation {token}; reservations + dirty preserved)"
                    );
                    crate::log(
                        project,
                        EventKind::Respawn,
                        json!({ "op": "crew-control relaunch", "name": name, "pane_id": pane_id, "token": token }),
                    );
                }
                crate::control::RelaunchAction::Rollback => {
                    let journal = crate::control::load_relaunch_journal(project)?
                        .ok_or_else(|| anyhow!("relaunch journal vanished mid-transaction"))?;
                    crate::control::rollback_relaunch(project, &journal)?;
                    crate::control::clear_relaunch_journal(project)?;
                    crate::log(
                        project,
                        EventKind::Respawn,
                        json!({ "op": "crew-control relaunch ROLLED BACK", "name": name, "err": format!("{:#}", launch.unwrap_err()) }),
                    );
                    bail!(
                        "relaunch of {name} failed after the stop — the prior durable record is restored; \
                         the old pane ({}) is closed and the workspace has no agent for it: re-spawn or retry",
                        old.pane_id
                    );
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptDispatch {
    pub pin: String,
    pub project: String,
    pub sender: String,
    pub prompt: String,
    pub urgent: bool,
    /// The bead this prompt is about; rides `corr` so the doorbell can
    /// supersede an older brief about the same work.
    pub bead: Option<String>,
}

impl PromptDispatch {
    pub(crate) fn subject(&self) -> String {
        format!("crew prompt for {}", self.pin)
    }

    pub(crate) fn mail_args(&self) -> Vec<String> {
        crate::toron_argv::to_strings(crate::toron_argv::mail_send(
            &self.project,
            &self.sender,
            &self.pin,
            &self.subject(),
            &self.prompt,
            &crate::toron_argv::MailOpts {
                importance: self.urgent.then_some("urgent"),
                corr: self.bead.as_deref(),
                wake: None,
            },
        ))
    }

    pub(crate) fn confirmation(&self) -> Value {
        json!({
            "pin": self.pin,
            "sent": true,
            "urgent": self.urgent,
            "project": self.project,
        })
    }
}

fn prompt_sender(cfg: &Config, r#as: Option<&str>) -> String {
    if let Some(s) = r#as.filter(|s| !s.trim().is_empty()) {
        return s.to_string();
    }
    if let Ok(s) = std::env::var("AGENT_NAME")
        && !s.trim().is_empty()
    {
        return s;
    }
    if let Some(name) = cfg
        .agent_mail
        .as_ref()
        .and_then(|m| m.name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    "agent".to_string()
}

/// Send one prompt as toron mail.
fn toron_mail_send(dispatch: &PromptDispatch) -> Result<()> {
    let args = dispatch.mail_args();
    let out = Command::new("toron")
        .args(&args)
        .output()
        .with_context(|| "run toron mail send")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "toron mail send failed for {}: {}{}",
            dispatch.pin,
            stderr.trim(),
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!(" {}", stdout.trim())
            }
        );
    }
    Ok(())
}

/// Where the brief book lives: per project, beside the other state.
fn briefs_path(project: &str) -> std::path::PathBuf {
    crate::config::state_dir()
        .join("briefs")
        .join(format!("{}.json", crate::state::state_key(project)))
}

fn load_briefs(project: &str) -> crate::crew_briefs::BriefBook {
    std::fs::read_to_string(briefs_path(project))
        .ok()
        .and_then(|body| serde_json::from_str(&body).ok())
        .unwrap_or_default()
}

/// The live brief on a bead thread, if any. The assign gate reads this:
/// a bead with a live brief is held until it is done or withdrawn.
pub(crate) fn live_brief_for_bead(project: &str, bead: &str) -> Option<crate::crew_briefs::Brief> {
    load_briefs(project).live_for_bead(bead).cloned()
}

/// The bead of this pin's live brief, used as the auto-lease reason so the
/// normal bead-close release also frees pre-edit leases (bd-lk0kt rework).
pub(crate) fn current_bead_for_pin(project: &str, pin: &str) -> Option<String> {
    load_briefs(project)
        .briefs
        .iter()
        .find(|brief| {
            brief.pin == pin && brief.closed_ts_us.is_none() && brief.withdrawn_ts_us.is_none()
        })
        .and_then(|brief| brief.bead.clone())
}

fn save_briefs(project: &str, book: &crate::crew_briefs::BriefBook) -> Result<()> {
    let path = briefs_path(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(book)?;
    crate::project_state::write_atomic(&path, body.as_bytes())
        .map_err(|e| anyhow!("save briefs: {e}"))
}

fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Record a dispatch as a brief and append the id the crew replies with.
/// On a bead thread the live brief is replaced: the new brief carries
/// `supersedes` naming the old id, and the book marks the old one
/// withdrawn so `crew inbox --open` only ever shows the live one.
fn open_brief(
    project: &str,
    pin: &str,
    subject: &str,
    bead: Option<&str>,
) -> Result<(String, Option<String>)> {
    let mut book = load_briefs(project);
    let id = format!("{}-{}", pin, now_us());
    let superseded = bead
        .and_then(|b| book.live_for_bead(b))
        .map(|b| b.id.clone());
    let brief = crate::crew_briefs::Brief {
        id: id.clone(),
        pin: pin.to_string(),
        subject: subject.to_string(),
        opened_ts_us: now_us(),
        closed_ts_us: None,
        receipt: None,
        receipt_typed: false,
        bead: bead.map(str::to_string),
        supersedes: superseded.clone(),
        withdrawn_ts_us: None,
    };
    let now = now_us();
    book.reduce(crate::crew_briefs::Msg::Opened { brief, now_us: now });
    save_briefs(project, &book)?;
    Ok((id, superseded))
}

/// The crew's structured reply (bd-0uzrq.4): close the brief, then wake the
/// captain ONCE. A busy captain defers to the project's dispatcher — the same
/// contract crews get — and a replayed reply emits nothing.
struct LiveReceiptChecks {
    project_dir: std::path::PathBuf,
}

impl crate::crew_receipt::ReceiptChecks for LiveReceiptChecks {
    fn bead_exists(&self, id: &str) -> bool {
        crate::br::Bead::exists(Some(&self.project_dir), id)
    }
    fn commit_exists(&self, repo: &std::path::Path, sha: &str) -> bool {
        crate::cmd::ship::sha_exists_in(repo, sha)
    }
    fn is_ancestor(&self, repo: &std::path::Path, ancestor: &str, descendant: &str) -> bool {
        crate::cmd::ship::is_ancestor_in(repo, ancestor, descendant)
    }
    fn commit_cites_bead(&self, repo: &std::path::Path, sha: &str, bead: &str) -> bool {
        crate::cmd::ship::commit_cites_bead(repo, sha, bead)
    }
}

fn resolve_receipt(
    cfg: &Config,
    project: &str,
    text: Option<&str>,
    json: Option<&str>,
) -> Result<(String, bool)> {
    match (text, json) {
        (Some(t), None) => Ok((t.to_string(), false)),
        (None, None) => bail!("crew done needs --receipt or --receipt-json"),
        (Some(_), Some(_)) => bail!("--receipt and --receipt-json are mutually exclusive"),
        (None, Some(source)) => {
            use std::io::Read;
            let raw = if source == "-" {
                let mut s = String::new();
                std::io::stdin()
                    .read_to_string(&mut s)
                    .map_err(|e| anyhow!("read --receipt-json -: {e}"))?;
                s
            } else {
                std::fs::read_to_string(source)
                    .map_err(|e| anyhow!("read --receipt-json {source}: {e}"))?
            };
            let checks = LiveReceiptChecks {
                project_dir: crate::project_dir(cfg, project),
            };
            let r = crate::crew_receipt::validate(&raw, &cfg.workspace_root(), project, &checks)
                .map_err(|e| anyhow!("invalid typed receipt ({e})"))?;
            Ok((crate::crew_receipt::canonical(&r), true))
        }
    }
}

fn cmd_crew_done(
    cfg: &Config,
    project: &str,
    brief: &str,
    receipt_text: Option<&str>,
    receipt_json: Option<&str>,
    r#as: Option<&str>,
) -> Result<()> {
    let (receipt, receipt_typed) = resolve_receipt(cfg, project, receipt_text, receipt_json)?;
    let mut book = load_briefs(project);
    if book.get(brief).is_none() {
        bail!("no such brief: {brief} — see `flywheel crew inbox --open --project {project}`");
    }
    if receipt_typed {
        let parsed = crate::crew_receipt::parse(&receipt)?;
        if parsed.brief_id != brief {
            bail!(
                "receipt.brief_id is {:?}, expected {brief}",
                parsed.brief_id
            );
        }
    }
    let effects = book.reduce(crate::crew_briefs::Msg::Done {
        id: brief.to_string(),
        receipt: receipt.clone(),
        now_us: now_us(),
    });
    if let Some(row) = book.briefs.iter_mut().find(|b| b.id == brief) {
        row.receipt_typed = receipt_typed;
    }
    save_briefs(project, &book)?;
    // bd-9nck5: the mail fallback's sender is an IDENTITY, not a record id.
    // The one ladder is --as → AGENT_NAME; when neither is bound, the brief's
    // own pin is the last rung. A brief id has no mail key, so using it made
    // the fallback fail after the pane wake had already failed.
    let reporter = crate::authority::select_agent_identity(r#as, &|k| std::env::var(k).ok());
    let mut wake = "replay: the brief was already closed; nothing rang".to_string();
    for effect in &effects {
        let crate::crew_briefs::Effect::WakeCaptain { id, pin } = effect;
        let reporter = reporter.clone().unwrap_or_else(|| pin.clone());
        let key = crate::project_dir_str(cfg, project)?;
        let Some(captain) = crate::state::captain_pin(project, &key) else {
            wake = "closed; no captain is bound for this project, so nothing rang".to_string();
            continue;
        };
        // bd-r4egi: the alias must name the captain, never a crew pin. A
        // crew-held alias rings that crew's pane while the real captain
        // sleeps, so warn loudly (advisory: the close still lands).
        if let Ok(binds) = crate::state::load_role_binds(project)
            && crate::captain_slot::arriver_is_crew(None, &binds, &captain)
        {
            eprintln!(
                "flywheel: warning: captain alias for {project} names crew pin {captain} — crew done rings that pane, not the real captain; rebind with `toron contact captain --pin <pin> --project {project}`"
            );
        }
        wake = send_done_reply_mail(cfg, project, &captain, brief, &receipt, &reporter)?;
        crate::log(
            project,
            EventKind::Send,
            json!({
                "op": "crew-done",
                "brief": id,
                "pin": pin,
                "from": reporter,
                "receipt": receipt,
                "wake": wake,
            }),
        );
    }
    println!("brief {brief} closed; {wake}");
    // bd-t5f0v: advisory only, and worded conditionally — a clean skip is a
    // valid answer and never blocks the close.
    let bead = book
        .get(brief)
        .and_then(|b| b.subject.split_whitespace().find(|w| w.starts_with("bd-")))
        .unwrap_or(brief);
    println!("{}", crate::cmd::ship::lesson_advisory(bead));
    if receipt_typed {
        println!(
            "next: flywheel crew land {brief} --proof-receipt <proof.json> --project {project}"
        );
    }
    // bd-lk0kt: a seat without a brief leases paths under the fallback reason;
    // the close is the only moment that can free those remaining leases.
    if let Some(pin) = book.get(brief).map(|b| b.pin.clone())
        && let Err(e) = crate::pre_edit::release_all_fallback(project, &pin)
    {
        eprintln!("flywheel: fallback pre-edit lease release failed: {e}");
    }
    Ok(())
}

/// bd-bi0mv: land every bead named in a brief's typed receipt by delegating to
/// `ship land` — there is no second close path.
fn cmd_crew_land(
    cfg: &Config,
    brief_id: &str,
    proof_receipt: &std::path::Path,
    project: Option<&str>,
    as_pin: Option<&str>,
) -> Result<()> {
    let project = project.unwrap_or("flywheel").to_string();
    let book = load_briefs(&project);
    let row = book
        .get(brief_id)
        .ok_or_else(|| anyhow!("no such brief: {brief_id}"))?;
    if !row.receipt_typed {
        bail!("brief {brief_id} has no typed receipt — close it with --receipt-json first");
    }
    let raw = row
        .receipt
        .as_deref()
        .ok_or_else(|| anyhow!("brief {brief_id} has an empty receipt"))?;
    let r = crate::crew_receipt::parse(raw)?;
    crate::crew_receipt::validate_structure(&r)?;
    let workspace_root = cfg.workspace_root();
    land_beads(&r, &workspace_root, &project, |bead, sha, repo| {
        crate::cmd::ship::ship_land(crate::cmd::ship::LandArgs {
            cfg,
            bead,
            sha,
            receipt: proof_receipt,
            project: Some(&project),
            as_pin,
            message: None,
            dir: None,
            repo: Some(repo),
            json: false,
        })
    })?;
    for b in &r.beads {
        println!("next: flywheel ship check {}", b.id);
    }
    Ok(())
}

/// Pure land plan: one call per bead with the SAME resolver validation used,
/// injected so delegation to `ship land` is testable without a live repo.
fn land_beads<F>(
    r: &crate::crew_receipt::CrewReceipt,
    workspace_root: &std::path::Path,
    project: &str,
    mut land: F,
) -> Result<()>
where
    F: FnMut(&str, &str, &std::path::Path) -> Result<()>,
{
    for b in &r.beads {
        let repo = crate::crew_receipt::resolve_repo(workspace_root, project, &b.repo)
            .map_err(|e| anyhow!("invalid typed receipt ({e})"))?;
        land(&b.id, &b.sha, &repo)?;
    }
    Ok(())
}

/// Mail the done reply to the captain; toron serve rings them.
fn send_done_reply_mail(
    cfg: &Config,
    project: &str,
    captain: &str,
    brief: &str,
    receipt: &str,
    reporter: &str,
) -> Result<String> {
    let mail = crate::cmd::mail::mail_or_die(cfg)?;
    let key = crate::project_dir_str(cfg, project)?;
    let sent_value = mail.with_name(reporter.to_string()).send(
        &key,
        &[captain.to_string()],
        &format!("[crew] {brief} done"),
        receipt,
        "normal",
        false,
        None,
    )?;
    Ok(format!("reply mailed to {captain} ({sent_value})"))
}

/// `crew inbox --open`: a silent crew is a row with an age.
fn cmd_crew_inbox(
    cfg: &Config,
    project: &str,
    open: bool,
    pin: Option<&str>,
    json: bool,
) -> Result<()> {
    let _ = cfg;
    let book = load_briefs(project);
    let now = now_us();
    let rows = book.open_for(pin, now);
    let receipt_json = |b: &crate::crew_briefs::Brief| -> Value {
        match (b.receipt_typed, b.receipt.as_deref()) {
            (true, Some(raw)) => crate::crew_receipt::parse(raw)
                .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
                .unwrap_or(Value::Null),
            (true, None) => Value::Null,
            (false, raw) => json!(raw),
        }
    };
    let listed: Vec<Value> = if open {
        rows.iter()
            .map(|r| {
                let b = book.get(&r.id);
                json!({
                    "id": r.id,
                    "pin": r.pin,
                    "subject": r.subject,
                    "age_secs": r.age_secs,
                    "receipt_typed": b.is_some_and(|b| b.receipt_typed),
                    "receipt": b.map(receipt_json).unwrap_or(Value::Null),
                })
            })
            .collect()
    } else {
        book.briefs
            .iter()
            .map(|b| {
                json!({
                    "id": b.id,
                    "pin": b.pin,
                    "subject": b.subject,
                    "age_secs": now.saturating_sub(b.opened_ts_us) / 1_000_000,
                    "closed": b.closed_ts_us.is_some(),
                    "receipt_typed": b.receipt_typed,
                    "receipt": receipt_json(b),
                })
            })
            .collect()
    };
    if json {
        crate::output::print_json(&json!({
            "schema": "flywheel-crew-inbox.v1",
            "project": project,
            "open": rows.len(),
            "briefs": listed,
        }));
        return Ok(());
    }
    if listed.is_empty() {
        println!("no briefs for {project}");
        return Ok(());
    }
    for row in &listed {
        println!("{}", serde_json::to_string(row)?);
    }
    Ok(())
}

pub(crate) fn cmd_crew_prompt(
    cfg: &Config,
    project: &str,
    pin: &str,
    prompt: &str,
    r#as: Option<&str>,
    urgent: bool,
    bead: Option<&str>,
) -> Result<()> {
    let sender = prompt_sender(cfg, r#as);
    // bd-0uzrq.4: the dispatch IS a brief. Its id rides the body so the crew
    // replies with the one verb that closes it, and `crew inbox --open` can
    // show what nobody answered.
    let (brief, superseded) =
        open_brief(project, pin, prompt.lines().next().unwrap_or(prompt), bead)?;
    let project_dir = crate::project_dir(cfg, project);
    let traps_block = if project_dir.is_dir() {
        crate::cmd::memory::render_traps_section(&crate::cmd::memory::briefing_traps(
            prompt,
            bead,
            Some(&project_dir),
        ))
    } else {
        String::new()
    };
    let traps_suffix = if traps_block.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", traps_block.trim_end())
    };
    let supersedes_line = superseded
        .map(|old| format!("\nSupersedes: {old}"))
        .unwrap_or_default();
    let prompt = format!(
        "{prompt}{traps_suffix}\n\n---\nBrief id: {brief}{supersedes_line}\nReply when done: flywheel crew done {brief} --receipt \"<commit sha + proof receipt + test tail>\" --project {project}"
    );
    let dispatch = PromptDispatch {
        pin: pin.to_string(),
        project: project.to_string(),
        sender,
        prompt,
        urgent,
        bead: bead.map(str::to_string),
    };

    // The mail is the whole delivery: toron serve rings the recipient.
    toron_mail_send(&dispatch)?;

    crate::log(
        project,
        EventKind::Send,
        json!({
            "op": "crew-prompt",
            "to": pin,
            "urgent": urgent,
            "bead": bead,
        }),
    );
    print_json(&dispatch.confirmation());
    Ok(())
}

#[cfg(test)]
mod bd_bi0mv_land_tests {
    use super::land_beads;

    fn raw() -> String {
        format!(
            r#"{{"schema":"flywheel-crew-receipt.v1","brief_id":"b","beads":[
                    {{"id":"bd-a","repo":".","sha":"{}"}},
                    {{"id":"bd-b","repo":"../toron","sha":"{}"}}],
                    "fence":{{"sha":"{}","verdict":"green"}},
                    "tests":{{"cmd":"cargo test","tail":"ok"}}}}"#,
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
        )
    }

    #[test]
    fn land_targets_the_resolved_repo_not_the_callers_cwd() {
        let r = crate::crew_receipt::parse(&raw()).expect("parse");
        let root = std::path::Path::new("/ws");
        let mut calls = Vec::new();
        land_beads(&r, root, "flywheel", |bead, sha, repo| {
            calls.push((bead.to_string(), sha.to_string(), repo.to_path_buf()));
            Ok(())
        })
        .expect("land");
        assert_eq!(
            calls,
            vec![
                (
                    "bd-a".to_string(),
                    "a".repeat(40),
                    std::path::PathBuf::from("/ws/flywheel")
                ),
                (
                    "bd-b".to_string(),
                    "b".repeat(40),
                    std::path::PathBuf::from("/ws/toron")
                ),
            ]
        );
    }

    #[test]
    fn a_failing_land_stops_the_whole_receipt() {
        let r = crate::crew_receipt::parse(&raw()).expect("parse");
        let mut seen = Vec::new();
        let err = land_beads(
            &r,
            std::path::Path::new("/ws"),
            "flywheel",
            |bead, _sha, _repo| {
                seen.push(bead.to_string());
                if bead == "bd-a" {
                    anyhow::bail!("gate failed")
                }
                Ok(())
            },
        )
        .expect_err("first land fails");
        assert!(err.to_string().contains("gate failed"));
        assert_eq!(seen, vec!["bd-a"], "a failed land must not land the rest");
    }
}

#[cfg(test)]
mod bd_9nck5_tests {
    /// Drive the VERB, not done_reply_via_mail: the old unit test passed the
    /// reporter in by hand and so could never see that the verb derived it
    /// from the brief id. Here no --as is given, and the caller's identity is
    /// varied only through the AGENT_NAME ladder rung.
    fn fallback_sender(brief_pin: &str, agent: Option<&str>) -> String {
        let cfg = crate::config::Config::default();
        let mail = crate::mail::Mail::from_config(None)
            .expect("mail facade")
            .expect("in-process mailbox");
        let project = format!("crew-sender-{brief_pin}");
        mail.ensure_project(&project).expect("project");
        let mut names = vec![brief_pin, "SlateHarbor", &mail.name];
        if let Some(a) = agent {
            names.push(a);
        }
        for name in names {
            mail.register_fixture(&project, name, "test", "test", "bd-9nck5")
                .expect("register");
        }
        crate::state::save_captain_alias(&project, "SlateHarbor").expect("captain alias");
        let (brief, _) =
            super::open_brief(&project, brief_pin, "bd-9nck5 witness", None).expect("brief");

        match agent {
            Some(a) => unsafe { std::env::set_var("AGENT_NAME", a) },
            None => unsafe { std::env::remove_var("AGENT_NAME") },
        }
        super::cmd_crew_done(&cfg, &project, &brief, Some("receipt-9nck5"), None, None)
            .expect("the done verb must mail the captain when no pane route exists");

        let inbox = mail
            .inbox(&project, "SlateHarbor", false, 10)
            .expect("inbox");
        let rows = crate::mail::inbox_json_rows(&inbox);
        let subject = format!("[crew] {brief} done");
        rows.as_array()
            .and_then(|a| a.iter().find(|r| r["subject"].as_str() == Some(&subject)))
            .and_then(|r| r["sender"].as_str())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn the_done_fallback_sender_uses_the_identity_ladder() {
        let _g = crate::config::lock_env();
        let prev = std::env::var("AGENT_NAME").ok();

        // No --as and no AGENT_NAME: the brief's own pin is the sender. The
        // brief ID is a record id, not an identity, and has no mail key.
        assert_eq!(
            fallback_sender("BriefPinOne", None),
            "BriefPinOne",
            "the brief's pin must be the last rung, never the brief id"
        );
        // AGENT_NAME outranks the brief's pin.
        assert_eq!(
            fallback_sender("BriefPinTwo", Some("AmbientPin")),
            "AmbientPin",
            "AGENT_NAME must outrank the brief's pin"
        );

        match prev {
            Some(v) => unsafe { std::env::set_var("AGENT_NAME", v) },
            None => unsafe { std::env::remove_var("AGENT_NAME") },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    use crate::seat_resume::{PaneLiveness, RelaunchForeground};

    fn restart_seat(pin: &str, pane: &str, session: Option<&str>) -> ResumeSeat {
        // A server restart drops every pane to a shell: the harness is gone
        // but the block, its screen frame, and the recorded session survive.
        ResumeSeat {
            pin: pin.to_string(),
            pane: pane.to_string(),
            session: session.map(str::to_string),
            foreground: RelaunchForeground::Shell,
            liveness: PaneLiveness::Released,
        }
    }

    /// bd-0jaqn relaunch: a whole-plane restart drops every pane to a shell.
    /// Resume-all brings back every dropped seat with its recorded session
    /// and touches nothing else: a live TUI is left alone, and a seat with
    /// no recorded session is a loud skip, never a guessed resume.
    #[test]
    fn resume_all_brings_back_every_dropped_seat_with_its_recorded_session() {
        let mut live = restart_seat("TopazCove", "block:1", Some("ses-topaz"));
        live.foreground = RelaunchForeground::HarnessTui;
        live.liveness = PaneLiveness::Owned;
        let seats = vec![
            restart_seat("BrightCliff", "block:2", Some("ses-bright")),
            live,
            restart_seat("CloudyPeak", "block:3", None),
        ];
        let actions = resume_all_plan(seats);
        assert_eq!(
            actions,
            vec![
                ResumeAllAction::Retype {
                    pin: "BrightCliff".to_string(),
                    pane: "block:2".to_string(),
                    session: "ses-bright".to_string(),
                },
                ResumeAllAction::Skip {
                    pin: "TopazCove".to_string(),
                    why: "pane is not a dropped shell; left alone".to_string(),
                },
                ResumeAllAction::Skip {
                    pin: "CloudyPeak".to_string(),
                    why: "seat CloudyPeak dropped to a shell with no recorded session id; bind one explicitly: flywheel seat adopt CloudyPeak --pane block:3 --session <id>".to_string(),
                },
            ]
        );
    }

    #[derive(Parser, Debug)]
    struct Cli {
        #[command(subcommand)]
        cmd: CrewCmd,
    }

    #[test]
    fn crew_prompt_parses_project_as_and_urgent_flags() {
        let cli = Cli::try_parse_from([
            "flywheel",
            "prompt",
            "BlackGorge",
            "implement bead",
            "--project",
            "flywheel",
            "--as",
            "AmberHarbor",
            "--urgent",
        ])
        .expect("parse crew prompt");
        match cli.cmd {
            CrewCmd::Prompt {
                pin,
                prompt,
                project,
                r#as,
                urgent,
                bead,
            } => {
                assert!(bead.is_none(), "no --bead in this argv");
                assert_eq!(pin, "BlackGorge");
                assert_eq!(prompt, "implement bead");
                assert_eq!(project, "flywheel");
                assert_eq!(r#as.as_deref(), Some("AmberHarbor"));
                assert!(urgent);
            }
            other => panic!("expected Prompt, got {other:?}"),
        }
    }

    /// bd-0uzrq.11: `--bead` rides `corr`, and `corr` is what the doorbell
    /// supersedes on when a row has no thread. A captain's correction about the
    /// same bead therefore replaces the queued brief instead of ringing beside
    /// it.
    #[test]
    fn a_bead_prompt_carries_corr_and_the_parsed_flag_reaches_it() {
        let cli = Cli::try_parse_from([
            "flywheel",
            "prompt",
            "BlackGorge",
            "correct the brief",
            "--project",
            "flywheel",
            "--bead",
            "bd-0uzrq.11",
        ])
        .expect("parse crew prompt --bead");
        let bead = match cli.cmd {
            CrewCmd::Prompt { bead, .. } => bead,
            other => panic!("expected Prompt, got {other:?}"),
        };
        assert_eq!(bead.as_deref(), Some("bd-0uzrq.11"));

        let dispatch = PromptDispatch {
            pin: "BlackGorge".to_string(),
            project: "flywheel".to_string(),
            sender: "AmberHarbor".to_string(),
            prompt: "correct the brief".to_string(),
            urgent: false,
            bead: Some("bd-0uzrq.11".to_string()),
        };
        let args = dispatch.mail_args();
        let corr_at = args.iter().position(|a| a == "--corr");
        assert_eq!(
            corr_at.map(|at| args[at + 1].as_str()),
            Some("bd-0uzrq.11"),
            "the bead rides --corr: {args:?}"
        );
    }

    /// Gate 40: the probe mapping the relaunch door decides on. A live
    /// harness keeps the TUI path; a live shell means typing works; an
    /// unrecognised foreground (or a failed probe) means the pane is dead,
    /// never shell-ready; no probe at all leaves the call to the screen.
    #[test]
    fn probe_pane_liveness_maps_rex_facts_to_the_move_table() {
        use crate::seat_resume::PaneLiveness;
        use toron_plane::backend::error::BackendError;

        struct ScriptedProbe(Result<Option<bool>, &'static str>);
        impl crate::backend::MultiplexerBackend for ScriptedProbe {
            fn name(&self) -> &'static str {
                "scripted-probe"
            }
            fn agent_alive(
                &self,
                _pane_id: &str,
                _kind: &str,
            ) -> Result<Option<bool>, BackendError> {
                match &self.0 {
                    Ok(answer) => Ok(*answer),
                    Err("unsupported") => Err(BackendError::unsupported("agent_alive")),
                    Err(other) => Err(BackendError::timeout(other)),
                }
            }
        }

        let probe = |r: Result<Option<bool>, &'static str>| {
            let backend = ScriptedProbe(r);
            super::probe_pane_liveness(&backend, "block:1", "opencode", "TestPin")
        };
        assert_eq!(probe(Ok(Some(true))), PaneLiveness::Owned);
        assert_eq!(probe(Ok(Some(false))), PaneLiveness::Released);
        assert_eq!(probe(Ok(None)), PaneLiveness::Unknown);
        assert_eq!(probe(Err("unsupported")), PaneLiveness::Unprobed);
        assert_eq!(probe(Err("boom")), PaneLiveness::Unknown);
    }

    /// bd-s18-spawn-zero-panes-i2lgo: opencode runs under a node wrapper, so
    /// its foreground name is not the harness. The plane's program_status
    /// still reports it live; the probe must own the pane and relaunch it in
    /// place (exit keys then retype), never respawn it into a fresh pane.
    #[test]
    fn a_wrapped_live_harness_is_owned_from_program_status() {
        const FAKE_REX: &str = r#"#!/bin/sh
case "$*" in
  *"server.version"*)
    printf '%s\n' '{"rex_version":"1.0.2","api_revision":39}'
    ;;
  *"target.resolve"*)
    printf '%s\n' '{"results":[{"query":"block:probe","status":"resolved","target":{"kind":"block","session_id":"session:probe","window_id":"window:1","block_id":"block:probe","label":"Pin"}}]}'
    ;;
  *"session.list_blocks"*)
    printf '%s\n' '{"blocks":[{"block_id":"block:probe","window_id":"window:1","label":"Pin"}]}'
    ;;
  *"program_status"*)
    printf '%s\n' '{"records":[{"state":"idle","app":"opencode"}]}'
    ;;
  *" process"*)
    printf '%s\n' '{"foreground":{"name":"node","pid":11}}'
    ;;
  *)
    echo "unexpected $*" >&2
    exit 1
    ;;
esac
"#;
        let _rex = crate::backend::rex_test_guard::RexBinGuard::install(FAKE_REX);
        let backend = toron_plane::backend::superlogical::SuperlogicalBackend;
        assert_eq!(
            super::probe_pane_liveness(&backend, "block:probe", "opencode", "Pin"),
            crate::seat_resume::PaneLiveness::Owned
        );
        assert_eq!(
            crate::seat_resume::relaunch_step(
                crate::seat_resume::RelaunchForeground::HarnessTui,
                crate::seat_resume::PaneLiveness::Owned,
            ),
            crate::seat_resume::RelaunchStep::ExitKeys,
            "an owned TUI is quit and retyped in its own pane, never respawned"
        );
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

    /// Restores process env vars the test sets (the hermetic guard does not
    /// track these three, and a leak would rewrite other tests' seat prep).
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

    /// bd-0jaqn S15 gate 41: relaunching the second of two seats must rebuild
    /// that seat's OWN events setup — token, stateDir, watch project and
    /// delivery log all naming the relaunched pin under the spawn-time slug.
    /// The registry lookup returns the FILE STEM (a path-hashed key, not the
    /// slug); building the env from the stem strands the seat on phantom
    /// dirs while the verifier looks under the slug.
    #[test]
    fn relaunch_rebuilds_the_relaunched_seats_own_events_setup() {
        let _g = crate::config::lock_env();
        let state = crate::config::state_dir();
        // One workspace whose slug dir exists under the registry root, so the
        // registry file takes the path-hashed stem — exactly the live shape.
        let root = std::env::temp_dir().join(format!(
            "flywheel-relaunch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(root.join("seatproj")).expect("ws dir");
        std::fs::create_dir_all(root.join("home")).expect("home dir");
        let _override = crate::state::set_registry_root_override(root.clone());
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", root.join("home")) };
        let _data = RestoreEnv::set("XDG_DATA_HOME", &root.join("data"));
        let _url = RestoreEnv::set(
            "TORON_MCP_URL",
            std::path::Path::new("http://127.0.0.1:18080/mcp"),
        );
        let _logs = RestoreEnv::set("FLYWHEEL_TEST_DELIVERY_LOG_DIR", &root.join("logs"));

        let mut row_a = crate::state::SpawnEntry::profiled(
            "block:old-a",
            "flywheel-seatproj-oc1",
            "coder",
            "opencode",
            Some("PinA".to_string()),
        );
        row_a.harness_session = Some("ses-a-1".to_string());
        let mut row_b = crate::state::SpawnEntry::profiled(
            "block:old-b",
            "flywheel-seatproj-oc2",
            "coder",
            "opencode",
            Some("PinB".to_string()),
        );
        row_b.harness_session = Some("ses-b-1".to_string());
        crate::state::save_spawn_registry("seatproj", &[row_a, row_b]).expect("seed registry");

        // The lookup relaunch uses: the returned project is the file STEM.
        let (stem, seat) = crate::state::find_seat_by_pin("PinB").expect("PinB row");
        assert_ne!(
            stem, "seatproj",
            "the fixture must reproduce the stem/slug split"
        );
        assert_eq!(seat.mail_identity.as_deref(), Some("PinB"));

        // The relaunch construction from the seat setup: spawn derives and
        // persists (the live-proof flag wiring the seat log); relaunch loads
        // the setup with the spawn-time slug from the caller, never the
        // registry stem from the lookup.
        let mut edge = crate::seat_setup::gather_edge("opencode", &state);
        edge.delivery_log = Some(root.join("logs").join("seatproj-PinB.jsonl"));
        let spawn_inputs = crate::seat_setup::SeatInputs {
            project_slug: "seatproj".to_string(),
            pin: "PinB".to_string(),
            harness: "opencode".to_string(),
            mode: crate::seat_setup::SeatMode::Spawn,
            harness_session: seat.harness_session.clone(),
            env_model_pin: seat.model_pin.clone(),
            mail_identity: seat.mail_identity.clone(),
            plan_args: vec![],
            has_peer_prime: true,
            workspace: None,
            edge,
        };
        let spawn_setup = crate::seat_setup::derive(&spawn_inputs).expect("spawn setup");
        crate::seat_setup::persist(&state, &spawn_setup).expect("persist spawn setup");
        let relaunch_edge = crate::seat_setup::gather_edge("opencode", &state);
        let setup = crate::seat_setup::setup_for_pin(
            &state,
            &root,
            &stem,
            &seat,
            Some("seatproj"),
            &relaunch_edge,
        )
        .expect("relaunch setup");
        let cfg = crate::config::Config::default();
        let build = crate::seat_resume::resume_launch_build(&cfg, &FakeMint, &setup)
            .expect("relaunch build");
        let env = build.env;
        let command = build.command;

        // Every events value names the relaunched pin under the slug.
        assert_eq!(
            env.get("FLYWHEEL_MCP_PIN").map(String::as_str),
            Some("PinB"),
            "the pin rides the env: {env:?}"
        );
        assert_eq!(
            env.get("AGENT_NAME").map(String::as_str),
            Some("PinB"),
            "the pane keeps its mail identity: {env:?}"
        );
        let doc: serde_json::Value =
            serde_json::from_str(&env["OPENCODE_CONFIG_CONTENT"]).expect("valid plugin config");
        let plugins = doc["plugins"].as_array().expect("plugins array");
        assert_eq!(plugins.len(), 1, "one plugin entry: {doc}");
        let options = &plugins[0]["options"];
        let seat_state = state
            .join("mcp-events")
            .join("seatproj")
            .join("PinB")
            .join("state");
        assert_eq!(
            options["stateDir"].as_str(),
            Some(seat_state.to_str().expect("utf8")),
            "the plugin state dir is the seat's own: {options}"
        );
        assert_eq!(
            options["servers"]["toron"]["tokenFile"].as_str(),
            Some(
                crate::events_tokens::token_path(&state, "seatproj", "PinB")
                    .to_str()
                    .expect("utf8")
            ),
            "the token file is the seat's own: {options}"
        );
        for watch in options["watches"].as_array().expect("watches") {
            assert_eq!(
                watch["arguments"]["project"].as_str(),
                Some("seatproj"),
                "watches subscribe to the spawn-time project: {watch}"
            );
        }
        assert!(
            crate::events_tokens::token_path(&state, "seatproj", "PinB").is_file(),
            "the relaunched seat mints its own token file"
        );
        let log = env
            .get("MCP_EVENTS_DELIVERY_LOG")
            .expect("delivery log set");
        assert!(
            log.contains("seatproj-PinB.jsonl"),
            "the delivery log names the relaunched seat: {log}"
        );
        assert!(
            command.contains("seatproj"),
            "the typed command names the slug"
        );
        assert!(
            !command.contains(&stem),
            "no stem leaks into the typed command"
        );
        assert!(
            !command.contains("PinA"),
            "no sibling pin leaks into the typed command"
        );

        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
