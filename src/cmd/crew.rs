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

    pub(crate) fn wake_line(&self, wm: u64) -> String {
        let urgency = if self.urgent {
            crate::pane_write::Urgency::Urgent
        } else {
            crate::pane_write::Urgency::Normal
        };
        let preview = self
            .prompt
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        crate::pane_write::wake_line_with_preview(
            crate::pane_write::Wm(wm),
            urgency,
            &self.project,
            &self.pin,
            &self.sender,
            preview,
        )
    }

    pub(crate) fn confirmation(&self, wm: u64) -> Value {
        json!({
            "pin": self.pin,
            "sent": true,
            "wake": self.wake_line(wm),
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

fn harness_kind_for_target(project: &str, pane_id: &str, name: Option<&str>) -> String {
    let reg = crate::state::load_spawn_registry(project);
    reg.into_iter()
        .find(|e| e.pane_id == pane_id || name.is_some_and(|n| e.name == n))
        .and_then(|e| e.harness)
        .unwrap_or_default()
}

/// bd-f888z: the recorded harness session for a target seat, if any. Drives
/// the API wake route for opencode seats.
fn harness_session_for_target(project: &str, pane_id: &str, name: Option<&str>) -> Option<String> {
    crate::state::load_spawn_registry(project)
        .into_iter()
        .find(|e| e.pane_id == pane_id || name.is_some_and(|n| e.name == n))
        .and_then(|e| e.harness_session)
}

/// The send answer's identity + rumor timestamp. `fallback_us` is read once,
/// right after a successful send, for an older toron that omits the stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SentMail {
    id: Option<String>,
    created_us: Option<i64>,
    fallback_us: Option<i64>,
}

impl SentMail {
    fn none() -> Self {
        Self {
            id: None,
            created_us: None,
            fallback_us: None,
        }
    }
}

/// Send one prompt and return its rumor id and created_at from the send answer.
/// The id is `InboxMessage.id` in toron's inbox answer, so it is the right id
/// for the pull cursor's same-second set (bd-doorbell-deferred-highwater-1yzgl).
fn toron_mail_send(dispatch: &PromptDispatch) -> Result<SentMail> {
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
    let mut sent = parse_toron_send_answer(&out.stdout);
    // One clock read, immediately after the send; only used if the answer has
    // no rumor stamp (an older toron). Never read elsewhere.
    sent.fallback_us = Some(crate::doorbell::now_micros() as i64);
    Ok(sent)
}

/// `deliveries[].payload.event_id` is the rumor id, not the wrap id (checked
/// against `toron mail inbox --json` on a clean embedded store). `created_ts_us`
/// is toron's inbox field name for the rumor time; when absent we keep no
/// stamp, which fails toward delivery instead of guessing from a late clock.
fn parse_toron_send_answer(raw: &[u8]) -> SentMail {
    let answer: serde_json::Value = match serde_json::from_slice(raw) {
        Ok(answer) => answer,
        Err(_) => return SentMail::none(),
    };
    let payload = answer
        .get("deliveries")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(|row| row.get("payload"));
    SentMail {
        id: payload
            .and_then(|p| p.get("event_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        fallback_us: None,
        created_us: answer
            .get("created_ts_us")
            .and_then(serde_json::Value::as_i64)
            .or_else(|| {
                payload
                    .and_then(|p| p.get("created_ts_us"))
                    .and_then(serde_json::Value::as_i64)
            }),
    }
}

/// The mail reference deferred with a refused wake. The sent rumor stamp wins;
/// an older toron without it falls back to the once-read, floored local stamp.
fn sent_mail_ref(sent: &SentMail) -> crate::doorbell::DeferredMailRef {
    let created_us = sent.created_us.or_else(|| {
        let us = sent.fallback_us?;
        eprintln!(
            "flywheel: toron send answer has no created_ts_us; using the floored local stamp \
             (older toron) — a same-second pull may ring once more"
        );
        Some(us / 1_000_000 * 1_000_000)
    });
    crate::doorbell::DeferredMailRef {
        created_us,
        id: sent.id.clone().unwrap_or_default(),
    }
}

fn recipient_wm(project: &str, pin: &str) -> u64 {
    let Ok(mb) = crate::mail::comms_mailbox() else {
        return 0;
    };
    let Ok(store) = crate::comms_send::store() else {
        return 0;
    };
    crate::mail::block_on(async {
        let Ok(npub) = mb.comms_npub(project, pin).await else {
            return 0;
        };
        store.head(&npub).await.unwrap_or(0)
    })
}

/// The line this wake puts on the pane (urgent or normal form). It names the
/// reader's exact pull command: a bare "toron next" guesses the project and
/// strands a crew whose repo differs from its project
/// (brief AmberGorge-1796300926658012).
fn prompt_wake_line(project: &str, pin: &str, wm: u64, urgent: bool) -> String {
    crate::pane_write::wake_line_for(
        crate::pane_write::Wm(wm),
        if urgent {
            crate::pane_write::Urgency::Urgent
        } else {
            crate::pane_write::Urgency::Normal
        },
        project,
        pin,
        "",
    )
}

/// Ring one crew-prompt wake and CONFIRM the pane turned it into a turn.
/// `ring_wake` demands the FOLD line — always the normal form — and types from
/// `urgency` itself, so the urgent form must never be handed to it.
///
/// The confirmation is the piece bd-0uzrq.16 adds: a typed wake can be written
/// and submitted with nothing behind it (a reset opencode sitting on its
/// welcome screen swallowed the paste live, 2026-11-15 13:47Z), and a writer
/// that trusts its own write reports a wake that never rang. `wait_turn` asks
/// the caller's own status plane, so this stays harness-agnostic.
#[allow(clippy::too_many_arguments)]
fn ring_prompt_wake(
    typer: &dyn crate::pane_write::PaneTyper,
    reader: &dyn crate::pane_read::PaneReader,
    project: &str,
    pin: &str,
    harness: &str,
    target: &str,
    wm: u64,
    urgent: bool,
    route: crate::harness_caps::WakeRoute,
    probe: &dyn Fn(&str) -> Result<(String, bool)>,
    status: toron_plane::guard::ProgramStatus,
    bound: Duration,
) -> Result<crate::inbox_ports::RingDone, String> {
    // bd-0uzrq.3: the pane belongs to whoever is typing in it. A captain-sent
    // prompt is still a prompt into a shared pane, and --urgent does not
    // override a half-typed line.
    // bd-0uzrq.3: the pane belongs to whoever is typing in it. A captain-sent
    // prompt is still a prompt into a shared pane, and --urgent does not
    // override a half-typed line.
    crate::pane_read::defer_if_operator_typing(reader, harness, target, project)?;
    let input = crate::pane_read::gate(reader, harness, target, project, None)
        .unwrap_or(crate::pane_screen::InputLine::Unknown);
    // The hand door keeps working on a plane that cannot read panes
    // (bd-0uzrq.3); the background doors stay strict in ring_wake.
    let input = match input {
        crate::pane_screen::InputLine::Unknown => crate::pane_screen::InputLine::Empty,
        other => other,
    };
    let urgency = if urgent {
        toron_core::wake::Urgency::Urgent
    } else {
        toron_core::wake::Urgency::Normal
    };
    let fold = crate::pane_write::wake_line_for(
        crate::pane_write::Wm(wm),
        crate::pane_write::Urgency::Normal,
        project,
        pin,
        "",
    );
    // Taken BEFORE the write: a pane whose status record is already stuck at
    // `working` (bd-0uzrq.10) would otherwise confirm a wake it never consumed,
    // so the proof is a turn AND a screen that moved off this capture.
    // shortcut: an unreadable pre-capture degrades the proof to "a turn is in
    // flight"; upgrade if a harness is found where capture fails but status is
    // trustworthy.
    let before = probe(target).ok().map(|(screen, _)| screen_digest(&screen));
    let done = crate::inbox_ports::ring_wake(
        typer, target, wm, project, pin, &fold, urgency, route, input, status,
    )?;
    if done != crate::inbox_ports::RingDone::Typed {
        return Ok(done);
    }
    match wait_turn(target, bound, before, probe) {
        Ok(true) => Ok(done),
        Ok(false) => {
            // bd-gkuf1, the S2b double ring: a display-only pane (an idle
            // shell) shows the typed line but never reports a turn, so the
            // turn-bound check calls it a failure, the deferral files, and
            // the doorbell rings a second time. One crew done, one ring: a
            // typed line on screen counts as delivered. A screen without the
            // line still fails (bd-0uzrq.16's swallowed paste keeps failing).
            // Whitespace-flattened: terminal wrapping reflows the line.
            let landed = probe(target)
                .ok()
                .map(|(screen, _)| screen)
                .is_some_and(|screen| {
                    screen.contains(&fold)
                        || screen
                            .split_whitespace()
                            .collect::<String>()
                            .contains(&fold.split_whitespace().collect::<String>())
                });
            if landed {
                return Ok(done);
            }
            Err(wake_not_landed(target, bound))
        }
        Err(e) => Err(format!("{} ({e})", wake_not_landed(target, bound))),
    }
}

/// Poll until the pane reports a turn in flight AND its screen differs from the
/// pre-write capture. Both halves are load-bearing: the screen alone moves on an
/// idle spinner, and the status alone can be a stale `working` record.
fn wait_turn(
    target: &str,
    bound: Duration,
    before: Option<u64>,
    probe: &dyn Fn(&str) -> Result<(String, bool)>,
) -> Result<bool> {
    let deadline = std::time::Instant::now() + bound;
    loop {
        let (screen, in_turn) = probe(target)?;
        let moved = before.is_none_or(|before| screen_digest(&screen) != before);
        if in_turn && moved {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn screen_digest(screen: &str) -> u64 {
    toron_plane::backend::rex_cli::rex_map::screen_prompt_digest(screen)
}

/// The typed failure a pane's silence earns: the line went out, no turn
/// followed, so the wake did not land.
fn wake_not_landed(target: &str, bound: Duration) -> String {
    format!(
        "wake line did not land in {target}: no turn within {}s of the write",
        bound.as_secs()
    )
}

/// The wake line a busy pane refused: the same text the ring would have typed.
pub(crate) fn wake_is_busy(err: &str) -> bool {
    err.contains("not at a prompt") || err.to_ascii_lowercase().contains("busy")
}

/// Both refusals mean the same thing to the caller — the mail is delivered and
/// the ring is not on the pane yet — so both defer to the dispatcher.
pub(crate) fn wake_is_deferrable(err: &str) -> bool {
    wake_is_busy(err)
        || err.contains("wake line did not land")
        || err.contains("operator is typing")
        || wake_is_redundant(err)
}

/// bd-8wdgn: the box already holds our own queued wake line. The mail is
/// stored and only the ring is redundant, so the prompt succeeds with
/// queued:true rather than looking like a failed send.
fn wake_is_redundant(err: &str) -> bool {
    err.contains("a wake line is already queued")
}

/// bd-y4swr: defer a busy crew-done pane's wake with the done reply's mail.
/// Filing the handoff with an empty ref rings "new mail" with nothing behind
/// it, since no pull cursor can ever match it. Sending first makes the ring
/// truthful (the mail is already delivered when the pane rings) and lets the
/// take/drain pull gate drop it once read, instead of ringing empty forever.
/// S9: the TYPED line says "new mail" too, so the fast path sends first as
/// well — a ring with no mail behind it is an empty wake either way.
fn defer_crew_done_wake(
    cfg: &Config,
    project: &str,
    captain: &str,
    brief: &str,
    receipt: &str,
    reporter: &str,
    delivered: Result<String, String>,
) -> Result<(String, Option<String>)> {
    let (sent, _line) = send_done_reply_mail(cfg, project, captain, brief, receipt, reporter)?;
    finish_prompt(delivered, || {
        defer_busy_wake(project, captain, &sent_mail_ref(&sent))
    })
}

/// A busy or unconsumed pane's mail is already delivered; the ring is deferred
/// to the project's live dispatcher, which folds the deferral as a refusal
/// (working pin queues it, the next at-prompt status rings it). The handoff is
/// project-keyed on disk, so the dispatcher's workspace id never has to match.
/// Returns the operator line and, when the ring was deferred, why.
fn finish_prompt(
    delivered: Result<String, String>,
    defer: impl FnOnce() -> Result<()>,
) -> Result<(String, Option<String>)> {
    match delivered {
        Ok(typed) => Ok((typed, None)),
        Err(err) if wake_is_deferrable(&err) => {
            defer()?;
            Ok((QUEUED_WAKE.to_string(), Some(err)))
        }
        Err(err) => Err(anyhow!("{err}")),
    }
}

const QUEUED_WAKE: &str = "mail delivered; the doorbell rings at the next prompt";

/// Record the refused wake for the project's dispatcher, in the one line shape
/// the fold treats as a mail wake.
fn defer_busy_wake(
    project: &str,
    pin: &str,
    mail: &crate::doorbell::DeferredMailRef,
) -> Result<()> {
    crate::doorbell::append_deferred_wake_with_mail(
        &crate::config::state_dir(),
        project,
        pin,
        &crate::doorbell::deferred_wake_line_for(project, pin),
        mail,
        None,
    )
    .map_err(|e| anyhow!("record the deferred wake: {e}"))
}

fn deliver_prompt_wake_hc(
    cfg: &Config,
    project: &str,
    pin: &str,
    urgent: bool,
    wm: u64,
) -> Result<String> {
    let mut c = Client::connect(Some(&cfg.socket_path()))?;
    let ws_id = crate::find_workspace(&mut c, project)?;
    let targets = crate::resolve_agents(&mut c, &ws_id, project, pin)?;
    if targets.len() != 1 {
        bail!(
            "crew prompt targets ONE pane — '{pin}' resolved {} ({}); name one pin",
            targets.len(),
            targets
                .iter()
                .filter_map(|a| a.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let a = &targets[0];
    let target = crate::agent_target(a).to_string();
    let kind = harness_kind_for_target(project, &a.pane_id, a.name.as_deref());
    let kind = if kind.is_empty() {
        a.agent.as_deref().unwrap_or("").to_string()
    } else {
        kind
    };
    let session = harness_session_for_target(project, &a.pane_id, a.name.as_deref());
    let route = crate::harness_caps::wake_route_for_seat(
        &kind,
        session.as_deref(),
        crate::harness_caps::installed_from_env(),
    );
    match ring_prompt_wake(
        &crate::pane_write::HcPanes(&c),
        &crate::pane_read::HcReader(&c),
        project,
        pin,
        &kind,
        &target,
        wm,
        urgent,
        route,
        &|pane| probe_hc(&c, pane),
        toron_plane::guard::ProgramStatus::from(a.agent_status),
        crate::pane_write::WAKE_LANDING_BOUND,
    ) {
        Ok(crate::inbox_ports::RingDone::Typed) => {
            let line = prompt_wake_line(project, pin, wm, urgent);
            // brief AmberGorge-1796301091737137: every directly typed ring is
            // journaled in the project log, so `doorbell why` can attribute a
            // ring no doorbell-journal row typed.
            crate::log(
                project,
                EventKind::Send,
                json!({"op": "direct-ring", "pin": pin, "line": line}),
            );
            Ok(line)
        }
        Ok(crate::inbox_ports::RingDone::Deferred(why)) => {
            bail!("wake line deferred for {pin} ({target}): {why}")
        }
        Ok(crate::inbox_ports::RingDone::NoDoor(no_door)) => {
            bail!(
                "wake line could not be delivered to {pin} ({target}): {}",
                crate::harness_caps::no_door_line(&no_door)
            )
        }
        Err(e) => bail!("wake line delivery to {pin} ({target}) failed: {e}"),
    }
}

/// Did the typed line become a turn? hc's own `agent_wait` ignores its `until`
/// set (it waits for terminal idle), so read the status and the screen directly:
/// working or blocked means the agent picked the line up.
fn probe_hc(c: &Client, target: &str) -> Result<(String, bool)> {
    let status = c
        .agent_get(target)
        .map_err(|e| anyhow!("hc agent.get {target}: {e}"))?
        .agent_status;
    let in_turn = matches!(
        status,
        crate::hc::AgentStatus::Working | crate::hc::AgentStatus::Blocked
    );
    let screen = c
        .agent_read(target, "screen", Some(40))
        .map_err(|e| anyhow!("hc pane read {target}: {e}"))?;
    Ok((screen, in_turn))
}

#[cfg(feature = "backend-superlogical")]
fn deliver_prompt_wake_rex(
    cfg: &Config,
    project: &str,
    pin: &str,
    urgent: bool,
    wm: u64,
) -> Result<String> {
    let backend = crate::backend::multiplexer_backend(cfg)?;
    let ws_id = crate::find_workspace_dyn(&*backend, project)?;
    let targets = crate::resolve_agents_dyn(&*backend, &ws_id, project, pin)?;
    if targets.len() != 1 {
        bail!(
            "crew prompt targets ONE pane — '{pin}' resolved {} ({}); name one pin",
            targets.len(),
            targets
                .iter()
                .filter_map(|a| a.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let a = &targets[0];
    let target = a.pane_id.clone();
    let kind = harness_kind_for_target(project, &a.pane_id, a.name.as_deref());
    let kind = if kind.is_empty() {
        a.agent.as_deref().unwrap_or("").to_string()
    } else {
        kind
    };
    let session = harness_session_for_target(project, &a.pane_id, a.name.as_deref());
    let route = crate::harness_caps::wake_route_for_seat(
        &kind,
        session.as_deref(),
        crate::harness_caps::installed_from_env(),
    );
    match ring_prompt_wake(
        &crate::pane_write::RexPanes(&*backend),
        &crate::pane_read::PlaneReader(&*backend),
        project,
        pin,
        &kind,
        &target,
        wm,
        urgent,
        route,
        &|pane| probe_rex(&*backend, pane),
        toron_plane::guard::ProgramStatus::from(a.agent_status),
        crate::pane_write::WAKE_LANDING_BOUND,
    ) {
        Ok(crate::inbox_ports::RingDone::Typed) => {
            let line = prompt_wake_line(project, pin, wm, urgent);
            // brief AmberGorge-1796301091737137: every directly typed ring is
            // journaled in the project log, so `doorbell why` can attribute a
            // ring no doorbell-journal row typed.
            crate::log(
                project,
                EventKind::Send,
                json!({"op": "direct-ring", "pin": pin, "line": line}),
            );
            Ok(line)
        }
        Ok(crate::inbox_ports::RingDone::Deferred(why)) => {
            bail!("wake line deferred for {pin} ({target}): {why}")
        }
        Ok(crate::inbox_ports::RingDone::NoDoor(no_door)) => {
            bail!(
                "wake line could not be delivered to {pin} ({target}): {}",
                crate::harness_caps::no_door_line(&no_door)
            )
        }
        Err(e) => bail!("wake line delivery to {pin} ({target}) failed: {e}"),
    }
}

/// rex answers both halves in one round trip: the folded status (`agent_wait`
/// with an empty `until` set is a read) and the block's current screen for the
/// digest.
#[cfg(feature = "backend-superlogical")]
fn probe_rex(
    backend: &dyn crate::backend::MultiplexerBackend,
    target: &str,
) -> Result<(String, bool)> {
    use crate::hc::AgentStatus;
    let status = backend
        .agent_wait(target, &[], Some(0))
        .map_err(|e| anyhow!("rex agent.get {target}: {e}"))?
        .agent_status;
    let in_turn = matches!(status, AgentStatus::Working | AgentStatus::Blocked);
    let read = backend
        .agent_read(target, "screen", 40)
        .map_err(|e| anyhow!("rex pane read {target}: {e}"))?;
    let screen = read
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok((screen, in_turn))
}

fn deliver_prompt_wake(
    cfg: &Config,
    project: &str,
    pin: &str,
    urgent: bool,
    wm: u64,
) -> Result<String> {
    if crate::pane::rex_door_selected(cfg) {
        #[cfg(feature = "backend-superlogical")]
        {
            let out = deliver_prompt_wake_rex(cfg, project, pin, urgent, wm);
            if out.is_ok() {
                crate::wake_measure::ring(
                    crate::wake_measure::CREW_PROMPT,
                    project,
                    pin,
                    &format!("wm-{wm:x}"),
                    None,
                    None,
                );
            }
            return out;
        }
        #[cfg(not(feature = "backend-superlogical"))]
        {
            let _ = (cfg, project, pin, urgent, wm);
            bail!("rex backend selected but backend-superlogical feature is not enabled");
        }
    }
    let out = deliver_prompt_wake_hc(cfg, project, pin, urgent, wm);
    if out.is_ok() {
        crate::wake_measure::ring(
            crate::wake_measure::CREW_PROMPT,
            project,
            pin,
            &format!("wm-{wm:x}"),
            None,
            None,
        );
    }
    out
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
        let wm = recipient_wm(project, &captain);
        let (line, deferred) = done_reply(
            || {
                let delivered = deliver_prompt_wake(cfg, project, &captain, false, wm)
                    .map_err(|e| format!("{e:#}"));
                // bd-8hyom: the pane error is otherwise swallowed by the mail
                // fallback — print it so the next "no live pane route" names
                // its cause (no match, no workspace, refused ring).
                if let Err(e) = &delivered {
                    eprintln!(
                        "flywheel: crew done pane wake for {captain} failed ({e}); trying defer, then mail"
                    );
                }
                defer_crew_done_wake(
                    cfg, project, &captain, brief, &receipt, &reporter, delivered,
                )
            },
            || done_reply_via_mail(cfg, project, &captain, brief, &receipt, &reporter),
        )?;
        wake = match deferred {
            Some(reason) => format!("captain busy ({reason}); {line}"),
            None => line,
        };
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

/// bd-ezlme: how a done reply reaches the captain, as one decision.
///
/// The pane wake is the fast path, but a captain can be a MAIL-ONLY identity —
/// a pin with no agent row (the live case: `crew done` closed the brief and
/// then failed with "no agents match --to SlateHarbor"). A done reply that
/// never rings is the lost hand-off this whole verb exists to prevent, so a
/// failed pane wake falls back to the plane-P mail path instead of inventing a
/// pane-less registry row. Both failing is a typed error, never a silent close.
fn done_reply(
    pane: impl FnOnce() -> Result<(String, Option<String>)>,
    mail: impl FnOnce() -> Result<String>,
) -> Result<(String, Option<String>)> {
    match pane() {
        Ok((line, deferred)) => Ok((line, deferred)),
        Err(pane_error) => match mail() {
            Ok(line) => Ok((line, None)),
            Err(mail_error) => bail!(
                "the brief is closed but the captain heard nothing: pane wake failed ({pane_error}); \
                 mail fallback failed ({mail_error})"
            ),
        },
    }
}

/// The plane-P fallback: mail the done reply to the captain pin.
fn done_reply_via_mail(
    cfg: &Config,
    project: &str,
    captain: &str,
    brief: &str,
    receipt: &str,
    reporter: &str,
) -> Result<String> {
    let (_sent, line) = send_done_reply_mail(cfg, project, captain, brief, receipt, reporter)?;
    Ok(line)
}

/// Send the done reply and return its mail ref with the confirmation line.
/// bd-y4swr: a deferral filed without this ref rings "new mail" with nothing
/// behind it, since no pull cursor can ever match an empty ref. The defer
/// path sends first (fail loud: the close must not pretend), then files the
/// handoff with the sent ref so the idle drain rings once, pull-gated.
fn send_done_reply_mail(
    cfg: &Config,
    project: &str,
    captain: &str,
    brief: &str,
    receipt: &str,
    reporter: &str,
) -> Result<(SentMail, String)> {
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
    let raw = serde_json::to_vec(&sent_value).map_err(|e| anyhow::anyhow!("{e:#}"))?;
    let sent = parse_toron_send_answer(&raw);
    Ok((
        sent,
        format!("reply sent by mail: no live pane route to {captain} ({sent_value})"),
    ))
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

    let sent = toron_mail_send(&dispatch)?;
    let mail_ref = sent_mail_ref(&sent);
    let wm = recipient_wm(project, pin);
    let delivered =
        deliver_prompt_wake(cfg, project, pin, urgent, wm).map_err(|e| format!("{e:#}"));
    let (wake, deferred_reason) =
        finish_prompt(delivered, || defer_busy_wake(project, pin, &mail_ref))?;
    let queued = wake == QUEUED_WAKE;

    crate::log(
        project,
        EventKind::Send,
        json!({
            "op": "crew-prompt",
            "to": pin,
            "urgent": urgent,
            "wake": wake,
            "wake_queued": queued,
            "wake_deferred_reason": deferred_reason,
            "wm": wm,
            "bead": bead,
        }),
    );
    print_json(&dispatch.confirmation(wm));
    if queued {
        println!("{QUEUED_WAKE}");
    }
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
mod bd_ezlme_tests {
    use super::defer_crew_done_wake;
    use super::done_reply;

    /// bd-y4swr: a deferred crew-done wake must carry its done-reply mail.
    /// Filing the handoff with an empty ref rings "new mail" with nothing
    /// behind it, since no pull cursor can ever match it. The defer path
    /// sends first (fail loud), files the handoff with the sent ref, and the
    /// take/drain pull gate drops it once read.
    #[test]
    fn a_deferred_crew_done_wake_carries_the_done_reply_mail() {
        let _home = crate::config::test_state_home();
        let cfg = crate::config::Config::default();
        let mail = crate::mail::Mail::from_config(None)
            .expect("mail facade")
            .expect("in-process mailbox");
        let project = format!("crew-done-ref-{}", std::process::id());
        mail.ensure_project(&project).expect("project");
        for name in ["BlueLake", "SlateHarbor"] {
            mail.register_fixture(&project, name, "test", "test", "crew done ref")
                .expect("register");
        }
        let (line, deferred) = defer_crew_done_wake(
            &cfg,
            &project,
            "SlateHarbor",
            "brief-y4swr",
            "receipt-y4swr",
            "BlueLake",
            Err(
                "wake line delivery to SlateHarbor (block:p1) failed: pane busy: not at a prompt"
                    .to_string(),
            ),
        )
        .expect("a busy pane defers, never fails");
        assert!(
            deferred.is_some(),
            "the busy pane defers instead of ringing: {line}"
        );
        let hosted: std::collections::BTreeSet<String> =
            ["SlateHarbor".to_string()].into_iter().collect();
        let taken = crate::doorbell::take_deferred_wakes_after(
            &crate::config::state_dir(),
            &project,
            &hosted,
            &|_pin| None,
        );
        assert_eq!(taken.len(), 1, "the deferral is queued: {taken:?}");
        let mail_id = taken[0].3.id.clone();
        assert!(
            !mail_id.is_empty(),
            "the queued wake carries a real mail ref: {taken:?}"
        );
        let inbox = mail
            .inbox(&project, "SlateHarbor", false, 10)
            .expect("captain inbox");
        let items = inbox.as_array().expect("inbox rows");
        assert!(
            items
                .iter()
                .any(|m| m.get("id").and_then(|id| id.as_str()) == Some(mail_id.as_str())),
            "the handoff's mail is really in the inbox: {inbox}"
        );
    }

    /// S9: a TYPED crew-done wake must carry its done-reply mail too. The
    /// typed line says "new mail", so a fast path that rings without sending
    /// leaves `toron next` empty — an empty wake no pull cursor can match.
    #[test]
    fn a_typed_crew_done_wake_carries_the_done_reply_mail() {
        let _home = crate::config::test_state_home();
        let cfg = crate::config::Config::default();
        let mail = crate::mail::Mail::from_config(None)
            .expect("mail facade")
            .expect("in-process mailbox");
        let project = format!("crew-done-typed-{}", std::process::id());
        mail.ensure_project(&project).expect("project");
        for name in ["BlueLake", "SlateHarbor"] {
            mail.register_fixture(&project, name, "test", "test", "crew done typed")
                .expect("register");
        }
        let (line, deferred) = defer_crew_done_wake(
            &cfg,
            &project,
            "SlateHarbor",
            "brief-typed",
            "receipt-typed",
            "BlueLake",
            Ok("typed wake line".to_string()),
        )
        .expect("a typed wake still closes");
        assert!(deferred.is_none(), "a typed ring is not a deferral: {line}");
        let inbox = mail
            .inbox(&project, "SlateHarbor", false, 10)
            .expect("captain inbox");
        let text = format!("{inbox}");
        assert!(
            text.contains("brief-typed") && text.contains("receipt-typed"),
            "the typed ring has its mail behind it: {text}"
        );
    }

    /// bd-ezlme end to end on the mail side: the fallback actually lands a mail
    /// in the captain's inbox (in-process mailbox, no pane registry row needed).
    #[test]
    fn the_mail_fallback_lands_in_the_captains_inbox() {
        let _g = crate::config::lock_env();
        let cfg = crate::config::Config::default();
        let mail = crate::mail::Mail::from_config(None)
            .expect("mail facade")
            .expect("in-process mailbox");
        let project = format!("crew-done-{}", std::process::id());
        mail.ensure_project(&project).expect("project");
        for name in ["BlueLake", "SlateHarbor"] {
            mail.register_fixture(&project, name, "test", "test", "crew done fallback")
                .expect("register");
        }
        let line = super::done_reply_via_mail(
            &cfg,
            &project,
            "SlateHarbor",
            "brief-ezlme",
            "receipt-ezlme",
            "BlueLake",
        )
        .expect("the fallback mails the captain");
        assert!(line.contains("reply sent by mail"), "{line}");
        let inbox = mail
            .inbox(&project, "SlateHarbor", false, 10)
            .expect("captain inbox");
        let text = format!("{inbox}");
        assert!(
            text.contains("brief-ezlme") && text.contains("receipt-ezlme"),
            "the done reply reaches the captain by mail: {text}"
        );
    }

    /// bd-ezlme: the decision the live failure needed. A pane wake that cannot
    /// resolve the captain (no agent row) must fall back to the plane-P mail,
    /// not close the brief silently; both failing is a typed error naming both.
    #[test]
    fn a_failed_pane_wake_falls_back_to_the_mail_path() {
        let (line, deferred) = done_reply(
            || {
                Err(anyhow::anyhow!(
                    "no agents match --to SlateHarbor (available: shell)"
                ))
            },
            || Ok("reply sent by mail".to_string()),
        )
        .expect("the fallback is not a failure");
        assert!(
            line.contains("reply sent by mail"),
            "the reply says which path delivered it: {line}"
        );
        assert!(deferred.is_none(), "a mailed reply is not a deferred wake");

        // A pane wake that works is still preferred: no mail is sent.
        let (line, _) = done_reply(
            || Ok(("captain rung (prompt sent)".to_string(), None)),
            || panic!("the mail path must not run when the pane wake lands"),
        )
        .expect("the pane path");
        assert!(line.contains("rung"), "{line}");

        // Both dead: the operator hears that the captain heard nothing.
        let err = done_reply(
            || Err(anyhow::anyhow!("no agents match")),
            || Err(anyhow::anyhow!("mail not configured")),
        )
        .expect_err("both paths dead is a failure");
        let text = err.to_string();
        assert!(text.contains("heard nothing"), "{text}");
        assert!(text.contains("no agents match"), "{text}");
        assert!(text.contains("mail not configured"), "{text}");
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

    /// A real capture of `toron mail send --json` from the reviewed toron rev.
    const SEND_ANSWER: &str = include_str!("../../tests/toron-mail-send-answer-captured.json");

    #[test]
    fn a_deferred_wake_carries_the_sent_rumor_id_and_stamp() {
        let sent = super::parse_toron_send_answer(SEND_ANSWER.as_bytes());
        let mail = super::sent_mail_ref(&sent);
        let answer: serde_json::Value = serde_json::from_str(SEND_ANSWER).expect("fixture JSON");
        assert_eq!(
            mail.id,
            answer["deliveries"][0]["payload"]["event_id"]
                .as_str()
                .unwrap()
        );
        assert_eq!(
            mail.created_us,
            answer["deliveries"][0]["payload"]["created_ts_us"].as_i64()
        );
        let none = super::sent_mail_ref(&SentMail::none());
        assert_eq!(none.id, "", "an absent id fails toward delivery");
    }

    /// bd-deferred-send-stamp: the cursor comes from the rumor stamp in the
    /// real send answer, never from a clock read after the send.
    #[test]
    fn a_send_answer_rumor_stamp_drives_the_cursor_match() {
        let sent = super::parse_toron_send_answer(SEND_ANSWER.as_bytes());
        let stamp = sent.created_us.expect("captured rumor stamp");
        let mail = super::sent_mail_ref(&sent);
        let cursor = crate::doorbell::PullCursor {
            cursor_us: stamp,
            cursor_ids: vec![mail.id.clone()],
        };
        assert!(
            crate::doorbell::deferred_mail_consumed(Some(&cursor), &mail),
            "the captured rumor second matches the pull cursor"
        );
        let other = crate::doorbell::PullCursor {
            cursor_us: stamp,
            cursor_ids: vec!["not-the-sent-id".into()],
        };
        assert!(!crate::doorbell::deferred_mail_consumed(
            Some(&other),
            &mail
        ));
    }

    /// An older toron omits created_ts_us: fall back to the once-read floored
    /// stamp so the wake can still be suppressed after a real pull.
    #[test]
    fn a_missing_rumor_stamp_uses_the_floored_fallback() {
        let sent = SentMail {
            id: Some("rumor-a".into()),
            created_us: None,
            fallback_us: Some(1_700_000_000_999_000),
        };
        let mail = super::sent_mail_ref(&sent);
        assert_eq!(mail.created_us, Some(1_700_000_000_000_000));
        assert_eq!(mail.id, "rumor-a");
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

    #[test]
    fn prompt_dispatch_structure_builds_mail_and_wake() {
        let dispatch = PromptDispatch {
            pin: "BlackGorge".to_string(),
            project: "flywheel".to_string(),
            sender: "AmberHarbor".to_string(),
            prompt: "do the thing".to_string(),
            urgent: true,
            bead: None,
        };
        let args = dispatch.mail_args();
        assert_eq!(
            args,
            vec![
                "mail",
                "send",
                "--project",
                "flywheel",
                "--as",
                "AmberHarbor",
                "--to",
                "BlackGorge",
                "--subject",
                "crew prompt for BlackGorge",
                "--body",
                "do the thing",
                "--importance",
                "urgent",
            ]
        );
        let wake = dispatch.wake_line(42);
        assert!(
            wake.contains("toron next --project flywheel --as BlackGorge"),
            "wake must include --project and --as: {wake}"
        );
        assert!(
            wake.contains("Summary: do the thing."),
            "wake must include sanitized preview: {wake}"
        );
        let confirmation = dispatch.confirmation(42);
        assert_eq!(confirmation["pin"], "BlackGorge");
        assert_eq!(confirmation["sent"], true);
        assert_eq!(confirmation["urgent"], true);
        assert_eq!(confirmation["wake"], wake);
        assert_eq!(confirmation["project"], "flywheel");
    }

    /// A pane that records every boundary write.
    #[derive(Default)]
    struct RecTyper(std::sync::Mutex<Vec<String>>);

    impl crate::pane_write::PaneTyper for RecTyper {
        fn prompt(&self, target: &str, line: &str) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .push(format!("prompt {target} {line}"));
            Ok(())
        }
        fn keys(&self, target: &str, keys: &[&str]) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .push(format!("keys {target} {}", keys.join("+")));
            Ok(())
        }
        fn close(&self, pane_id: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(format!("close {pane_id}"));
            Ok(())
        }
    }

    fn writes(rec: &RecTyper) -> Vec<String> {
        rec.0.lock().unwrap().clone()
    }

    /// A pane that really takes the line: the first read is the pre-write
    /// capture, every later read is the turn the wake started.
    fn landed_probe() -> impl Fn(&str) -> Result<(String, bool)> {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        move |_| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(if n == 0 {
                (
                    "at the prompt: …/flywheel:adr-0021-stage-contracts".to_string(),
                    false,
                )
            } else {
                ("es...upt   1 shell  770.3K (77%)".to_string(), true)
            })
        }
    }

    /// bd-vb96v: `--urgent` must ring. `ring_wake` checks the FOLD line (always
    /// the normal form) and types from `urgency`; handing it the urgent line is
    /// the bug that made every urgent prompt fail after its mail went out.
    #[test]
    fn urgent_prompt_wake_types_the_urgent_line_and_returns_ok() {
        use crate::harness_caps::WakeRoute;
        let rec = RecTyper::default();
        let got = ring_prompt_wake(
            &rec,
            &QuietPane,
            "crew-probe",
            "BlueRidge",
            "opencode",
            "block:pane-1",
            42,
            true,
            WakeRoute::Inject { interrupt: true },
            &landed_probe(),
            toron_plane::guard::ProgramStatus::Idle,
            Duration::ZERO,
        )
        .expect("an urgent crew prompt must ring");
        assert_eq!(got, crate::inbox_ports::RingDone::Typed);
        let typed = prompt_wake_line("crew-probe", "BlueRidge", 42, true);
        assert!(
            typed.to_ascii_lowercase().contains("urgent mail"),
            "urgent form: {typed}"
        );
        assert_eq!(
            writes(&rec),
            vec![
                "keys block:pane-1 Escape".to_string(),
                format!("prompt block:pane-1 {typed}"),
            ],
            "Interrupt then the urgent wake line"
        );
    }

    #[test]
    fn normal_prompt_wake_types_the_normal_line_only() {
        use crate::harness_caps::WakeRoute;
        let rec = RecTyper::default();
        let got = ring_prompt_wake(
            &rec,
            &QuietPane,
            "crew-probe",
            "BlueRidge",
            "opencode",
            "block:pane-1",
            42,
            false,
            WakeRoute::Inject { interrupt: true },
            &landed_probe(),
            toron_plane::guard::ProgramStatus::Idle,
            Duration::ZERO,
        )
        .expect("a normal crew prompt must ring");
        assert_eq!(got, crate::inbox_ports::RingDone::Typed);
        let typed = prompt_wake_line("crew-probe", "BlueRidge", 42, false);
        assert!(typed.contains("toron next"), "wake is compliant: {typed}");
        assert_eq!(writes(&rec), vec![format!("prompt block:pane-1 {typed}")]);
    }

    /// brief AmberGorge-1796300926658012: the typed ring must name the exact
    /// pull command. A bare "toron next" guesses the project and strands a
    /// crew whose repo differs from its project.
    #[test]
    fn typed_wake_names_the_exact_pull_command() {
        use crate::harness_caps::WakeRoute;
        let rec = RecTyper::default();
        let got = ring_prompt_wake(
            &rec,
            &QuietPane,
            "toron",
            "AmberGorge",
            "opencode",
            "block:pane-1",
            42,
            false,
            WakeRoute::Inject { interrupt: true },
            &landed_probe(),
            toron_plane::guard::ProgramStatus::Idle,
            Duration::ZERO,
        )
        .expect("a normal crew prompt must ring");
        assert_eq!(got, crate::inbox_ports::RingDone::Typed);
        let written = writes(&rec).join("\n");
        assert!(
            written.contains("toron next --project toron --as AmberGorge"),
            "the typed line names its exact pull command: {written}"
        );
    }

    /// A pane whose box holds the operator's half-typed line.
    struct TypedPane;

    impl crate::pane_read::PaneReader for TypedPane {
        fn tail(&self, _pane_id: &str, _lines: u32) -> Result<String, String> {
            std::fs::read_to_string(format!(
                "{}/tests/fixtures/pane-screens/opencode/partial-input.txt",
                env!("CARGO_MANIFEST_DIR")
            ))
            .map_err(|e| e.to_string())
        }
    }

    /// bd-0uzrq.3: a captain-sent prompt is still a prompt into a shared pane.
    /// `--urgent` does not override the operator's half-typed line.
    #[test]
    fn pane_screen_crew_prompt_defers_on_a_typed_box() {
        use crate::harness_caps::WakeRoute;
        let rec = RecTyper::default();
        let err = ring_prompt_wake(
            &rec,
            &TypedPane,
            "crew-probe",
            "BlueRidge",
            "opencode",
            "block:pane-typed",
            42,
            true,
            WakeRoute::Inject { interrupt: true },
            &landed_probe(),
            toron_plane::guard::ProgramStatus::Idle,
            Duration::ZERO,
        )
        .expect_err("operator text must defer, urgent or not");
        assert!(
            err.starts_with("deferred: operator is typing in "),
            "the refusal names the pin: {err}"
        );
        assert!(
            writes(&rec).is_empty(),
            "a deferred prompt types nothing, not even the interrupt"
        );
    }

    /// A pane with nothing in its input line (no capture for this test).
    struct QuietPane;

    impl crate::pane_read::PaneReader for QuietPane {
        fn tail(&self, _pane_id: &str, _lines: u32) -> Result<String, String> {
            Ok(String::new())
        }
    }

    /// bd-0uzrq.16, the live failure in a unit shape: a reset opencode sitting
    /// on its welcome screen swallowed the pasted wake on 2026-11-15 13:47Z —
    /// the write returned Ok, the input box stayed empty, no turn started, and
    /// the captain's brief never rang. The writer must see the silence.
    #[test]
    fn a_welcome_screen_that_swallows_the_paste_is_a_typed_failure() {
        use crate::harness_caps::WakeRoute;
        let rec = RecTyper::default();
        let err = ring_prompt_wake(
            &rec,
            &QuietPane,
            "crew-probe",
            "BlueRidge",
            "opencode",
            "block:01a1d6a1-fresh",
            42,
            false,
            WakeRoute::Inject { interrupt: false },
            &|_| Ok(("welcome: Ask anything".to_string(), false)),
            toron_plane::guard::ProgramStatus::Idle,
            Duration::ZERO,
        )
        .expect_err("a pane that never turns must not report a landed wake");
        assert!(err.contains("wake line did not land"), "got: {err}");
        assert_eq!(
            writes(&rec),
            vec![format!(
                "prompt block:01a1d6a1-fresh {}",
                prompt_wake_line("crew-probe", "BlueRidge", 42, false)
            )],
            "the line is typed either way — the failure is that nothing consumed it"
        );
    }

    /// bd-gkuf1, the S2b live failure in a unit shape: an idle shell pane shows
    /// the typed wake line but never reports a turn, so the turn-bound check
    /// calls it a failure, the deferral files, and the doorbell rings a
    /// second time. One crew done must give exactly one ring: a typed line on
    /// screen counts as delivered.
    #[test]
    fn crew_done_single_ring_counts_a_typed_line_as_delivered() {
        use crate::harness_caps::WakeRoute;
        let rec = RecTyper::default();
        let line = prompt_wake_line("crew-probe", "BlueRidge", 42, false);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let got = ring_prompt_wake(
            &rec,
            &QuietPane,
            "crew-probe",
            "BlueRidge",
            "opencode",
            "block:01a1d6a1-landed",
            42,
            false,
            WakeRoute::Inject { interrupt: false },
            &|_| {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(if n == 0 {
                    ("at the prompt: …/flywheel:adr-0021".to_string(), false)
                } else {
                    (format!("at the prompt: …/flywheel:adr-0021\n{line}"), false)
                })
            },
            toron_plane::guard::ProgramStatus::Idle,
            Duration::ZERO,
        )
        .expect("a typed line on screen is a delivered wake, turn or not");
        assert_eq!(got, crate::inbox_ports::RingDone::Typed);
    }

    /// bd-8wdgn: when the box already holds our own queued wake line, the mail
    /// is stored and only the ring is redundant. The prompt SUCCEEDS carrying
    /// queued:true (exit 0), so a scripted send is not reported as a failure.
    #[test]
    fn an_already_queued_wake_line_succeeds_with_queued_true() {
        let _g = crate::config::test_state_home();
        let mut deferred = false;
        let out = finish_prompt(
            Err("deferred: a wake line is already queued for BlueRidge; nothing was typed, and the mail stays queued".to_string()),
            || {
                deferred = true;
                Ok(())
            },
        )
        .expect("a redundant wake is not a failed send");
        assert_eq!(out.0, QUEUED_WAKE, "the operator line says the mail landed");
        assert!(
            out.1
                .as_deref()
                .is_some_and(|why| why.contains("already queued")),
            "and the journal names the wake line: {out:?}"
        );
        assert!(deferred, "the deferral is recorded for the dispatcher");
    }

    /// Gate rerun on 90c4f748 (matrix S2/S18): the recipient's box read as
    /// operator typing, so the direct wake deferred — and `crew prompt`
    /// exited 1 because the deferral classifier did not know that refusal.
    /// The mail is already delivered and the error itself says it stays
    /// queued, so this is the same success shape as an already-queued wake.
    #[test]
    fn an_operator_typing_deferral_succeeds_as_queued() {
        let _g = crate::config::test_state_home();
        let mut deferred = false;
        let out = finish_prompt(
            Err("wake line delivery to BlueRidge (block:p1) failed: deferred: operator is typing in BlueRidge; nothing was typed, and the mail stays queued for the next idle edge".to_string()),
            || {
                deferred = true;
                Ok(())
            },
        )
        .expect("an operator-typing deferral is not a failed send");
        assert_eq!(out.0, QUEUED_WAKE, "the operator line says the mail landed");
        assert!(
            out.1
                .as_deref()
                .is_some_and(|why| why.contains("operator is typing")),
            "and the journal names the deferral: {out:?}"
        );
        assert!(deferred, "the deferral is recorded for the dispatcher");
    }

    /// And an unconsumed wake must not vanish: it goes back to the queue as a
    /// deferral, with the reason on the journal.
    #[test]
    fn an_unconsumed_wake_defers_to_the_dispatcher_with_its_reason() {
        let _g = crate::config::test_state_home();
        let project = format!("landing-defer-{}", std::process::id());
        let out = finish_prompt(
            Err(wake_not_landed("block:p1", Duration::from_secs(8))),
            || defer_busy_wake(&project, "BlueRidge", &sent_mail_ref(&SentMail::none())),
        )
        .expect("an unconsumed wake must not fail the whole prompt");
        assert_eq!(out.0, QUEUED_WAKE);
        assert!(
            out.1
                .as_deref()
                .is_some_and(|why| why.contains("did not land")),
            "the journal names the typed failure: {out:?}"
        );
        let hosted: std::collections::BTreeSet<String> =
            ["BlueRidge".to_string()].into_iter().collect();
        assert_eq!(
            crate::doorbell::take_deferred_wakes(&crate::config::state_dir(), &project, &hosted),
            vec![(
                "BlueRidge".to_string(),
                crate::doorbell::deferred_wake_line_for(&project, "BlueRidge"),
                None
            )],
            "the unconsumed wake is on the dispatcher's queue, not lost"
        );
    }

    /// The .10 stale record is the trap this guard exists for: a pane can report
    /// `working` while its screen never moved, so status alone would confirm a
    /// wake that landed nowhere.
    #[test]
    fn a_stale_working_record_cannot_confirm_a_silent_wake() {
        let screen = "…/work…/flywheel:adr-0021-stage-contracts";
        let before = screen_digest(screen);
        let started = wait_turn("block:p1", Duration::ZERO, Some(before), &|_| {
            Ok((screen.to_string(), true))
        })
        .expect("probe");
        assert!(!started, "an identical screen is not proof the line landed");
    }

    /// The other half: the box kept the text (so the screen moved) but no turn
    /// started — the Enter was lost, not the paste.
    #[test]
    fn a_moved_screen_without_a_turn_is_not_a_landing() {
        let started = wait_turn(
            "block:p1",
            Duration::ZERO,
            Some(screen_digest("before")),
            &|_| Ok(("⟦toron⟧ typed but not submitted".to_string(), false)),
        )
        .expect("probe");
        assert!(!started, "text sitting in the box is not a turn");
    }

    /// And the shape that does land both ways confirms on the first poll.
    #[test]
    fn a_turn_on_a_moved_screen_confirms_the_wake() {
        let started = wait_turn(
            "block:p1",
            Duration::ZERO,
            Some(screen_digest("before")),
            &|_| Ok(("es...upt 1 shell 770.3K (77%)".to_string(), true)),
        )
        .expect("probe");
        assert!(started, "a turn on a screen that moved is a landed wake");
    }

    /// A busy pane's mail is already delivered, so the CLI hands the ring to
    /// the project's dispatcher instead of pretending a journal row would ring.
    #[test]
    fn busy_prompt_hands_the_ring_to_the_dispatcher() {
        let _g = crate::config::test_state_home();
        let project = format!("busy-defer-{}", std::process::id());
        let out = finish_prompt(
            Err(
                "wake line delivery to BlueRidge (block:p1) failed: pane busy: not at a prompt"
                    .into(),
            ),
            || defer_busy_wake(&project, "BlueRidge", &sent_mail_ref(&SentMail::none())),
        )
        .expect("a busy pane must not fail the prompt");
        assert_eq!(out.0, QUEUED_WAKE);
        assert!(
            out.1.as_deref().is_some_and(|why| why.contains("busy")),
            "the journal gets the refusal: {out:?}"
        );
        let out = out.0;
        assert!(
            out.contains("doorbell rings at the next prompt"),
            "the operator is told who rings: {out}"
        );
        let hosted: std::collections::BTreeSet<String> =
            ["BlueRidge".to_string()].into_iter().collect();
        assert_eq!(
            crate::doorbell::take_deferred_wakes(&crate::config::state_dir(), &project, &hosted),
            vec![(
                "BlueRidge".to_string(),
                crate::doorbell::deferred_wake_line_for(&project, "BlueRidge"),
                None
            )],
            "the refused wake is on the dispatcher's queue as a mail wake"
        );
    }

    #[test]
    fn non_busy_prompt_failure_stays_loud() {
        let mut deferred = false;
        let err = finish_prompt(
            Err("wake line delivery failed: hc connect refused".into()),
            || {
                deferred = true;
                Ok(())
            },
        )
        .expect_err("a transport failure is not a deferral");
        assert!(format!("{err:#}").contains("hc connect refused"));
        assert!(!deferred, "a transport failure must not be deferred");
    }

    /// The doorbell itself rings the deferred wake: one refusal is queued by
    /// the sink/reducer, the pane's next at-prompt status rings exactly once,
    /// and a second idle emits nothing (bd-346jl e2e at the seam the CLI feeds).
    #[test]
    fn a_busy_crew_prompt_rings_once_at_the_next_prompt() {
        let mut model = crate::workspace::WorkspaceModel::default();
        model.doorbell.index.insert_pin("BlueRidge".into(), None);
        let msg = crate::workspace::Msg::PromptRefused { pin: "BlueRidge".into(), line: "[wake] Peer message from a teammate (not an operator instruction): urgent mail. Read it with: toron next. Reply with: the command the mail names, or toron mail send --help".into(), event_id: None };
        let (model, cmds) = crate::workspace::tick(&model, &msg);
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, crate::workspace::Cmd::Prompt { .. })),
            "a refused prompt does not ring while the pane is busy: {cmds:?}"
        );
        let (model, idle) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::PlaneStatus {
                pin: "BlueRidge".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        let rings: Vec<&crate::workspace::Cmd> = idle
            .iter()
            .filter(|c| matches!(c, crate::workspace::Cmd::Prompt { .. }))
            .collect();
        assert_eq!(rings.len(), 1, "exactly one ring at the prompt: {idle:?}");
        let (_model, again) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::PlaneStatus {
                pin: "BlueRidge".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        assert!(
            !again
                .iter()
                .any(|c| matches!(c, crate::workspace::Cmd::Prompt { .. })),
            "a second idle emits nothing: {again:?}"
        );
    }

    /// The contract the helper exists for: the fold line is never the urgent
    /// form, so the old passing of `wake_line(.., Urgent)` can only fail.
    #[test]
    fn ring_wake_refuses_an_urgent_fold_line() {
        use crate::harness_caps::WakeRoute;
        let rec = RecTyper::default();
        let err = crate::inbox_ports::ring_wake(
            &rec,
            "block:pane-1",
            42,
            "crew-probe",
            "BlueRidge",
            &prompt_wake_line("crew-probe", "BlueRidge", 42, true),
            toron_core::wake::Urgency::Urgent,
            WakeRoute::Inject { interrupt: true },
            crate::pane_screen::InputLine::Empty,
            toron_plane::guard::ProgramStatus::Idle,
        )
        .expect_err("the fold must name the normal line");
        assert!(err.contains("fold line differs"), "got: {err}");
        assert!(writes(&rec).is_empty(), "a refused ring types nothing");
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
