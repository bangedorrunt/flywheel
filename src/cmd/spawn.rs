//! `flywheel add` / `flywheel steer` verbs + preflight gate (split from
//! `main.rs`, bd-wave5). Crew creation lives here; the send verbs live in
//! [`super::send`].

use std::collections::{BTreeMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

#[cfg(test)]
use crate::cmd::internal::skill_injection_prefix;
use crate::cmd::send::launch_pending_error;
use crate::config::Config;
use crate::hc::{AgentInfo, Client};
use crate::output::{dim, kind_paint, print_json};
#[cfg(test)]
use crate::pane_write;
#[cfg(feature = "backend-superlogical")]
use crate::partition_workspaces;
use crate::state::EventKind;

/// Claude Code stops at a first-run folder trust prompt; the plugin never
/// loads and the seat has no watches. Refuse the spawn before reporting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeTrustRefusal {
    ConfigUnavailable { path: PathBuf, detail: String },
    Untrusted { project_dir: PathBuf },
}

impl std::fmt::Display for ClaudeTrustRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConfigUnavailable { path, detail } => write!(
                f,
                "claude spawn refused: cannot read Claude config {} ({detail}); \
                 fix that config with an accepted trust record for the project dir, then respawn",
                path.display()
            ),
            Self::Untrusted { project_dir } => write!(
                f,
                "claude spawn refused: project directory {} has no accepted Claude Code trust \
                 record; open it (or a trusted parent) in Claude Code and accept the folder trust \
                 prompt, then respawn",
                project_dir.display()
            ),
        }
    }
}

impl std::error::Error for ClaudeTrustRefusal {}

pub(crate) fn claude_config_path(home: Option<PathBuf>, config_dir: Option<String>) -> PathBuf {
    match config_dir {
        Some(dir) if !dir.trim().is_empty() => PathBuf::from(dir).join(".claude.json"),
        _ => home.unwrap_or_default().join(".claude.json"),
    }
}

/// Claude resolves trust from the project dir up to the nearest ancestor with
/// a record; an accepted ancestor covers its children, a rejected one does not
/// open a dialog at all. Read-only: never writes the config.
pub(crate) fn check_claude_project_trust(
    project_dir: &Path,
    config_path: &Path,
) -> std::result::Result<(), ClaudeTrustRefusal> {
    let raw = std::fs::read_to_string(config_path).map_err(|error| {
        ClaudeTrustRefusal::ConfigUnavailable {
            path: config_path.to_path_buf(),
            detail: error.to_string(),
        }
    })?;
    let doc: Value =
        serde_json::from_str(&raw).map_err(|error| ClaudeTrustRefusal::ConfigUnavailable {
            path: config_path.to_path_buf(),
            detail: error.to_string(),
        })?;
    let projects = doc.get("projects").and_then(Value::as_object);
    let mut cursor = Some(project_dir);
    while let Some(dir) = cursor {
        // Claude writes a false default entry for the child itself. That is
        // not a veto: an accepted record on ANY ancestor covers the seat.
        if projects
            .and_then(|map| map.get(&dir.to_string_lossy().to_string()))
            .and_then(|entry| entry.get("hasTrustDialogAccepted"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Ok(());
        }
        cursor = dir.parent();
    }
    Err(ClaudeTrustRefusal::Untrusted {
        project_dir: project_dir.to_path_buf(),
    })
}

pub(crate) fn item_is_claude(item: &crate::SpawnItem) -> bool {
    crate::harness_registry::canonical(item.kind.as_deref().unwrap_or(&item.short)) == "claude"
}

/// Both spawn planes call this after the kind/profile harness is resolved.
pub(crate) fn refuse_untrusted_claude_seats(dir: &Path, items: &[crate::SpawnItem]) -> Result<()> {
    let claude_seat = items.iter().any(item_is_claude);
    if claude_seat {
        let config_path =
            claude_config_path(dirs::home_dir(), std::env::var("CLAUDE_CONFIG_DIR").ok());
        check_claude_project_trust(dir, &config_path).map_err(|e| anyhow!("{e}"))?;
    }
    Ok(())
}

/// Grok stops at an interactive browser sign-in screen when it has no auth;
/// the seat then sits rex-Blocked until the add wait burns out. Refuse the
/// add up front with the fix instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrokAuthRefusal {
    NotSignedIn { detail: String },
    ProbeFailed { detail: String },
}

impl std::fmt::Display for GrokAuthRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSignedIn { .. } => write!(
                f,
                "grok add refused: the grok CLI is not signed in, so the seat would sit \
                 Blocked on a browser sign-in screen; run `grok login` (headless: \
                 `grok login --device-code`) or set XAI_API_KEY, then add again"
            ),
            Self::ProbeFailed { detail } => write!(
                f,
                "grok add refused: could not probe grok auth ({detail}); sign in with \
                 `grok login` or set XAI_API_KEY, then add again"
            ),
        }
    }
}

impl std::error::Error for GrokAuthRefusal {}

/// Pure: does this `grok models` output prove a signed-in grok? The CLI
/// prints a `not authenticated` notice and still exits 0, so the text —
/// not the status — is the signal.
fn grok_models_output_is_authed(output: &str) -> bool {
    !output.to_lowercase().contains("not authenticated")
}

/// Probe grok auth without spending a model call. `XAI_API_KEY` is grok's
/// documented headless auth; when set, the CLI needs no login screen.
pub(crate) fn check_grok_auth(grok_bin: &str) -> std::result::Result<(), GrokAuthRefusal> {
    if std::env::var("XAI_API_KEY")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        return Ok(());
    }
    let out = doorbell_rt::file_host::run_cli(grok_bin, &["models"], 30).ok_or_else(|| {
        GrokAuthRefusal::ProbeFailed {
            detail: format!("{grok_bin} models did not answer within 30s"),
        }
    })?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if grok_models_output_is_authed(&text) {
        return Ok(());
    }
    let detail = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no output")
        .to_string();
    Err(GrokAuthRefusal::NotSignedIn { detail })
}

/// Pure: is a grok seat anywhere in this add plan (`--gk N` or a kind that
/// resolves to grok)?
fn plan_includes_grok(
    counts: &crate::AgentCounts,
    kinds: &[(String, u32)],
    resolve: impl Fn(&str) -> String,
) -> bool {
    counts.gk.is_some_and(|n| n > 0)
        || kinds
            .iter()
            .any(|(short, n)| *n > 0 && resolve(short) == "grok")
}

/// Refuse a retired harness anywhere a plan names one (bd-xswbw): `--kind
/// gemini` (or `gm`, or a custom kinds mapping that resolves to it) fails
/// here instead of launching the retired binary.
pub(crate) fn refuse_retired_plan(
    kinds: &[(String, u32)],
    resolve: impl Fn(&str) -> String,
) -> Result<()> {
    for (short, _) in kinds {
        crate::harness_registry::refuse_retired_harness("--kind", short)?;
        crate::harness_registry::refuse_retired_harness("--kind", &resolve(short))?;
    }
    Ok(())
}

#[cfg(test)]
mod grok_auth_tests {
    use super::GrokAuthRefusal;
    use super::{check_grok_auth, grok_models_output_is_authed, plan_includes_grok};

    fn counts(gk: Option<u32>) -> crate::AgentCounts {
        crate::AgentCounts {
            oc: None,
            pi: None,
            gk,
        }
    }

    #[test]
    fn models_notice_means_no_auth() {
        assert!(!grok_models_output_is_authed(
            "You are not authenticated.\n\nAvailable models:\n  * grok-4.6 (default)\n"
        ));
        assert!(grok_models_output_is_authed(
            "Available models:\n  * grok-4.6 (default)\n"
        ));
    }

    #[test]
    fn refusal_names_the_fix() {
        let msg = GrokAuthRefusal::NotSignedIn { detail: "x".into() }.to_string();
        assert!(msg.contains("grok login"), "names the fix: {msg}");
    }

    #[test]
    fn unauthenticated_grok_bin_is_refused() {
        let dir = std::env::temp_dir().join(format!("grok-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        let stub = dir.join("grok");
        std::fs::write(&stub, "#!/bin/sh\necho 'You are not authenticated.'\n").expect("stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let err = check_grok_auth(&stub.to_string_lossy()).expect_err("stub is not signed in");
        assert_eq!(
            err,
            GrokAuthRefusal::NotSignedIn {
                detail: "You are not authenticated.".into()
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_scan_finds_grok_seats() {
        let id = |s: &str| s.to_string();
        assert!(plan_includes_grok(&counts(Some(1)), &[], id));
        assert!(!plan_includes_grok(&counts(None), &[], id));
        assert!(plan_includes_grok(&counts(None), &[("grok".into(), 1)], id));
        assert!(plan_includes_grok(
            &counts(None),
            &[("gk".into(), 2)],
            |s| { if s == "gk" { "grok".into() } else { s.into() } }
        ));
        assert!(!plan_includes_grok(&counts(None), &[("oc".into(), 1)], id));
    }
}

#[cfg(test)]
mod retired_harness_tests {
    use super::refuse_retired_plan;

    #[test]
    fn retired_kind_refuses_with_the_successor() {
        let id = |s: &str| s.to_string();
        let err = refuse_retired_plan(&[("gemini".into(), 1)], id).expect_err("gemini is retired");
        let msg = format!("{err:#}");
        assert!(msg.contains("gemini"), "names the retired harness: {msg}");
        assert!(msg.contains("agy"), "points at the successor: {msg}");
        let err = refuse_retired_plan(&[("gm".into(), 1)], id).expect_err("gm is retired");
        assert!(format!("{err:#}").contains("agy"));
        assert!(refuse_retired_plan(&[("oc".into(), 1)], id).is_ok());
        assert!(refuse_retired_plan(&[("grok".into(), 1)], id).is_ok());
        assert!(refuse_retired_plan(&[], id).is_ok());
    }

    #[test]
    fn custom_kinds_mapping_to_gemini_refuses() {
        let err = refuse_retired_plan(&[("x".into(), 1)], |_| "gemini".to_string())
            .expect_err("a custom mapping onto gemini is still gemini");
        assert!(format!("{err:#}").contains("agy"));
    }
}
#[cfg(test)]
use crate::uncommitted_decision_docs;
use crate::{
    LaunchCtx, ProfileLaunchPlan, SpawnOpts, agent_name_n, bare_model_launch,
    bind_pane_mail_identity, bind_spawn_role, check_project_spelling, cmd_arrive, comms_inbox_on,
    dead_panes, ensure_and_join_channels, free_spawn_ordinal, is_still_booting, log,
    note_role_bind_result, pane_takes_hc_stamp, peer_prompt_template, pinned_mail_identity,
    preflight_kind_integration, prime_bootstrap, prime_line_via_send_text, probe_agent_liveness,
    profile_launch_plan, project_dir, project_workspaces, publish_presence_for_registry,
    read_integration_statuses, recipe_counts, refuse_unpinned_spawn, slugify_label,
    spawn_items_from_plan, spawn_join_notice, spawn_model_rows, start_agent_with_retry_profile,
    swarm_label, utf8_path, verify_or_respawn_pane,
};
use crate::{
    agent_ref, backend, config, doorbell, hc, models, pane, profile, request_receipts, state,
};

/// bd-add-plane-dnzz: rex-plane add. The hc arm below builds an
/// `hc::Client` and its workspace list, so a rex-plane swarm is invisible
/// ("no flywheel-owned swarm") and `spawn --join` never gains a pane.
/// This arm resolves the owned workspace through the multiplexer backend
/// (`partition_workspaces` + `add_target_from_split`, the same partition
/// spawn uses) and creates panes through it too (`pane_split` + `pane_run`
/// with the env-prefixed command, the same shape `cmd_spawn_rex` uses —
/// the trait's `pane_split` carries no env map, so the pin rides as an
/// `env K=V` prefix via `rex_env_command`). hc-only gates (shell-prompt
/// wait, foreground wait, integration preflight, send-text prime) are
/// skipped: rex blocks report readiness via `agent_wait` and the prime
/// rides `pane_run`.
/// bd-wake-lost-idle-seat-n5ijh: confirm a rex prime submitted. `pane_run`
/// pastes and presses Enter in one input call, but the Enter can still be
/// lost by the TUI; probe the box empty, re-send Enter at most twice
/// (journaled), else warn loudly naming the seat.
fn confirm_rex_prime(
    backend: &dyn crate::backend::MultiplexerBackend,
    pane_id: &str,
    kind: &str,
    project: &str,
    prime: &str,
    name: &str,
) {
    let mut journal: Vec<String> = Vec::new();
    let submitted = crate::confirm_prime_submit(
        &mut || {
            crate::pane_read::gate(
                &crate::pane_read::PlaneReader(backend),
                kind,
                pane_id,
                project,
                Some(prime),
            )
            .is_ok_and(|l| l == crate::pane_screen::InputLine::Empty)
        },
        &mut || backend.agent_send_keys(pane_id, &["Enter"]).is_ok(),
        2,
        &mut journal,
    );
    for entry in &journal {
        eprintln!("flywheel: warn: rex prime for {name} ({pane_id}): {entry}");
    }
    if !submitted {
        eprintln!(
            "flywheel: warn: rex prime for {name} ({pane_id}) never submitted (box still holds the prime after Enter retries) — seat may be idle with an unsubmitted prime"
        );
    }
}

/// The dispatcher's key for a workspace: the live session id, or the label
/// only when the plane answered none.
fn dispatcher_workspace<'a>(ws: &'a hc::WorkspaceInfo, label: &'a str) -> &'a str {
    if ws.workspace_id.is_empty() {
        label
    } else {
        ws.workspace_id.as_str()
    }
}

/// The rex add extras, bundled to keep cmd_add_rex within the arg budget.
pub(crate) struct RexAddExtras<'a> {
    pub request_key: Option<&'a str>,
    pub join_channels: &'a [String],
    pub model: Option<&'a str>,
}

/// Throwaway (`e2e-`) seats must live under the temp dir: a seat started in
/// the real HOME strands panes, doorbell loops and launchd units when a gate
/// fails. Point `FLYWHEEL_ROOT` at a temp dir for live runs.
pub(crate) fn refuse_non_temp_seat_dir(project: &str, dir: &std::path::Path) -> anyhow::Result<()> {
    let name = std::path::Path::new(project)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(project);
    if !name.starts_with("e2e-") || under_temp_dir(dir) {
        return Ok(());
    }
    anyhow::bail!(
        "refusing to start e2e- seat {project:?} outside a temp dir (got {}); point FLYWHEEL_ROOT at a temp dir",
        dir.display()
    )
}

fn under_temp_dir(dir: &std::path::Path) -> bool {
    let tmp = std::env::temp_dir();
    let canonical_tmp = tmp.canonicalize().ok();
    let dir = lexically_normal(dir);
    dir.starts_with(lexically_normal(&tmp))
        || canonical_tmp.is_some_and(|t| {
            dir.canonicalize()
                .map_or_else(|_| dir.starts_with(&t), |d| d.starts_with(&t))
        })
}

fn lexically_normal(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn cmd_add_rex(
    cfg: &Config,
    project: &str,
    counts: &crate::AgentCounts,
    kinds: &[(String, u32)],
    settle_secs: u64,
    extras: RexAddExtras<'_>,
) -> Result<()> {
    let RexAddExtras {
        request_key,
        join_channels,
        model,
    } = extras;
    crate::check_project_spelling(project, "add")?;
    refuse_non_temp_seat_dir(project, &crate::project_dir(cfg, project))?;
    // A mutating door must not pave over a corrupt fleet: refuse first.
    state::load_spawn_registry_strict(project).map_err(|e| anyhow!("{e}"))?;
    let plan = crate::recipe_counts(None, counts, kinds)?;
    let request_key = request_key.map(str::trim).filter(|k| !k.is_empty());
    let add_base = format!("{}-add", swarm_label(project));
    let add_subject = match request_key {
        Some(key) => crate::request_receipts::label_for_request_key(&add_base, key),
        None => crate::slugify_label(&add_base).0,
    };
    let add_plan = crate::request_receipts::plan_digest(
        &plan
            .iter()
            .map(|(short, n)| (cfg.resolve_kind(short), *n, None))
            .collect::<Vec<_>>(),
    );
    if let Some(key) = request_key {
        match crate::request_receipts::spawn_gate(
            crate::request_receipts::load_spawn_row(project, &add_subject).as_ref(),
            &add_plan,
        ) {
            crate::request_receipts::Gate::Proceed => {}
            crate::request_receipts::Gate::Replay => {
                print_json(&json!({
                    "request_key": key,
                    "slot": add_subject,
                    "already_added": true,
                    "replay": true,
                }));
                eprintln!(
                    "flywheel: add request key {key:?} already settled this slot ({add_subject}) — \
                     replaying, no second add. Its panes: flywheel list --json."
                );
                return Ok(());
            }
            crate::request_receipts::Gate::InFlight => bail!(
                "add request key {key:?} is IN FLIGHT (slot {add_subject}) — a second dispatch \
                 could add panes into a workspace that is still receiving the first. Inspect it \
                 with `flywheel status {project}`, or retry with a fresh --request-key."
            ),
            crate::request_receipts::Gate::Conflict => bail!(
                "add request key {key:?} was already used for a DIFFERENT plan (the recorded plan \
                 digest differs) — refusing to hand back another add's slot under this key. Use a \
                 fresh --request-key for the new plan."
            ),
        }
    }
    let add_effect = match request_key {
        Some(_) => agent_ref::AgentEffectGuard::begin_with(
            agent_ref::AgentEffect::prepare(project, &add_subject, agent_ref::AgentPhase::Spawn)
                .with_plan_digest(add_plan),
        )?,
        None => {
            agent_ref::AgentEffectGuard::begin(project, &add_subject, agent_ref::AgentPhase::Spawn)?
        }
    };
    let dir = crate::project_dir(cfg, project);
    let backend = backend::multiplexer_backend(cfg)?;
    let ws_list = backend.workspace_list()?;
    let agents = backend.agent_list().unwrap_or_default();
    let split = crate::partition_workspaces(
        project,
        ws_list,
        &agents,
        state::load_spawn_meta(project).as_deref(),
    );
    if !split.foreign.is_empty() {
        let detail: Vec<String> = split
            .foreign
            .iter()
            .map(|ws| {
                format!(
                    "{} (label {:?}, {} panes)",
                    ws.workspace_id, ws.label, ws.pane_count
                )
            })
            .collect();
        eprintln!(
            "flywheel: warn: {} foreign workspace(s) share the {project} label but are not flywheel-owned — leaving them alone: {}",
            split.foreign.len(),
            detail.join(", ")
        );
    }
    let ws_id = crate::add_target_from_split(&split, &agents, project)?;
    let mut taken_names = crate::add_taken_names(
        agents
            .iter()
            .map(|a| (a.name.as_deref(), a.pane_id.as_str())),
        &state::load_spawn_registry(project),
    );
    let existing: Vec<AgentInfo> = agents
        .into_iter()
        .filter(|a| a.workspace_id == ws_id)
        .collect();
    let panes = backend.pane_list(Some(&ws_id))?;
    let root = panes
        .first()
        .ok_or_else(|| anyhow!("workspace {ws_id} has no panes"))?
        .pane_id
        .clone();
    let mut ordinals: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for a in &existing {
        let Some(name) = a.name.as_deref() else {
            continue;
        };
        for (short, _) in &plan {
            if let Some(o) = crate::agent_ordinal(name, project, short) {
                ordinals
                    .entry(short.clone())
                    .and_modify(|m| *m = (*m).max(o))
                    .or_insert(o);
            }
        }
    }
    let mut prev = root;
    let model_reg = crate::models::ModelRegistry::load_routing().ok();
    let mut spawned: Vec<Value> = Vec::new();
    for (short, n) in &plan {
        let kind = cfg.resolve_kind(short);
        for _ in 0..*n {
            let ordinal = ordinals.entry(short.clone()).or_insert(0);
            *ordinal += 1;
            *ordinal = free_spawn_ordinal(project, short, *ordinal, &taken_names);
            let name = crate::agent_name_n(project, short, *ordinal);
            taken_names.insert(name.clone());
            let mail_identity = crate::pinned_mail_identity(cfg, project, &name, &kind);
            if mail_identity.is_none() {
                crate::refuse_unpinned_spawn(&name, None, backend::mail_backend(cfg).is_ok())?;
            }
            let identity = mail_identity.as_deref().unwrap_or(&name);
            let (add_args_raw, env_model_pin) = add_model_launch(&kind, model)?;
            // One value for every launch path (bd-0jaqn): derive the seat
            // setup from the add inputs, persist it, and launch only from it —
            // the same construction spawn uses, so an added seat relaunches
            // and resumes with its recorded session. The prime always travels
            // via pane_run on this path, never in-arg.
            let state_dir = crate::config::state_dir();
            let mut edge = crate::seat_setup::gather_edge(&kind, &state_dir);
            if let Some(dir) = std::env::var("FLYWHEEL_TEST_DELIVERY_LOG_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
            {
                edge.delivery_log = Some(std::path::PathBuf::from(dir).join(format!(
                    "{}-{}.jsonl",
                    crate::cmd::spawn::sanitize_seat_segment(project),
                    crate::cmd::spawn::sanitize_seat_segment(
                        mail_identity.as_deref().unwrap_or(&name)
                    ),
                )));
            }
            let harness_session = fresh_session_id(&kind)
                .or_else(|| crate::captain_directory::capture_harness_session(&kind));
            let setup = crate::seat_setup::derive(&crate::seat_setup::SeatInputs {
                project_slug: project.to_string(),
                pin: mail_identity.as_deref().unwrap_or(&name).to_string(),
                harness: kind.clone(),
                mode: crate::seat_setup::SeatMode::Spawn,
                harness_session,
                env_model_pin: env_model_pin.clone(),
                mail_identity: mail_identity.clone(),
                plan_args: add_args_raw,
                has_peer_prime: true,
                workspace: Some(crate::swarm_label(project)),
                edge,
            })?;
            if let Err(e) = crate::seat_setup::persist(&state_dir, &setup) {
                eprintln!("flywheel: warn: cannot persist seat setup for {name}: {e:#}");
            }
            let mut pane_env = crate::pane::pane_env_for_launch(
                cfg,
                mail_identity.as_deref(),
                setup.env_model_pin.as_deref(),
            )?;
            {
                let cli = crate::events_tokens::ToronTokenCli {
                    bin: std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string()),
                };
                let now_us = chrono::Utc::now().timestamp_micros();
                crate::cmd::spawn::prepare_seat_events(&cli, &setup.spec(), now_us, &mut pane_env);
            }
            let cwd = crate::utf8_path(&dir, "workspace dir")?;
            let split_pane = backend
                .pane_split(&prev, "down", Some(&cwd))
                .map_err(|e| anyhow!("add {name}: rex split failed: {e:#}"))?;
            prev = split_pane.pane_id.clone();
            if let Err(e) = crate::pane::wait_rex_shell_ready(
                &*backend,
                &prev,
                &name,
                &prev,
                Duration::from_secs(15),
            ) {
                eprintln!("flywheel: warn: {name} shell readiness check: {e:#}");
            }
            let command = crate::pane::prepare_rex_launch_command(
                &crate::config::state_dir(),
                identity,
                &pane_env,
                &kind,
                crate::seat_setup::SeatLaunch::spawn(&setup),
            )?;
            if let Err(e) = backend.pane_run(&prev, &command) {
                bail!("add {name}: rex run failed on {prev}: {e:#}");
            }
            if let Err(e) = backend.agent_rename(&prev, Some(identity)) {
                eprintln!("flywheel: warn: add rename {prev} → {identity} failed: {e:#}");
            }
            crate::pane::wait_for_agent_ready(
                &*backend,
                &prev,
                &name,
                &kind,
                std::time::Duration::from_secs(90),
                &crate::pane::rex_capture_tail,
            )
            .map_err(|e| anyhow!("add {name}: agent did not reach ready in {prev}: {e:#}"))?;
            if settle_secs > 0 {
                std::thread::sleep(Duration::from_secs(settle_secs));
            }
            let prime = crate::doorbell::identity_prime(&name, identity, project);
            if let Err(e) = backend.pane_run(&prev, &prime) {
                eprintln!("flywheel: warn: rex prime for {name} ({prev}) failed: {e:#}");
            } else {
                confirm_rex_prime(&*backend, &prev, &kind, project, &prime, &name);
            }
            crate::bind_pane_mail_identity(cfg, project, &name, &prev, mail_identity.as_deref());
            record_added_seat(
                cfg,
                project,
                &name,
                &prev,
                &kind,
                mail_identity.as_deref(),
                AddedSeatModel {
                    reg: model_reg.as_ref(),
                    ask: model,
                    harness_session: setup.harness_session.as_deref(),
                },
            );
            // bd-w5tgg: best-effort like spawn — the seat is already launched and
            // registered, so a remote mailbox's failed role pin (ADR-0027) must warn,
            // not exit 1 with the pane line unprinted.
            let bound = crate::bind_spawn_role(cfg, project, None, short, mail_identity.as_deref());
            crate::note_role_bind_result(bound, project);
            println!("  {} {}", kind_paint(&kind), prev);
            spawned.push(json!({ "name": name, "kind": kind, "pane_id": prev }));
        }
    }
    let registry = state::load_spawn_registry(project);
    if let Err(e) = state::save_agent_names(&dir, &registry) {
        eprintln!("flywheel: cannot save .flywheel/agent-names.json: {e:#}");
    }
    if let Err(e) = state::publish_agent_bindings(project, &registry) {
        eprintln!("flywheel: cannot publish shared agent bindings: {e:#}");
    }
    if !join_channels.is_empty() {
        let pins: Vec<String> = registry
            .iter()
            .filter_map(|e| e.mail_identity.clone())
            .collect();
        ensure_and_join_channels(project, join_channels, &pins);
    }
    crate::log(
        project,
        state::EventKind::Add,
        json!({ "workspace_id": ws_id, "agents": spawned }),
    );
    add_effect.settle(Some(&format!("workspace={ws_id} added={}", spawned.len())));
    Ok(())
}

/// Persist an `add` seat's harness and model (bd-8fiwv): the add path used to
/// leave both empty, so `swarm status` showed `-` and the reconciler saw an
/// empty harness. The model is the harness's fallback route (coupled default,
/// then the implied slot), the same value a bare spawn would launch.
/// The model inputs for an added seat: registry plus an optional explicit
/// ask, plus the freshly minted harness session the relaunch needs to
/// reopen. One struct keeps `record_added_seat` within clippy's arg budget.
pub(crate) struct AddedSeatModel<'a> {
    pub reg: Option<&'a crate::models::ModelRegistry>,
    pub ask: Option<&'a str>,
    pub harness_session: Option<&'a str>,
}

impl<'a> AddedSeatModel<'a> {
    pub fn ask_else_fallback(&self, kind: &str) -> Option<String> {
        match self.ask.filter(|m| !m.trim().is_empty()) {
            // bd-iu00a: an explicit --model wins (from: user).
            Some(ask) => Some(ask.trim().to_string()),
            None => self
                .reg
                .and_then(|r| bare_fallback_model(r, kind))
                .map(|(choice, _)| choice.as_ask().to_string()),
        }
    }
}

/// bd-syne9: an explicit `--model` on `add` must reach the launch, not just
/// the registry. Mirrors the bare spawn lane — argv where the harness takes a
/// flag, pane env where it does not (opencode's root rejects `--model`).
fn add_model_launch(kind: &str, ask: Option<&str>) -> Result<(Vec<String>, Option<String>)> {
    let Some(ask) = ask.filter(|m| !m.trim().is_empty()) else {
        return Ok((Vec::new(), None));
    };
    crate::bare_model_launch(
        kind,
        &crate::models::ModelChoice::parse(ask.trim()),
        "",
        None,
    )
}

pub(crate) fn record_added_seat(
    cfg: &Config,
    project: &str,
    name: &str,
    pane_id: &str,
    kind: &str,
    mail_identity: Option<&str>,
    model: AddedSeatModel<'_>,
) {
    let mut entry = match mail_identity {
        Some(mid) => state::SpawnEntry::with_mail_identity(pane_id, name, mid),
        None => state::SpawnEntry::legacy(pane_id, name),
    };
    entry.harness = Some(kind.to_string());
    entry.model = model.ask_else_fallback(kind);
    entry.model_pin = entry.model.clone();
    entry.harness_session = model.harness_session.map(str::to_string);
    crate::record_spawn_entry(cfg, project, entry);
}

/// bd-koafr: the add door takes ONE options struct, like spawn, so the
/// argument count stays clippy-clean as options grow.
#[derive(Debug, Clone, Default)]
pub(crate) struct AddOpts {
    pub counts: crate::AgentCounts,
    pub kinds: Vec<(String, u32)>,
    pub settle_secs: u64,
    pub request_key: Option<String>,
    pub join_channels: Vec<String>,
    pub assign: Vec<String>,
    /// bd-iu00a: an optional explicit model ask; None means harness-default.
    pub model: Option<String>,
}

pub(crate) fn cmd_add(cfg: &Config, project: &str, opts: AddOpts) -> Result<()> {
    let AddOpts {
        counts,
        kinds,
        settle_secs,
        request_key,
        join_channels,
        assign,
        model,
    } = opts;
    let counts = &counts;
    let kinds = &kinds;
    let request_key = request_key.as_deref();
    let join_channels = &join_channels;
    crate::check_project_spelling(project, "add")?;
    refuse_non_temp_seat_dir(project, &crate::project_dir(cfg, project))?;
    let assign = super::spawn::parse_assign(&assign)?;
    let _ = &assign;
    // A mutating door must not pave over a corrupt fleet: refuse first.
    state::load_spawn_registry_strict(project).map_err(|e| anyhow!("{e}"))?;
    // Grok with no auth sits Blocked on a browser sign-in screen until the
    // add wait burns out (bd-i4p0s). Refuse fast with the fix instead.
    if plan_includes_grok(counts, kinds, |s| cfg.resolve_kind(s)) {
        check_grok_auth("grok").map_err(|e| anyhow!("{e}"))?;
    }
    // Retired harnesses never reach a pane (bd-xswbw).
    refuse_retired_plan(kinds, |s| cfg.resolve_kind(s))?;
    // One plane resolution for the whole door, with spawn's guard: a typo'd
    // backend refuses before any side effect (the hc arm below dials the
    // socket directly, bypassing the factory), and an explicit rex pin with no
    // CLI refuses here instead of after the effect row is journaled.
    let plane = crate::backend::resolve_plane(cfg);
    crate::backend::factory::require_mux_for_spawn(plane.configured.as_str())?;
    if plane.plane == crate::backend::Plane::Rex {
        if !plane.rex_reachable {
            bail!(
                "add: {} — install the rex CLI or select the fallback (FLYWHEEL_BACKEND=hc)",
                plane.reason
            );
        }
        return cmd_add_rex(
            cfg,
            project,
            counts,
            kinds,
            settle_secs,
            RexAddExtras {
                request_key,
                join_channels,
                model: model.as_deref(),
            },
        );
    }
    let plan = crate::recipe_counts(None, counts, kinds)?;
    let request_key = request_key.map(str::trim).filter(|k| !k.is_empty());
    let add_base = format!("{}-add", swarm_label(project));
    let add_subject = match request_key {
        Some(key) => crate::request_receipts::label_for_request_key(&add_base, key),
        None => crate::slugify_label(&add_base).0,
    };
    let add_plan = crate::request_receipts::plan_digest(
        &plan
            .iter()
            .map(|(short, n)| (cfg.resolve_kind(short), *n, None))
            .collect::<Vec<_>>(),
    );
    if let Some(key) = request_key {
        match crate::request_receipts::spawn_gate(
            crate::request_receipts::load_spawn_row(project, &add_subject).as_ref(),
            &add_plan,
        ) {
            crate::request_receipts::Gate::Proceed => {}
            crate::request_receipts::Gate::Replay => {
                print_json(&json!({
                    "request_key": key,
                    "slot": add_subject,
                    "already_added": true,
                    "replay": true,
                }));
                eprintln!(
                    "flywheel: add request key {key:?} already settled this slot ({add_subject}) — \
                     replaying, no second add. Its panes: flywheel list --json."
                );
                return Ok(());
            }
            crate::request_receipts::Gate::InFlight => bail!(
                "add request key {key:?} is IN FLIGHT (slot {add_subject}) — a second dispatch \
                 could add panes into a workspace that is still receiving the first. Inspect it \
                 with `flywheel status {project}`, or retry with a fresh --request-key."
            ),
            crate::request_receipts::Gate::Conflict => bail!(
                "add request key {key:?} was already used for a DIFFERENT plan (the recorded plan \
                 digest differs) — refusing to hand back another add's slot under this key. Use a \
                 fresh --request-key for the new plan."
            ),
        }
    }
    let add_effect = match request_key {
        Some(_) => agent_ref::AgentEffectGuard::begin_with(
            agent_ref::AgentEffect::prepare(project, &add_subject, agent_ref::AgentPhase::Spawn)
                .with_plan_digest(add_plan),
        )?,
        None => {
            agent_ref::AgentEffectGuard::begin(project, &add_subject, agent_ref::AgentPhase::Spawn)?
        }
    };
    let dir = crate::project_dir(cfg, project);
    let mut c = crate::hc::Client::connect(Some(&cfg.socket_path()))?;
    let ws_id = crate::add_target_workspace(&mut c, project)?;
    let agents = c.agent_list()?;
    let mut taken_names = crate::add_taken_names(
        agents
            .iter()
            .map(|a| (a.name.as_deref(), a.pane_id.as_str())),
        &state::load_spawn_registry(project),
    );
    let existing: Vec<AgentInfo> = agents
        .into_iter()
        .filter(|a| a.workspace_id == ws_id)
        .collect();
    let panes = c.pane_list()?;
    let root = panes
        .first()
        .ok_or_else(|| anyhow!("workspace {ws_id} has no panes"))?;
    let mut ordinals: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for a in &existing {
        let Some(name) = a.name.as_deref() else {
            continue;
        };
        for (short, _) in &plan {
            if let Some(o) = crate::agent_ordinal(name, project, short) {
                ordinals
                    .entry(short.clone())
                    .and_modify(|m| *m = (*m).max(o))
                    .or_insert(o);
            }
        }
    }
    let mut prev = root.pane_id.clone();
    let model_reg = crate::models::ModelRegistry::load_routing().ok();
    let mut spawned: Vec<Value> = Vec::new();
    let integration_statuses = crate::read_integration_statuses();
    let mut preflighted_kinds: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (short, n) in &plan {
        let kind = cfg.resolve_kind(short);
        if preflighted_kinds.insert(kind.clone()) {
            crate::preflight_kind_integration(&mut c, &kind, &integration_statuses);
        }
        for _ in 0..*n {
            let ordinal = ordinals.entry(short.clone()).or_insert(0);
            *ordinal += 1;
            *ordinal = free_spawn_ordinal(project, short, *ordinal, &taken_names);
            let name = crate::agent_name_n(project, short, *ordinal);
            taken_names.insert(name.clone());
            let mail_identity = crate::pinned_mail_identity(cfg, project, &name, &kind);
            if mail_identity.is_none() {
                crate::refuse_unpinned_spawn(&name, None, backend::mail_backend(cfg).is_ok())?;
            }
            let (launch_args, env_model_pin) = add_model_launch(&kind, model.as_deref())?;
            // One value for every launch path (bd-0jaqn): derive the seat
            // setup from the add inputs, persist it, and launch only from it —
            // the same construction spawn uses, so an added seat relaunches
            // and resumes with its recorded session. The prime always travels
            // via send_text on this path, never in-arg.
            let state_dir = crate::config::state_dir();
            let mut edge = crate::seat_setup::gather_edge(&kind, &state_dir);
            if let Some(dir) = std::env::var("FLYWHEEL_TEST_DELIVERY_LOG_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
            {
                edge.delivery_log = Some(std::path::PathBuf::from(dir).join(format!(
                    "{}-{}.jsonl",
                    crate::cmd::spawn::sanitize_seat_segment(project),
                    crate::cmd::spawn::sanitize_seat_segment(
                        mail_identity.as_deref().unwrap_or(&name)
                    ),
                )));
            }
            let harness_session = fresh_session_id(&kind)
                .or_else(|| crate::captain_directory::capture_harness_session(&kind));
            let setup = crate::seat_setup::derive(&crate::seat_setup::SeatInputs {
                project_slug: project.to_string(),
                pin: mail_identity.as_deref().unwrap_or(&name).to_string(),
                harness: kind.clone(),
                mode: crate::seat_setup::SeatMode::Spawn,
                harness_session,
                env_model_pin: env_model_pin.clone(),
                mail_identity: mail_identity.clone(),
                plan_args: launch_args,
                has_peer_prime: true,
                workspace: Some(crate::swarm_label(project)),
                edge,
            })?;
            if let Err(e) = crate::seat_setup::persist(&state_dir, &setup) {
                eprintln!("flywheel: warn: cannot persist seat setup for {name}: {e:#}");
            }
            let mut pane_env = crate::pane::pane_env_for_launch(
                cfg,
                mail_identity.as_deref(),
                setup.env_model_pin.as_deref(),
            )?;
            {
                let cli = crate::events_tokens::ToronTokenCli {
                    bin: std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string()),
                };
                let now_us = chrono::Utc::now().timestamp_micros();
                crate::cmd::spawn::prepare_seat_events(&cli, &setup.spec(), now_us, &mut pane_env);
            }
            let p = crate::hc::pane_split(
                &c,
                &prev,
                "down",
                Some(&crate::utf8_path(&dir, "workspace dir")?),
                Some(&pane_env),
            )?;
            prev = p.pane_id.clone();
            let shell_ready = crate::hc::wait_shell_prompt(&c, &prev, Duration::from_secs(15));
            if !shell_ready {
                eprintln!(
                    "flywheel: warn: shell for {name} ({prev}) did not render a prompt \
                     within 15s — the launch command may be mangled by the booting shell"
                );
            }
            let agent = crate::start_agent_with_retry(
                &mut c,
                &name,
                &kind,
                &prev,
                crate::seat_setup::SeatLaunch::spawn(&setup),
            )
            .with_context(|| {
                format!(
                    "add {name}: pane {prev} left behind — close it with `hc terminal close {prev}`"
                )
            })?;
            let foreground =
                crate::hc::wait_agent_foreground(&c, &prev, &kind, &name, Duration::from_secs(15));
            if !foreground {
                match crate::hc::pane_process_info(&c, &prev)
                    .map(|pi| crate::hc::pane_agent_alive(&pi, &kind))
                {
                    Ok(Some(false)) => bail!(
                        "add {name}: agent process gone on {prev} — undriven shell left behind; close it with `hc terminal close {prev}`"
                    ),
                    Ok(_) => eprintln!(
                        "flywheel: warn: {name} ({prev}) not foreground within 15s — boot unverified; check with `hc terminal process-info --pane {prev}`"
                    ),
                    Err(e) => eprintln!(
                        "flywheel: warn: {name} ({prev}) liveness probe failed: {e:#} — boot unverified"
                    ),
                }
            }
            if settle_secs > 0 {
                std::thread::sleep(Duration::from_secs(settle_secs));
            }
            if !crate::needs_in_arg_prime(&kind) {
                crate::prime_line_via_send_text(
                    &mut c,
                    &prev,
                    &crate::doorbell::identity_prime(
                        &name,
                        mail_identity.as_deref().unwrap_or(&name),
                        project,
                    ),
                );
                prime_bootstrap(&mut c, &prev, &kind);
            }
            crate::bind_pane_mail_identity(
                cfg,
                project,
                &name,
                &agent.pane_id,
                mail_identity.as_deref(),
            );
            record_added_seat(
                cfg,
                project,
                &name,
                &agent.pane_id,
                &kind,
                mail_identity.as_deref(),
                crate::cmd::spawn::AddedSeatModel {
                    reg: model_reg.as_ref(),
                    ask: model.as_deref(),
                    harness_session: setup.harness_session.as_deref(),
                },
            );
            // bd-w5tgg: best-effort like spawn — the seat is already launched and
            // registered, so a remote mailbox's failed role pin (ADR-0027) must warn,
            // not exit 1 with the pane line unprinted.
            let bound = crate::bind_spawn_role(cfg, project, None, short, mail_identity.as_deref());
            crate::note_role_bind_result(bound, project);
            println!("  {} {}", crate::output::kind_paint(&kind), agent.pane_id);
            spawned
                .push(json!({ "name": agent.name, "kind": agent.agent, "pane_id": agent.pane_id }));
        }
    }
    let registry = state::load_spawn_registry(project);
    if let Err(e) = state::save_agent_names(&dir, &registry) {
        eprintln!("flywheel: cannot save .flywheel/agent-names.json: {e:#}");
    }
    if let Err(e) = state::publish_agent_bindings(project, &registry) {
        eprintln!("flywheel: cannot publish shared agent bindings: {e:#}");
    }
    if !join_channels.is_empty() {
        let pins: Vec<String> = registry
            .iter()
            .filter_map(|e| e.mail_identity.clone())
            .collect();
        ensure_and_join_channels(project, join_channels, &pins);
    }
    crate::log(
        project,
        state::EventKind::Add,
        json!({ "workspace_id": ws_id, "agents": spawned }),
    );
    add_effect.settle(Some(&format!("workspace={ws_id} added={}", spawned.len())));
    dispatch_assignments(project, &assign, None)?;
    Ok(())
}

pub(crate) fn preflight_gate(
    cfg: &Config,
    skip: bool,
    mode: crate::preflight::Mode,
    project: Option<&str>,
) -> Result<()> {
    if skip {
        return Ok(());
    }
    let checks = crate::preflight::run(cfg, mode, project);
    if crate::preflight::all_pass(&checks) {
        return Ok(());
    }
    eprint!("{}", crate::preflight::render(&checks));
    bail!("preflight failed — fix the above or pass --skip-preflight");
}

/// `flywheel preflight --mode <m> [--project <p>] [--work] [--json]`
pub(crate) fn cmd_preflight(
    cfg: &Config,
    mode: &str,
    project: Option<&str>,
    work: bool,
    json: bool,
) -> Result<()> {
    let pf_mode = crate::preflight::Mode::named(mode, work).ok_or_else(|| {
        anyhow::anyhow!("unknown preflight mode: {mode} (steer|loop|workflow|cron)")
    })?;
    let checks = crate::preflight::run(cfg, pf_mode, project);
    if json {
        print_json(&crate::preflight::to_json(&checks));
    } else {
        print!("{}", crate::preflight::render(&checks));
    }
    if !crate::preflight::all_pass(&checks) {
        std::process::exit(1);
    }
    Ok(())
}

/// ADR-0019 D10 hosted park arm. The caller is hosted (`location == hosted`
/// for `--as`, no rex block). New key: write `Prepared` then `Parked` with
/// the typed payload and return handled — no fact, no dispatch. Same key
/// while parked: `in_flight`. Past the bound: settle `Unknown` with
/// `approval_expired` and mail the asker. A denied key replays
/// `approval_denied` and never dispatches. Returns true when the steer is
/// fully answered here; false means the normal gate path continues.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostedParkOpts<'a> {
    pub project_owned: &'a str,
    pub pin: &'a str,
    pub objective: &'a str,
    pub direct: bool,
    pub crew: Option<&'a str>,
    pub reuse: Option<&'a str>,
    pub retain: bool,
    pub retire_orphans: bool,
    pub request_key: Option<&'a str>,
}

pub(crate) fn cmd_steer_hosted_park(opts: HostedParkOpts<'_>) -> Result<bool> {
    let HostedParkOpts {
        project_owned,
        pin,
        objective,
        direct,
        crew,
        reuse,
        retain,
        retire_orphans,
        request_key,
    } = opts;
    let key = request_key
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("steer: hosted pin {pin} parks for approval — pass --request-key <key>")
        })?;
    let slot = crate::request_receipts::door_slot(project_owned, "steer", key);
    let payload = crate::request_receipts::SteerPayload {
        objective: objective.to_string(),
        crew: crew.unwrap_or("-").to_string(),
        direct,
        reuse: reuse.unwrap_or("-").to_string(),
        retain,
        retire_orphans,
        project: project_owned.to_string(),
        bead_id: None,
    };
    let digest = payload.digest();
    match crate::request_receipts::load_door_receipt(project_owned, "steer", &slot) {
        None => {
            if crate::request_receipts::has_other_parked_steer(project_owned, pin, &slot) {
                print_json(&json!({
                    "approval": "in_flight",
                    "request_key": key,
                    "slot": slot,
                    "reason": "another steer is already parked for this pin",
                }));
                bail!(
                    "steer: a parked steer is already awaiting approval for pin {pin} — in_flight"
                );
            }
            crate::request_receipts::park_steer(project_owned, &slot, &digest, payload, pin)?;
            print_json(&json!({
                "approval": "required",
                "request_key": key,
                "slot": slot,
                "asker": pin,
            }));
            eprintln!(
                "flywheel: steer parked for operator approval (slot {slot}) — run `flywheel captain approve {project_owned} --request-key {key} --as <operator-pin> --decision approve|deny`"
            );
            Ok(true)
        }
        Some(row) if row.state == agent_ref::EffectState::Parked => {
            let parked_at = row.parked_at_ms.ok_or_else(|| {
                anyhow::anyhow!(
                    "steer: parked row for slot {slot} has no park timestamp — approval_mismatch"
                )
            })?;
            if crate::request_receipts::approval_expired(
                parked_at,
                crate::request_receipts::now_ms(),
            ) {
                let mut expired = row;
                expired.state = agent_ref::EffectState::Unknown;
                expired.evidence = Some("approval_expired".to_string());
                crate::request_receipts::journal_door_row(project_owned, &expired)?;
                crate::mail_approval_notice(project_owned, pin, key)?;
                print_json(&json!({
                    "approval": "expired",
                    "request_key": key,
                    "slot": slot,
                }));
                return Ok(true);
            }
            print_json(&json!({
                "approval": "in_flight",
                "request_key": key,
                "slot": slot,
            }));
            bail!("steer: slot {slot} is parked awaiting approval — in_flight");
        }
        Some(row)
            if row.state == agent_ref::EffectState::Settled
                && row.evidence.as_deref() == Some("denied") =>
        {
            print_json(&json!({
                "approval": "approval_denied",
                "request_key": key,
                "slot": slot,
                "replay": true,
            }));
            eprintln!(
                "flywheel: steer key already denied (slot {slot}) — approval_denied, not dispatching"
            );
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SteerOpts<'a> {
    pub objective: &'a str,
    pub direct: bool,
    pub crew: Option<&'a str>,
    pub project: Option<&'a str>,
    pub reuse: Option<&'a str>,
    pub retain: bool,
    pub retire_orphans: bool,
    pub json: bool,
    pub yes: bool,
    pub request_key: Option<&'a str>,
    pub as_agent: Option<&'a str>,
}

pub(crate) fn cmd_steer(cfg: &Config, opts: SteerOpts<'_>) -> Result<()> {
    let SteerOpts {
        objective,
        direct,
        crew,
        project,
        reuse,
        retain,
        retire_orphans,
        json,
        yes,
        request_key,
        as_agent,
    } = opts;
    if objective.trim().is_empty() {
        bail!("steer: objective must not be empty");
    }
    let explicit_project = project.is_some();
    let project_owned = crate::cron::detect_project(cfg, project).ok_or_else(|| {
        anyhow::anyhow!(
            "steer: --project is required for AUTHORITATIVE MaterialContext path              (pass --project <slug> or run from a workspace/<project> cwd)"
        )
    })?;
    crate::check_project_spelling(&project_owned, "steer")?;
    if !explicit_project {
        eprintln!("flywheel: steer: inheriting --project={project_owned} from workspace cwd");
    }
    let project: Option<&str> = Some(project_owned.as_str());
    let hosted_pin: Option<&str> = match as_agent {
        Some(pin)
            if crate::request_receipts::is_hosted_caller(agent_ref::binding_location_for(
                &project_owned,
                pin,
            )) =>
        {
            Some(pin)
        }
        _ => None,
    };
    if let Some(pin) = hosted_pin
        && cmd_steer_hosted_park(HostedParkOpts {
            project_owned: &project_owned,
            pin,
            objective,
            direct,
            crew,
            reuse,
            retain,
            retire_orphans,
            request_key,
        })?
    {
        return Ok(());
    }
    let request_key = request_key.map(str::trim).filter(|k| !k.is_empty());
    let direct_flag = if direct { "direct" } else { "goal" };
    let retain_flag = if retain { "retain" } else { "reap" };
    let orphans_flag = if retire_orphans { "orphans" } else { "keep" };
    let steer_digest = crate::request_receipts::payload_digest(
        "steer-v1",
        &[
            objective,
            crew.unwrap_or("-"),
            direct_flag,
            reuse.unwrap_or("-"),
            retain_flag,
            orphans_flag,
        ],
    );
    let mut steer_receipt: Option<crate::request_receipts::DoorReceiptGuard> = None;
    if let Some(key) = request_key {
        let slot = crate::request_receipts::door_slot(&project_owned, "steer", key);
        match crate::request_receipts::receipt_gate(
            crate::request_receipts::load_door_receipt(&project_owned, "steer", &slot).as_ref(),
            &steer_digest,
        ) {
            crate::request_receipts::Gate::Proceed => {
                steer_receipt = Some(crate::request_receipts::DoorReceiptGuard::begin(
                    &project_owned,
                    "steer",
                    &slot,
                    &steer_digest,
                )?);
            }
            crate::request_receipts::Gate::Replay => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "request_key": key,
                        "slot": slot,
                        "already_steered": true,
                        "replay": true,
                    }))?
                );
                eprintln!(
                    "flywheel: steer request key {key:?} already settled this slot ({slot}) — \
                     replaying, no second dispatch. Its run: flywheel history --project \
                     {project_owned}."
                );
                return Ok(());
            }
            crate::request_receipts::Gate::InFlight => bail!(
                "steer request key {key:?} is IN FLIGHT (slot {slot}) — a second dispatch could \
                 start a second run under the same objective. Inspect it with `flywheel status \
                 {project_owned}`, or retry with a fresh --request-key once the first settles."
            ),
            crate::request_receipts::Gate::Conflict => bail!(
                "steer request key {key:?} was already used for a DIFFERENT objective or mode (the \
                 recorded payload digest differs) — refusing to hand back another steer's slot \
                 under this key. Use a fresh --request-key for the new steer."
            ),
        }
    }
    let summary = format!("AUTHORITATIVE OPERATOR OBJECTIVE: {objective}");
    if let Err(e) =
        crate::append_pending_fact(&crate::config::state_dir(), &project_owned, &summary)
    {
        if let Some(g) = steer_receipt.take() {
            g.mark_failed(&format!("material fact queue failed: {e:#}"));
        }
        bail!(
            "steer: could not queue material MaterialContext fact for project {project_owned}: {e:#}"
        );
    }
    let mut crew_owned = crew.map(|s| s.to_string());
    let mut role_model_owned: Vec<String> = Vec::new();
    let mut role_harness_owned: Vec<String> = Vec::new();
    if !json && yes && crew.is_some() {
        eprintln!(
            "flywheel: warn: --yes is redundant with an explicit --crew (briefing already skipped)"
        );
    }
    let brief = crate::briefing_enabled(json, yes, crew, std::io::stdin().is_terminal());
    if brief {
        if let Some(p) = project {
            let ws_label = state::load_spawn_meta(p).unwrap_or_else(|| crate::swarm_label(p));
            // Wave11: label-pinned entry (same single world read as assemble).
            let snap =
                crate::snapshot::assemble_with_label(cfg, p, &ws_label, crate::doorbell_now_unix());
            eprintln!("{}", crate::snapshot::bearings_line(&snap));
        }
        let mut ctx =
            crate::steer_briefing_context(objective, if direct { "goal-direct" } else { "goal" })?;
        crate::enrich_suggestions_live(
            &mut ctx,
            objective,
            &crate::authority::RuntimeAuthority::resolve(),
        );
        let outcome = crate::steer_brief::run_briefing(
            &ctx,
            &mut std::io::stdin().lock(),
            &mut std::io::stdout(),
        )?;
        match outcome {
            crate::steer_brief::BriefingOutcome::Abort => {
                if let Some(g) = steer_receipt.take() {
                    g.mark_failed("aborted by the operator at the briefing gate");
                }
                bail!("steer: aborted by the operator at the briefing gate");
            }
            crate::steer_brief::BriefingOutcome::Go {
                budget,
                role_models,
                role_harnesses,
            } => {
                crew_owned = Some(budget.to_string());
                role_model_owned = role_models
                    .iter()
                    .map(|(role, model)| format!("{role}={model}"))
                    .collect();
                role_harness_owned = role_harnesses
                    .iter()
                    .map(|(role, kind)| format!("{role}={kind}"))
                    .collect();
            }
        }
    }
    match crate::check_bead_file_hold(cfg, &project_owned, objective)? {
        crate::HoldVerdict::Clear => {}
        crate::HoldVerdict::Held => {
            if let Some(g) = steer_receipt.take() {
                g.settle_file_held();
            }
            print_json(&json!({
                "file_hold": true,
                "objective": objective,
            }));
            eprintln!("flywheel: steer: target bead is file-held — not dispatching");
            return Ok(());
        }
        crate::HoldVerdict::Unknown(msg) => {
            if let Some(g) = steer_receipt.take() {
                g.mark_unknown(&msg);
            }
            bail!("steer: file-hold check could not notify the holder: {msg}");
        }
    }
    let run = crate::steer_run_cmd(
        objective,
        direct,
        crew_owned.as_deref(),
        project,
        reuse,
        retain,
        retire_orphans,
        json,
        &role_model_owned,
        &role_harness_owned,
    );
    let out = crate::cmd_workflow(cfg, &run);
    if let Some(g) = steer_receipt.take() {
        match &out {
            Ok(()) => g.settle(crate::request_receipts::Delivery::Queued),
            Err(e) => g.mark_unknown(&format!("steer dispatch failed: {e:#}")),
        }
    }
    out
}

/// Dispatched from `main()`; moved from crate root (bd-wave5-main-eviction-d5hht).
/// flywheel ADR-0022 phase 1: the dry-run plan builder.
///
/// Resolves exactly as the real spawn does (`spawn_model_rows` /
/// `bare_model_launch` provenance plus `headless::interactive_model_plan`
/// per item) and returns the `flywheel-plan.v1` without touching any pane,
/// registry, mail, or journal state. Provenance: bare `--model` => User;
/// profile model => Profile; implied slot model => Slot; coupled default =>
/// HarnessDefault; no model at all => `model: null`.
///
/// Pure except for catalog/registry/profile lookups, which are reads.
/// A dry-run never refuses: where the real spawn would bail (unknown
/// profile), the plan builder errors the same way; where it would fall back
/// to "(harness default)", the plan says `model: null`.
/// ADR-0022 §3.1: spawn's launch decision IS the verified PlanMachine's
/// verdict. Pure: builds the machine with `PlanContext { yes, ..default }`,
/// steps `Resolve { needs_consent, jev: Ok }` — the plan records no Jev
/// failure, so `Ok` is honest today — and reads the resulting state:
/// Confirmed launches, anything else asks with today's refusal lines.
/// The PlanCmd `Journal` and `Launch` commands are descriptive here, never
/// executed: executing `Journal` comes with the effect journal wiring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanGate {
    Launch,
    Ask {
        consent: Vec<String>,
        blocked: Vec<String>,
    },
}

pub(crate) fn plan_gate(plan: &crate::swarm_plan::Plan, yes: bool) -> PlanGate {
    use crate::elm::plan_statechart::{JevOutcome, PlanEvent, PlanState, build_plan_machine};
    use toron_core::kernel::MachineState;
    let machine = build_plan_machine();
    let start = MachineState::at(
        PlanState::Drafting,
        crate::elm::plan_statechart::PlanContext {
            yes,
            ..Default::default()
        },
    );
    let out = machine.step_state(
        &start,
        &PlanEvent::Resolve {
            needs_consent: plan.needs_consent.clone(),
            jev: JevOutcome::Ok,
        },
    );
    if out.configuration.primary() == Some(&PlanState::Confirmed) {
        return PlanGate::Launch;
    }
    let mut consent = Vec::new();
    if !yes {
        for item in &plan.needs_consent {
            consent.push(format!(
                "consent required: {} {} ({})",
                item.seat,
                item.field,
                item.reason.as_str()
            ));
        }
        consent.push("re-run with --yes to proceed".to_string());
    }
    let mut blocked = Vec::new();
    for seat in &plan.seats {
        for (field_name, field) in [
            ("model", &seat.model),
            ("effort", &seat.effort),
            ("mode", &seat.mode),
            ("phase", &seat.phase),
        ] {
            if let Some(f) = field
                && let crate::swarm_plan::FieldStatus::Blocked { remedy } = &f.status
            {
                blocked.push(format!(
                    "{} {} {} `{}` is blocked: {}",
                    seat.role, seat.harness, field_name, f.value, remedy
                ));
            }
        }
    }
    PlanGate::Ask { consent, blocked }
}

/// Resolve one seat's model ask into its plan field (ADR-0022 D4 phase
/// 3a). The ask goes through `resolve_ask` (retirement, ambiguity, and
/// registry membership); the flag then goes through the existing launch
/// resolution so the delivery check sees exactly what would launch.
/// Returns the field plus the launch flag, so the caller can reuse the
/// flag for the effort delivery check without resolving twice.
fn resolve_model_field(
    registry: &models::ModelRegistry,
    harness: &str,
    ask: &crate::models::ModelChoice,
    from: crate::swarm_plan::Provenance,
    effort: Option<&str>,
) -> (crate::swarm_plan::Field, String) {
    use crate::models::{ModelChoice, RegistryMembership, Resolution};
    use crate::swarm_plan::{resolved_field, unresolved_field};
    let ModelChoice::Model(ask) = ask else {
        return (
            crate::swarm_plan::harness_default_field(from),
            String::new(),
        );
    };
    match registry.resolve_ask(ask, harness) {
        Resolution::Resolved {
            id,
            registry: reg,
            was,
        } => {
            let flag = registry.resolve(&id, harness);
            let launch = crate::headless::interactive_model_plan(harness, &flag, effort);
            let delivered =
                launch.args().iter().any(|a| a == &flag) || launch.env_pin() == Some(flag.as_str());
            let marker = match reg {
                RegistryMembership::Registered => None,
                RegistryMembership::Unregistered => Some("unregistered".to_string()),
            };
            (
                resolved_field(harness, flag.clone(), from, delivered, marker, was),
                flag,
            )
        }
        Resolution::Ambiguous { ask, candidates } => {
            let message = format!(
                "ambiguous model `{ask}` — did you mean one of: {}",
                candidates.join(", ")
            );
            (
                unresolved_field(harness, &ask, from, message),
                String::new(),
            )
        }
        Resolution::Retired { ask, remedy } => {
            (unresolved_field(harness, &ask, from, remedy), String::new())
        }
    }
}

/// Load the standing-preference store for a spawn: a missing file reads as
/// empty; a corrupt file fails loud naming the path.
fn load_spawn_preferences(path: &std::path::Path) -> Result<crate::preferences::PreferenceSet> {
    crate::preferences::PreferenceSet::load(path)
}

/// Effective bare ask with provenance: user `--model` (User), else the
/// standing model preference (Preference), else none (the existing default
/// chain decides). Provider pairs the user ask; effort is
/// preference-or-nothing. The plan and the launch read this: one
/// precedence, two readers.
pub(crate) struct BareAsk {
    model: Option<(crate::models::ModelChoice, crate::swarm_plan::Provenance)>,
    provider: String,
    effort: Option<(String, crate::swarm_plan::Provenance)>,
}

fn prefer_bare_inputs(
    prefs: &crate::preferences::PreferenceSet,
    item: &crate::SpawnItem,
    project: &str,
    bare_model: &str,
    bare_provider: &str,
) -> BareAsk {
    use crate::models::ModelChoice;
    use crate::swarm_plan::Provenance;
    let effort = crate::prefer_fill(prefs, item, crate::preferences::Field::Effort, project)
        .map(|value| (value, Provenance::Preference));
    if bare_model.is_empty() {
        match crate::prefer_fill(prefs, item, crate::preferences::Field::Model, project) {
            Some(model) => BareAsk {
                model: Some((ModelChoice::parse(&model), Provenance::Preference)),
                provider: String::new(),
                effort,
            },
            None => BareAsk {
                model: None,
                provider: String::new(),
                effort,
            },
        }
    } else {
        BareAsk {
            model: Some((ModelChoice::parse(bare_model), Provenance::User)),
            provider: bare_provider.to_string(),
            effort,
        }
    }
}

/// Per-role patch overrides: the single lowering of `--patch` specs into
/// launch inputs. `build_dry_run_plan` and every launch path
/// read this map, so plan and launch are one decision. Later patches win
/// per field; a model override clears its provider (the plan resolves the
/// raw value, so the launch must look it up raw too).
#[derive(Default)]
pub(crate) struct RoleOverride {
    pub harness: Option<String>,
    pub model: Option<(crate::models::ModelChoice, String)>,
    pub effort: Option<String>,
    pub mode: Option<String>,
}

/// Lower parsed patches into per-role launch inputs. ONE place where a patch
/// becomes launch input (bd-8g3uo rework).
pub(crate) fn patch_role_overrides(
    patches: &[crate::swarm_plan::PlanPatch],
) -> std::collections::BTreeMap<String, RoleOverride> {
    let mut map = std::collections::BTreeMap::new();
    for p in patches {
        let e = map
            .entry(p.seat.clone())
            .or_insert_with(RoleOverride::default);
        match &p.field {
            crate::swarm_plan::PatchField::Harness => e.harness = Some(p.value.clone()),
            crate::swarm_plan::PatchField::Model => {
                e.model = Some((crate::models::ModelChoice::parse(&p.value), String::new()))
            }
            crate::swarm_plan::PatchField::Effort => e.effort = Some(p.value.clone()),
            crate::swarm_plan::PatchField::Mode => e.mode = Some(p.value.clone()),
            // `spawn --patch` rejects `role` before it gets here.
            crate::swarm_plan::PatchField::Role => {}
        }
    }
    map
}

/// Effective bare launch triple for one role: the base ask with the role's
/// patch overrides applied. Every bare launch site (hc first, hc pane, rex)
/// AND the launch-parity test read this — one application point.
pub(crate) fn patched_bare_launch(
    overrides: &std::collections::BTreeMap<String, RoleOverride>,
    role: &str,
    ask: BareAsk,
) -> (crate::models::ModelChoice, String, Option<String>) {
    let ov = overrides.get(role);
    let (model, provider) = match ov.and_then(|o| o.model.clone()) {
        Some(pair) => pair,
        None => (
            ask.model
                .map(|(m, _)| m)
                .unwrap_or_else(|| crate::models::ModelChoice::parse("")),
            ask.provider,
        ),
    };
    let effort = ov
        .and_then(|o| o.effort.clone())
        .or_else(|| ask.effort.map(|(e, _)| e));
    (model, provider, effort)
}

/// Apply a role's patch overrides to a profile shadow in place. Same map as
/// the bare path; the launch plan builders then see patched values.
pub(crate) fn patch_shadow_profile(
    overrides: &std::collections::BTreeMap<String, RoleOverride>,
    role: &str,
    shadow: &mut crate::profile::Profile,
) {
    if let Some(o) = overrides.get(role) {
        if let Some((m, _)) = &o.model {
            shadow.model = m.as_ask().to_string();
        }
        if let Some(e) = &o.effort {
            shadow.effort = e.clone();
        }
    }
}

/// Mode argv for one role through the same builder the plan uses
/// (`headless::mode_launch_args`): empty when unpatched or undeployable.
/// Every launch path that reads overrides appends this to the seat's argv.
pub(crate) fn patched_mode_argv(
    overrides: &std::collections::BTreeMap<String, RoleOverride>,
    role: &str,
    harness: &str,
) -> Vec<String> {
    match overrides.get(role).and_then(|o| o.mode.clone()) {
        Some(m) => crate::headless::mode_launch_args(harness, &m).0,
        None => Vec::new(),
    }
}

/// Records the launched harness when the profile set none.
pub(crate) fn with_recorded_harness(mut entry: state::SpawnEntry, kind: &str) -> state::SpawnEntry {
    if entry.harness.is_none() {
        entry.harness = Some(kind.to_string());
    }
    entry
}

/// Merge freshly spawned rows into the persisted registry (bd-8hyom): spawn
/// saved only its new rows, wiping arrive-bound rows (a captain in another
/// session) so crew done lost its pane route. Reap-then-append with
/// replace-by-pane: dead rows go, live rows stay, fresh rows win.
/// `live` is None when the plane is unreadable — then every row stays.
pub(crate) fn merge_spawn_registry(
    existing: Vec<state::SpawnEntry>,
    live: Option<&std::collections::HashSet<String>>,
    backend: &str,
    fresh: Vec<state::SpawnEntry>,
) -> Vec<state::SpawnEntry> {
    let kept: Vec<state::SpawnEntry> = match live {
        Some(live) => crate::pane::reap_closed_rows(existing, live, backend).0,
        // The plane is unreadable: keep every row (fail open, never wipe).
        None => existing,
    };
    let fresh_panes: std::collections::HashSet<&str> =
        fresh.iter().map(|e| e.pane_id.as_str()).collect();
    let mut merged: Vec<state::SpawnEntry> = kept
        .into_iter()
        .filter(|e| !fresh_panes.contains(e.pane_id.as_str()))
        .collect();
    merged.extend(fresh);
    merged
}

/// bd-0jaqn gate 45 (pure rule): which live-registry rows a fresh spawn
/// retires to the resumable shelf. A row is stale when its pane is set, is
/// not one of this spawn's fresh panes, and has no live agent — a gone seat
/// from a closed workspace. The merge above keeps such rows (fail open: a
/// lingering pane still lists), so without this the next `swarm status`
/// counts them as fleet. Fresh rows and agent-live rows always stay; rows
/// with an empty pane (never launched) stay too. Only call on the success
/// path (fresh seats bound): a failing spawn leaves state untouched.
pub(crate) fn stale_spawn_rows<'a>(
    registry: &'a [state::SpawnEntry],
    fresh_panes: &std::collections::HashSet<String>,
    agent_panes: &std::collections::HashSet<String>,
) -> Vec<&'a state::SpawnEntry> {
    registry
        .iter()
        .filter(|e| {
            !e.pane_id.is_empty()
                && !fresh_panes.contains(&e.pane_id)
                && !agent_panes.contains(&e.pane_id)
        })
        .collect()
}

/// bd-rrlo2: outcome of the spawn-time token ensure, for logs and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeatTokenOutcome {
    Minted,
    Rotated,
    Current,
}

/// bd-rrlo2: make sure the seat's token file exists before launch, minting
/// (journaled, 0600, TTL) or rotating via the existing rotation when due.
/// A missing journal beside an existing file re-mints to heal it. Never
/// writes plaintext anywhere but the 0600 file.
pub(crate) fn ensure_seat_events_token<C: crate::events_tokens::TokenCli>(
    cli: &C,
    state_dir: &std::path::Path,
    project: &str,
    pin: &str,
    now_us: i64,
) -> Result<SeatTokenOutcome, String> {
    use crate::events_tokens as et;
    let token_path = et::token_path(state_dir, project, pin);
    let journal = state_dir.join("events-token-journal.jsonl");
    if token_path.is_file()
        && let Ok((hash, expires_us)) = et::last_minted(&journal, project, pin)
    {
        let state = et::TokenState {
            hash,
            minted_us: 0,
            expires_us,
            path: token_path.display().to_string(),
        };
        if let Some(plan) =
            et::rotation_plan(&state, now_us, (et::ROTATE_BEFORE_SECS as i64) * 1_000_000)
        {
            et::rotate(cli, &plan, pin, project, &token_path, &journal, now_us)?;
            return Ok(SeatTokenOutcome::Rotated);
        }
        return Ok(SeatTokenOutcome::Current);
    }
    et::mint_and_store(
        cli,
        pin,
        project,
        et::PIN_TTL_SECS,
        &token_path,
        &journal,
        now_us,
    )?;
    Ok(SeatTokenOutcome::Minted)
}

#[cfg(test)]
pub(crate) fn provision_seat_events_token<C: crate::events_tokens::TokenCli>(
    cli: &C,
    state_dir: &std::path::Path,
    project: &str,
    kind: &str,
    pin: &str,
    now_us: i64,
) {
    if !crate::harness_registry::has_events_door(kind) {
        return;
    }
    if let Err(e) = ensure_seat_events_token(cli, state_dir, project, pin, now_us) {
        eprintln!(
            "flywheel: warn: events token mint failed for {pin}: {e}; using doorbell fallback"
        );
    }
}

#[cfg(test)]
pub(crate) fn provision_seat_before_launch<C: crate::events_tokens::TokenCli>(
    cli: &C,
    state_dir: &std::path::Path,
    project: &str,
    kind: &str,
    pin: Option<&str>,
    now_us: i64,
) {
    let Some(pin) = pin else { return };
    provision_seat_events_token(cli, state_dir, project, kind, pin, now_us);
}

/// Pure spec for preparing a seat's MCP Events wiring before launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SeatEventsSpec {
    pub project: String,
    pub pin: String,
    /// The opencode/claude session flywheel minted for this seat, when it has one.
    pub harness_session: Option<String>,
    pub client: crate::harness_registry::EventsClient,
    pub state_dir: std::path::PathBuf,
    pub data_home: std::path::PathBuf,
    pub toron_mcp_url: String,
    pub opencode_plugin_package: String,
    /// Operator pi settings, read at the edge; the plan stays pure.
    /// Read at the spawn edge for pi seats only. Ok({}) means no operator
    /// settings file; Err fails that seat open. Other harnesses get None.
    pub pi_operator_settings: Option<Result<serde_json::Value, String>>,
    /// Live-proof only: per-seat opt-in delivery log. Fleet seats get None.
    pub delivery_log: Option<std::path::PathBuf>,
}

/// Ordered side-effect plan produced by [`plan_seat_events`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SeatEventsEffect {
    EnsureToken {
        token_path: std::path::PathBuf,
    },
    EnsureDir {
        path: std::path::PathBuf,
    },
    WriteJsonConfig {
        path: std::path::PathBuf,
        content: serde_json::Value,
    },
    WritePiSeatSettings {
        agent_dir: std::path::PathBuf,
        operator: serde_json::Value,
        plugin: std::path::PathBuf,
    },
    MergeOpencodePlugin {
        package: String,
        options: serde_json::Value,
    },
    SetEnv {
        key: &'static str,
        value: String,
    },
}

pub(crate) fn sanitize_seat_segment(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn toron_events_watch(
    id: &str,
    project: &str,
    importance: Option<&str>,
    session_delivery: Option<&str>,
    with_payload_full: bool,
) -> serde_json::Value {
    let mut arguments = serde_json::json!({ "project": project });
    if let Some(level) = importance {
        arguments["importance"] = serde_json::json!(level);
    }
    let mut watch = serde_json::json!({
        "id": id,
        "server": "toron",
        "name": "mail.addressed",
        "arguments": arguments,
        "mode": "push",
    });
    if let Some(delivery) = session_delivery {
        watch["sessionDelivery"] = serde_json::json!(delivery);
    }
    if with_payload_full {
        watch["payload"] = serde_json::json!("full");
    }
    watch
}

fn toron_events_config(
    project: &str,
    toron_mcp_url: &str,
    seat_state_dir: &std::path::Path,
    token_file: Option<&std::path::Path>,
    with_payload_full: bool,
    urgent_steering: bool,
) -> serde_json::Value {
    let mut toron_server = serde_json::json!({
        "transport": "http",
        "url": toron_mcp_url,
    });
    if let Some(token_path) = token_file {
        toron_server["tokenFile"] = serde_json::json!(token_path.display().to_string());
    }
    let watches = if urgent_steering {
        vec![
            toron_events_watch(
                "mail-addressed-urgent",
                project,
                Some("urgent"),
                Some("steer"),
                with_payload_full,
            ),
            {
                let mut watch = toron_events_watch(
                    "mail-addressed-normal",
                    project,
                    Some("normal"),
                    Some("queue"),
                    with_payload_full,
                );
                let args = watch["arguments"].as_object_mut().expect("watch arguments");
                args.remove("importance");
                args.insert("importance_not".into(), serde_json::json!("urgent"));
                watch
            },
        ]
    } else {
        vec![toron_events_watch(
            "mail-addressed",
            project,
            None,
            None,
            with_payload_full,
        )]
    };
    let mut doc = serde_json::json!({
        "stateDir": seat_state_dir.display().to_string(),
        "servers": { "toron": toron_server },
        "watches": watches,
    });
    if with_payload_full {
        doc["payload"] = serde_json::json!("full");
    }
    doc
}

// pi/claude watch schemas are strictObject: sessionDelivery is rejected.
fn split_mail_watches_without_session_delivery(content: &mut serde_json::Value) {
    let Some(base) = content["watches"]
        .as_array()
        .and_then(|w| w.first().cloned())
    else {
        return;
    };
    let mut urgent = base.clone();
    urgent["id"] = serde_json::json!("mail-addressed-urgent");
    urgent["arguments"]["importance"] = serde_json::json!("urgent");
    let mut queue = base;
    queue["id"] = serde_json::json!("mail-addressed-normal");
    if let Some(args) = queue["arguments"].as_object_mut() {
        args.remove("importance");
        args.insert("importance_not".into(), serde_json::json!("urgent"));
    }
    content["watches"] = serde_json::json!([urgent, queue]);
}

/// Pure plan: map a seat's [`SeatEventsSpec`] to the ordered effects needed
/// to prepare its events door. Performs no I/O, clock, or env reads.
pub(crate) fn plan_seat_events(spec: &SeatEventsSpec) -> Vec<SeatEventsEffect> {
    use crate::harness_registry::{EventsClient, EventsPlugin};

    // Only a pi seat carries a settings read; a bad one wires no door.
    if spec
        .pi_operator_settings
        .as_ref()
        .is_some_and(|settings| settings.is_err())
    {
        return Vec::new();
    }

    let token_path = crate::events_tokens::token_path(&spec.state_dir, &spec.project, &spec.pin);
    let seat_root = spec
        .state_dir
        .join("mcp-events")
        .join(sanitize_seat_segment(&spec.project))
        .join(sanitize_seat_segment(&spec.pin));
    let seat_state_dir = seat_root.join("state");
    let seat_data_dir = seat_root.join("data");
    let seat_config_path = seat_root.join("mcp-events.json");

    let mut effects = match spec.client {
        EventsClient::None => Vec::new(),
        EventsClient::DaemonPump => vec![SeatEventsEffect::EnsureToken { token_path }],
        EventsClient::Plugin(plugin) => {
            let mut effects = vec![
                SeatEventsEffect::EnsureToken {
                    token_path: token_path.clone(),
                },
                SeatEventsEffect::EnsureDir {
                    path: seat_state_dir.clone(),
                },
            ];
            match plugin {
                EventsPlugin::OpencodeInline => {
                    let options = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        true,
                        true,
                    );
                    effects.push(SeatEventsEffect::MergeOpencodePlugin {
                        package: spec.opencode_plugin_package.clone(),
                        options,
                    });
                }
                EventsPlugin::AgyBridge => {
                    let content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        true,
                        false,
                    );
                    effects.push(SeatEventsEffect::EnsureDir {
                        path: seat_data_dir.clone(),
                    });
                    effects.push(SeatEventsEffect::WriteJsonConfig {
                        path: seat_config_path.clone(),
                        content,
                    });
                    effects.push(SeatEventsEffect::SetEnv {
                        key: "MCP_EVENTS_CONFIG",
                        value: seat_config_path.display().to_string(),
                    });
                    effects.push(SeatEventsEffect::SetEnv {
                        key: "MCP_EVENTS_STATE_DIR",
                        value: seat_state_dir.display().to_string(),
                    });
                    effects.push(SeatEventsEffect::SetEnv {
                        key: "MCP_EVENTS_DATA_DIR",
                        value: seat_data_dir.display().to_string(),
                    });
                }
                EventsPlugin::ClaudePlugin { .. } => {
                    let mut content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        false,
                        false,
                    );
                    split_mail_watches_without_session_delivery(&mut content);
                    effects.push(SeatEventsEffect::WriteJsonConfig {
                        path: seat_config_path.clone(),
                        content,
                    });
                    effects.push(SeatEventsEffect::SetEnv {
                        key: "MCP_EVENTS_CONFIG",
                        value: seat_config_path.display().to_string(),
                    });
                    effects.push(SeatEventsEffect::SetEnv {
                        key: "MCP_EVENTS_STATE_DIR",
                        value: seat_state_dir.display().to_string(),
                    });
                }
                EventsPlugin::PiExtension => {
                    let mut content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        false,
                        false,
                    );
                    split_mail_watches_without_session_delivery(&mut content);
                    effects.push(SeatEventsEffect::WriteJsonConfig {
                        path: seat_config_path.clone(),
                        content,
                    });
                    // bd-events-plugin-pins-5h110: this seat loads ONLY the
                    // installed pinned package. No legacy extension, no
                    // inherited npm package, no second client on the seat.
                    let agent_dir = spec
                        .state_dir
                        .join("pi-agents")
                        .join(sanitize_seat_segment(&spec.project))
                        .join(sanitize_seat_segment(&spec.pin));
                    effects.push(SeatEventsEffect::EnsureDir {
                        path: agent_dir.clone(),
                    });
                    effects.push(SeatEventsEffect::WritePiSeatSettings {
                        agent_dir: agent_dir.clone(),
                        operator: spec
                            .pi_operator_settings
                            .clone()
                            .and_then(Result::ok)
                            .unwrap_or_default(),
                        plugin: crate::harness_registry::pi_plugin_path(&spec.data_home),
                    });
                    effects.push(SeatEventsEffect::SetEnv {
                        key: "PI_CODING_AGENT_DIR",
                        value: agent_dir.display().to_string(),
                    });
                    effects.push(SeatEventsEffect::SetEnv {
                        key: "PI_MCP_EVENTS_CONFIG",
                        value: seat_config_path.display().to_string(),
                    });
                }
            }
            if let Some(path) = &spec.delivery_log {
                effects.push(SeatEventsEffect::SetEnv {
                    key: "MCP_EVENTS_DELIVERY_LOG",
                    value: path.display().to_string(),
                });
            }
            effects
        }
    };
    // brief AmberGorge-1796307940412012: every seat with an events door
    // carries its pin, so MCP Events channel hints name the exact --as.
    if !matches!(spec.client, EventsClient::None) {
        effects.push(SeatEventsEffect::SetEnv {
            key: "FLYWHEEL_MCP_PIN",
            value: spec.pin.clone(),
        });
        if let Some(session) = &spec.harness_session {
            effects.push(SeatEventsEffect::SetEnv {
                key: "FLYWHEEL_SESSION_ID",
                value: session.clone(),
            });
        }
    }
    effects
}

pub(crate) fn normalize_toron_mcp_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "http://127.0.0.1:18080/mcp".to_string();
    }
    if trimmed.ends_with("/mcp") {
        trimmed.to_string()
    } else {
        format!("{}/mcp", trimmed.trim_end_matches('/'))
    }
}

/// Edge interpreter for [`plan_seat_events`]: stages env changes and commits
/// them only when every effect succeeds, so a failure never leaves half-wired
/// env vars in `pane_env`.
pub(crate) fn interpret_seat_events<C: crate::events_tokens::TokenCli>(
    cli: &C,
    spec: &SeatEventsSpec,
    effects: &[SeatEventsEffect],
    now_us: i64,
    pane_env: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let mut staged = pane_env.clone();
    for effect in effects {
        match effect {
            SeatEventsEffect::EnsureToken { token_path } => {
                ensure_seat_events_token(cli, &spec.state_dir, &spec.project, &spec.pin, now_us)?;
                if !token_path.is_file() {
                    return Err(format!(
                        "token file missing after mint: {}",
                        token_path.display()
                    ));
                }
            }
            SeatEventsEffect::EnsureDir { path } => {
                std::fs::create_dir_all(path)
                    .map_err(|e| format!("create dir {}: {e}", path.display()))?;
            }
            SeatEventsEffect::WriteJsonConfig { path, content } => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("create config dir {}: {e}", parent.display()))?;
                }
                let json = serde_json::to_string_pretty(content)
                    .map_err(|e| format!("serialize config {}: {e}", path.display()))?;
                std::fs::write(path, format!("{json}\n"))
                    .map_err(|e| format!("write config {}: {e}", path.display()))?;
            }
            SeatEventsEffect::WritePiSeatSettings {
                agent_dir,
                operator,
                plugin,
            } => {
                let settings =
                    hc::pi_seat_settings(operator, plugin).map_err(|e| format!("{e:#}"))?;
                std::fs::write(
                    agent_dir.join("settings.json"),
                    format!(
                        "{}\n",
                        serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?
                    ),
                )
                .map_err(|e| format!("write pi seat settings: {e}"))?;
            }
            SeatEventsEffect::MergeOpencodePlugin { package, options } => {
                hc::apply_opencode_mcp_events_plugin(&mut staged, package, options)
                    .map_err(|e| format!("{e:#}"))?;
            }
            SeatEventsEffect::SetEnv { key, value } => {
                staged.insert((*key).to_string(), value.clone());
            }
        }
    }
    *pane_env = staged;
    Ok(())
}

/// Fail-open spawn step: plan and interpret seat events preparation, warning
/// and keeping the seat as a plain doorbell pin on any failure.
pub(crate) fn prepare_seat_events<C: crate::events_tokens::TokenCli>(
    cli: &C,
    spec: &SeatEventsSpec,
    now_us: i64,
    pane_env: &mut BTreeMap<String, String>,
) {
    // bd-0jaqn addendum: pre-747e91ff refused to build seat paths with no
    // HOME (the edge snapshot would hold relative data-home and plugin
    // paths). Keep that fail-closed edge in the effectful interpreter —
    // gather/derive stay pure and total — so the seat still spawns, on the
    // doorbell fallback, exactly as before.
    if std::env::var("HOME").is_err() {
        eprintln!(
            "flywheel: warn: HOME is unset; using doorbell fallback for {}",
            spec.pin
        );
        return;
    }
    if let Some(Err(err)) = &spec.pi_operator_settings {
        eprintln!(
            "flywheel: warn: seat events preparation for {} failed: {err}; using doorbell fallback",
            spec.pin
        );
        return;
    }
    let effects = plan_seat_events(spec);
    if let Err(err) = interpret_seat_events(cli, spec, &effects, now_us, pane_env) {
        eprintln!(
            "flywheel: warn: seat events preparation for {} failed: {err}; using doorbell fallback",
            spec.pin
        );
    }
}

/// Refuse a claude seat when the operator has enabled another plugin with our
/// pinned plugin's name. Claude keys plugins by name, so an enabled marketplace
/// copy plus `--plugin-dir` can shadow the pinned copy or double-deliver. Read
/// only; the operator removes the entry, flywheel never edits global config.
///
/// Exception: our own global registration (`mcp-events@flywheel` backed by
/// our marketplace at the install root) never clashes — but only once the
/// global-plugins flag is on, since step 3 removes per-seat injection at the
/// same time. With the flag off, an ours-looking entry is still refused.
fn claude_plugin_clash_for_kind(kind: &str) -> Result<(), String> {
    use crate::harness_registry::{EventsClient, EventsPlugin};
    if !matches!(
        crate::harness_registry::events_client(kind),
        EventsClient::Plugin(EventsPlugin::ClaudePlugin { .. })
    ) {
        return Ok(());
    }
    let config_dir = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude")
        });
    let settings_path = config_dir.join("settings.json");
    let Ok(raw) = std::fs::read_to_string(&settings_path) else {
        return Ok(());
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(());
    };
    let Some(enabled) = doc
        .get("enabledPlugins")
        .and_then(serde_json::Value::as_object)
    else {
        return Ok(());
    };
    let data_home = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share")
        });
    let install_root = crate::harness_registry::claude_plugin_path(&data_home);
    let global_on = std::env::var("FLYWHEEL_MCP_GLOBAL_PLUGINS").is_ok_and(|v| v == "1");
    for name in enabled.keys() {
        if name == "mcp-events" || name.starts_with("mcp-events@") {
            if global_on
                && name == crate::cmd::integration_all::CLAUDE_PLUGIN_ID
                && own_marketplace_points_at(&doc, &install_root)
            {
                continue;
            }
            return Err(format!(
                "claude seat: enabled plugin {name} in {} clashes with the pinned mcp-events plugin; remove it from enabledPlugins (or disable it) before spawning",
                settings_path.display()
            ));
        }
    }
    Ok(())
}

/// True when settings.json declares our marketplace pointing at our install
/// root: the entry is ours, not a foreign copy squatting the name.
fn own_marketplace_points_at(doc: &serde_json::Value, install_root: &std::path::Path) -> bool {
    doc.get("extraKnownMarketplaces")
        .and_then(|v| v.get(crate::cmd::integration_all::CLAUDE_MARKETPLACE))
        .and_then(|v| v.get("source"))
        .and_then(|v| v.get("path"))
        .and_then(|v| v.as_str())
        .is_some_and(|p| std::path::Path::new(p.trim_end_matches('/')) == install_root)
}

/// Mint a fresh harness session id at the spawn edge (clock + pid + counter;
/// impure by nature). `None` for harnesses without session ids.
pub(crate) fn fresh_session_id(kind: &str) -> Option<String> {
    let crate::harness_registry::SessionResume::ChosenId { .. } =
        crate::harness_registry::session_resume(kind)
    else {
        return None;
    };
    if crate::harness_registry::canonical(kind) == "opencode" {
        Some(opencode_session_id())
    } else {
        Some(claude_session_id())
    }
}

pub(crate) fn opencode_session_id() -> String {
    let (pid, now, seq) = session_seed();
    format!("ses-{pid}-{now}-{seq:x}")
}

/// A version-4-shaped UUID from the clock, pid and a counter; Claude's
/// `--session-id` accepts only UUIDs.
pub(crate) fn claude_session_id() -> String {
    let (pid, now, seq) = session_seed();
    let mut bits = now ^ (u128::from(pid) << 96) ^ (u128::from(seq) << 64);
    bits = (bits & !(0xf << 76)) | (0x4 << 76);
    bits = (bits & !(0x3 << 62)) | (0x2 << 62);
    let h = format!("{bits:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

pub(crate) fn session_seed() -> (u32, u128, u64) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (std::process::id(), now, seq)
}

/// Deliver `crew-card.md` via each harness's system-prompt carrier so crew
/// rules survive context compaction. Harnesses without a carrier keep the
/// one-line PTY fallback in `launch_bootstrap`.
pub(crate) fn crew_card_args_for(kind: &str, card_path: Option<&std::path::Path>) -> Vec<String> {
    let Some(card_path) = card_path else {
        return vec![];
    };
    let path = card_path.to_string_lossy().into_owned();
    match crate::harness_registry::canonical(kind).as_str() {
        "claude" => vec!["--append-system-prompt-file".to_string(), path],
        "pi" => vec!["--append-system-prompt".to_string(), path],
        _ => vec![],
    }
}

pub(crate) fn default_crew_card_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    let card_path = std::path::Path::new(&home).join(".agents/skills/flywheel-crew/crew-card.md");
    card_path.is_file().then_some(card_path)
}

/// Verbatim `add`-accepted flags from a spawn request (bd-gjtcw): the join
/// hint hands back what the operator asked for, never a guessed harness.
pub(crate) fn requested_spawn_flags(opts: &SpawnOpts) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (flag, n) in [
        ("--oc", opts.counts.oc),
        ("--pi", opts.counts.pi),
        ("--gk", opts.counts.gk),
    ] {
        if let Some(n) = n {
            parts.push(format!("{flag} {n}"));
        }
    }
    for (kind, n) in &opts.kinds {
        parts.push(format!("--kind {kind}={n}"));
    }
    parts.join(" ")
}

/// Parse every `--patch` spec once, preserving the raw spec for errors.
fn parse_role_patches(specs: &[String]) -> Result<Vec<crate::swarm_plan::PlanPatch>> {
    specs
        .iter()
        .map(|spec| {
            let patch = crate::swarm_plan::parse_patch(spec)
                .map_err(|e| anyhow::anyhow!("bad --patch {spec:?}: {e}"))?;
            if matches!(patch.field, crate::swarm_plan::PatchField::Role) {
                bail!(
                    "spawn --patch {spec:?}: `role` is the seat's identity in a plan; patch harness|model|effort|mode (a live role change is `swarm apply --patch <seat>.role=…`)"
                );
            }
            Ok(patch)
        })
        .collect()
}

/// Effective profile for one item: standing model/effort preferences fill a
/// copy, so the launch routes exactly what the plan resolved. Returns the
/// shadow plus the model and effort asks with provenance (a profile row
/// falls back to the profile's own values). The plan and the launch read
/// this: one precedence, two readers. The harness still comes from
/// `prefer_kind` at the call site.
type Ask = Option<(String, crate::swarm_plan::Provenance)>;

fn prefer_shadow_profile(
    prefs: &crate::preferences::PreferenceSet,
    item: &crate::SpawnItem,
    profile: &profile::Profile,
    project: &str,
) -> (profile::Profile, Ask, Ask) {
    use crate::swarm_plan::Provenance;
    let mut shadow = profile.clone();
    let model = if let Some(value) =
        crate::prefer_fill(prefs, item, crate::preferences::Field::Model, project)
    {
        shadow.model = value.clone();
        Some((value, Provenance::Preference))
    } else if shadow.model.is_empty() {
        None
    } else {
        Some((shadow.model.clone(), Provenance::Profile))
    };
    let effort = if let Some(value) =
        crate::prefer_fill(prefs, item, crate::preferences::Field::Effort, project)
    {
        shadow.effort = value.clone();
        Some((value, Provenance::Preference))
    } else if shadow.effort.is_empty() {
        None
    } else {
        Some((shadow.effort.clone(), Provenance::Profile))
    };
    (shadow, model, effort)
}

/// The request half of a dry-run plan: what to spawn, with what bare ask and
/// with which per-role patches.
pub(crate) struct PlanAsk<'a> {
    pub items: &'a [crate::SpawnItem],
    pub bare_model: &'a str,
    pub bare_provider: &'a str,
    pub overrides: &'a std::collections::BTreeMap<String, RoleOverride>,
}

pub(crate) fn build_dry_run_plan(
    cfg: &Config,
    catalog: &profile::ProfileCatalog,
    registry: &models::ModelRegistry,
    prefs: &crate::preferences::PreferenceSet,
    project: &str,
    ask: PlanAsk<'_>,
) -> Result<crate::swarm_plan::Plan> {
    use crate::swarm_plan::seat_status;
    let mut plan = crate::swarm_plan::Plan::new("swarm");
    for item in ask.items {
        let (harness, model, effort) = if item.profile.is_some() {
            let p = catalog
                .get(item.profile.as_deref().unwrap_or(""))
                .ok_or_else(|| {
                    anyhow!(
                        "unknown profile '@{}' (flywheel profile list)",
                        item.profile.as_deref().unwrap_or("")
                    )
                })?;
            let (_, model_ask, effort) = prefer_shadow_profile(prefs, item, p, project);
            let harness = crate::prefer_kind(cfg, item, catalog, registry, prefs, project)?;
            let model = match model_ask {
                Some((ask, from)) => match crate::models::ModelChoice::parse(&ask) {
                    crate::models::ModelChoice::HarnessDefault => {
                        Some((crate::models::ModelChoice::HarnessDefault, from))
                    }
                    crate::models::ModelChoice::Model(ask) => {
                        let (_, resolved) = registry.resolve_profile_route(&harness, &ask)?;
                        if resolved.is_empty() {
                            None
                        } else {
                            Some((crate::models::ModelChoice::Model(resolved), from))
                        }
                    }
                },
                None => None,
            };
            (harness, model, effort)
        } else {
            let harness = crate::prefer_kind(cfg, item, catalog, registry, prefs, project)?;
            let ask = prefer_bare_inputs(prefs, item, project, ask.bare_model, ask.bare_provider);
            let model = match ask.model {
                Some((choice, from)) => Some((bare_with_provider(choice, &ask.provider), from)),
                None => bare_fallback_model(registry, &harness),
            };
            (harness, model, ask.effort)
        };
        let patch = ask.overrides.get(item.short.as_str());
        let harness = patch.and_then(|o| o.harness.clone()).unwrap_or(harness);
        let model = match patch.and_then(|o| o.model.clone()) {
            Some((m, _)) => Some((m, crate::swarm_plan::Provenance::User)),
            None => model,
        };
        let effort = match patch.and_then(|o| o.effort.clone()) {
            Some(e) => Some((e, crate::swarm_plan::Provenance::User)),
            None => effort,
        };
        let patch_mode = patch
            .and_then(|o| o.mode.clone())
            .map(|m| (m, crate::swarm_plan::Provenance::User));
        let effort_str = effort.as_ref().map(|(value, _)| value.as_str());
        let (model_field, flag) = match model {
            None => (None, String::new()),
            Some((ask, from)) => {
                let (field, flag) = resolve_model_field(registry, &harness, &ask, from, effort_str);
                (Some(field), flag)
            }
        };
        let launch = crate::headless::interactive_model_plan(&harness, &flag, effort_str);
        let (_, effort_field) = seat_status(&harness, None, effort, &launch);
        // Spawn carries no mode/phase ask today: profiles name neither,
        // and stage contracts (the phase source) arrive with workflows.
        // Wired through the field fns so the values flow when a source
        // lands; today they render as null.
        let mode_field = crate::swarm_plan::mode_field(&harness, patch_mode);
        let phase_field = crate::swarm_plan::phase_field(&harness, None);
        plan.seats.push(crate::swarm_plan::Seat {
            role: item.short.clone(),
            count: item.count,
            harness,
            model: model_field,
            effort: effort_field,
            mode: mode_field,
            phase: phase_field,
            placement: "pane".to_string(),
        });
    }
    // ADR-0022 D5: the plan carries its computed consent set and the
    // effective policy into `--dry-run --json` and the launch gates below.
    let policy = cfg.consent_policy();
    let est = crate::swarm_plan::estimate_usd_per_mtok(&plan, registry);
    plan.needs_consent = crate::swarm_plan::needs_consent(&plan, &policy, est, cfg.crew_max());
    plan.policy = Some(policy);
    Ok(plan)
}

/// Bare-item model fallback in launch order (`bare_model_launch`): the
/// coupled default first (what the launch actually pins), then the implied
/// slot model, else none (`model: null` in the plan).
pub(crate) fn bare_fallback_model(
    registry: &models::ModelRegistry,
    harness: &str,
) -> Option<(crate::models::ModelChoice, crate::swarm_plan::Provenance)> {
    use crate::models::ModelChoice;
    if let Some(id) = registry.coupled_default_model(harness)
        && !id.is_empty()
    {
        return Some((
            ModelChoice::Model(id),
            crate::swarm_plan::Provenance::HarnessDefault,
        ));
    }
    // bd-iu00a: an OPEN harness with no model ask uses its OWN configured
    // model. Only a closed/coupled harness keeps the implied slot fallback.
    if crate::harness_registry::tier_of(harness).is_some_and(|t| t.may_be_asked_for_a_model()) {
        return Some((
            ModelChoice::HarnessDefault,
            crate::swarm_plan::Provenance::HarnessDefault,
        ));
    }
    if let Some(slot) = models::implied_slot_name_for_harness(harness)
        .and_then(|name| registry.effective_slot_model(name))
        && !slot.is_empty()
    {
        return Some((
            ModelChoice::Model(slot),
            crate::swarm_plan::Provenance::Slot,
        ));
    }
    None
}

/// `--provider` joins a concrete bare id; the harness-default ask has no id
/// to prefix, so it passes through untouched.
fn bare_with_provider(
    choice: crate::models::ModelChoice,
    provider: &str,
) -> crate::models::ModelChoice {
    use crate::models::ModelChoice;
    match choice {
        ModelChoice::HarnessDefault => ModelChoice::HarnessDefault,
        ModelChoice::Model(id) if provider.is_empty() => ModelChoice::Model(id),
        ModelChoice::Model(id) => ModelChoice::Model(format!("{provider}/{id}")),
    }
}

pub(crate) fn cmd_spawn(cfg: &Config, project: &str, opts: SpawnOpts) -> Result<()> {
    check_project_spelling(project, "spawn")?;
    refuse_non_temp_seat_dir(project, &crate::project_dir(cfg, project))?;
    let assign = super::spawn::parse_assign(&opts.assign)?;
    // A mutating door must not pave over a corrupt fleet: refuse first.
    state::load_spawn_registry_strict(project).map_err(|e| anyhow!("{e}"))?;
    let dir = project_dir(cfg, project);
    if !dir.exists() {
        let mut msg = format!(
            "project dir missing: {} (run: flywheel init {project})",
            dir.display()
        );
        if let Some(parent) = dir.parent().filter(|p| p.is_dir())
            && let Ok(rd) = std::fs::read_dir(parent)
        {
            let mut names: Vec<String> = rd
                .filter_map(std::result::Result::ok)
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().to_str().map(String::from))
                .filter(|n| !n.starts_with('.'))
                .collect();
            names.sort();
            if !names.is_empty() {
                msg.push_str(&format!(
                    "
projects available: {}",
                    names
                        .iter()
                        .take(10)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        bail!("{msg}");
    }
    let plane = crate::backend::resolve_plane(cfg);
    crate::backend::factory::require_mux_for_spawn(plane.configured.as_str())?;
    let prefs = load_spawn_preferences(&crate::preferences::preferences_path())?;
    if plane.plane == crate::backend::Plane::Rex {
        #[cfg(feature = "backend-superlogical")]
        {
            if !plane.rex_reachable {
                bail!(
                    "spawn: {} — install the rex CLI or select the fallback (FLYWHEEL_BACKEND=hc)",
                    plane.reason
                );
            }
            return cmd_spawn_rex(cfg, project, opts, &prefs);
        }
        #[cfg(not(feature = "backend-superlogical"))]
        bail!(
            "spawn: the rex pane plane needs the backend-superlogical feature (this is a lean hc-only build)"
        );
    }
    let kind_count_escape =
        opts.counts.oc.unwrap_or(0) + opts.counts.pi.unwrap_or(0) + opts.counts.gk.unwrap_or(0) > 0
            || !opts.kinds.is_empty()
            || !opts.bare_model.is_empty();
    if kind_count_escape && !opts.escape {
        eprintln!(
            "flywheel: spawn with --oc/--model/--provider is the escape hatch; default multi-lane is `workflow compose --parts wave-swarm --run`. Pass --escape to silence."
        );
    }
    let plan = match recipe_counts(opts.recipe.as_deref(), &opts.counts, &opts.kinds) {
        Ok(p) => p,
        Err(_e) if opts.profile_name.is_some() => Vec::new(),
        Err(e) => return Err(e),
    };
    // Retired harnesses never reach a pane (bd-xswbw).
    refuse_retired_plan(
        &plan
            .iter()
            .map(|(s, n)| (s.clone(), *n))
            .collect::<Vec<_>>(),
        |s| cfg.resolve_kind(s),
    )?;
    let catalog = profile::ProfileCatalog::load()?;
    let model_reg = models::ModelRegistry::load_routing()?;
    let profile_plan = match opts.profile_name.as_deref() {
        Some(p) => {
            let profile = catalog
                .get(p)
                .ok_or_else(|| anyhow!("unknown profile '@{p}' (flywheel profile list)"))?;
            Some((p, profile, opts.profile_count))
        }
        None => None,
    };
    let items = spawn_items_from_plan(plan, profile_plan);
    if items.is_empty() {
        bail!("nothing to spawn: pass --oc/--pi/--gk counts, --recipe NAME, or --profile NAME");
    }
    refuse_untrusted_claude_seats(&dir, &items)?;
    let patches = parse_role_patches(&opts.patches)?;
    let overrides = patch_role_overrides(&patches);
    let plan = build_dry_run_plan(
        cfg,
        &catalog,
        &model_reg,
        &prefs,
        project,
        PlanAsk {
            items: &items,
            bare_model: &opts.bare_model,
            bare_provider: &opts.bare_provider,
            overrides: &overrides,
        },
    )?;
    for (spec, patch) in opts.patches.iter().zip(patches.iter()) {
        crate::swarm_plan::validate_patch(&plan, patch)
            .map_err(|e| anyhow::anyhow!("bad --patch {spec:?}: {e}"))?;
    }
    if opts.dry_run {
        // bd-koafr: the assignment rides the envelope, never the seat plan.
        let doc = dry_run_doc(&plan, &assign);
        if opts.json {
            print_json(&doc);
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into())
            );
        }
        return Ok(());
    }
    if let PlanGate::Ask { consent, blocked } = plan_gate(&plan, opts.yes) {
        for line in &consent {
            eprintln!("consent: {line}");
        }
        for line in &blocked {
            eprintln!("blocked: {line}");
        }
        if !blocked.is_empty() {
            anyhow::bail!(
                "spawn refused: {} blocked field(s) would not be honoured — fix the ask (a blocked ask must not launch)",
                blocked.len()
            );
        }
        anyhow::bail!(
            "spawn refused: {} consent item(s) need operator sign-off — re-run with --yes",
            plan.needs_consent.len()
        );
    }
    // ADR-0022 D1 (bd-6setu.3): the plan is a durable object from the moment it
    // resolves to launch. The id is minted once and kept, so a replay names the
    // plan the swarm runs instead of rebuilding it from flags.
    let plan_record = crate::state::record_plan(project, &plan)?;
    let base_label = opts
        .label_override
        .as_deref()
        .map(String::from)
        .unwrap_or_else(|| swarm_label(project));
    let request_key = opts
        .request_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let plan = request_receipts::plan_digest(
        &items
            .iter()
            .map(|i| (i.short.clone(), i.count, i.kind.clone()))
            .collect::<Vec<_>>(),
    );
    let raw_label = match request_key {
        Some(key) => request_receipts::label_for_request_key(&base_label, key),
        None => base_label,
    };
    let (label, changed) = slugify_label(&raw_label);
    if changed && opts.label_override.is_some() {
        eprintln!(
            "flywheel: label {:?} normalized to {label:?} (slugs: lowercase + hyphens)",
            opts.label_override.as_deref()
        );
    }
    if label.is_empty() {
        bail!("workspace label must contain at least one alphanumeric character");
    }
    if let Some(key) = request_key {
        match request_receipts::spawn_gate(
            request_receipts::load_spawn_row(project, &label).as_ref(),
            &plan,
        ) {
            request_receipts::Gate::Proceed => {}
            request_receipts::Gate::Replay => {
                print_json(&json!({
                    "request_key": key,
                    "label": label,
                    "already_exists": true,
                    "replay": true,
                }));
                eprintln!(
                    "flywheel: request key {key:?} already settled this slot ({label}) — replaying, \
                     no second dispatch. Its panes: flywheel list --json."
                );
                return Ok(());
            }
            request_receipts::Gate::InFlight => bail!(
                "spawn request key {key:?} is IN FLIGHT (workspace label {label}) — a second \
                 dispatch could fork a crew into one workspace. Inspect it with `flywheel status \
                 {project}`, or retry with a fresh --request-key once the first attempt settles."
            ),
            request_receipts::Gate::Conflict => bail!(
                "spawn request key {key:?} was already used for a DIFFERENT plan (the recorded plan \
                 digest differs) — refusing to hand back another crew's slot under this key. Use a \
                 fresh --request-key for the new plan."
            ),
        }
    }
    if !opts.yes && std::io::stdin().is_terminal() {
        let rows = spawn_model_rows(
            &items,
            &catalog,
            &model_reg,
            cfg,
            &opts.bare_model,
            &prefs,
            project,
        )?;
        let defaults_on = model_reg.defaults.as_ref().is_some_and(|d| d.active());
        eprintln!("flywheel: spawn {project} — resolved models:");
        for (lane, h, m) in &rows {
            eprintln!("  {lane:24} {h:10} {m}");
        }
        if defaults_on {
            eprintln!(
                "  (operator default active: all slot aliases resolve through it — flywheel model clear-default to lift)"
            );
        }
        let go: bool = dialoguer::Confirm::new()
            .with_prompt("dispatch this crew?")
            .default(true)
            .interact()?;
        if !go {
            bail!("spawn: aborted by the operator at the model reconfirm gate");
        }
    }
    if opts.label_override.is_some()
        && let Err(e) = state::save_spawn_meta(project, &label)
    {
        eprintln!("flywheel: cannot save spawn label metadata: {e:#}");
    }

    let mut c = Client::connect(Some(&cfg.socket_path()))?;
    let split = project_workspaces(&mut c, project)?;
    if !split.foreign.is_empty() {
        let detail: Vec<String> = split
            .foreign
            .iter()
            .map(|ws| {
                format!(
                    "{} (label {:?}, {} panes)",
                    ws.workspace_id, ws.label, ws.pane_count
                )
            })
            .collect();
        eprintln!(
            "flywheel: warn: {} foreign workspace(s) share the {project} label but are not flywheel-owned — leaving them alone: {}",
            split.foreign.len(),
            detail.join(", ")
        );
    }
    let all_agents = c.agent_list()?;
    let plane_backend = backend::multiplexer_backend(cfg)?;
    let mut dead_owned: Vec<hc::WorkspaceInfo> = Vec::new();
    let mut live_owned: Vec<hc::WorkspaceInfo> = Vec::new();
    for ws in &split.owned {
        let ws_agents: Vec<_> = all_agents
            .iter()
            .filter(|a| a.workspace_id == ws.workspace_id)
            .collect();
        if ws_agents.is_empty() {
            live_owned.push(ws.clone());
            continue;
        }
        if ws_agents
            .iter()
            .any(|a| matches!(a.agent_status.as_str(), "working" | "blocked"))
        {
            live_owned.push(ws.clone());
            continue;
        }
        let mut all_dead = true;
        for a in &ws_agents {
            let kind = a.agent.as_deref().unwrap_or("opencode");
            let name = a.name.as_deref().unwrap_or("<null>");
            let alive = probe_agent_liveness(plane_backend.as_ref(), &a.pane_id, kind, name);
            if alive != Some(false) {
                all_dead = false;
                break;
            }
        }
        if all_dead {
            dead_owned.push(ws.clone());
        } else {
            live_owned.push(ws.clone());
        }
    }
    if !dead_owned.is_empty() {
        let detail: Vec<String> = dead_owned
            .iter()
            .map(|ws| {
                format!(
                    "{} (label {:?}, {} panes)",
                    ws.workspace_id, ws.label, ws.pane_count
                )
            })
            .collect();
        eprintln!(
            "flywheel: closing {} stale workspace(s) for {project} — all panes process-dead (bd-eign.3 B): {}",
            dead_owned.len(),
            detail.join(", ")
        );
        for ws in &dead_owned {
            if let Err(e) = c.workspace_close(&ws.workspace_id, true) {
                eprintln!("flywheel: close {} failed: {e:#}", ws.workspace_id);
            }
        }
        pane::reap_dead_registry_rows(project, &mut c);
    }
    let orphans = live_owned;
    let mut adopt: Option<hc::WorkspaceInfo> = None;
    if !orphans.is_empty() && opts.retire_orphans {
        let detail: Vec<String> = orphans
            .iter()
            .map(|ws| {
                format!(
                    "{} (label {:?}, {} panes)",
                    ws.workspace_id, ws.label, ws.pane_count
                )
            })
            .collect();
        eprintln!(
            "flywheel: closing {} pre-existing workspace(s) for {project}: {}",
            orphans.len(),
            detail.join(", ")
        );
        for ws in &orphans {
            if let Err(e) = c.workspace_close(&ws.workspace_id, true) {
                eprintln!("flywheel: close {} failed: {e:#}", ws.workspace_id);
            }
        }
        pane::reap_dead_registry_rows(project, &mut c);
    } else if !orphans.is_empty() {
        let detail: Vec<String> = orphans
            .iter()
            .map(|ws| {
                format!(
                    "{} (label {:?}, {} panes)",
                    ws.workspace_id, ws.label, ws.pane_count
                )
            })
            .collect();
        let live_ids: HashSet<&str> = orphans.iter().map(|ws| ws.workspace_id.as_str()).collect();
        let live_agents: Vec<hc::AgentInfo> = all_agents
            .iter()
            .filter(|a| live_ids.contains(a.workspace_id.as_str()))
            .cloned()
            .collect();
        // The ACTIVE plane is the truth for pane liveness: a closed rex pane
        // can linger in the hc client's list and look like a live fleet.
        let live_panes: std::collections::HashSet<String> = backend::multiplexer_backend(cfg)
            .ok()
            .and_then(|b| b.pane_list(None).ok())
            .map(|panes| panes.into_iter().map(|p| p.pane_id).collect())
            .unwrap_or_default();
        match crate::classify_spawn_workspace(&orphans, &live_agents, &live_panes) {
            crate::SpawnWorkspace::Fresh => {}
            crate::SpawnWorkspace::Add { index } => {
                let existing = orphans[index].clone();
                eprintln!(
                    "flywheel: {project}: workspace {} hosts no crew pins — adding panes into it",
                    existing.workspace_id
                );
                adopt = Some(existing);
            }
            crate::SpawnWorkspace::Join => {
                if opts.join {
                    eprintln!(
                        "{}",
                        spawn_join_notice(
                            project,
                            &detail.join(", "),
                            &requested_spawn_flags(&opts)
                        )
                    );
                    let pin =
                        crate::authority::select_agent_identity(None, &|k| std::env::var(k).ok());
                    return cmd_arrive(cfg, project, pin.as_deref(), None, None, None);
                }
                bail!(
                    "found {} pre-existing workspace(s) for {project} — stale panes from a killed swarm would race the new one: {}. Close them first (flywheel kill {project} or terminal workspace close <id>), pass --join to attach, or --retire-orphans to close them automatically.",
                    orphans.len(),
                    detail.join(", ")
                );
            }
        }
    }
    let first_pin = items.first().and_then(|item| {
        let kind = crate::prefer_kind(cfg, item, &catalog, &model_reg, &prefs, project).ok()?;
        pinned_mail_identity(cfg, project, &agent_name_n(project, &item.short, 1), &kind)
    });
    let mut first_bare: Option<(Vec<String>, Option<String>)> = None;
    let mut first_plan: Option<ProfileLaunchPlan> = match items.first() {
        Some(item) => {
            let kind = crate::prefer_kind(cfg, item, &catalog, &model_reg, &prefs, project)?;
            let kind = overrides
                .get(item.short.as_str())
                .and_then(|o| o.harness.clone())
                .unwrap_or(kind);
            match item.profile.as_deref().map(|pn| catalog.get(pn)) {
                Some(Some(p)) => {
                    let (mut shadow, _, _) = prefer_shadow_profile(&prefs, item, p, project);
                    patch_shadow_profile(&overrides, item.short.as_str(), &mut shadow);
                    let mut plan = profile_launch_plan(&kind, &shadow, None)?;
                    plan.args
                        .extend(patched_mode_argv(&overrides, item.short.as_str(), &kind));
                    Some(plan)
                }
                _ => {
                    let ask = prefer_bare_inputs(
                        &prefs,
                        item,
                        project,
                        &opts.bare_model,
                        &opts.bare_provider,
                    );
                    let (eff_model, eff_provider, eff_effort) =
                        patched_bare_launch(&overrides, item.short.as_str(), ask);
                    let (mut args, env_pin) =
                        bare_model_launch(&kind, &eff_model, &eff_provider, eff_effort.as_deref())?;
                    args.extend(patched_mode_argv(&overrides, item.short.as_str(), &kind));
                    first_bare = Some((args, env_pin));
                    None
                }
            }
        }
        None => None,
    };
    let mut plane_env = hc::plane_launch_env(cfg, first_pin.as_deref());
    if let Some(m) = first_plan
        .as_ref()
        .and_then(|p| p.env_model_pin.clone())
        .or_else(|| first_bare.as_ref().and_then(|(_, pin)| pin.clone()))
    {
        hc::apply_opencode_model_pin(&mut plane_env, &m)?;
    }
    let spawn_effect = match request_key {
        Some(_) => agent_ref::AgentEffectGuard::begin_with(
            agent_ref::AgentEffect::prepare(project, &label, agent_ref::AgentPhase::Spawn)
                .with_plan_digest(plan.clone()),
        )?,
        None => agent_ref::AgentEffectGuard::begin(project, &label, agent_ref::AgentPhase::Spawn)?,
    };
    let adopted = adopt.is_some();
    let (ws, root) = match adopt {
        Some(existing) => {
            let root = c
                .pane_list()?
                .into_iter()
                .find(|p| p.workspace_id == existing.workspace_id)
                .ok_or_else(|| {
                    anyhow!(
                        "workspace {} has no panes to add into",
                        existing.workspace_id
                    )
                })?;
            println!("workspace {} reused (no crew pins)", existing.workspace_id);
            (existing, root)
        }
        None => {
            let (ws, root) = c.workspace_create(
                Some(&utf8_path(&dir, "workspace dir")?),
                Some(&label),
                !opts.no_focus,
                Some(&plane_env),
            )?;
            let root = root.ok_or_else(|| anyhow!("workspace_create returned no root pane"))?;
            println!(
                "{}",
                if opts.no_focus {
                    format!("workspace {} created (background)", ws.workspace_id)
                } else {
                    format!("workspace {} created", ws.workspace_id)
                }
            );
            (ws, root)
        }
    };

    let mut spawned: Vec<Value> = Vec::new();
    let mut booted: Vec<(String, String, String)> = Vec::new();
    let mut registry: Vec<state::SpawnEntry> = Vec::new();
    let mut prev = root.pane_id.clone();
    // An adopted workspace's shell env is fixed: split a fresh pane for the
    // first agent so its model pin still lands.
    let mut first = !adopted;
    let mut ordinals: BTreeMap<String, u32> = BTreeMap::new();
    let peer_aware = opts.peer_aware && !opts.no_peer_aware;
    let peer_template: Option<String> = if peer_aware {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("integrations/peer-aware.md.tpl");
        match std::fs::read_to_string(&p) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!(
                    "flywheel: cannot read peer-aware template {}: {e}",
                    p.display()
                );
                None
            }
        }
    } else {
        None
    };
    let mut taken_names: std::collections::HashSet<String> = c
        .agent_list()
        .map(|agents| agents.into_iter().filter_map(|a| a.name).collect())
        .unwrap_or_default();
    let integration_statuses = read_integration_statuses();
    let mut preflighted_kinds: HashSet<String> = HashSet::new();
    for item in &items {
        let kind = crate::prefer_kind(cfg, item, &catalog, &model_reg, &prefs, project)?;
        let kind = overrides
            .get(item.short.as_str())
            .and_then(|o| o.harness.clone())
            .unwrap_or(kind);
        if preflighted_kinds.insert(kind.clone()) {
            preflight_kind_integration(&mut c, &kind, &integration_statuses);
        }
        for _ in 0..item.count {
            let ordinal = ordinals.entry(item.short.clone()).or_insert(0);
            *ordinal += 1;
            *ordinal = free_spawn_ordinal(project, &item.short, *ordinal, &taken_names);
            let name = agent_name_n(project, &item.short, *ordinal);
            taken_names.insert(name.clone());
            let mail_identity = pinned_mail_identity(cfg, project, &name, &kind);
            if mail_identity.is_none() {
                refuse_unpinned_spawn(
                    &name,
                    item.profile.as_deref(),
                    backend::mail_backend(cfg).is_ok(),
                )?;
            }
            let identity = mail_identity.as_deref().unwrap_or(&name);
            let (mut agent_args, model_pin, env_model_pin): (
                Vec<String>,
                Option<String>,
                Option<String>,
            ) = match &item.profile {
                Some(pname) => {
                    let p = catalog
                        .get(pname)
                        .expect("profile resolved at plan build (bd-eign.13)");
                    let (mut shadow, _, _) = prefer_shadow_profile(&prefs, item, p, project);
                    patch_shadow_profile(&overrides, item.short.as_str(), &mut shadow);
                    let mut plan = if first {
                        first_plan.take().ok_or_else(|| {
                            anyhow!(
                                "internal: the first agent's plan was resolved before \
                                 workspace.create but is no longer available"
                            )
                        })?
                    } else {
                        profile_launch_plan(&kind, &shadow, None)?
                    };
                    plan.args
                        .extend(patched_mode_argv(&overrides, item.short.as_str(), &kind));
                    // bd-t2z0b: say which verified tool build this seat gets.
                    if let Some(v) = &plan.version {
                        eprintln!("flywheel: {name}: {kind} pinned to v{v} (mise.toml)");
                    }
                    let model_pin = match crate::models::ModelChoice::parse(&plan.model) {
                        crate::models::ModelChoice::HarnessDefault => None,
                        crate::models::ModelChoice::Model(_) => Some(plan.model),
                    };
                    (plan.args, model_pin, plan.env_model_pin)
                }
                None => {
                    let (args, env_pin) = if first {
                        first_bare.take().ok_or_else(|| {
                            anyhow!(
                                "internal: the first agent's bare model plan was resolved before \
                                 workspace.create but is no longer available"
                            )
                        })?
                    } else {
                        let ask = prefer_bare_inputs(
                            &prefs,
                            item,
                            project,
                            &opts.bare_model,
                            &opts.bare_provider,
                        );
                        let (eff_model, eff_provider, eff_effort) =
                            patched_bare_launch(&overrides, item.short.as_str(), ask);
                        let (mut args, env_pin) = bare_model_launch(
                            &kind,
                            &eff_model,
                            &eff_provider,
                            eff_effort.as_deref(),
                        )?;
                        args.extend(patched_mode_argv(&overrides, item.short.as_str(), &kind));
                        (args, env_pin)
                    };
                    (args, None, env_pin)
                }
            };
            // One value for every launch path (bd-0jaqn): derive the seat
            // setup from spawn inputs, persist it, and launch only from it.
            // The peer-prime decision moves up here: derive needs it, and it
            // depends only on template/name/identity/project.
            let peer_args: Vec<String> = peer_template
                .as_ref()
                .map(|t| vec![peer_prompt_template(t, &name, identity, project)])
                .unwrap_or_else(|| vec![doorbell::identity_prime(&name, identity, project)]);
            let has_peer_prime = !peer_args.is_empty();
            let state_dir = crate::config::state_dir();
            let mut edge = crate::seat_setup::gather_edge(&kind, &state_dir);
            if let Some(dir) = std::env::var("FLYWHEEL_TEST_DELIVERY_LOG_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
            {
                edge.delivery_log = Some(std::path::PathBuf::from(dir).join(format!(
                    "{}-{}.jsonl",
                    crate::cmd::spawn::sanitize_seat_segment(project),
                    crate::cmd::spawn::sanitize_seat_segment(
                        mail_identity.as_deref().unwrap_or(&name)
                    ),
                )));
            }
            let harness_session = fresh_session_id(&kind)
                .or_else(|| crate::captain_directory::capture_harness_session(&kind));
            let setup = crate::seat_setup::derive(&crate::seat_setup::SeatInputs {
                project_slug: project.to_string(),
                pin: mail_identity.as_deref().unwrap_or(&name).to_string(),
                harness: kind.clone(),
                mode: crate::seat_setup::SeatMode::Spawn,
                harness_session,
                env_model_pin: env_model_pin.clone(),
                mail_identity: mail_identity.clone(),
                plan_args: agent_args.clone(),
                has_peer_prime,
                workspace: Some(label.clone()),
                edge,
            })?;
            if let Err(e) = crate::seat_setup::persist(&state_dir, &setup) {
                eprintln!("flywheel: warn: cannot persist seat setup for {name}: {e:#}");
            }
            // The model pin rides the pane env exactly once, from the setup.
            let mut pane_env = crate::pane::pane_env_for_launch(
                cfg,
                mail_identity.as_deref(),
                setup.env_model_pin.as_deref(),
            )?;
            claude_plugin_clash_for_kind(&kind).map_err(anyhow::Error::msg)?;
            let cli = crate::events_tokens::ToronTokenCli {
                bin: std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string()),
            };
            let now_us = chrono::Utc::now().timestamp_micros();
            crate::cmd::spawn::prepare_seat_events(&cli, &setup.spec(), now_us, &mut pane_env);
            agent_args = setup.argv_launch.clone();

            if let Some(line) = crate::seat_resume::deprecation_notice(&kind) {
                eprintln!("{line}");
            }
            // bd-mdpfr: hooks are installed by the operator-run integration
            // verb against the agent's real config dir, never at spawn.
            let pane_id = if first {
                first = false;
                prev.clone()
            } else {
                let p = hc::pane_split(
                    &c,
                    &prev,
                    "down",
                    Some(&utf8_path(&dir, "workspace dir")?),
                    Some(&pane_env),
                )?;
                prev = p.pane_id.clone();
                prev.clone()
            };
            let skills_digest = item
                .profile
                .as_deref()
                .and_then(|pname| catalog.get(pname))
                .and_then(|p| profile::skills_digest(&p.skills));

            let shell_ready = hc::wait_shell_prompt(&c, &pane_id, Duration::from_secs(15));
            if !shell_ready {
                eprintln!(
                    "flywheel: warn: shell for {name} ({pane_id}) did not render a prompt \
                     within 15s — the launch command may be mangled by the booting shell"
                );
            }
            let agent = start_agent_with_retry_profile(
                &mut c,
                &name,
                &kind,
                &pane_id,
                crate::seat_setup::SeatLaunch::spawn(&setup),
                LaunchCtx {
                    profile_name: item.profile.as_deref(),
                    project: Some(project),
                    cfg: Some(cfg),
                },
            )?;
            let ready =
                hc::wait_agent_foreground(&c, &pane_id, &kind, &name, Duration::from_secs(15));
            if !ready {
                eprintln!(
                    "flywheel: warn: {name} not foreground within 15s of spawn — the boot window race (bd-eign.6) still applies; prompts dispatched before the TUI is up may be lost"
                );
            }
            if opts.settle_secs > 0 {
                std::thread::sleep(Duration::from_secs(opts.settle_secs));
            }
            if has_peer_prime {
                prime_line_via_send_text(&mut c, &pane_id, &peer_args[0]);
                if comms_inbox_on() {
                    prime_bootstrap(&mut c, &pane_id, &kind);
                }
            } else {
                prime_line_via_send_text(
                    &mut c,
                    &pane_id,
                    &doorbell::identity_prime(&name, identity, project),
                );
                prime_bootstrap(&mut c, &pane_id, &kind);
            }
            if !opts.no_verify {
                let live = verify_or_respawn_pane(
                    &mut c,
                    &pane_id,
                    &name,
                    &kind,
                    &agent_args,
                    !has_peer_prime,
                    Duration::from_secs(120),
                )?;
                if !live {
                    bail!(
                        "{name} ({pane_id}) has no live agent process after spawn + recovery — the pane is a dead shell. Inspect it (hc terminal read {pane_id}), then recover manually (flywheel recover {project} {name}) or kill + re-spawn."
                    );
                }
            }
            booted.push((pane_id.clone(), name.clone(), kind.clone()));
            // governed-by: ADR-0001 (mail-register-on-spawn) — the pin was
            bind_pane_mail_identity(
                cfg,
                project,
                &name,
                &agent.pane_id,
                mail_identity.as_deref(),
            );
            note_role_bind_result(
                bind_spawn_role(
                    cfg,
                    project,
                    item.profile.as_deref(),
                    &item.short,
                    mail_identity.as_deref(),
                ),
                project,
            );
            let mut entry = match (&item.profile, &mail_identity) {
                (Some(p), Some(mid)) => state::SpawnEntry::profiled(
                    agent.pane_id.clone(),
                    name.clone(),
                    p.clone(),
                    kind.clone(),
                    Some(mid.clone()),
                ),
                (Some(p), None) => {
                    eprintln!(
                        "flywheel: warn: spawned {name} ({}) profile {p} with no mail identity (mail not configured); doorbell sweep skips unpinned panes",
                        agent.pane_id
                    );
                    state::SpawnEntry::profiled(
                        agent.pane_id.clone(),
                        name.clone(),
                        p.clone(),
                        kind.clone(),
                        None,
                    )
                }
                (None, Some(mid)) => state::SpawnEntry::with_mail_identity(
                    agent.pane_id.clone(),
                    name.clone(),
                    mid.clone(),
                ),
                (None, None) => {
                    eprintln!(
                        "flywheel: warn: spawned {name} ({}) with no mail identity (unpinned legacy entry); doorbell sweep skips unpinned panes — re-register with a mail identity to restore inbox checks",
                        agent.pane_id
                    );
                    state::SpawnEntry::legacy(agent.pane_id.clone(), name.clone())
                }
            };
            entry.model_pin = model_pin;
            entry.effort = item
                .profile
                .as_deref()
                .and_then(|pname| catalog.get(pname))
                .map(|p| p.effort.clone())
                .filter(|e| !e.is_empty());
            entry.mode = None;
            entry.skills_digest = skills_digest;
            entry.harness_session = setup.harness_session.clone();
            registry.push(with_recorded_harness(entry, &kind));
            println!(
                "  {} {}",
                kind_paint(&kind),
                dim(&format!("({})", agent.pane_id))
            );
            spawned.push(json!({
                "name": agent.name, "kind": agent.agent, "pane_id": agent.pane_id, "status": agent.agent_status.as_str()
            }));
        }
    }

    log(
        project,
        EventKind::Spawn,
        json!({
            "workspace_id": ws.workspace_id, "label": label, "agents": spawned,
            "plan_id": plan_record.id
        }),
    );

    // bd-8hyom: merge, never wipe — an arrive-bound row (a captain in another
    // session) must survive spawn or crew done loses its pane route.
    let live = c.pane_list().ok().map(|panes| {
        panes
            .into_iter()
            .map(|p| p.pane_id)
            .collect::<std::collections::HashSet<_>>()
    });
    if live.is_none() {
        eprintln!("flywheel: cannot list panes, keeping existing registry rows");
    }
    // Fresh panes gate the GS-039 name-binding check below: rows that heal
    // (fresh panes) must never fail, and stale rows retire to the resumable
    // shelf on the success path (see the stale retire below).
    let fresh_panes: std::collections::HashSet<String> =
        registry.iter().map(|e| e.pane_id.clone()).collect();
    let mut registry = merge_spawn_registry(
        state::load_spawn_registry(project),
        live.as_ref(),
        "hc",
        registry,
    );

    if let Err(e) = state::save_spawn_registry(project, &registry) {
        eprintln!("flywheel: cannot save spawn registry: {e:#}");
    }
    if let Err(e) = state::save_agent_names(&dir, &registry) {
        eprintln!("flywheel: cannot save .flywheel/agent-names.json: {e:#}");
    }
    if let Err(e) = state::publish_agent_bindings(project, &registry) {
        eprintln!("flywheel: cannot publish shared agent bindings: {e:#}");
    }
    doorbell::register_workspace_subscriptions(
        &config::state_dir(),
        project,
        &label,
        &registry
            .iter()
            .filter_map(|e| e.mail_identity.clone())
            .collect::<Vec<_>>(),
    );
    {
        use doorbell_rt::subscribe::SubscriptionStore;
        let prefix = format!("spawn-{label}-");
        let landed = SubscriptionStore::open(&config::state_dir())
            .list()
            .iter()
            .filter(|s| s.id.starts_with(&prefix))
            .count();
        let wake = agent_ref::AgentEffect {
            state: if landed == 0 {
                agent_ref::EffectState::Unknown
            } else {
                agent_ref::EffectState::Settled
            },
            evidence: Some(format!("subscribers={landed}")),
            ..agent_ref::AgentEffect::prepare(project, &label, agent_ref::AgentPhase::Wake)
        };
        if let Err(e) = agent_ref::journal_effect(project, &wake) {
            eprintln!("flywheel: warn: cannot journal wake observation for {label}: {e:#}");
        }
        if landed == 0 {
            eprintln!(
                "flywheel: WARNING — no doorbell wake subscription landed for workspace {label} \
                 (subscribers=0): rings / inbox-digest wakes / ack-SLA nudges will NOT be delivered \
                 to this swarm. Check the plane with `flywheel doorbell status`; re-arm with \
                 `doorbell start --host {project}/{label}` (bd-enov/F17)."
            );
        }
    }

    if !opts.no_verify {
        let listed = c.workspace_list()?;
        let created_id = ws.workspace_id.clone();
        if !listed.iter().any(|lws| lws.workspace_id == created_id) {
            bail!(
                "spawn created workspace {created_id} but `flywheel list` cannot see it — hc's session registry (session.json) failed to persist the workspace.
recovery: restart hc (launchctl kickstart -k gui/$(id -u)/com.hc... or `hc restart`), then re-run: flywheel spawn {project}
the panes may still be live in hc; `--no-verify` skips this check in scripts"
            );
        }
    }

    if !opts.no_verify && !registry.is_empty() {
        let routable = |e: &state::SpawnEntry| -> String {
            if pane_takes_hc_stamp(&e.pane_id) {
                e.mail_identity
                    .clone()
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| e.name.clone())
            } else {
                e.name.clone()
            }
        };
        let agents_now = c.agent_list()?;
        for e in &registry {
            if e.pane_id.is_empty() {
                continue;
            }
            let want = routable(e);
            let agent = agents_now.iter().find(|a| {
                a.pane_id == e.pane_id
                    && (a.name.as_deref().is_none_or(|n| n.is_empty())
                        || a.name.as_deref() != Some(want.as_str()))
            });
            let Some(agent) = agent else { continue };
            // bd-0jaqn wake-B: only bind panes in the spawned workspace. A
            // stale row can name a pane that now lives in another session;
            // renaming it there would relabel someone else's seat.
            if agent.workspace_id != ws.workspace_id {
                eprintln!(
                    "flywheel: GS-039 P0-4 name-bind skips foreign pane {} (not in {}): {want}",
                    e.pane_id, ws.workspace_id
                );
                continue;
            }
            if let Err(err) = c.agent_rename(&e.pane_id, &want) {
                eprintln!(
                    "flywheel: GS-039 P0-4 name-bind rename {} → {} failed: {err:#}",
                    e.pane_id, want
                );
            }
        }
        let agents_after = c.agent_list()?;
        // Only fresh seats gate swarm ready. Stale rows retire below, on
        // the success path only — never fatal, and a failing spawn leaves
        // state untouched.
        let still_unbound: Vec<String> = registry
            .iter()
            .filter(|e| !e.pane_id.is_empty() && fresh_panes.contains(&e.pane_id))
            .filter(
                |e| match agents_after.iter().find(|a| a.pane_id == e.pane_id) {
                    None => true,
                    Some(a) => {
                        let want = routable(e);
                        a.name.as_deref().is_none_or(|n| n.is_empty())
                            || a.name.as_deref() != Some(want.as_str())
                    }
                },
            )
            .map(|e| {
                let seen = agents_after
                    .iter()
                    .find(|a| a.pane_id == e.pane_id)
                    .and_then(|a| a.name.clone())
                    .unwrap_or_else(|| "<missing>".into());
                format!("{} ({}) saw={seen}", e.name, e.pane_id)
            })
            .collect();
        if !still_unbound.is_empty() {
            bail!(
                "spawn name-binding failed after settle (GS-039 P0-4 / GS-043 AgentRef): panes still unbound/wrong-name: {}. Refusing swarm ready — rebind manually (flywheel rebind {project}) or re-spawn.",
                still_unbound.join(", ")
            );
        }
        // bd-0jaqn gate 45: a non-fresh row with no live agent is a gone seat
        // from a closed workspace. It leaves the live registry for the
        // resumable shelf (relaunchable) so a later `swarm status` never
        // counts it as fleet.
        let agent_panes: std::collections::HashSet<String> =
            agents_after.iter().map(|a| a.pane_id.clone()).collect();
        let stale: Vec<(String, String)> = stale_spawn_rows(&registry, &fresh_panes, &agent_panes)
            .iter()
            .map(|e| (format!("{} ({})", e.name, e.pane_id), e.pane_id.clone()))
            .collect();
        if !stale.is_empty() {
            let gone: std::collections::HashSet<&str> =
                stale.iter().map(|(_, pane)| pane.as_str()).collect();
            let kept: Vec<state::SpawnEntry> = registry
                .iter()
                .filter(|e| !gone.contains(e.pane_id.as_str()))
                .cloned()
                .collect();
            match state::save_spawn_registry(project, &kept) {
                Err(e) => eprintln!("flywheel: cannot save reaped registry: {e:#}"),
                Ok(()) => {
                    state::archive_dropped_rows(project, &registry, &kept);
                    registry = kept;
                    eprintln!(
                        "flywheel: retired {} gone seat(s) to the resumable shelf: {}",
                        stale.len(),
                        stale
                            .iter()
                            .map(|(name, _)| name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
        }
    }

    if !opts.no_verify {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let agents = c.agent_list()?;
            let pending: Vec<AgentInfo> = agents
                .iter()
                .filter(|a| a.workspace_id == ws.workspace_id && is_still_booting(a))
                .cloned()
                .collect();
            if pending.is_empty() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                bail!(
                    "{}",
                    launch_pending_error(&pending).expect("pending non-empty here")
                );
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        let dead = dead_panes(&booted, |pane_id, kind| {
            hc::pane_process_info(&c, pane_id)
                .ok()
                .and_then(|pi| hc::pane_agent_alive(&pi, kind))
        });
        if !dead.is_empty() {
            let list = dead
                .iter()
                .map(|(_, n, p)| format!("{n} ({p})"))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "swarm not ready: {} — no live agent process (dead shell). Re-run spawn, or recover manually (flywheel recover {project} <name> / hc terminal read <id>)",
                list
            );
        }
    }

    if opts.no_verify {
        spawn_effect.mark_unknown(Some("--no-verify: workspace + readiness gates skipped"));
    } else {
        spawn_effect.settle(Some(&format!(
            "workspace={} panes={}",
            ws.workspace_id,
            booted.len()
        )));
    }

    let presence_project = project_dir(cfg, project)
        .to_str()
        .map(str::to_string)
        .unwrap_or_else(|| project.to_string());
    let (presence_mail, presence_mail_err) = match crate::mail_or_die(cfg) {
        Ok(m) => (Some(m), String::new()),
        Err(e) => (None, format!("{e:#}")),
    };
    let launched: HashSet<String> = booted
        .iter()
        .map(|(pane_id, _, _)| pane_id.clone())
        .collect();
    publish_presence_for_registry(
        presence_mail.as_ref(),
        &presence_mail_err,
        &presence_project,
        project,
        &registry,
        live.as_ref(),
        &launched,
    );

    if !opts.join_channels.is_empty() {
        let pins: Vec<String> = registry
            .iter()
            .filter_map(|e| e.mail_identity.clone())
            .collect();
        ensure_and_join_channels(project, &opts.join_channels, &pins);
    }

    if peer_aware {
        let exe = crate::self_exe().unwrap_or_else(|_| PathBuf::from("flywheel"));
        doorbell::ensure_running(
            &exe,
            &config::state_dir(),
            dispatcher_workspace(&ws, &label),
            project,
        )
        .context("doorbell dispatcher")?;
    }

    println!(
        "swarm ready: flywheel {} {} {}",
        kind_paint("send"),
        dim(project),
        dim("--to all --stage ce-execute")
    );
    dispatch_assignments(project, &assign, None)?;
    Ok(())
}

/// Rex arm of [`cmd_spawn`]: same plan/receipt/registry/presence contract over
/// `&dyn MultiplexerBackend`, never `Client::connect`. Kept as a separate
/// function so the hc path above stays byte-identical and this arm lifts
/// off cleanly. Selection is `REX_SESSION` (set = rex, empty = hc);
/// transport fallback inside `auto` stays Connect/Io/Timeout only.
///
/// Known deltas vs the hc path (all fail-closed or loud, never silent):
/// shell gate bails instead of warning (no verify-or-respawn net on rex),
/// per-kind hc preflight and the process-liveness probe are skipped
/// (hc-client-coupled), and the harness launch-hook bootstrap is not
/// installed (prime goes through `pane_run`).
/// bd-rex-reliability-ioyz D: drain the pre-subscribed event stream for
/// `terminal.child_exited` for `pane`. Raw lines carry the code (the event
/// map keeps child exits unmapped so the code survives); any other event
/// is not an exit. Bounded (~1 s): no event inside the bound is unknown,
/// never success.
#[cfg(feature = "backend-superlogical")]
fn poll_child_exit(
    stream: Option<&mut Box<dyn toron_plane::backend::EventStream>>,
    pane: &str,
) -> Option<i32> {
    let stream = stream?;
    for _ in 0..10_000 {
        match stream.read_event() {
            Ok(Some(toron_plane::backend::BackendEvent::Raw(line))) => {
                if let Some((block, code)) =
                    toron_plane::backend::superlogical::child_exit_code(&line)
                    && block == pane
                {
                    return Some(code);
                }
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    None
}

/// D: the recorded outcome for a child that exited with `code`. Nonzero is a
/// typed failure carrying the code; zero is the one-shot success.
#[cfg(feature = "backend-superlogical")]
fn exited_status(name: &str, pane: &str, code: i32) -> String {
    if code != 0 {
        eprintln!(
            "flywheel: {name} ({pane}) exited with code {code} — headless one-shot typed failure"
        );
    }
    format!("exited: {code}")
}

#[cfg(feature = "backend-superlogical")]
/// Dispatched from `main()`; moved from crate root (bd-wave5-main-eviction-d5hht).
pub(crate) fn cmd_spawn_rex(
    cfg: &Config,
    project: &str,
    opts: SpawnOpts,
    prefs: &crate::preferences::PreferenceSet,
) -> Result<()> {
    // A mutating door must not pave over a corrupt fleet: refuse first.
    state::load_spawn_registry_strict(project).map_err(|e| anyhow!("{e}"))?;
    let dir = project_dir(cfg, project);
    refuse_non_temp_seat_dir(project, &dir)?;
    let kind_count_escape =
        opts.counts.oc.unwrap_or(0) + opts.counts.pi.unwrap_or(0) + opts.counts.gk.unwrap_or(0) > 0
            || !opts.kinds.is_empty()
            || !opts.bare_model.is_empty();
    if kind_count_escape && !opts.escape {
        eprintln!(
            "flywheel: spawn with --oc/--model/--provider is the escape hatch; default multi-lane is `workflow compose --parts wave-swarm --run`. Pass --escape to silence."
        );
    }
    let plan = match recipe_counts(opts.recipe.as_deref(), &opts.counts, &opts.kinds) {
        Ok(p) => p,
        Err(_e) if opts.profile_name.is_some() => Vec::new(),
        Err(e) => return Err(e),
    };
    // Retired harnesses never reach a pane (bd-xswbw).
    refuse_retired_plan(
        &plan
            .iter()
            .map(|(s, n)| (s.clone(), *n))
            .collect::<Vec<_>>(),
        |s| cfg.resolve_kind(s),
    )?;
    let catalog = profile::ProfileCatalog::load()?;
    let model_reg = models::ModelRegistry::load_routing()?;
    let profile_plan = match opts.profile_name.as_deref() {
        Some(p) => {
            let profile = catalog
                .get(p)
                .ok_or_else(|| anyhow!("unknown profile '@{p}' (flywheel profile list)"))?;
            Some((p, profile, opts.profile_count))
        }
        None => None,
    };
    let items = spawn_items_from_plan(plan, profile_plan);
    if items.is_empty() {
        bail!("nothing to spawn: pass --oc/--pi/--gk counts, --recipe NAME, or --profile NAME");
    }
    refuse_untrusted_claude_seats(&dir, &items)?;
    let patches = parse_role_patches(&opts.patches)?;
    let overrides = patch_role_overrides(&patches);
    let plan = build_dry_run_plan(
        cfg,
        &catalog,
        &model_reg,
        prefs,
        project,
        PlanAsk {
            items: &items,
            bare_model: &opts.bare_model,
            bare_provider: &opts.bare_provider,
            overrides: &overrides,
        },
    )?;
    for (spec, patch) in opts.patches.iter().zip(patches.iter()) {
        crate::swarm_plan::validate_patch(&plan, patch)
            .map_err(|e| anyhow::anyhow!("bad --patch {spec:?}: {e}"))?;
    }
    if opts.dry_run {
        if opts.json {
            print_json(&serde_json::to_value(&plan)?);
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&plan).unwrap_or_else(|_| "{}".into())
            );
        }
        return Ok(());
    }
    if let PlanGate::Ask { consent, blocked } = plan_gate(&plan, opts.yes) {
        for line in &consent {
            eprintln!("consent: {line}");
        }
        for line in &blocked {
            eprintln!("blocked: {line}");
        }
        if !blocked.is_empty() {
            anyhow::bail!(
                "spawn refused: {} blocked field(s) would not be honoured — fix the ask (a blocked ask must not launch)",
                blocked.len()
            );
        }
        anyhow::bail!(
            "spawn refused: {} consent item(s) need operator sign-off — re-run with --yes",
            plan.needs_consent.len()
        );
    }
    // ADR-0022 D1 (bd-6setu.3): the plan is a durable object from the moment it
    // resolves to launch. The id is minted once and kept, so a replay names the
    // plan the swarm runs instead of rebuilding it from flags.
    let plan_record = crate::state::record_plan(project, &plan)?;
    let base_label = opts
        .label_override
        .as_deref()
        .map(String::from)
        .unwrap_or_else(|| swarm_label(project));
    let request_key = opts
        .request_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let plan = request_receipts::plan_digest(
        &items
            .iter()
            .map(|i| (i.short.clone(), i.count, i.kind.clone()))
            .collect::<Vec<_>>(),
    );
    let raw_label = match request_key {
        Some(key) => request_receipts::label_for_request_key(&base_label, key),
        None => base_label,
    };
    let (label, changed) = slugify_label(&raw_label);
    if changed && opts.label_override.is_some() {
        eprintln!(
            "flywheel: label {:?} normalized to {label:?} (slugs: lowercase + hyphens)",
            opts.label_override.as_deref()
        );
    }
    if label.is_empty() {
        bail!("workspace label must contain at least one alphanumeric character");
    }
    if let Some(key) = request_key {
        match request_receipts::spawn_gate(
            request_receipts::load_spawn_row(project, &label).as_ref(),
            &plan,
        ) {
            request_receipts::Gate::Proceed => {}
            request_receipts::Gate::Replay => {
                print_json(&json!({
                    "request_key": key,
                    "label": label,
                    "already_exists": true,
                    "replay": true,
                }));
                eprintln!(
                    "flywheel: request key {key:?} already settled this slot ({label}) — replaying, \
                     no second dispatch. Its panes: flywheel list --json."
                );
                return Ok(());
            }
            request_receipts::Gate::InFlight => bail!(
                "spawn request key {key:?} is IN FLIGHT (workspace label {label}) — a second \
                 dispatch could fork a crew into one workspace. Inspect it with `flywheel status \
                 {project}`, or retry with a fresh --request-key once the first attempt settles."
            ),
            request_receipts::Gate::Conflict => bail!(
                "spawn request key {key:?} was already used for a DIFFERENT plan (the recorded plan \
                 digest differs) — refusing to hand back another crew's slot under this key. Use a \
                 fresh --request-key for the new plan."
            ),
        }
    }
    if !opts.yes && std::io::stdin().is_terminal() {
        let rows = spawn_model_rows(
            &items,
            &catalog,
            &model_reg,
            cfg,
            &opts.bare_model,
            prefs,
            project,
        )?;
        let defaults_on = model_reg.defaults.as_ref().is_some_and(|d| d.active());
        eprintln!("flywheel: spawn {project} — resolved models:");
        for (lane, h, m) in &rows {
            eprintln!("  {lane:24} {h:10} {m}");
        }
        if defaults_on {
            eprintln!(
                "  (operator default active: all slot aliases resolve through it — flywheel model clear-default to lift)"
            );
        }
        let go: bool = dialoguer::Confirm::new()
            .with_prompt("dispatch this crew?")
            .default(true)
            .interact()?;
        if !go {
            bail!("spawn: aborted by the operator at the model reconfirm gate");
        }
    }
    if opts.label_override.is_some()
        && let Err(e) = state::save_spawn_meta(project, &label)
    {
        eprintln!("flywheel: cannot save spawn label metadata: {e:#}");
    }

    let backend = backend::multiplexer_backend(cfg)?;
    let split = {
        let ws_list = backend.workspace_list()?;
        let agents = backend.agent_list().unwrap_or_default();
        partition_workspaces(
            project,
            ws_list,
            &agents,
            state::load_spawn_meta(project).as_deref(),
        )
    };
    if !split.foreign.is_empty() {
        let detail: Vec<String> = split
            .foreign
            .iter()
            .map(|ws| {
                format!(
                    "{} (label {:?}, {} panes)",
                    ws.workspace_id, ws.label, ws.pane_count
                )
            })
            .collect();
        eprintln!(
            "flywheel: warn: {} foreign workspace(s) share the {project} label but are not flywheel-owned — leaving them alone: {}",
            split.foreign.len(),
            detail.join(", ")
        );
    }
    let orphans = split.owned;
    let mut adopt: Option<hc::WorkspaceInfo> = None;
    if !orphans.is_empty() && opts.retire_orphans {
        let detail: Vec<String> = orphans
            .iter()
            .map(|ws| {
                format!(
                    "{} (label {:?}, {} panes)",
                    ws.workspace_id, ws.label, ws.pane_count
                )
            })
            .collect();
        eprintln!(
            "flywheel: closing {} pre-existing workspace(s) for {project}: {}",
            orphans.len(),
            detail.join(", ")
        );
        for ws in &orphans {
            if let Err(e) = backend.workspace_close(&ws.workspace_id, true) {
                eprintln!("flywheel: close {} failed: {e:#}", ws.workspace_id);
            }
        }
        let live: std::collections::HashSet<String> = backend
            .pane_list(None)
            .map(|panes| panes.into_iter().map(|p| p.pane_id).collect())
            .unwrap_or_default();
        let (kept, pruned) = crate::pane::reap_closed_rows(
            state::load_spawn_registry(project),
            &live,
            backend.name(),
        );
        if pruned > 0 {
            eprintln!("flywheel: reaped {pruned} dead-pane registry row(s) for {project}");
            if let Err(e) = state::save_spawn_registry(project, &kept) {
                eprintln!("flywheel: cannot save reaped registry: {e:#}");
            }
        }
    } else if !orphans.is_empty() {
        let detail: Vec<String> = orphans
            .iter()
            .map(|ws| {
                format!(
                    "{} (label {:?}, {} panes)",
                    ws.workspace_id, ws.label, ws.pane_count
                )
            })
            .collect();
        let live_agents = backend.agent_list().unwrap_or_default();
        let live_panes: std::collections::HashSet<String> = backend
            .pane_list(None)
            .map(|panes| panes.into_iter().map(|p| p.pane_id).collect())
            .unwrap_or_default();
        match crate::classify_spawn_workspace(&orphans, &live_agents, &live_panes) {
            crate::SpawnWorkspace::Fresh => {}
            crate::SpawnWorkspace::Add { index } => {
                let existing = orphans[index].clone();
                eprintln!(
                    "flywheel: {project}: workspace {} hosts no crew pins — adding panes into it",
                    existing.workspace_id
                );
                adopt = Some(existing);
            }
            crate::SpawnWorkspace::Join => {
                if opts.join {
                    eprintln!(
                        "{}",
                        spawn_join_notice(
                            project,
                            &detail.join(", "),
                            &requested_spawn_flags(&opts)
                        )
                    );
                    let pin =
                        crate::authority::select_agent_identity(None, &|k| std::env::var(k).ok());
                    return cmd_arrive(cfg, project, pin.as_deref(), None, None, None);
                }
                bail!(
                    "found {} pre-existing workspace(s) for {project} — stale panes from a killed swarm would race the new one: {}. Close them first (flywheel kill {project}), pass --join to attach, or --retire-orphans to close them automatically.",
                    orphans.len(),
                    detail.join(", ")
                );
            }
        }
    }
    let spawn_effect = match request_key {
        Some(_) => agent_ref::AgentEffectGuard::begin_with(
            agent_ref::AgentEffect::prepare(project, &label, agent_ref::AgentPhase::Spawn)
                .with_plan_digest(plan.clone()),
        )?,
        None => agent_ref::AgentEffectGuard::begin(project, &label, agent_ref::AgentPhase::Spawn)?,
    };
    let adopted = adopt.is_some();
    let ws = match adopt {
        Some(existing) => {
            println!("workspace {} reused (no crew pins)", existing.workspace_id);
            existing
        }
        None => {
            let ws = backend.workspace_create(Some(&label))?;
            println!(
                "{}",
                if opts.no_focus {
                    format!("workspace {} created (background)", ws.workspace_id)
                } else {
                    format!("workspace {} created", ws.workspace_id)
                }
            );
            ws
        }
    };

    let mut spawned: Vec<Value> = Vec::new();
    let mut booted: Vec<(String, String, String)> = Vec::new();
    let mut registry: Vec<state::SpawnEntry> = Vec::new();
    let panes = backend.pane_list(Some(&ws.workspace_id))?;
    let mut prev = panes
        .first()
        .map(|p| p.pane_id.clone())
        .ok_or_else(|| anyhow!("rex: workspace {} has no panes", ws.workspace_id))?;
    let mut exit_stream =
        toron_plane::backend::superlogical::subscribe_session(&ws.workspace_id).ok();
    if let Some(stream) = exit_stream.as_mut() {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(2_000)));
        let live = matches!(stream.read_event(), Ok(Some(_)));
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        if !live {
            eprintln!(
                "flywheel: warn: rex events stream was not live before spawn — a one-shot exit \
                 code will read unknown (no replay on rex events)"
            );
            exit_stream = None;
        }
    }
    if let Some(stream) = exit_stream.as_mut() {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    }
    // An adopted workspace's blocks keep their env: split a fresh one for the
    // first agent so its env-carried model pin still lands.
    let mut first = !adopted;
    let mut ordinals: BTreeMap<String, u32> = BTreeMap::new();
    let peer_aware = opts.peer_aware && !opts.no_peer_aware;
    let peer_template: Option<String> = if peer_aware {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("integrations/peer-aware.md.tpl");
        match std::fs::read_to_string(&p) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!(
                    "flywheel: cannot read peer-aware template {}: {e:#}",
                    p.display()
                );
                None
            }
        }
    } else {
        None
    };
    let mut taken_names: std::collections::HashSet<String> = backend
        .agent_list()
        .map(|agents| agents.into_iter().filter_map(|a| a.name).collect())
        .unwrap_or_default();
    for item in &items {
        let kind = crate::prefer_kind(cfg, item, &catalog, &model_reg, prefs, project)?;
        let kind = overrides
            .get(item.short.as_str())
            .and_then(|o| o.harness.clone())
            .unwrap_or(kind);
        for _ in 0..item.count {
            let ordinal = ordinals.entry(item.short.clone()).or_insert(0);
            *ordinal += 1;
            *ordinal = free_spawn_ordinal(project, &item.short, *ordinal, &taken_names);
            let name = agent_name_n(project, &item.short, *ordinal);
            taken_names.insert(name.clone());
            let mail_identity = pinned_mail_identity(cfg, project, &name, &kind);
            if mail_identity.is_none() {
                refuse_unpinned_spawn(
                    &name,
                    item.profile.as_deref(),
                    backend::mail_backend(cfg).is_ok(),
                )?;
            }
            let identity = mail_identity.as_deref().unwrap_or(&name);
            let (agent_args, model_pin, env_model_pin): (
                Vec<String>,
                Option<String>,
                Option<String>,
            ) = match &item.profile {
                Some(pname) => {
                    let p = catalog
                        .get(pname)
                        .expect("profile resolved at plan build (bd-eign.13)");
                    let (mut shadow, _, _) = prefer_shadow_profile(prefs, item, p, project);
                    patch_shadow_profile(&overrides, item.short.as_str(), &mut shadow);
                    let mut plan = profile_launch_plan(&kind, &shadow, None)?;
                    plan.args
                        .extend(patched_mode_argv(&overrides, item.short.as_str(), &kind));
                    // bd-t2z0b: say which verified tool build this seat gets.
                    if let Some(v) = &plan.version {
                        eprintln!("flywheel: {name}: {kind} pinned to v{v} (mise.toml)");
                    }
                    let model_pin = match crate::models::ModelChoice::parse(&plan.model) {
                        crate::models::ModelChoice::HarnessDefault => None,
                        crate::models::ModelChoice::Model(_) => Some(plan.model),
                    };
                    (plan.args, model_pin, plan.env_model_pin)
                }
                None => {
                    let ask = prefer_bare_inputs(
                        prefs,
                        item,
                        project,
                        &opts.bare_model,
                        &opts.bare_provider,
                    );
                    let (eff_model, eff_provider, eff_effort) =
                        patched_bare_launch(&overrides, item.short.as_str(), ask);
                    let (mut args, env_pin) =
                        bare_model_launch(&kind, &eff_model, &eff_provider, eff_effort.as_deref())?;
                    args.extend(patched_mode_argv(&overrides, item.short.as_str(), &kind));
                    (args, None, env_pin)
                }
            };
            // One value for every launch path (bd-0jaqn): derive the seat
            // setup from spawn inputs, persist it, and launch only from it.
            let peer_args: Vec<String> = peer_template
                .as_ref()
                .map(|t| vec![peer_prompt_template(t, &name, identity, project)])
                .unwrap_or_else(|| vec![doorbell::identity_prime(&name, identity, project)]);
            let has_peer_prime = !peer_args.is_empty();
            let state_dir = crate::config::state_dir();
            let mut edge = crate::seat_setup::gather_edge(&kind, &state_dir);
            if let Some(dir) = std::env::var("FLYWHEEL_TEST_DELIVERY_LOG_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
            {
                edge.delivery_log = Some(std::path::PathBuf::from(dir).join(format!(
                    "{}-{}.jsonl",
                    crate::cmd::spawn::sanitize_seat_segment(project),
                    crate::cmd::spawn::sanitize_seat_segment(
                        mail_identity.as_deref().unwrap_or(&name)
                    ),
                )));
            }
            let harness_session = fresh_session_id(&kind)
                .or_else(|| crate::captain_directory::capture_harness_session(&kind));
            let setup = crate::seat_setup::derive(&crate::seat_setup::SeatInputs {
                project_slug: project.to_string(),
                pin: mail_identity.as_deref().unwrap_or(&name).to_string(),
                harness: kind.clone(),
                mode: crate::seat_setup::SeatMode::Spawn,
                harness_session,
                env_model_pin: env_model_pin.clone(),
                mail_identity: mail_identity.clone(),
                plan_args: agent_args.clone(),
                has_peer_prime,
                workspace: Some(label.clone()),
                edge,
            })?;
            if let Err(e) = crate::seat_setup::persist(&state_dir, &setup) {
                eprintln!("flywheel: warn: cannot persist seat setup for {name}: {e:#}");
            }
            claude_plugin_clash_for_kind(&kind).map_err(anyhow::Error::msg)?;
            let cli = crate::events_tokens::ToronTokenCli {
                bin: std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string()),
            };
            let now_us = chrono::Utc::now().timestamp_micros();
            let mut pane_env = crate::pane::pane_env_for_launch(
                cfg,
                mail_identity.as_deref(),
                setup.env_model_pin.as_deref(),
            )?;
            crate::cmd::spawn::prepare_seat_events(&cli, &setup.spec(), now_us, &mut pane_env);
            let cwd = utf8_path(&dir, "workspace dir")?;
            let command = crate::pane::rex_env_command(
                &pane_env,
                &kind,
                crate::seat_setup::SeatLaunch::spawn(&setup),
            );
            let pane_id = if first {
                toron_plane::backend::superlogical::create_agent_block(
                    &ws.workspace_id,
                    identity,
                    Some(&cwd),
                    &command,
                )
                .map_err(|e| anyhow!("spawn: rex run for {name} (pin {identity}): {e:#}"))?
            } else {
                toron_plane::backend::superlogical::create_split_block(
                    &ws.workspace_id,
                    &prev,
                    "below",
                    identity,
                    Some(&cwd),
                    &command,
                )
                .map_err(|e| anyhow!("spawn: rex split for {name} (pin {identity}): {e:#}"))?
            };
            first = false;
            prev = pane_id.clone();
            let launched_status: String = match poll_child_exit(exit_stream.as_mut(), &pane_id) {
                Some(code) => exited_status(&name, &pane_id, code),
                None => match backend.agent_wait(
                    &pane_id,
                    &[hc::AgentStatus::Idle, hc::AgentStatus::Working],
                    Some(90_000),
                ) {
                    Ok(a) => a.agent_status.as_str().to_string(),
                    Err(e) => match poll_child_exit(exit_stream.as_mut(), &pane_id) {
                        Some(code) => exited_status(&name, &pane_id, code),
                        None => {
                            eprintln!(
                                "flywheel: warn: {name} not ready within 90s of spawn (dispatching anyway): {e}"
                            );
                            "unknown".to_string()
                        }
                    },
                },
            };
            if opts.settle_secs > 0 {
                std::thread::sleep(Duration::from_secs(opts.settle_secs));
            }
            if let Err(e) = backend.pane_run(&pane_id, &peer_args[0]) {
                eprintln!("flywheel: warn: rex prime for {name} ({pane_id}) failed: {e:#}");
            } else {
                confirm_rex_prime(&*backend, &pane_id, &kind, project, &peer_args[0], &name);
            }
            bind_pane_mail_identity(cfg, project, &name, &pane_id, mail_identity.as_deref());
            note_role_bind_result(
                bind_spawn_role(
                    cfg,
                    project,
                    item.profile.as_deref(),
                    &item.short,
                    mail_identity.as_deref(),
                ),
                project,
            );
            let mut entry = match (&item.profile, &mail_identity) {
                (Some(p), Some(mid)) => state::SpawnEntry::profiled(
                    pane_id.clone(),
                    name.clone(),
                    p.clone(),
                    kind.clone(),
                    Some(mid.clone()),
                ),
                (Some(p), None) => {
                    eprintln!(
                        "flywheel: warn: spawned {name} ({}) profile {p} with no mail identity (mail not configured); doorbell sweep skips unpinned panes",
                        pane_id
                    );
                    state::SpawnEntry::profiled(
                        pane_id.clone(),
                        name.clone(),
                        p.clone(),
                        kind.clone(),
                        None,
                    )
                }
                (None, Some(mid)) => state::SpawnEntry::with_mail_identity(
                    pane_id.clone(),
                    name.clone(),
                    mid.clone(),
                ),
                (None, None) => {
                    eprintln!(
                        "flywheel: warn: spawned {name} ({}) with no mail identity (unpinned legacy entry); doorbell sweep skips unpinned panes — re-register with a mail identity to restore inbox checks",
                        pane_id
                    );
                    state::SpawnEntry::legacy(pane_id.clone(), name.clone())
                }
            };
            entry.model_pin = model_pin;
            entry.effort = item
                .profile
                .as_deref()
                .and_then(|pname| catalog.get(pname))
                .map(|p| p.effort.clone())
                .filter(|e| !e.is_empty());
            entry.mode = None;
            entry.skills_digest = item
                .profile
                .as_deref()
                .and_then(|pname| catalog.get(pname))
                .and_then(|p| profile::skills_digest(&p.skills));
            entry.harness_session = setup.harness_session.clone();
            registry.push(with_recorded_harness(entry, &kind));
            println!("  {} {}", kind_paint(&kind), dim(&format!("({})", pane_id)));
            let exit_code: Option<i32> = launched_status
                .strip_prefix("exited:")
                .and_then(|s| s.trim().parse().ok());
            spawned.push(json!({
                "name": name, "kind": kind, "pane_id": pane_id, "status": launched_status, "exit_code": exit_code
            }));
            booted.push((pane_id.clone(), name.clone(), kind.clone()));
        }
    }

    log(
        project,
        EventKind::Spawn,
        json!({
            "workspace_id": ws.workspace_id, "label": label, "agents": spawned,
            "plan_id": plan_record.id
        }),
    );

    // bd-8hyom: merge, never wipe — an arrive-bound row (a captain in another
    // session) must survive spawn or crew done loses its pane route.
    let live = backend.pane_list(None).ok().map(|panes| {
        panes
            .into_iter()
            .map(|p| p.pane_id)
            .collect::<std::collections::HashSet<_>>()
    });
    if live.is_none() {
        eprintln!("flywheel: cannot list panes, keeping existing registry rows");
    }
    // Fresh panes gate the GS-039 name-binding check below: stale rows with
    // dead panes are retired to the resumable shelf on the success path
    // (see the stale retire below) and must not fail a re-spawn that heals.
    let fresh_panes: std::collections::HashSet<String> =
        registry.iter().map(|e| e.pane_id.clone()).collect();
    let mut registry = merge_spawn_registry(
        state::load_spawn_registry(project),
        live.as_ref(),
        backend.name(),
        registry,
    );

    if let Err(e) = state::save_spawn_registry(project, &registry) {
        eprintln!("flywheel: cannot save spawn registry: {e:#}");
    }
    if let Err(e) = state::save_agent_names(&dir, &registry) {
        eprintln!("flywheel: cannot save .flywheel/agent-names.json: {e:#}");
    }
    if let Err(e) = state::publish_agent_bindings(project, &registry) {
        eprintln!("flywheel: cannot publish shared agent bindings: {e:#}");
    }
    doorbell::register_workspace_subscriptions(
        &config::state_dir(),
        project,
        &label,
        &registry
            .iter()
            .filter_map(|e| e.mail_identity.clone())
            .collect::<Vec<_>>(),
    );
    {
        use doorbell_rt::subscribe::SubscriptionStore;
        let prefix = format!("spawn-{label}-");
        let landed = SubscriptionStore::open(&config::state_dir())
            .list()
            .iter()
            .filter(|s| s.id.starts_with(&prefix))
            .count();
        let wake = agent_ref::AgentEffect {
            state: if landed == 0 {
                agent_ref::EffectState::Unknown
            } else {
                agent_ref::EffectState::Settled
            },
            evidence: Some(format!("subscribers={landed}")),
            ..agent_ref::AgentEffect::prepare(project, &label, agent_ref::AgentPhase::Wake)
        };
        if let Err(e) = agent_ref::journal_effect(project, &wake) {
            eprintln!("flywheel: warn: cannot journal wake observation for {label}: {e:#}");
        }
        if landed == 0 {
            eprintln!(
                "flywheel: WARNING — no doorbell wake subscription landed for workspace {label} \
                 (subscribers=0): rings / inbox-digest wakes / ack-SLA nudges will NOT be delivered \
                 to this swarm. Check the plane with `flywheel doorbell status`; re-arm with \
                 `doorbell start --host {project}/{label}` (bd-enov/F17)."
            );
        }
    }

    if !opts.no_verify {
        let listed = backend.workspace_list()?;
        if !listed.iter().any(|lws| lws.workspace_id == ws.workspace_id) {
            bail!(
                "spawn created workspace {} but the backend cannot list it — the session registry failed to persist. Re-run: flywheel spawn {project} \
                 (the panes may still be live; --no-verify skips this check in scripts)",
                ws.workspace_id
            );
        }
    }

    if !opts.no_verify && !registry.is_empty() {
        let routable_label = |e: &state::SpawnEntry| -> String {
            e.mail_identity
                .as_deref()
                .filter(|m| !m.is_empty())
                .unwrap_or(e.name.as_str())
                .to_string()
        };
        let agents_now = backend.agent_list()?;
        for e in &registry {
            if e.pane_id.is_empty() {
                continue;
            }
            let routable = routable_label(e);
            let agent = agents_now
                .iter()
                .find(|a| a.pane_id == e.pane_id && a.name.as_deref() != Some(routable.as_str()));
            let Some(agent) = agent else { continue };
            // bd-0jaqn wake-B: only bind panes in the spawned workspace. A
            // stale row can name a pane that now lives in another session;
            // renaming it there would relabel someone else's seat.
            if agent.workspace_id != ws.workspace_id {
                eprintln!(
                    "flywheel: GS-039 P0-4 name-bind skips foreign pane {} (not in {}): {routable}",
                    e.pane_id, ws.workspace_id
                );
                continue;
            }
            if let Err(err) = backend.agent_rename(&e.pane_id, Some(routable.as_str())) {
                eprintln!(
                    "flywheel: GS-039 P0-4 name-bind rename {} → {routable} failed: {err:#}",
                    e.pane_id
                );
            }
        }
        let agents_after = backend.agent_list()?;
        // Only fresh seats gate swarm ready. Stale rows retire below, on the
        // success path only — never fatal, and a failing spawn leaves state
        // untouched.
        let still_unbound: Vec<String> = registry
            .iter()
            .filter(|e| !e.pane_id.is_empty() && fresh_panes.contains(&e.pane_id))
            .filter(|e| {
                let routable = routable_label(e);
                match agents_after.iter().find(|a| a.pane_id == e.pane_id) {
                    None => true,
                    Some(a) => a.name.as_deref() != Some(routable.as_str()),
                }
            })
            .map(|e| {
                let seen = agents_after
                    .iter()
                    .find(|a| a.pane_id == e.pane_id)
                    .and_then(|a| a.name.clone())
                    .unwrap_or_else(|| "<missing>".into());
                format!("{} ({}) saw={seen}", e.name, e.pane_id)
            })
            .collect();
        if !still_unbound.is_empty() {
            bail!(
                "spawn name-binding failed after settle (GS-039 P0-4 / GS-043 AgentRef): panes still unbound/wrong-name: {}. Refusing swarm ready — rebind manually (flywheel rebind {project}) or re-spawn.",
                still_unbound.join(", ")
            );
        }
        // bd-0jaqn gate 45: a non-fresh row with no live agent is a gone seat
        // from a closed workspace. It leaves the live registry for the
        // resumable shelf (relaunchable) so a later `swarm status` never
        // counts it as fleet.
        let agent_panes: std::collections::HashSet<String> =
            agents_after.iter().map(|a| a.pane_id.clone()).collect();
        let stale: Vec<(String, String)> = stale_spawn_rows(&registry, &fresh_panes, &agent_panes)
            .iter()
            .map(|e| (format!("{} ({})", e.name, e.pane_id), e.pane_id.clone()))
            .collect();
        if !stale.is_empty() {
            let gone: std::collections::HashSet<&str> =
                stale.iter().map(|(_, pane)| pane.as_str()).collect();
            let kept: Vec<state::SpawnEntry> = registry
                .iter()
                .filter(|e| !gone.contains(e.pane_id.as_str()))
                .cloned()
                .collect();
            match state::save_spawn_registry(project, &kept) {
                Err(e) => eprintln!("flywheel: cannot save reaped registry: {e:#}"),
                Ok(()) => {
                    state::archive_dropped_rows(project, &registry, &kept);
                    registry = kept;
                    eprintln!(
                        "flywheel: retired {} gone seat(s) to the resumable shelf: {}",
                        stale.len(),
                        stale
                            .iter()
                            .map(|(name, _)| name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
        }
    }

    if !opts.no_verify {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let agents = backend.agent_list()?;
            let pending: Vec<AgentInfo> = agents
                .iter()
                .filter(|a| a.workspace_id == ws.workspace_id && is_still_booting(a))
                .cloned()
                .collect();
            if pending.is_empty() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                bail!(
                    "{}",
                    launch_pending_error(&pending).expect("pending non-empty here")
                );
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    if opts.no_verify {
        spawn_effect.mark_unknown(Some("--no-verify: workspace + readiness gates skipped"));
    } else {
        spawn_effect.settle(Some(&format!(
            "workspace={} panes={}",
            ws.workspace_id,
            booted.len()
        )));
    }

    let presence_project = project_dir(cfg, project)
        .to_str()
        .map(str::to_string)
        .unwrap_or_else(|| project.to_string());
    let (presence_mail, presence_mail_err) = match crate::mail_or_die(cfg) {
        Ok(m) => (Some(m), String::new()),
        Err(e) => (None, format!("{e:#}")),
    };
    let launched: HashSet<String> = booted
        .iter()
        .map(|(pane_id, _, _)| pane_id.clone())
        .collect();
    publish_presence_for_registry(
        presence_mail.as_ref(),
        &presence_mail_err,
        &presence_project,
        project,
        &registry,
        live.as_ref(),
        &launched,
    );

    if !opts.join_channels.is_empty() {
        let pins: Vec<String> = registry
            .iter()
            .filter_map(|e| e.mail_identity.clone())
            .collect();
        ensure_and_join_channels(project, &opts.join_channels, &pins);
    }

    if peer_aware {
        let exe = crate::self_exe().unwrap_or_else(|_| PathBuf::from("flywheel"));
        doorbell::ensure_running(
            &exe,
            &config::state_dir(),
            dispatcher_workspace(&ws, &label),
            project,
        )
        .context("doorbell dispatcher")?;
    }

    println!(
        "swarm ready: flywheel {} {} {}",
        kind_paint("send"),
        dim(project),
        dim("--to all --stage ce-execute")
    );
    Ok(())
}

/// bd-durable-doorbell-lngf: the registered workspaces of `project` that
/// ever ran a dispatcher (the lazy-heal scope). The dispatcher key is the
/// workspace LABEL (`swarm_label`, e.g. `flywheel-flywheel`) — the same key
/// `cmd_spawn` writes pid/gen files under — never the hc pane-id prefix.
pub(crate) fn doorbell_project_workspaces(project: &str) -> Vec<String> {
    let registry = state::load_spawn_registry(project);
    if registry.is_empty() {
        return Vec::new();
    }
    let state_dir = config::state_dir();
    let mut candidates = Vec::new();
    if let Some(meta) = state::load_spawn_meta(project) {
        candidates.push(meta);
    }
    candidates.push(swarm_label(project));
    candidates
        .into_iter()
        .filter(|l| doorbell::state_file(&state_dir, l).exists())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// bd-durable-doorbell-lngf: register the local supervisor —
/// `heal_tick` + an every-minute schedule on the cron host (idempotent by
/// name). This process becomes a supervisor WORKER until it exits; the
/// schedule itself lives server-side, so ticks that land while nothing is
/// connected stay queued and execute at-least-once later. Server
/// unreachable → skip silently; the lazy fallback still covers us.
pub(crate) fn ensure_doorbell_supervisor(cfg: &crate::config::Config, project: &str) {
    if let Err(e) = crate::daemon::install_doorbell_supervisor(cfg, project) {
        eprintln!("flywheel: doorbell supervisor install failed: {e:#}");
    }
}

/// Thin proxy to the daemon CLI when it hosts wake (bd-asr2.5, D1).
/// Lifecycle verbs (status/start/stop) exec `doorbell` — byte-identical
/// output by construction. Read verbs (why/afk/re_inject) stay local: they
/// read the same journal files either way, so output is identical without
/// a proxy hop. Returns true when proxied.
pub(crate) fn proxy_doorbell_verb(cfg: &Config, verb: &str, extra: &[String]) -> Result<bool> {
    let url = match doorbell::resolve_host(
        &config::state_dir(),
        cfg.doorbell_url(),
        None,
        doorbell_rt::lease::unix_now(),
    ) {
        doorbell::DoorbellHost::Proxy { url } => url,
        doorbell::DoorbellHost::Embedded => return Ok(false),
    };
    let host = url
        .trim_start_matches("http://")
        .split(['/', ':'])
        .next()
        .unwrap_or("");
    if host != "127.0.0.1" && host != "localhost" {
        anyhow::bail!("flywheel doorbell {verb}: remote daemon {url} is operated out of band");
    }
    let port = url
        .trim_start_matches("http://")
        .split('/')
        .next()
        .and_then(|h| h.split(':').nth(1))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "flywheel doorbell {verb}: configured doorbell url {url} names no port \
                 and there is no default doorbell port; add one explicitly"
            )
        })?;
    eprintln!("flywheel doorbell: daemon host {url} — proxying `{verb}`");
    let colocated = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("doorbell")))
        .filter(|p| p.is_file());
    let mut cmd = match colocated {
        Some(p) => std::process::Command::new(p),
        None => std::process::Command::new("doorbell"),
    };
    let st = cmd
        .arg(verb)
        .args(extra)
        .arg("--state-dir")
        .arg(config::state_dir())
        .arg("--port")
        .arg(port)
        .status();
    let st = match st {
        Ok(st) => st,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "flywheel doorbell: `doorbell` binary not on PATH nor beside {} — degraded local handling (install with `cargo install --path crates/doorbell-cli`): {e:#}",
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.display().to_string()))
                    .unwrap_or_else(|| "?".into())
            );
            return Ok(false);
        }
        Err(e) => {
            anyhow::bail!("exec `doorbell` (is doorbell-cli installed on PATH?): {e:#}")
        }
    };
    if !st.success() {
        anyhow::bail!("doorbell {verb} failed: {st}");
    }
    Ok(true)
}

#[cfg(test)]
mod spawn_profile_plan_tests {
    use super::*;
    use crate::config::lock_env;

    /// bd-edva3: spawn never reads the spawner's environment for an agy
    /// conversation id — the seat's PreInvocation hook reports it later.
    /// `derive` is pure: it takes the session as data, never env.
    #[test]
    fn agy_conversation_id_never_read_from_spawner_env() {
        let _env = lock_env();
        unsafe { std::env::set_var("ANTIGRAVITY_CONVERSATION_ID", "captains-own-conversation") };
        // The edge mint leaves agy alone: a RecordedId seat's id arrives via
        // its hook, never the spawner's env.
        assert_eq!(fresh_session_id("agy"), None, "agy mints no id at spawn");
        let setup = test_derive(
            "agy",
            None,
            vec!["--agent".to_string(), "build".to_string()],
        );
        assert_eq!(
            setup.harness_session, None,
            "no id is minted or read at derive"
        );
        assert!(
            !setup.argv_launch.iter().any(|a| a.contains("captains-own")),
            "no spawner env leaks into the launch: {:?}",
            setup.argv_launch
        );
        assert_eq!(
            &setup.argv_launch[..2],
            ["--agent", "build"],
            "the plan leads"
        );
    }

    #[test]
    fn opencode_session_mint_keeps_one_standalone_switch() {
        let first = test_derive(
            "opencode",
            Some("ses-1"),
            vec!["--agent".to_string(), "build".to_string()],
        );
        assert_eq!(
            first
                .argv_launch
                .iter()
                .filter(|arg| *arg == "--standalone")
                .count(),
            1,
            "the common spawn path must add exactly one standalone switch: {:?}",
            first.argv_launch
        );
        // A plan that already carries the switch is not doubled: derive
        // inserts it only when missing.
        let second = test_derive(
            "oc",
            Some("ses-2"),
            vec!["--standalone".to_string(), "--agent".to_string()],
        );
        assert_eq!(
            second
                .argv_launch
                .iter()
                .filter(|arg| *arg == "--standalone")
                .count(),
            1,
            "a second derive must not duplicate the switch: {:?}",
            second.argv_launch
        );
    }

    /// bd-f888z: opencode seats get a unique `ses-` session minted into argv,
    /// recorded on the setup; other harnesses are untouched.
    #[test]
    fn opencode_session_minted_into_argv_and_recorded() {
        let sid = fresh_session_id("opencode").expect("opencode session");
        assert!(sid.starts_with("ses-"), "{sid}");
        let setup = test_derive(
            "opencode",
            Some(&sid),
            vec!["--agent".to_string(), "build".to_string()],
        );
        assert_eq!(setup.argv_launch[0], "--standalone");
        assert_eq!(
            setup.argv_launch[setup.argv_launch.len() - 2..],
            ["--session".to_string(), sid.clone()],
            "opencode must own its server so the seat's plugin config is the server's config"
        );
        assert_eq!(setup.harness_session.as_deref(), Some(sid.as_str()));
        let other = fresh_session_id("oc").expect("alias session");
        assert_ne!(sid, other, "each seat gets a unique session");

        let pi = test_derive("pi", None, vec!["--model".to_string(), "x".to_string()]);
        assert_eq!(
            pi.argv_launch,
            vec!["--model", "x"],
            "pi resumes from its seat dir"
        );
    }

    #[test]
    fn claude_session_is_a_uuid_passed_with_session_id() {
        let sid = fresh_session_id("claude").expect("claude session");
        assert!(uuid::Uuid::parse_str(&sid).is_ok(), "{sid}");
        let setup = test_derive("claude", Some(&sid), vec![]);
        assert!(setup.argv_launch.contains(&"--session-id".to_string()));
        assert!(setup.argv_launch.contains(&sid));
    }

    /// Test-only derive: hermetic edge, spawn mode, no disk or env reads.
    /// The session is minted at the edge (`fresh_session_id`) and rides in.
    fn test_derive(
        harness: &str,
        session: Option<&str>,
        plan_args: Vec<String>,
    ) -> crate::seat_setup::SeatSetup {
        use crate::seat_setup::{EdgeSnapshot, SeatInputs, SeatMode};
        let edge = EdgeSnapshot {
            state_dir: std::path::PathBuf::from("/tmp/flywheel-spawn-test"),
            data_home: std::path::PathBuf::from("/tmp/flywheel-spawn-test/data"),
            toron_mcp_url: "http://127.0.0.1:18080/mcp".to_string(),
            opencode_plugin_package: "file:///tmp/flywheel-spawn-test/plugin".to_string(),
            pi_operator_settings: None,
            card_path: None,
            delivery_log: None,
        };
        crate::seat_setup::derive(&SeatInputs {
            project_slug: "seatproj".to_string(),
            pin: "PinB".to_string(),
            harness: harness.to_string(),
            mode: SeatMode::Spawn,
            harness_session: session.map(str::to_string),
            env_model_pin: None,
            mail_identity: Some("PinB".to_string()),
            plan_args,
            has_peer_prime: false,
            workspace: None,
            edge,
        })
        .expect("test setup derives")
    }

    #[test]
    fn pi_seats_take_the_pi_style_events_bridge() {
        assert!(crate::harness_registry::is_pi_style_events("pi"));
        for kind in ["opencode", "oc", "claude", "codex", "grok", ""] {
            assert!(
                !crate::harness_registry::is_pi_style_events(kind),
                "{kind} keeps its own path"
            );
        }
    }

    struct FakeMint {
        calls: std::cell::Cell<usize>,
    }
    impl crate::events_tokens::TokenCli for FakeMint {
        fn mint(&self, _pin: &str, _project: &str, _ttl: u64) -> Result<String, String> {
            let n = self.calls.get();
            self.calls.set(n + 1);
            Ok(format!("secret-token-{n}"))
        }
        fn revoke(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// bd-rrlo2: only harnesses with an events door get a token minted —
    /// config-file bridges plus the pump's no-door seats.
    #[test]
    fn only_events_door_harnesses_get_a_token() {
        for kind in [
            "opencode",
            "oc",
            "pi",
            "agy",
            "antigravity",
            "grok",
            "codex",
            "claude",
        ] {
            assert!(
                crate::harness_registry::has_events_door(kind),
                "{kind} has an events door"
            );
        }
        // `fx` is a registered doorbell-only harness; the other three are
        // unknown names and must not be guessed into a door.
        for kind in ["fx", "codex-unknown", "", "Muse"] {
            assert!(
                !crate::harness_registry::has_events_door(kind),
                "{kind} keeps the doorbell fallback"
            );
        }
    }

    /// bd-rrlo2: spawning a pi, opencode and agy seat mints a 0600 token
    /// file plus a journal row without plaintext; a second pass reuses the
    /// file, and an expired token rotates. A skipped mint leaves nothing.
    #[test]
    fn spawn_mints_a_per_pin_token_before_launch() {
        let _home = crate::config::test_state_home();
        let state = crate::config::state_dir();
        let cli = FakeMint {
            calls: std::cell::Cell::new(0),
        };
        let now_us = 5_000_000i64;
        // Through the same gate the spawn loop uses: doors get tokens,
        // other harnesses keep the doorbell fallback and no file.
        for (kind, pin) in [
            ("pi", "PiSeat"),
            ("opencode", "OpencodeSeat"),
            ("agy", "AgySeat"),
            ("claude", "ClaudeSeat"),
        ] {
            if !crate::harness_registry::has_events_door(kind) {
                continue;
            }
            let before = cli.calls.get();
            let outcome =
                super::ensure_seat_events_token(&cli, &state, "demo", pin, now_us).expect("mint");
            assert_eq!(outcome, super::SeatTokenOutcome::Minted, "{pin}");
            if kind == "claude" {
                assert_eq!(
                    cli.calls.get(),
                    before + 1,
                    "the claude door mints once, on its first launch"
                );
            }
            let token_path = crate::events_tokens::token_path(&state, "demo", pin);
            assert!(token_path.is_file(), "{pin} token file exists");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&token_path)
                    .expect("meta")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "the token file must be 0600: {mode:o}");
            }
        }
        let journal =
            std::fs::read_to_string(state.join("events-token-journal.jsonl")).expect("journal");
        assert!(
            !journal.contains("secret-token"),
            "the journal carries hashes, never plaintext"
        );
        assert!(
            journal.contains("\"op\":\"minted\""),
            "every mint is journaled: {journal}"
        );
        // A second pass reuses the file: no re-mint.
        let outcome = super::ensure_seat_events_token(&cli, &state, "demo", "PiSeat", now_us + 1)
            .expect("reuse");
        assert_eq!(outcome, super::SeatTokenOutcome::Current);
        assert_eq!(cli.calls.get(), 4, "no re-mint while current");
        // An expired token rotates: new file content, revoke covered by
        // the rotate unit tests.
        let late = now_us + (crate::events_tokens::PIN_TTL_SECS as i64 + 10) * 1_000_000;
        let outcome =
            super::ensure_seat_events_token(&cli, &state, "demo", "PiSeat", late).expect("rotate");
        assert_eq!(outcome, super::SeatTokenOutcome::Rotated);
        let enabled = crate::config::Config::default().doorbell_toron_events_in(&state);
        assert!(enabled, "minted tokens switch the default pump on");
        assert!(
            crate::events_tokens::token_path(&state, "demo", "ClaudeSeat").is_file(),
            "claude is an events door and keeps its token"
        );
        assert!(
            !crate::events_tokens::token_path(&state, "demo", "FxSeat").is_file(),
            "a registered no-door harness keeps no token file"
        );
        // The pump covers the no-door seat once its token exists. grok stays
        // the daemon-pump witness (agy rides its own plugin, not the pump).
        let seats = vec![("grok".to_string(), Some("GrokSeat".to_string()), true)];
        assert_eq!(
            crate::events_source::seats_to_pump(enabled, &seats),
            vec!["GrokSeat".to_string()],
            "the pump covers the no-door seat once its token exists (pi/opencode ride their own config)"
        );
    }

    #[test]
    fn spawn_loop_provisions_a_token_through_the_seam() {
        let _home = crate::config::test_state_home();
        let state = crate::config::state_dir();
        let cli = FakeMint {
            calls: std::cell::Cell::new(0),
        };
        let now_us = 5_000_000i64;
        super::provision_seat_before_launch(&cli, &state, "demo", "pi", Some("SeamPi"), now_us);
        assert!(
            crate::events_tokens::token_path(&state, "demo", "SeamPi").is_file(),
            "the spawn step mints a token for an events-door harness"
        );
        super::provision_seat_before_launch(
            &cli,
            &state,
            "demo",
            "claude",
            Some("SeamClaude"),
            now_us,
        );
        assert!(
            crate::events_tokens::token_path(&state, "demo", "SeamClaude").is_file(),
            "claude now provisions a token through the same seam"
        );
        super::provision_seat_before_launch(&cli, &state, "demo", "fx", Some("SeamFx"), now_us);
        assert!(
            !crate::events_tokens::token_path(&state, "demo", "SeamFx").is_file(),
            "a registered no-door harness keeps no token file"
        );
        super::provision_seat_before_launch(&cli, &state, "demo", "pi", None, now_us);
        assert_eq!(cli.calls.get(), 2, "one mint per events-door seat");
    }

    /// bd-rrlo2: the rex spawn path never reached the mint. This is that
    /// preparation seam, driven through a FakeMint and a throwaway state dir:
    /// it must end with a 0600 token on disk AND a seat config pointing at it.
    /// The setup is what spawn derives; the prepare runs on its spec.
    #[test]
    fn rex_preparation_mints_0600_token_and_points_seat_config() {
        let _home = crate::config::test_state_home();
        let state = crate::config::state_dir();
        let cli = FakeMint {
            calls: std::cell::Cell::new(0),
        };
        let mut pane_env = std::collections::BTreeMap::new();
        let edge = crate::seat_setup::gather_edge("opencode", &state);
        let setup = crate::seat_setup::derive(&crate::seat_setup::SeatInputs {
            project_slug: "demo".to_string(),
            pin: "RexSeat".to_string(),
            harness: "opencode".to_string(),
            mode: crate::seat_setup::SeatMode::Spawn,
            harness_session: Some("ses-rex-1".to_string()),
            env_model_pin: None,
            mail_identity: Some("RexSeat".to_string()),
            plan_args: vec![],
            has_peer_prime: true,
            workspace: None,
            edge,
        })
        .expect("spawn setup derives");
        super::prepare_seat_events(
            &cli,
            &setup.spec(),
            chrono::Utc::now().timestamp_micros(),
            &mut pane_env,
        );
        let token = crate::events_tokens::token_path(&state, "demo", "RexSeat");
        assert!(token.is_file(), "rex preparation must mint the token file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&token)
                .expect("token metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "the token file must be 0600: {mode:o}");
        }
        let config = pane_env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("opencode seat config written");
        assert!(
            config.contains(token.to_string_lossy().as_ref()),
            "seat config must point at the token file: {config}"
        );
        assert_eq!(cli.calls.get(), 1, "exactly one mint");
    }

    /// bd-rrlo2: both spawn entrypoints must prepare the seat's events from
    /// its setup before launch. Removing a call (the original defect) turns
    /// this RED.
    #[test]
    fn both_spawn_paths_call_events_preparation() {
        let src = crate::test_source::crate_source();
        for (entry, until) in [
            ("pub(crate) fn cmd_spawn(", "\nfn poll_child_exit("),
            (
                "pub(crate) fn cmd_spawn_rex(",
                "\npub(crate) fn doorbell_project_workspaces(",
            ),
        ] {
            let start = src
                .find(entry)
                .unwrap_or_else(|| panic!("expected {entry:?}"));
            let end = src[start..]
                .find(until)
                .map(|i| start + i)
                .unwrap_or(src.len());
            let body = &src[start..end];
            assert!(
                body.contains("prepare_seat_events("),
                "{entry} must prepare its events seats from the setup before launch"
            );
        }
    }

    /// bd-u7m1y: re-spawning one seat must never revoke another seat's
    /// token. Mint B then A (A's row is the global last), expire both,
    /// re-ensure B: only B rotates — A's file and hash are untouched.
    #[test]
    fn respawning_one_seat_never_revokes_another_seat_token() {
        let _home = crate::config::test_state_home();
        let state = crate::config::state_dir();
        let cli = FakeMint {
            calls: std::cell::Cell::new(0),
        };
        let t0 = 5_000_000i64;
        let late = t0 + (crate::events_tokens::PIN_TTL_SECS as i64 + 10) * 1_000_000;
        for pin in ["SeatB", "SeatA"] {
            let outcome =
                super::ensure_seat_events_token(&cli, &state, "demo", pin, t0).expect("mint");
            assert_eq!(outcome, super::SeatTokenOutcome::Minted, "{pin}");
        }
        let file_a0 =
            std::fs::read_to_string(crate::events_tokens::token_path(&state, "demo", "SeatA"))
                .expect("A token file");
        let hash_a = crate::events_tokens::token_hash(&file_a0);
        // Re-spawn B with both tokens expired: only B may rotate.
        let outcome =
            super::ensure_seat_events_token(&cli, &state, "demo", "SeatB", late).expect("re");
        assert_eq!(outcome, super::SeatTokenOutcome::Rotated);
        assert_eq!(
            std::fs::read_to_string(crate::events_tokens::token_path(&state, "demo", "SeatA"))
                .expect("A token file"),
            file_a0,
            "A keeps its plaintext"
        );
        let journal =
            std::fs::read_to_string(state.join("events-token-journal.jsonl")).expect("journal");
        assert!(
            !journal
                .lines()
                .any(|l| l.contains("revok") && l.contains(&hash_a)),
            "A's hash is never revoked"
        );
        let file_b =
            std::fs::read_to_string(crate::events_tokens::token_path(&state, "demo", "SeatB"))
                .expect("B token file");
        assert_ne!(file_b, file_a0, "B got a fresh token");
    }

    use crate::{
        SpawnItem, bare_model_launch, interactive_pane_args, profile_launch_args,
        profile_launch_plan, spawn_items_from_plan, spawn_model_rows,
    };

    fn profile(harness: &str, model: &str) -> profile::Profile {
        profile::Profile {
            harness: harness.into(),
            model: model.into(),
            ..Default::default()
        }
    }

    #[test]
    fn plain_plan_passes_through() {
        let plan = vec![("oc".to_string(), 2), ("pi".to_string(), 1)];
        let items = spawn_items_from_plan(plan, None);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].short, "oc");
        assert_eq!(items[0].count, 2);
        assert!(items[0].kind.is_none());
        assert!(items[0].profile.is_none());
        assert!(items[1].profile.is_none());
    }

    #[test]
    fn profile_item_carries_harness_and_name_base() {
        let items = spawn_items_from_plan(
            vec![],
            Some(("coder", &profile("opencode", "deepseek-v4-flash"), 2)),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].short, "coder");
        assert_eq!(items[0].count, 2);
        assert_eq!(items[0].kind.as_deref(), Some("opencode"));
        assert_eq!(items[0].profile.as_deref(), Some("coder"));
    }

    #[test]
    fn profile_count_floor_is_one() {
        let items = spawn_items_from_plan(vec![], Some(("coder", &profile("opencode", "m"), 0)));
        assert_eq!(items[0].count, 1);
    }

    #[test]
    fn profile_merges_with_plain_for_mixed_crews() {
        let items = spawn_items_from_plan(
            vec![("oc".to_string(), 1)],
            Some(("reviewer", &profile("pi", "smol"), 1)),
        );
        assert_eq!(items.len(), 2);
        assert!(items[0].profile.is_none());
        assert_eq!(items[1].profile.as_deref(), Some("reviewer"));
        assert_eq!(items[1].kind.as_deref(), Some("pi"));
    }

    /// Registry provider must prefix the spawn flag (coder → opencode-go,
    /// not a bare id that omp then binds to provider `deepseek`).
    #[test]
    fn launch_args_resolve_registry_provider() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cfg_home = dir.path().join("config");
        std::fs::create_dir_all(cfg_home.join("flywheel")).expect("config dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg_home) };
        std::fs::write(
            cfg_home.join("flywheel/models.toml"),
            "[models.\"opencode-go/deepseek-v4.1-flash\"]\n",
        )
        .expect("models.toml");
        let p = profile("pi", "deepseek-v4.1-flash");
        let args = profile_launch_args("pi", &p, None).expect("launch args");
        assert_eq!(
            args,
            vec!["--model", "opencode-go/deepseek-v4.1-flash"],
            "spawn must inject registry provider, not bare id: {args:?}"
        );
    }

    #[test]
    fn opencode_seat_plan_carries_the_standalone_switch() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };
        let p = profile("opencode", "deepseek-v4.1-flash");
        let plan = profile_launch_plan("opencode", &p, None).expect("opencode plan");
        assert!(
            plan.args.iter().any(|arg| arg == "--standalone"),
            "opencode must own its server: {args:?}",
            args = plan.args
        );
    }

    #[test]
    fn launch_args_follow_harness_forms() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };
        let p = profile("opencode", "deepseek-v4.1-flash");
        assert_eq!(
            profile_launch_plan("opencode", &p, None)
                .expect("opencode")
                .args,
            vec!["--standalone".to_string()],
            "an opencode seat must run its own server so its plugin config is the server's config"
        );
        assert_eq!(
            profile_launch_plan("opencode", &p, None)
                .expect("opencode")
                .env_model_pin
                .as_deref(),
            Some("opencode-go/deepseek-v4.1-flash"),
            "the pin must be delivered by pane env, not dropped"
        );
        assert!(
            profile_launch_args("opencode", &p, None).is_err(),
            "the argv-only view must refuse rather than silently drop the pin"
        );
        let pi = profile("pi", "glm-5.3");
        assert_eq!(
            profile_launch_args("pi", &pi, None).expect("pi"),
            vec!["--model", "zai/glm-5.3"]
        );
        let mut pi = profile("pi", "zai/glm-5.3");
        pi.effort = "max".into();
        pi.smol = "zai/glm-4.5-air".into();
        assert_eq!(
            profile_launch_args("pi", &pi, None).expect("pi"),
            vec!["--model", "zai/glm-5.3", "--thinking", "max"]
        );
        let mut unknown = profile("hermes", "glm-5.3");
        unknown.effort = "max".into();
        assert_eq!(
            profile_launch_args("hermes", &unknown, None).expect("unknown harness, routable model"),
            [] as [String; 0]
        );
    }

    /// ADR-0013 P1-7: the plan's pin is the CONCRETE registry route the argv
    /// embeds — a declared `@slot` alias is expanded before it is recorded, so
    /// the spawn ledger can never pin a pane to an unresolved alias.
    #[test]
    fn launch_plan_pin_is_the_resolved_route_not_the_slot_alias() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };
        let slot = profile("pi", "@standard");
        let plan = profile_launch_plan("pi", &slot, None).expect("standard slot plan");
        let (args, pin) = (&plan.args, &plan.model);
        assert!(
            !pin.starts_with('@'),
            "the pin is the resolved route, never the slot alias: {pin}"
        );
        assert_eq!(
            pin, "opencode-go/muse-spark-1.3-contributor",
            "the compiled-in `standard` slot resolves to its Muse pin"
        );
        assert!(
            args.iter().any(|a| a.contains(pin.as_str())),
            "the argv embeds the recorded pin: {args:?} vs {pin}"
        );
        let plan = profile_launch_plan("pi", &profile("pi", "zai/glm-5.3"), None)
            .expect("concrete model plan");
        let (args, pin) = (&plan.args, &plan.model);
        assert_eq!(pin, "zai/glm-5.3");
        assert_eq!(*args, vec!["--model", "zai/glm-5.3"]);
    }

    /// STRICT routing: a profile model that is NOT a registry id fails the
    /// launch naming the fix — nothing bypasses the registry (the old
    /// passthrough spawned broken bare ids).
    /// bd-62ke: an explicit Profile.provider pins the provider half of the
    /// composite registry key (bd-1t3j) — it overrides the registry's
    /// default-provider fallback when one model id exists under multiple
    /// providers, and an unknown provider fails loudly naming the pair.
    #[test]
    fn launch_args_explicit_provider_wins_over_default() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cfg_home = dir.path().join("config");
        std::fs::create_dir_all(cfg_home.join("flywheel")).expect("config dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg_home) };
        std::fs::write(
            cfg_home.join("flywheel/models.toml"),
            "[models.\"aaa/glm-5.2\"]\n[models.\"zzz/glm-5.2\"]\n",
        )
        .expect("models.toml");
        let bare = profile("pi", "glm-5.2");
        assert_eq!(
            profile_launch_args("pi", &bare, None).expect("bare"),
            vec!["--model", "aaa/glm-5.2"]
        );
        let mut pinned = profile("pi", "glm-5.2");
        pinned.provider = "zzz".into();
        assert_eq!(
            profile_launch_args("pi", &pinned, None).expect("pinned"),
            vec!["--model", "zzz/glm-5.2"]
        );
        let mut ghost = profile("pi", "glm-5.2");
        ghost.provider = "qqq".into();
        assert_eq!(
            profile_launch_args("pi", &ghost, None).expect("unknown provider passes through"),
            vec!["--model", "qqq/glm-5.2"],
            "explicit unregistered pair launches verbatim"
        );
    }

    /// bd-j3so: a BARE harness + provider/model pair spawns without a named
    /// profile. Lenient routing by design — an id REGISTERED in the composite
    /// registry routes through it (default-provider fallback, explicit
    /// provider pin), an unregistered pair passes through verbatim (the
    /// operator named it explicitly; no profile indirection to protect).
    #[test]
    fn bare_harness_model_pair_routes_without_profile() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cfg_home = dir.path().join("config");
        std::fs::create_dir_all(cfg_home.join("flywheel")).expect("config dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg_home) };
        std::fs::write(
            cfg_home.join("flywheel/models.toml"),
            "[models.\"aaa/glm-5.2\"]\n[models.\"zzz/glm-5.2\"]\n",
        )
        .expect("models.toml");
        let (args, pin) =
            bare_model_launch("pi", &model_ask("glm-5.2"), "", None).expect("bare id");
        assert_eq!(
            args,
            vec!["--model", "aaa/glm-5.2"],
            "registered bare id routes"
        );
        assert_eq!(pin, None, "pi carries no env pin");
        let (args, _) =
            bare_model_launch("pi", &model_ask("glm-5.2"), "zzz", None).expect("pinned");
        assert_eq!(
            args,
            vec!["--model", "zzz/glm-5.2"],
            "explicit provider wins"
        );
        let (args, _) = bare_model_launch("pi", &model_ask("ghost-model"), "", None)
            .expect("lenient passthrough");
        assert_eq!(args, vec!["--model", "ghost-model"]);
        let (args, _) = bare_model_launch("pi", &model_ask("ghost-model"), "qqq", None)
            .expect("pair passthrough");
        assert_eq!(args, vec!["--model", "qqq/ghost-model"]);
        assert_eq!(
            bare_model_launch("pi", &model_ask(""), "", None)
                .expect("empty model")
                .0,
            Vec::<String>::new(),
            "bd-iu00a: bare pi without --model uses the harness own model"
        );
    }

    /// bd-oc-bare-spawn-model-argv-zbzt: the bare kind/count lane launches
    /// through `hc agent start --kind <harness>` exactly like the profile
    /// lane, so it must deliver the model the SAME way — argv for harnesses
    /// that take a flag, pane env for opencode, whose ROOT command rejects
    /// `--model` outright (`ERROR Unrecognized flag: --model in command
    /// opencode`, measured live 2026-10-07 on v2.0.24; the corpse pane died
    /// before it could draw its TUI).
    #[test]
    fn bare_opencode_spawn_never_emits_model_argv() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cfg_home = dir.path().join("config");
        std::fs::create_dir_all(cfg_home.join("flywheel")).expect("config dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg_home) };
        let (args, env_pin) = bare_model_launch("opencode", &model_ask(""), "", None)
            .expect("opencode cheap implied");
        assert!(
            !args.iter().any(|a| a == "--model"),
            "opencode's root command rejects --model; argv must carry none: {args:?}"
        );
        assert_eq!(
            args,
            [] as [String; 0],
            "no argv at all reaches the opencode root command: {args:?}"
        );
        assert_eq!(
            env_pin.as_deref(),
            None,
            "bd-iu00a: the implied cheap slot is now harness-default, so no env pin"
        );
        let (args, env_pin) = bare_model_launch(
            "opencode",
            &model_ask("muse-spark-1.3-contributor"),
            "opencode-go",
            None,
        )
        .expect("explicit bare pair");
        assert_eq!(args, [] as [String; 0], "still no argv: {args:?}");
        assert_eq!(
            env_pin.as_deref(),
            Some("opencode-go/muse-spark-1.3-contributor")
        );
        let (pi_args, pi_env) =
            bare_model_launch("pi", &model_ask(""), "", None).expect("pi harness-default");
        assert_eq!(
            pi_args,
            Vec::<String>::new(),
            "bd-iu00a: pi's IMPLIED standard slot is now harness-default — no argv"
        );
        assert_eq!(pi_env, None, "pi needs no env pin");
    }

    /// bd-oc-bare-spawn-model-argv-zbzt: the rate-limit fallback hops re-launch
    /// INTO an existing pane, so they use the argv-only view — which must be
    /// the INTERACTIVE form (opencode takes no model flag on the command hc
    /// starts) and must REFUSE an env-delivered pin instead of silently
    /// launching a seat whose env already says something else.
    #[test]
    fn interactive_pane_args_is_argv_only_and_refuses_env_pins() {
        assert_eq!(
            interactive_pane_args("pi", "opencode-go/muse-spark-1.3-contributor", None)
                .expect("pi argv"),
            vec!["--model", "opencode-go/muse-spark-1.3-contributor"]
        );
        assert_eq!(
            interactive_pane_args("grok", "grok-4.5", None).expect("grok argv"),
            vec!["-m", "grok-4.5"]
        );
        let err = interactive_pane_args("opencode", "opencode/big-pickle", None)
            .expect_err("an env pin cannot ride argv into an existing pane");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("no model flag") && msg.contains("re-spawn the pane"),
            "the refusal must name the reason and the remedy: {msg}"
        );
    }

    /// ADR-0007 D1 (implicit): a bare kind/count spawn with NO --model rides
    /// the harness's implied slot (opencode→cheap, pi→standard, grok→premium).
    #[test]
    fn bare_spawn_without_model_uses_implied_slot() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cfg_home = dir.path().join("config");
        std::fs::create_dir_all(cfg_home.join("flywheel")).expect("config dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg_home) };
        let (args, env_pin) =
            bare_model_launch("opencode", &model_ask(""), "", None).expect("cheap implied");
        assert!(
            args.is_empty() && env_pin.is_none(),
            "bd-iu00a: opencode spawn without --model injects nothing: {args:?} {env_pin:?}"
        );
        let (args, env_pin) =
            bare_model_launch("pi", &model_ask(""), "", None).expect("standard implied");
        assert_eq!(
            args,
            Vec::<String>::new(),
            "bd-iu00a: pi spawn without --model injects no model: {args:?}"
        );
        assert_eq!(env_pin, None, "pi rides argv");
        let err = bare_model_launch("grok", &model_ask(""), "", None).expect_err("closed premium");
        assert!(
            err.to_string().contains("grok"),
            "the refusal names the harness that cannot be routed: {err}"
        );
        assert_eq!(
            bare_model_launch("kind-without-slot", &model_ask(""), "", None)
                .expect("unknown kind has no implied slot"),
            (vec![], None)
        );
    }

    /// bd-ovew: bare grok spawn must never imply the premium zai id — the
    /// grok harness runs only its own models. Zero-config (nothing
    /// grok-family registered) fails loud naming --model; a registered
    /// grok id routes in bare flag form.
    #[test]
    fn bare_grok_spawn_never_implies_foreign_model() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cfg_home = dir.path().join("config");
        std::fs::create_dir_all(cfg_home.join("flywheel")).expect("config dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg_home) };
        let err = bare_model_launch("grok", &model_ask(""), "", None)
            .expect_err("bare grok without a registered grok model must fail loud");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("--model") && !msg.contains("glm"),
            "loud error names --model, leaks no zai id: {msg}"
        );
        std::fs::write(
            cfg_home.join("flywheel/models.toml"),
            "[models.\"grok/grok-4.5\"]\n",
        )
        .expect("models.toml");
        let (args, pin) = bare_model_launch("grok", &model_ask(""), "", None).expect("grok routed");
        assert_eq!(
            args,
            vec!["-m", "grok-4.5"],
            "registered grok id routes, no premium leak: {args:?}"
        );
        assert_eq!(pin, None, "grok rides argv");
    }

    /// bd-ll3k: the reconfirm table resolves profile and kind lanes
    /// through the registry, collapsing onto `[defaults]` when set.
    #[test]
    fn spawn_model_rows_show_resolved_pairs_and_defaults() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cfg_home = dir.path().join("config");
        std::fs::create_dir_all(cfg_home.join("flywheel")).expect("config dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg_home) };
        let cfg = Config::default();
        let mut catalog = profile::ProfileCatalog::load_from(None).expect("catalog");
        let mut reg = models::ModelRegistry::load_routing().expect("routing");
        let items = vec![
            SpawnItem {
                short: "coder".into(),
                count: 2,
                kind: None,
                profile: Some("coder".into()),
            },
            SpawnItem {
                short: "oc".into(),
                count: 1,
                kind: None,
                profile: None,
            },
        ];
        let rows = spawn_model_rows(
            &items,
            &catalog,
            &reg,
            &cfg,
            "",
            &crate::preferences::PreferenceSet::new(),
            "test",
        )
        .expect("rows");
        assert_eq!(
            rows[0],
            (
                "@coder x2".to_string(),
                "opencode".to_string(),
                "harness-default".to_string()
            ),
            "coder resolves harness-default on opencode: {rows:?}"
        );
        assert_eq!(
            rows[1],
            (
                "oc x1".to_string(),
                "opencode".to_string(),
                "opencode/big-pickle".to_string()
            ),
            "kind lane rides its implied slot: {rows:?}"
        );
        catalog.profiles.get_mut("coder").unwrap().model = "@standard".into();
        reg.defaults = Some(models::DefaultsSpec {
            harness: "pi".to_string(),
            model: "opencode-go/muse-spark-1.3-contributor".to_string(),
            fallback: None,
        });
        let rows = spawn_model_rows(
            &items,
            &catalog,
            &reg,
            &cfg,
            "",
            &crate::preferences::PreferenceSet::new(),
            "test",
        )
        .expect("rows");
        assert!(
            rows.iter()
                .all(|(_, _, m)| m == "opencode-go/muse-spark-1.3-contributor"),
            "defaults collapse every lane: {rows:?}"
        );
    }

    /// ADR-0022 D4 phase 3a (bd-uivb4): the strictness split ends. An
    /// unregistered explicit id passes through (the plan marks it
    /// `registry: unregistered`); caps exclusion still refuses.
    #[test]
    fn launch_args_unregistered_model_passes_through_marked() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };
        let p = profile("omp", "totally-unknown-model");
        let args = profile_launch_args("pi", &p, None).expect("unknown id passes through");
        assert_eq!(
            args,
            vec!["--model", "totally-unknown-model"],
            "unregistered id launches verbatim: {args:?}"
        );
        let bp = profile("pi", "big-pickle");
        let err = profile_launch_args("pi", &bp, None).expect_err("caps must refuse");
        assert!(
            err.to_string().contains("not routable"),
            "caps exclusion is an error: {err}"
        );
        assert_eq!(
            profile_launch_plan("opencode", &profile("opencode", "big-pickle"), None)
                .expect("capped harness ok")
                .env_model_pin
                .as_deref(),
            Some("opencode/big-pickle")
        );
        let mut role = profile("pi", "zai/glm-4.5-air");
        role.smol = "ghost-role".into();
        assert_eq!(
            profile_launch_args("pi", &role, None).expect("unknown id passes through"),
            vec!["--model", "zai/glm-4.5-air"],
            "unregistered model launches verbatim (smol is advisory here)"
        );
    }

    #[test]
    fn launch_args_precede_peer_text() {
        let _g = lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };
        let p = profile("opencode", "deepseek-v4.1-flash");
        let plan = profile_launch_plan("opencode", &p, None).expect("launch args");
        let mut args = plan.args.clone();
        args.extend(vec!["peer template".to_string()]);
        assert_eq!(
            args,
            vec!["--standalone", "peer template"],
            "launch args still precede the peer text"
        );
        assert_eq!(
            plan.env_model_pin.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash"),
            "the model still reaches the seat, by env"
        );
    }

    #[test]
    fn skill_prefix_built_once_for_fresh_profiled_agent() {
        let entry = state::SpawnEntry::profiled(
            "w1:p1",
            "flywheel-flywheel-coder",
            "coder",
            "opencode",
            None,
        );
        let skills = vec!["code-quality".to_string(), "tdd".to_string()];
        let p =
            skill_injection_prefix(&entry, &skills).expect("fresh profiled agent gets the prefix");
        assert_eq!(
            p,
            "Read skill://code-quality skill://tdd before starting.\n\n"
        );
        let mut injected = entry;
        injected.skills_injected = true;
        assert!(skill_injection_prefix(&injected, &skills).is_none());
    }

    #[test]
    fn skill_prefix_skips_legacy_and_skillless() {
        let legacy = state::SpawnEntry::legacy("w1:p1", "flywheel-flywheel-oc");
        assert!(skill_injection_prefix(&legacy, &["x".to_string()]).is_none());
        let profiled = state::SpawnEntry::profiled(
            "w1:p1",
            "flywheel-flywheel-coder",
            "coder",
            "opencode",
            None,
        );
        assert!(skill_injection_prefix(&profiled, &[]).is_none());
    }
}

#[cfg(test)]
mod profile_run_spawn_tests {
    use super::*;
    use crate::config::lock_env;
    use crate::{
        profile_launch_args, project_dir_str, record_spawn_entry, resolved_spec_workspace,
    };

    fn profile(harness: &str, model: &str) -> profile::Profile {
        profile::Profile {
            harness: harness.into(),
            model: model.into(),
            ..Default::default()
        }
    }

    /// Hermetic cfg: temp workspace root; the state dir must be isolated via
    /// XDG_STATE_HOME (state::state_dir honors it — config.rs 193.2), and
    /// the env lock serializes against other env-mutating tests.
    fn hermetic() -> (Config, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state_home = dir.path().join("state");
        unsafe { std::env::set_var("XDG_STATE_HOME", &state_home) };
        let cfg = Config {
            workspace_root: Some(dir.path().join("ws").to_string_lossy().into_owned()),
            ..Default::default()
        };
        (cfg, dir)
    }

    #[test]
    fn profile_run_launch_args_non_empty_for_known_profile() {
        let _guard = crate::config::lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };
        let mut coder = profile("pi", "zai/glm-5.3");
        coder.effort = "max".into();
        let args = profile_launch_args("pi", &coder, None).expect("launch args");
        assert!(
            !args.is_empty(),
            "known profile must inject model/effort args"
        );
        assert!(
            args.iter().any(|a| a.contains("glm-5.3")),
            "model flag present: {args:?}"
        );
        assert!(
            args.iter().any(|a| a.contains("max")),
            "effort flag present: {args:?}"
        );
    }

    /// bd-ude8: `resolved_spec_workspace` must return a PANE id — `profile
    /// run`/`squad spawn` hand it to `agent_start` as the pane, and hc
    /// rejects a workspace id with `agent_pane_not_found`.
    #[test]
    fn resolved_spec_workspace_returns_pane_id() {
        use crate::backend::MultiplexerBackend;
        use crate::hc::{PaneInfo, WorkspaceInfo};
        use toron_plane::backend::types::AgentStatus;

        struct MockMux {
            ws: Vec<WorkspaceInfo>,
            panes: Vec<PaneInfo>,
        }
        impl MultiplexerBackend for MockMux {
            fn name(&self) -> &'static str {
                "mock-mux"
            }
            fn workspace_list(
                &self,
            ) -> Result<Vec<WorkspaceInfo>, toron_plane::backend::BackendError> {
                Ok(self.ws.clone())
            }
            fn workspace_create(
                &self,
                _label: Option<&str>,
            ) -> Result<WorkspaceInfo, toron_plane::backend::BackendError> {
                let id = "ws-1".to_string();
                Ok(WorkspaceInfo {
                    workspace_id: id,
                    number: 1,
                    label: "mock".into(),
                    focused: false,
                    pane_count: 1,
                    tab_count: 1,
                    active_tab_id: "t1".into(),
                    agent_status: AgentStatus::Idle,
                    cwd: None,
                })
            }
            fn pane_list(
                &self,
                workspace_id: Option<&str>,
            ) -> Result<Vec<PaneInfo>, toron_plane::backend::BackendError> {
                let ws = workspace_id.unwrap_or_default();
                Ok(self
                    .panes
                    .iter()
                    .filter(|p| p.workspace_id == ws)
                    .cloned()
                    .collect())
            }
        }
        fn pane(ws: &str, n: u32) -> PaneInfo {
            PaneInfo {
                pane_id: format!("{ws}:p{n}"),
                terminal_id: format!("term-{n}"),
                workspace_id: ws.into(),
                tab_id: format!("{ws}:t1"),
                focused: false,
                agent_status: AgentStatus::Idle,
                revision: 0,
                title: None,
                cwd: None,
                agent: None,
                agent_session: None,
                display_agent: None,
                foreground_cwd: None,
                label: None,
                scroll: None,
                state_labels: serde_json::Map::new(),
                terminal_title: None,
                terminal_title_stripped: None,
                tokens: serde_json::Map::new(),
            }
        }
        let _g = lock_env();
        let (cfg, _dir) = hermetic();

        let mux = MockMux {
            ws: vec![WorkspaceInfo {
                workspace_id: "wA".into(),
                number: 1,
                label: "proj".into(),
                focused: false,
                pane_count: 1,
                tab_count: 1,
                active_tab_id: "wA:t1".into(),
                agent_status: AgentStatus::Idle,
                cwd: None,
            }],
            panes: vec![pane("wA", 1)],
        };
        let got = resolved_spec_workspace(&cfg, &mux, "omp").expect("resolves");
        assert_eq!(got, "wA:p1", "must return a pane id, not workspace id");

        let mux2 = MockMux {
            ws: vec![],
            panes: vec![pane("ws-1", 1)],
        };
        let got2 = resolved_spec_workspace(&cfg, &mux2, "omp").expect("resolves");
        assert_eq!(got2, "ws-1:p1", "created workspace's root pane");
    }

    #[test]
    fn record_spawn_entry_records_profile_for_conditioning() {
        let _g = lock_env();
        let (cfg, _dir) = hermetic();
        let entry = state::SpawnEntry::profiled(
            "w1:p1",
            "profile-coder",
            "coder",
            "omp",
            Some("loud-lion".into()),
        );
        record_spawn_entry(&cfg, "flywheel", entry);
        let key = project_dir_str(&cfg, "flywheel").expect("key");
        let registry = state::load_spawn_registry(&key);
        assert_eq!(registry.len(), 1);
        assert_eq!(registry[0].name, "profile-coder");
        assert_eq!(registry[0].profile.as_deref(), Some("coder"));
        assert_eq!(registry[0].harness.as_deref(), Some("omp"));
    }

    #[test]
    fn record_spawn_entry_preserves_others_and_replaces_same_name() {
        let _g = lock_env();
        let (cfg, _dir) = hermetic();
        record_spawn_entry(
            &cfg,
            "flywheel",
            state::SpawnEntry::profiled("w1:p1", "profile-coder", "coder", "omp", None),
        );
        record_spawn_entry(
            &cfg,
            "flywheel",
            state::SpawnEntry::profiled("w1:p2", "profile-planner", "planner", "omp", None),
        );
        record_spawn_entry(
            &cfg,
            "flywheel",
            state::SpawnEntry::profiled("w1:p9", "profile-coder", "coder", "omp", None),
        );
        let key = project_dir_str(&cfg, "flywheel").expect("key");
        let registry = state::load_spawn_registry(&key);
        assert_eq!(registry.len(), 2, "coder row replaced, planner preserved");
        let coder = registry
            .iter()
            .find(|e| e.name == "profile-coder")
            .expect("coder row present");
        assert_eq!(
            coder.pane_id, "w1:p9",
            "re-spawn replaces the same-name row"
        );
        assert_eq!(coder.profile.as_deref(), Some("coder"));
        assert!(
            registry.iter().any(|e| e.name == "profile-planner"),
            "unrelated rows preserved"
        );
    }
}

#[cfg(test)]
mod internal_respawn_tests {
    use super::*;
    use crate::backend::MultiplexerBackend;
    use crate::cmd::internal::{respawn_launch_args, respawn_with_backend};
    use crate::config::lock_env;
    use crate::hc::AgentStatus;
    use crate::hc::{PaneInfo, WorkspaceInfo};
    use crate::project_dir_str;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Hermetic cfg: temp workspace root + temp XDG dirs. `XDG_CONFIG_HOME`
    /// isolates the profile catalog (profiles.toml), `XDG_STATE_HOME` the
    /// state dir (spawn registry).
    fn hermetic() -> (Config, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state_home = dir.path().join("state");
        let config_home = dir.path().join("config");
        unsafe { std::env::set_var("XDG_STATE_HOME", &state_home) };
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &config_home) };
        std::fs::create_dir_all(config_home.join("flywheel")).expect("config dir");
        let cfg = Config {
            workspace_root: Some(dir.path().join("ws").to_string_lossy().into_owned()),
            ..Default::default()
        };
        (cfg, dir)
    }

    fn write_profiles_toml(dir: &tempfile::TempDir) {
        std::fs::write(
            dir.path().join("config/flywheel/profiles.toml"),
            "[profiles.pi-coder]\nharness = \"pi\"\nmodel = \"zai/glm-5.3\"\neffort = \"max\"\nsmol = \"zai/glm-4.5-air\"\n",
        )
        .expect("profiles.toml");
        std::fs::write(
            dir.path().join("config/flywheel/models.toml"),
            "[models.\"zai/glm-4.5-air\"]\n",
        )
        .expect("models.toml");
    }

    fn agent(name: &str, pane: &str, ws: &str, status: AgentStatus) -> AgentInfo {
        AgentInfo {
            agent: Some(name.to_string()),
            agent_status: status,
            cwd: None,
            display_agent: None,
            focused: false,
            foreground_cwd: None,
            interactive_ready: false,
            launch_pending: false,
            name: Some(name.to_string()),
            pane_id: pane.to_string(),
            revision: 0,
            state_change_seq: 0,
            completion_seq: None,
            state_labels: serde_json::Map::new(),
            tab_id: "t1".into(),
            terminal_id: "term".into(),
            terminal_title: None,
            workspace_id: ws.to_string(),
        }
    }

    fn pane(ws: &str, n: u32) -> PaneInfo {
        PaneInfo {
            pane_id: format!("{ws}:p{n}"),
            terminal_id: format!("term-{n}"),
            workspace_id: ws.into(),
            tab_id: format!("{ws}:t1"),
            focused: false,
            agent_status: AgentStatus::Idle,
            revision: 0,
            title: None,
            cwd: None,
            agent: None,
            agent_session: None,
            display_agent: None,
            foreground_cwd: None,
            label: None,
            scroll: None,
            state_labels: serde_json::Map::new(),
            terminal_title: None,
            terminal_title_stripped: None,
            tokens: serde_json::Map::new(),
        }
    }

    fn workspace(label: &str) -> WorkspaceInfo {
        WorkspaceInfo {
            workspace_id: "wA".into(),
            number: 1,
            label: label.into(),
            focused: false,
            pane_count: 1,
            tab_count: 1,
            active_tab_id: "wA:t1".into(),
            agent_status: AgentStatus::Idle,
            cwd: None,
        }
    }

    struct MockMux {
        ws_label: String,
        agents: Mutex<Vec<AgentInfo>>,
        started: Mutex<Vec<StartedAgent>>,
        splits: AtomicUsize,
        closes: AtomicUsize,
    }

    /// (name, kind, pane_id, args) captured from each `agent_start`.
    type StartedAgent = (String, String, String, Vec<String>);

    impl MockMux {
        fn new(ws_label: &str, agents: Vec<AgentInfo>) -> Self {
            Self {
                ws_label: ws_label.into(),
                agents: Mutex::new(agents),
                started: Mutex::new(Vec::new()),
                splits: AtomicUsize::new(0),
                closes: AtomicUsize::new(0),
            }
        }
    }

    impl MultiplexerBackend for MockMux {
        fn name(&self) -> &'static str {
            "mock-mux"
        }
        fn workspace_list(&self) -> Result<Vec<WorkspaceInfo>, toron_plane::backend::BackendError> {
            Ok(vec![workspace(&self.ws_label)])
        }
        fn pane_list(
            &self,
            _workspace_id: Option<&str>,
        ) -> Result<Vec<PaneInfo>, toron_plane::backend::BackendError> {
            Ok(self
                .agents
                .lock()
                .expect("mock agents lock")
                .iter()
                .map(|a| pane(&a.workspace_id, 1))
                .collect())
        }
        fn pane_split(
            &self,
            _parent_pane_id: &str,
            _direction: &str,
            _cwd: Option<&str>,
        ) -> Result<PaneInfo, toron_plane::backend::BackendError> {
            self.splits.fetch_add(1, Ordering::SeqCst);
            Ok(pane("wA", 2))
        }
        fn pane_close(&self, _pane_id: &str) -> Result<(), toron_plane::backend::BackendError> {
            self.closes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn agent_list(&self) -> Result<Vec<AgentInfo>, toron_plane::backend::BackendError> {
            Ok(self.agents.lock().expect("mock agents lock").clone())
        }
        fn agent_start(
            &self,
            name: &str,
            kind: &str,
            pane_id: &str,
            args: &[String],
        ) -> Result<AgentInfo, toron_plane::backend::BackendError> {
            self.started.lock().expect("mock started lock").push((
                name.into(),
                kind.into(),
                pane_id.into(),
                args.to_vec(),
            ));
            let mut agents = self.agents.lock().expect("mock agents lock");
            agents.push(agent(name, pane_id, "wA", AgentStatus::Idle));
            Ok(agents.last().expect("just pushed").clone())
        }
        fn agent_rename(
            &self,
            _target: &str,
            _new_name: Option<&str>,
        ) -> Result<(), toron_plane::backend::BackendError> {
            Ok(())
        }
    }

    /// bd-ude8: non-omp kinds keep the split+close cycle.
    #[test]
    fn non_omp_respawn_splits_and_closes_old_pane() {
        let _g = lock_env();
        let (cfg, _dir) = hermetic();
        let mux = MockMux::new(
            "flywheel-demo",
            vec![agent("flywheel-demo-oc", "wA:p1", "wA", AgentStatus::Idle)],
        );

        respawn_with_backend(&mux, &cfg, "demo", "flywheel-demo-oc", "opencode", true)
            .expect("respawn ok");

        assert_eq!(
            mux.splits.load(Ordering::SeqCst),
            1,
            "non-omp respawn splits a fresh pane"
        );
        assert_eq!(
            mux.closes.load(Ordering::SeqCst),
            1,
            "non-omp respawn closes the old pane"
        );
        let started = mux.started.lock().expect("mock started lock");
        assert_eq!(started.len(), 1);
        assert_eq!(
            started[0].2, "wA:p2",
            "agent starts on the fresh split pane"
        );
        // bd-0jaqn gate 45: no launch path is bare anymore — even an
        // unprofiled seat launches from a setup (private server + session),
        // never an empty argv that joins the shared background service.
        assert!(
            started[0].3.iter().any(|a| a == "--standalone"),
            "a private server, never the shared one: {:?}",
            started[0].3
        );
    }

    /// bd-ude8: respawn argv comes ONLY from the registry-pinned profile —
    /// legacy entries (no profile) and unknown names keep the empty argv.
    #[test]
    fn respawn_args_only_from_registry_pinned_profile() {
        let _g = lock_env();
        let (cfg, dir) = hermetic();
        write_profiles_toml(&dir);
        let key = project_dir_str(&cfg, "demo").expect("key");
        state::save_spawn_registry(
            &key,
            &[
                state::SpawnEntry::profiled("wA:p1", "profile-coder", "pi-coder", "pi", None),
                state::SpawnEntry::legacy("wA:p2", "flywheel-demo-oc"),
            ],
        )
        .expect("registry");

        let pi = respawn_launch_args(&cfg, "demo", "profile-coder", "pi");
        assert!(!pi.is_empty(), "profiled agent re-injects its launch args");
        assert!(
            pi.iter().any(|a| a.contains("glm-5.3")),
            "model flag: {pi:?}"
        );

        let legacy = respawn_launch_args(&cfg, "demo", "flywheel-demo-oc", "opencode");
        assert!(legacy.is_empty(), "legacy entry (no profile) → empty argv");

        let unknown = respawn_launch_args(&cfg, "demo", "no-such-agent", "pi");
        assert!(unknown.is_empty(), "unknown agent → empty argv");
    }
}

#[cfg(test)]
mod workspace_origin_tests {
    use super::*;
    use crate::hc::{AgentInfo, AgentStatus, WorkspaceInfo};
    use crate::{
        PrimeChoice, SpawnWorkspace, WorkspaceOrigin, add_target_from_split,
        classify_spawn_workspace, classify_workspace_origin, partition_workspaces, prime_choice,
    };

    fn ws(id: &str, label: &str, panes: u64) -> WorkspaceInfo {
        WorkspaceInfo {
            workspace_id: id.to_string(),
            number: 0,
            label: label.to_string(),
            focused: false,
            pane_count: panes,
            tab_count: 0,
            active_tab_id: String::new(),
            agent_status: AgentStatus::Idle,
            cwd: None,
        }
    }

    fn agent(name: &str, workspace_id: &str) -> AgentInfo {
        AgentInfo {
            agent: Some("opencode".into()),
            agent_status: AgentStatus::Idle,
            cwd: None,
            display_agent: None,
            focused: false,
            foreground_cwd: None,
            interactive_ready: true,
            launch_pending: false,
            name: Some(name.to_string()),
            pane_id: format!("{workspace_id}:p1"),
            revision: 1,
            state_change_seq: 0,
            completion_seq: None,
            state_labels: serde_json::Map::new(),
            tab_id: "t1".into(),
            terminal_id: "term_1".into(),
            terminal_title: None,
            workspace_id: workspace_id.to_string(),
        }
    }

    /// bd-627z.3 gate: every ownership signal in one table — base label,
    /// swarm label, flywheel-prefixed agents, recorded spawn meta, plain
    /// agents, unrelated workspaces, and the precedence pairs.
    /// One row of the workspace-origin table, named rather than a five-tuple:
    /// the fields read at the assertion sites, and clippy's `type_complexity`
    /// stays quiet (same shape as `pane`'s `RouteRow`).
    struct OriginRow {
        case: &'static str,
        w: WorkspaceInfo,
        agents: Vec<AgentInfo>,
        spawn_label: Option<&'static str>,
        want: Option<WorkspaceOrigin>,
    }

    #[test]
    fn classify_workspace_origin_rows() {
        let cases: [OriginRow; 9] = [
            OriginRow {
                case: "base_label_alone_is_foreign",
                w: ws("w17", "toron", 2),
                agents: vec![],
                spawn_label: None,
                want: Some(WorkspaceOrigin::Foreign),
            },
            OriginRow {
                case: "swarm_label_is_owned",
                w: ws("w2A", "flywheel-toron", 3),
                agents: vec![],
                spawn_label: None,
                want: Some(WorkspaceOrigin::Owned),
            },
            OriginRow {
                case: "request_key_label_is_owned",
                w: ws("w2C", "flywheel-toron-rk-toron-host-cut-1", 1),
                agents: vec![],
                spawn_label: None,
                want: Some(WorkspaceOrigin::Owned),
            },
            OriginRow {
                case: "flywheel_prefixed_agents_mark_owned",
                w: ws("w9", "custom-swarm-label", 1),
                agents: vec![agent("flywheel-toron-oc", "w9")],
                spawn_label: None,
                want: Some(WorkspaceOrigin::Owned),
            },
            OriginRow {
                case: "recorded_spawn_meta_label_marks_owned",
                w: ws("w9", "my-special-label", 1),
                agents: vec![],
                spawn_label: Some("my-special-label"),
                want: Some(WorkspaceOrigin::Owned),
            },
            OriginRow {
                case: "unrelated_workspace_is_skipped",
                w: ws("w1", "scratchpad", 1),
                agents: vec![],
                spawn_label: None,
                want: None,
            },
            OriginRow {
                case: "base_label_with_plain_agent_stays_foreign",
                w: ws("w17", "toron", 1),
                agents: vec![agent("oc", "w17")],
                spawn_label: None,
                want: Some(WorkspaceOrigin::Foreign),
            },
            OriginRow {
                case: "spawn_meta_beats_base_label",
                w: ws("w2B", "toron", 1),
                agents: vec![],
                spawn_label: Some("toron"),
                want: Some(WorkspaceOrigin::Owned),
            },
            OriginRow {
                case: "flywheel_agents_beat_base_label",
                w: ws("w17", "toron", 1),
                agents: vec![agent("flywheel-toron-oc", "w17")],
                spawn_label: None,
                want: Some(WorkspaceOrigin::Owned),
            },
        ];
        for row in cases {
            assert_eq!(
                classify_workspace_origin("toron", &row.w, &row.agents, row.spawn_label),
                row.want,
                "{}",
                row.case
            );
        }
    }

    #[test]
    fn partition_splits_owned_foreign_and_drops_unrelated() {
        let ws_list = vec![
            ws("wA", "flywheel-toron", 2),
            ws("wB", "toron", 1),
            ws("wC", "scratch", 1),
        ];
        let split = partition_workspaces("toron", ws_list, &[], None);
        assert_eq!(split.owned.len(), 1);
        assert_eq!(split.owned[0].workspace_id, "wA");
        assert_eq!(split.foreign.len(), 1);
        assert_eq!(split.foreign[0].workspace_id, "wB");
    }

    #[test]
    fn add_targets_owned_workspace() {
        let ws_list = vec![
            ws("w37", "toron", 6),
            ws("w83", "flywheel-toron", 3),
            ws("wX", "scratchpad", 1),
        ];
        let split = partition_workspaces("toron", ws_list, &[], None);
        assert_eq!(split.foreign.len(), 1);
        assert_eq!(split.foreign[0].workspace_id, "w37");
        assert_eq!(split.owned.len(), 1);
        assert_eq!(split.owned[0].workspace_id, "w83");
        let target = add_target_from_split(&split, &[], "toron").unwrap();
        assert_eq!(target, "w83", "add must target the owned swarm workspace");
    }

    #[test]
    fn add_refuses_when_only_foreign_workspace_exists() {
        let ws_list = vec![ws("w37", "toron", 6)];
        let split = partition_workspaces("toron", ws_list, &[], None);
        let err = add_target_from_split(&split, &[], "toron").unwrap_err();
        assert!(
            err.to_string().contains("no flywheel-owned swarm"),
            "expected refuse, got: {err}"
        );
    }

    #[test]
    fn spawn_prime_is_launch_bootstrap_under_the_flag_and_ready_check_without() {
        use crate::pane_write::Harness;
        assert_eq!(prime_choice(false, "pi"), PrimeChoice::LegacyReady);
        assert_eq!(prime_choice(false, "claude"), PrimeChoice::LegacyReady);
        assert_eq!(
            prime_choice(true, "pi"),
            PrimeChoice::Bootstrap(Harness::Pi)
        );
        assert_eq!(
            prime_choice(true, "claude"),
            PrimeChoice::Bootstrap(Harness::Claude)
        );
        assert_eq!(
            prime_choice(true, "who-knows"),
            PrimeChoice::Bootstrap(Harness::Other)
        );
        let text = pane_write::launch_bootstrap(Harness::Pi);
        assert!(text.contains("toron next") && !text.contains("READY"));
        let src = crate::test_source::crate_source();
        let call_lines = |p: &str| {
            src.lines()
                .filter(|l| l.trim_start().starts_with(p))
                .count()
        };
        assert_eq!(
            call_lines("prime_bootstrap("),
            4,
            "spawn (peer arm + plain arm) + add + re-launch"
        );
        assert_eq!(
            call_lines("prime_via_send_text("),
            0,
            "no spawn path calls the legacy prime directly"
        );
        let a = src.find("\nfn prime_bootstrap_with(").unwrap();
        let body = &src[a..a + src[a..].find("\n}\n").unwrap()];
        assert!(
            body.contains("pane_write::launch_bootstrap_into(c, pane_id, h);")
                && body.contains("note_launch_hook(kind);"),
            "the flag arm goes through the PaneWrite sink: {body}"
        );
        let arm = concat!("=> prime_via", "_send_text(c, pane_id)");
        assert_eq!(src.matches(arm).count(), 1);
    }

    #[test]
    fn crew_card_args_use_system_prompt_carrier() {
        let card = std::path::Path::new("/fake/crew-card.md");
        assert!(crew_card_args_for("claude", None).is_empty());
        let claude = crew_card_args_for("claude", Some(card));
        assert_eq!(claude.len(), 2);
        assert_eq!(claude[0], "--append-system-prompt-file");
        assert!(claude[1].ends_with("crew-card.md"));
        let pi = crew_card_args_for("pi", Some(card));
        assert_eq!(pi.len(), 2);
        assert_eq!(pi[0], "--append-system-prompt");
        assert!(crew_card_args_for("opencode", Some(card)).is_empty());
    }

    #[test]
    fn add_prime_wired_into_add_path() {
        let src = crate::test_source::crate_source();
        let add = src.find("fn cmd_add(").expect("cmd_add present in main.rs");
        let add_body = &src[add..];
        let prime_fn = src
            .find("fn prime_via_send_text(")
            .expect("prime_via_send_text present in main.rs");
        let prime_body = &src[prime_fn..];
        assert!(
            add_body.contains("if settle_secs > 0 {\n                std::thread::sleep")
                && add_body
                    .find("if settle_secs > 0")
                    .expect("settle sleep in cmd_add")
                    < add_body
                        .find("prime_bootstrap(&mut c, &prev, &kind)")
                        .expect("prime call in cmd_add"),
            "cmd_add must sleep the settle BEFORE priming (bd-umb3)"
        );
        assert!(
            add_body.contains("prime_bootstrap(&mut c, &prev, &kind);"),
            "cmd_add must invoke the retried boot prime for each new pane (bd-umb3)"
        );
        assert!(
            prime_body.contains("manual socket prime: hc terminal send-text"),
            "prime_via_send_text must warn with the manual socket one-liner (bd-umb3)"
        );
    }

    #[test]
    fn add_mints_mail_identity_and_writes_agent_names() {
        let src = crate::test_source::crate_source();
        let add = src.find("fn cmd_add(").expect("cmd_add present in main.rs");
        let add_body = &src[add..];
        assert!(
            add_body.contains("register_spawned_agent(cfg, project, &name, &kind, &agent.pane_id)"),
            "cmd_add must register a unique mail identity per added pane (bd-add-missing-mail-identity-16le)"
        );
        assert!(
            add_body.contains("state::save_agent_names(&dir, &registry)"),
            "cmd_add must write the project-local agent-names.json mirror (bd-add-missing-mail-identity-16le)"
        );
    }

    #[test]
    fn add_never_passes_launch_text_as_agent_start_args() {
        let src = crate::test_source::crate_source();
        let add = crate::tripwire::find_fn(&src, "cmd_add");
        let add_end = crate::tripwire::find_fn(&src, "preflight_gate");
        let add_body = &src[add..add_end];
        assert!(
            !add_body.contains("add_args.push(doorbell::identity_prime"),
            "cmd_add must not push the identity line into agent.start args — opencode \
             reads a positional arg as a directory and dies chdir ENOENT"
        );
        let typed = add_body
            .find("prime_line_via_send_text(")
            .expect("cmd_add must type the identity line via pane.send_text");
        assert!(
            add_body[typed..].contains("doorbell::identity_prime("),
            "the typed prime must carry the pane's identity line"
        );
        let settle = add_body
            .find("if settle_secs > 0")
            .expect("settle sleep in cmd_add");
        assert!(
            settle < typed,
            "cmd_add must settle BEFORE typing the identity prime (bd-eign.6 L2)"
        );
    }

    /// bd-gjtcw: a shell-only owned workspace is not a stale swarm — spawn adds
    /// panes into it instead of refusing and then no-op joining.
    #[test]
    fn empty_workspace_classifies_as_add() {
        let owned = vec![ws("w-empty", "flywheel-demo", 1)];
        assert_eq!(
            classify_spawn_workspace(&owned, &[], &std::collections::HashSet::new()),
            SpawnWorkspace::Add { index: 0 },
            "no agent in the workspace means nothing can race the new panes"
        );
        assert_eq!(
            classify_spawn_workspace(&[], &[], &std::collections::HashSet::new()),
            SpawnWorkspace::Fresh,
            "no owned workspace means a fresh one"
        );
    }

    /// bd-89q4r: a labelled agent whose pane is gone is an orphan, not a
    /// fleet. Only an agent on a pane still in the plane's pane_list counts.
    #[test]
    fn labelled_agent_without_a_live_pane_does_not_join() {
        let owned = vec![ws("w-orphan", "flywheel-demo", 1)];
        let agents = vec![agent("flywheel-demo-oc-1", "w-orphan")];
        assert_eq!(
            classify_spawn_workspace(&owned, &agents, &std::collections::HashSet::new()),
            SpawnWorkspace::Add { index: 0 },
            "a stale terminal label must not force --retire-orphans on the next spawn"
        );
        let live = std::collections::HashSet::from(["w-orphan:p1".to_string()]);
        assert_eq!(
            classify_spawn_workspace(&owned, &agents, &live),
            SpawnWorkspace::Join,
            "the same label with a live pane is still the fleet to join"
        );
    }

    /// The multiplexer's own shell is not a crew pin: a shell-only workspace
    /// with a live shell pane still takes the Add path (bd-89q4r).
    #[test]
    fn shell_only_workspace_classifies_as_add_with_a_live_pane() {
        let owned = vec![ws("w-shell", "flywheel-demo", 1)];
        let shell = agent("shell", "w-shell");
        let live = std::collections::HashSet::from(["w-shell:p1".to_string()]);
        assert_eq!(
            classify_spawn_workspace(&owned, &[shell], &live),
            SpawnWorkspace::Add { index: 0 },
            "the shell is not the fleet"
        );
    }

    /// A pin that survived the dead-pane probe IS the fleet: join stays loud.
    #[test]
    fn live_pin_classifies_as_join() {
        let owned = vec![ws("w-live", "flywheel-demo", 2)];
        let agents = vec![agent("flywheel-demo-oc-1", "w-live")];
        let live = std::collections::HashSet::from(["w-live:p1".to_string()]);
        assert_eq!(
            classify_spawn_workspace(&owned, &agents, &live),
            SpawnWorkspace::Join
        );
        // A workspace with no agent alongside a live one still joins.
        let owned = vec![
            ws("w-empty", "flywheel-demo", 1),
            ws("w-live", "flywheel-demo", 2),
        ];
        assert_eq!(
            classify_spawn_workspace(&owned, &agents, &live),
            SpawnWorkspace::Join,
            "one live pin makes the project a fleet"
        );
    }
}

/// bd-s18-spawn-zero-panes-i2lgo: `rex ls` carries no pane count, so the rex
/// adapter's workspace row read 0 panes for a live swarm. The plane's block
/// list is the count.
#[cfg(all(test, feature = "backend-superlogical"))]
mod workspace_pane_count_tests {
    const FAKE_REX: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> @@LOG@@
case "$*" in
  *"server.version"*)
    printf '%s\n' '{"rex_version":"1.0.2","api_revision":39}'
    ;;
  *"session.list_blocks"*)
    printf '%s\n' '{"blocks":[{"block_id":"block:a","window_id":"window:1","label":"A"},{"block_id":"block:b","window_id":"window:1","label":"B"}]}'
    ;;
  *" ls "*)
    printf '%s\n' '{"sessions":[{"session_id":"session:count-1","label":"flywheel-count"}]}'
    ;;
  *)
    echo "unexpected $*" >&2
    exit 1
    ;;
esac
"#;

    #[test]
    fn a_live_workspace_counts_the_planes_blocks() {
        let _guard = crate::backend::rex_test_guard::RexBinGuard::install(FAKE_REX);
        use crate::backend::MultiplexerBackend as _;
        let workspaces = toron_plane::backend::superlogical::SuperlogicalBackend
            .workspace_list()
            .expect("workspace list");
        assert_eq!(workspaces.len(), 1);
        assert_eq!(
            workspaces[0].pane_count, 2,
            "rex ls has no pane_count; the plane's blocks are the truth"
        );
    }
}

/// bd-s18-spawn-zero-panes-i2lgo: relaunch read a live opencode TUI as dead
/// because its foreground process is a wrapper, not the harness binary. The
/// harness's own program_status report is the plane fact that decides.
#[cfg(all(test, feature = "backend-superlogical"))]
mod relaunch_liveness_tests {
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

    #[test]
    fn a_wrapped_live_harness_is_alive_from_program_status() {
        let _guard = crate::backend::rex_test_guard::RexBinGuard::install(FAKE_REX);
        use crate::backend::MultiplexerBackend as _;
        let alive = toron_plane::backend::superlogical::SuperlogicalBackend
            .agent_alive("block:probe", "opencode")
            .expect("agent_alive");
        assert_eq!(
            alive,
            Some(true),
            "a wrapped foreground is not dead when the harness reports a live state"
        );
    }
}

#[cfg(test)]
mod launch_args_tests {
    fn body_of<'a>(src: &'a str, start: &str, end: &str) -> &'a str {
        let start = src
            .find(start)
            .unwrap_or_else(|| panic!("expected {start:?}"));
        let end = src[start..]
            .find(end)
            .map(|at| start + at)
            .unwrap_or(src.len());
        &src[start..end]
    }

    #[test]
    fn every_launch_path_assembles_argv_from_one_place() {
        let src = include_str!("spawn.rs");
        // Every launch path derives one SeatSetup and launches only from it:
        // derive() assembles plan + plugin + card + session from the registry
        // tables, so no path repeats per-field argv work.
        for (name, start, end) in [
            (
                "cmd_add",
                "pub(crate) fn cmd_add(",
                "\npub(crate) fn preflight_gate(",
            ),
            (
                "cmd_add_rex",
                "pub(crate) fn cmd_add_rex(",
                "\nfn add_model_launch(",
            ),
            (
                "cmd_spawn",
                "pub(crate) fn cmd_spawn(",
                "\nfn poll_child_exit(",
            ),
            (
                "cmd_spawn_rex",
                "pub(crate) fn cmd_spawn_rex(",
                "\npub(crate) fn doorbell_project_workspaces(",
            ),
        ] {
            let body = body_of(src, start, end);
            assert!(
                body.contains("seat_setup::derive("),
                "{name} must derive its setup instead of assembling argv"
            );
            assert!(
                body.contains("setup.argv_launch")
                    || body.contains("SeatLaunch::spawn(&setup)")
                    || body.contains("SeatLaunch::resume(&setup)"),
                "{name} must launch from the setup argv (a SeatLaunch only a setup can build), not the raw plan"
            );
            assert!(
                !body.contains("harness_launch_args("),
                "{name} must not assemble argv itself"
            );
            assert!(
                !body.contains("plugin_dir_args("),
                "{name} still builds plugin args on its own"
            );
        }
    }
}

#[cfg(test)]
mod adr0013_spawn_effect_tests {
    use super::{build_dry_run_plan, spawn_items_from_plan};
    use crate::profile;

    /// Slice one top-level function body. Both needles carry a real newline so
    /// they can only match real code — never a test literal, which spells the
    /// newline as an escape and so contains no newline character.
    fn body_of<'a>(src: &'a str, start_needle: &str, end_needle: &str) -> &'a str {
        let start = src
            .find(start_needle)
            .unwrap_or_else(|| panic!("expected {start_needle:?}"));
        let end = src[start..]
            .find(end_needle)
            .map(|i| start + i)
            .unwrap_or(src.len());
        assert!(start < end, "{start_needle:?} must precede {end_needle:?}");
        &src[start..end]
    }

    /// ADR-0022 phase 1: `--dry-run` returns before any effect. In both
    /// spawn entrypoints the dry-run branch precedes the receipt digest,
    /// the intent journal, and every pane/registry/mail dispatch, so a dry
    /// run cannot create a pane or write any state.
    #[test]
    fn dry_run_returns_before_any_effect() {
        let src = crate::test_source::crate_source();
        for entry in ["pub(crate) fn cmd_spawn(", "pub(crate) fn cmd_spawn_rex("] {
            let start = src
                .find(entry)
                .unwrap_or_else(|| panic!("expected {entry:?}"));
            let body = &src[start..];
            let dry = body
                .find("if opts.dry_run {")
                .unwrap_or_else(|| panic!("{entry} must have a dry-run branch"));
            for effect in [
                "request_receipts::plan_digest(",
                "AgentEffectGuard::begin",
                "workspace_create(",
                "pane_split(",
            ] {
                if let Some(pos) = body.find(effect) {
                    assert!(dry < pos, "{entry}: dry-run must precede {effect:?}");
                }
            }
            assert!(
                body[dry..].contains("return Ok(())"),
                "{entry}: dry-run branch must return"
            );
        }
    }

    /// ADR-0022 D4 phase 3a (bd-uivb4): the dry-run plan carries the
    /// resolution. Ambiguous bare ask from the user blocks listing the
    /// candidates; replaced ids resolve with from=replacement and was set.
    #[test]
    fn dry_run_resolution_marks_ambiguous_and_replaced() {
        use std::collections::BTreeMap;
        let mut models = BTreeMap::new();
        for key in ["a/m", "b/m", "old/r", "new/r", "zai/ok"] {
            models.insert(
                key.to_string(),
                crate::models::ModelEntry {
                    caps: vec![],
                    fallback: None,
                    ..Default::default()
                },
            );
        }
        models.insert(
            "old/r".to_string(),
            crate::models::ModelEntry {
                caps: vec![],
                fallback: None,
                replaced_by: Some("new/r".to_string()),
                retired: false,
                ..Default::default()
            },
        );
        let reg = crate::models::ModelRegistry {
            models,
            slots: Default::default(),
            user_keys: Default::default(),
            defaults: None,
        };
        let cfg = crate::config::Config::default();
        let catalog = profile::ProfileCatalog::default();
        let items = spawn_items_from_plan(vec![("pi".to_string(), 1)], None);
        let plan = build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &crate::preferences::PreferenceSet::new(),
            "test",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "m",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        match &f.status {
            crate::swarm_plan::FieldStatus::Blocked { remedy } => {
                assert!(
                    remedy.contains("a/m") && remedy.contains("b/m"),
                    "remedy lists candidates: {remedy}"
                );
            }
            other => panic!("user ambiguity must block, got {other:?}"),
        }
        let plan = build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &crate::preferences::PreferenceSet::new(),
            "test",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "old/r",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.from, crate::swarm_plan::Provenance::Replacement);
        assert_eq!(f.was.as_deref(), Some("old/r"));
        assert_eq!(f.status, crate::swarm_plan::FieldStatus::Honored);
    }

    /// ADR-0022 D4 phase 3a (bd-uivb4): the same ambiguous ask from a
    /// profile degrades instead of blocking.
    #[test]
    fn dry_run_ambiguous_from_profile_is_degraded() {
        use std::collections::BTreeMap;
        let mut models = BTreeMap::new();
        for key in ["a/m", "b/m"] {
            models.insert(
                key.to_string(),
                crate::models::ModelEntry {
                    caps: vec![],
                    fallback: None,
                    ..Default::default()
                },
            );
        }
        let reg = crate::models::ModelRegistry {
            models,
            slots: Default::default(),
            user_keys: Default::default(),
            defaults: None,
        };
        let cfg = crate::config::Config::default();
        let mut catalog = profile::ProfileCatalog::default();
        catalog.profiles.insert(
            "coder".to_string(),
            crate::profile::Profile {
                harness: "pi".into(),
                model: "m".into(),
                ..Default::default()
            },
        );
        let items = spawn_items_from_plan(
            Vec::new(),
            Some(("coder", catalog.profiles.get("coder").unwrap(), 1)),
        );
        let plan = build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &crate::preferences::PreferenceSet::new(),
            "test",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert!(
            matches!(f.status, crate::swarm_plan::FieldStatus::Degraded { .. }),
            "profile ambiguity degrades: {:?}",
            f.status
        );
    }

    /// I4: the spawn intent is committed before the workspace dispatch.
    #[test]
    fn spawn_journals_intent_before_dispatch() {
        let src = crate::test_source::crate_source();
        let spawn = body_of(&src, "pub(crate) fn cmd_spawn(", "\nfn poll_child_exit(");
        let intent = spawn
            .find("AgentEffectGuard::begin(project, &label, agent_ref::AgentPhase::Spawn)")
            .expect("cmd_spawn must journal the spawn intent");
        let dispatch = spawn
            .find("c.workspace_create(")
            .expect("cmd_spawn must create the workspace");
        assert!(
            intent < dispatch,
            "I4: the spawn intent must precede the workspace dispatch"
        );
    }

    /// bd-command-receipts-zile: the receipt check is a precondition, not a
    /// postscript. `spawn_gate` reads the journal for the key's slot BEFORE
    /// the effect guard journals anything and before the workspace dispatch,
    /// so a replay returns without a second crew and an unresolved slot
    /// refuses instead of racing one.
    #[test]
    fn the_spawn_receipt_gate_precedes_dispatch() {
        let src = crate::test_source::crate_source();
        let spawn = body_of(&src, "pub(crate) fn cmd_spawn(", "\nfn poll_child_exit(");
        let gate = spawn
            .find("request_receipts::spawn_gate(")
            .expect("cmd_spawn must consult the request-key receipt");
        let guard = spawn
            .find("AgentEffectGuard::begin")
            .expect("cmd_spawn must journal the spawn intent");
        let dispatch = spawn
            .find("c.workspace_create(")
            .expect("cmd_spawn must create the workspace");
        assert!(
            gate < guard,
            "the receipt is read before the intent is journaled"
        );
        assert!(guard < dispatch, "and the intent before the dispatch");
        let replay_arm = spawn
            .split_once("request_receipts::Gate::Replay =>")
            .map(|(_, rest)| rest)
            .expect("the replay arm exists");
        let replay_arm = replay_arm
            .split("request_receipts::Gate::InFlight")
            .next()
            .expect("the in-flight arm follows the replay arm");
        assert!(
            replay_arm.contains("return Ok(())"),
            "a settled slot must return before dispatch: {replay_arm}"
        );
        assert!(
            spawn.contains("with_plan_digest"),
            "the keyed attempt records the plan it was dispatched for"
        );
    }

    /// bd-command-receipts-zile: `add` creates panes, so its receipt gate and
    /// intent row stand before the first split for the same reason spawn's do
    /// — a retried call must add nothing, not add again.
    #[test]
    fn the_add_receipt_gate_precedes_dispatch() {
        let src = include_str!("spawn.rs");
        let add = body_of(
            src,
            "pub(crate) fn cmd_add(",
            "\n// ---- list / status ----",
        );
        let gate = add
            .find("request_receipts::spawn_gate(")
            .expect("cmd_add must consult the request-key receipt");
        let guard = add
            .find("AgentEffectGuard::begin")
            .expect("cmd_add must journal the add intent");
        let dispatch = add
            .find("hc::pane_split(")
            .expect("cmd_add must split panes");
        assert!(
            gate < guard,
            "the receipt is read before the intent is journaled"
        );
        assert!(
            guard < dispatch,
            "and the intent before the first pane split"
        );
        let replay_arm = add
            .split_once("request_receipts::Gate::Replay =>")
            .map(|(_, rest)| rest)
            .expect("the replay arm exists");
        let replay_arm = replay_arm
            .split("request_receipts::Gate::InFlight")
            .next()
            .expect("the in-flight arm follows the replay arm");
        assert!(
            replay_arm.contains("return Ok(())"),
            "a settled slot must return before dispatch: {replay_arm}"
        );
        assert!(
            add.contains("let add_base = format!(\"{}-add\", swarm_label(project));"),
            "the add slot must not be the swarm's own spawn subject"
        );
        assert!(
            add.contains("add_effect.settle("),
            "the add row settles with its own evidence"
        );
    }

    /// ADR-0019 D10: the approved payload runs the same goal delegate as a
    /// local steer, with empty crew/reuse meaning absent. Pure command
    /// construction — execution stays downstream.
    #[test]
    fn approved_payload_builds_the_goal_delegate() {
        let payload = crate::request_receipts::SteerPayload {
            objective: "o".to_string(),
            crew: "-".to_string(),
            direct: true,
            reuse: "-".to_string(),
            retain: false,
            retire_orphans: false,
            project: "flywheel".to_string(),
            bead_id: None,
        };
        let (name, inputs, crew, execute, mode, project) = match crate::approved_run_cmd(&payload) {
            crate::cmd::workflow::WorkflowCmd::Run {
                name,
                inputs,
                crew,
                execute,
                mode,
                project,
                ..
            } => (name, inputs, crew, execute, mode, project),
            _ => panic!("approved steer must run the goal delegate"),
        };
        assert_eq!(name, "ce-lfg");
        assert!(execute);
        assert_eq!(mode, "pane");
        assert_eq!(project.as_deref(), Some("flywheel"));
        assert_eq!(crew, None, "absent crew stays absent, never \"-\"");
        let inputs = inputs.unwrap_or_default();
        let parsed: serde_json::Value = serde_json::from_str(&inputs).expect("inputs JSON");
        assert_eq!(parsed["objective"], "o");
    }

    /// bd-4fgc: the steer door is effectful (a MaterialContext fact plus a
    /// workflow run), so its receipt gate and intent row stand before the first
    /// effect. A retried steer replays; it never queues a second fact or
    /// dispatches a second run.
    #[test]
    fn the_steer_receipt_gate_precedes_dispatch() {
        let src = include_str!("spawn.rs");
        let steer = body_of(
            src,
            "pub(crate) fn cmd_steer(",
            "\n/// ADR-0022 W4 testable seam",
        );
        let gate = steer
            .find("request_receipts::receipt_gate(")
            .expect("cmd_steer must consult the request-key receipt");
        let guard = steer
            .find("DoorReceiptGuard::begin(")
            .expect("cmd_steer must journal the steer intent");
        let fact = steer
            .find("append_pending_fact(")
            .expect("cmd_steer must queue the MaterialContext fact");
        let dispatch = steer
            .find("cmd_workflow(cfg, &run)")
            .expect("cmd_steer must dispatch the run");
        assert!(
            gate < guard,
            "the receipt is read before the intent is journaled"
        );
        assert!(guard < fact, "and the intent before the first effect");
        assert!(fact < dispatch, "and the fact before the run dispatch");
        let replay_arm = steer
            .split_once("request_receipts::Gate::Replay =>")
            .map(|(_, rest)| rest)
            .expect("the replay arm exists");
        let replay_arm = replay_arm
            .split("request_receipts::Gate::InFlight")
            .next()
            .expect("the in-flight arm follows the replay arm");
        assert!(
            replay_arm.contains("return Ok(())"),
            "a settled slot must return before dispatch: {replay_arm}"
        );
        assert!(
            steer.contains("g.settle(") && steer.contains("mark_unknown("),
            "the steer row settles on the observed outcome, never by assumption"
        );
    }

    /// bd-4fgc: the halt door is effectful too (it appends a `Halt` the host
    /// folds), so the same ordering holds — and one `queue_halt` serves both
    /// `flywheel halt` and `supervisor halt`.
    #[test]
    fn the_halt_receipt_gate_precedes_dispatch() {
        let src = include_str!("../supervisor_host.rs");
        let halt = body_of(src, "\npub fn queue_halt(", "\nfn print_view(");
        let gate = halt
            .find("crate::request_receipts::receipt_gate(")
            .expect("queue_halt must consult the request-key receipt");
        let guard = halt
            .find("DoorReceiptGuard::begin(")
            .expect("queue_halt must journal the halt intent");
        let effect = halt
            .find("append_input(")
            .expect("queue_halt must append the Halt");
        assert!(
            gate < guard,
            "the receipt is read before the intent is journaled"
        );
        assert!(
            guard < effect,
            "and the intent before the Halt is queued: {halt}"
        );
        let replay_arm = halt
            .split_once("crate::request_receipts::Gate::Replay =>")
            .map(|(_, rest)| rest)
            .expect("the replay arm exists");
        let replay_arm = replay_arm
            .split("crate::request_receipts::Gate::InFlight")
            .next()
            .expect("the in-flight arm follows the replay arm");
        assert!(
            replay_arm.contains("return Ok(())"),
            "a settled slot must return before the append: {replay_arm}"
        );
        assert!(
            halt.contains("door_slot(project, \"halt\", key)"),
            "the halt slot names its own door"
        );
    }

    /// I5: Settled needs apply evidence; `--no-verify` journals Unknown.
    #[test]
    fn spawn_never_settles_without_apply_evidence() {
        let src = crate::test_source::crate_source();
        let spawn = body_of(&src, "pub(crate) fn cmd_spawn(", "\nfn poll_child_exit(");
        let unknown = spawn
            .find("spawn_effect.mark_unknown(Some(\"--no-verify")
            .expect("--no-verify must journal Unknown, not Settled");
        let settle = spawn
            .find("spawn_effect.settle(Some(&format!(")
            .expect("verified spawns must journal Settled with evidence");
        assert!(
            unknown < settle,
            "Unknown and Settled are exclusive branches"
        );
        assert!(
            spawn.contains("\"workspace={} panes={}\""),
            "Settled must cite the verified workspace + live panes"
        );
    }

    /// P1-7/P1-8 (Wave C): the spawn ledger records the Muse/slot pin the
    /// launch plan resolved AND a bounded digest of the attached skills. One
    /// `profile_launch_plan` call feeds argv and ledger alike — the spawn path
    /// never re-derives a second, possibly-divergent route.
    #[test]
    fn spawn_ledger_records_model_pin_and_skills_digest() {
        let src = crate::test_source::crate_source();
        let spawn = body_of(&src, "pub(crate) fn cmd_spawn(", "\nfn poll_child_exit(");
        assert!(
            spawn.contains("profile_launch_plan(&kind, "),
            "cmd_spawn must resolve argv + pin in ONE call (P1-7)"
        );
        assert!(
            spawn.contains("prefer_shadow_profile(&prefs, item, p, project)"),
            "cmd_spawn must route the effective (preference-filled) profile through that one call"
        );
        assert!(
            !spawn.contains("profile_launch_args("),
            "cmd_spawn must not re-derive a second launch plan"
        );
        assert!(
            spawn.contains("entry.model_pin = model_pin;"),
            "the spawn row must carry the resolved Muse/slot pin (P1-7)"
        );
        assert!(
            spawn.contains("entry.skills_digest = skills_digest;"),
            "the spawn row must carry the bounded skills digest (P1-8)"
        );
        assert!(
            spawn.contains("profile::skills_digest(&p.skills)"),
            "the digest must be taken from the profile's attached skills (P1-8)"
        );
    }

    /// bd-rex-reliability-ioyz (A+B fence): the post-spawn repair pass
    /// compares and renames to the mail PIN (`mail_identity`), never the
    /// lane name. A revert to `e.name` reopens the measured defect (a live
    /// pin-labelled block renamed back to the lane, unroutable again), so
    /// this asserts the call site positively names `mail_identity` — a
    /// symbol-absence grep is not evidence.
    #[test]
    fn rex_repair_pass_binds_the_mail_pin_not_the_lane_name() {
        let src = include_str!("spawn.rs");
        let spawn = body_of(
            src,
            "pub(crate) fn cmd_spawn_rex(",
            "\nfn doorbell_project_workspaces(",
        );
        let repair = spawn
            .find("let routable_label = |e: &state::SpawnEntry|")
            .expect("cmd_spawn_rex must carry the A+B repair pass");
        let repair = &spawn[repair..];
        let rename = repair
            .find("backend.agent_rename(&e.pane_id, Some(routable.as_str()))")
            .expect("the repair rename must pass the routable PIN label");
        let routable = 0usize;
        assert!(
            routable < rename,
            "the closure must be defined before the rename call"
        );
        let closure = &repair[routable..rename];
        assert!(
            closure.contains("e.mail_identity"),
            "the routable label must come from mail_identity: {closure}"
        );
        assert!(
            repair.contains("a.name.as_deref() != Some(routable.as_str())"),
            "the comparison must be against the PIN label, never e.name"
        );
    }

    /// I6: the wake read is its own observation row, separate from spawn.
    #[test]
    fn wake_observation_is_separate_journal_evidence() {
        let src = crate::test_source::crate_source();
        let spawn = body_of(&src, "pub(crate) fn cmd_spawn(", "\nfn poll_child_exit(");
        let obs = &spawn[spawn
            .find("agent_ref::AgentEffect {")
            .expect("cmd_spawn must journal the wake observation")..];
        let row = obs
            .find("agent_ref::AgentEffect {")
            .map(|i| &obs[i..])
            .expect("the wake observation is its own effect row");
        let row = &row[..row.find("};\n").expect("the wake effect literal ends")];
        assert!(
            row.contains("agent_ref::AgentPhase::Wake"),
            "the wake read is its own effect row: {row}"
        );
        assert!(
            row.contains("subscribers={landed}"),
            "the wake row must carry the observed subscriber count: {row}"
        );
        assert!(
            row.contains("agent_ref::EffectState::Unknown"),
            "a wake read that found nothing is Unknown, not a silent absence: {row}"
        );
        assert!(
            !row.contains("spawn_effect"),
            "wake observation is separate evidence — it must never settle the spawn effect: {row}"
        );
    }

    /// D9: register is an effect with intent before the upsert, and both
    /// failure paths land Unknown (an unobservable upsert is not absence).
    #[test]
    fn register_journals_intent_and_unknown_on_failure() {
        let src = include_str!("../main.rs");
        let register = body_of(
            src,
            "\npub(crate) fn pinned_mail_identity(",
            "\npub(crate) fn bind_pane_mail_identity(",
        );
        let intent = register
            .find("agent_ref::AgentPhase::Register")
            .expect("pinned_mail_identity must journal the register intent");
        let upsert = register
            .find("mail.ensure_project(&key)")
            .expect("pinned_mail_identity must ensure the project");
        assert!(
            intent < upsert,
            "I4: register intent must precede the first upsert call"
        );
        assert_eq!(
            register.matches("mark_unknown(Some(&format!").count(),
            2,
            "ensure_project and register_agent failures both journal Unknown"
        );
        assert!(
            register.contains("g.settle(Some(&format!(\"pin={mail_name}\")"),
            "a drawn + registered pin settles with the pin as evidence"
        );
    }

    /// D9: the per-pin presence publish journals intent before the invoke and
    /// a terminal row from the observed outcome. Scoped to the owning
    /// function (`publish_presence_for_registry`): the presence code never
    /// lived inline in `cmd_spawn` — the old slice only caught it through an
    /// EOF-fallback accident.
    #[test]
    fn presence_journals_per_pin_effect() {
        let src = crate::test_source::crate_source();
        let start = crate::test_source::find_close(&src, "fn publish_presence_for_registry(");
        let spawn = body_of(&src[start..], "fn publish_presence_for_registry(", "\nfn ");
        let intent = spawn
            .find("agent_ref::AgentPhase::Presence")
            .expect("presence publish must journal its intent");
        let invoke = spawn
            .find("m.presence_publish(")
            .expect("presence publish invokes the mail surface");
        assert!(
            intent < invoke,
            "I4: presence intent must precede the publish invoke"
        );
        assert!(
            spawn.contains("g.mark_unknown(Some(&ev))"),
            "an unobservable presence publish journals Unknown, never Settled"
        );
    }
}

#[cfg(test)]
mod taken_name_recovery_tests {
    use super::*;
    use crate::backend::MultiplexerBackend;
    use crate::hc::AgentStatus;
    use crate::{
        StartAttempt, TakenNameAction, TakenNameOps, is_taken_name_error,
        start_agent_with_retry_dyn_profile, start_agent_with_taken_name_clear, taken_name_action,
    };
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use toron_plane::backend::BackendError;
    use toron_plane::backend::error::BackendErrorCode;

    /// The error an hc name collision really surfaces as: the wire code
    /// (no typed variant) plus the name in the message.
    fn taken(name: &str) -> BackendError {
        BackendError {
            code: BackendErrorCode::Other("agent_name_taken".into()),
            message: format!("agent name '{name}' is already taken"),
        }
    }

    fn row(name: &str, pane: &str) -> AgentInfo {
        AgentInfo {
            agent: Some(name.to_string()),
            agent_status: AgentStatus::Idle,
            cwd: None,
            display_agent: None,
            focused: false,
            foreground_cwd: None,
            interactive_ready: false,
            launch_pending: false,
            name: Some(name.to_string()),
            pane_id: pane.to_string(),
            revision: 0,
            state_change_seq: 0,
            completion_seq: None,
            state_labels: serde_json::Map::new(),
            tab_id: "t1".into(),
            terminal_id: "term".into(),
            terminal_title: None,
            workspace_id: "wA".into(),
        }
    }

    /// The `(name, pane)` binding table a live hc would show, with call
    /// counters. `agent_start` refuses while ANY row holds the name (hc's
    /// own semantics); `agent_rename` rewrites the row whose pane matches —
    /// exactly what "renames whatever agent that pane holds" means.
    struct NameMux {
        bindings: Mutex<Vec<(String, String)>>,
        starts: AtomicUsize,
        renames: Mutex<Vec<(String, String)>>,
    }

    impl NameMux {
        fn new(rows: &[(&str, &str)]) -> Self {
            Self {
                bindings: Mutex::new(
                    rows.iter()
                        .map(|(n, p)| (n.to_string(), p.to_string()))
                        .collect(),
                ),
                starts: AtomicUsize::new(0),
                renames: Mutex::new(Vec::new()),
            }
        }
        fn starts(&self) -> usize {
            self.starts.load(Ordering::SeqCst)
        }
        fn renames(&self) -> Vec<(String, String)> {
            self.renames.lock().expect("renames lock").clone()
        }
    }

    impl MultiplexerBackend for NameMux {
        fn name(&self) -> &'static str {
            "name-taken-mux"
        }
        fn agent_list(&self) -> std::result::Result<Vec<AgentInfo>, BackendError> {
            Ok(self
                .bindings
                .lock()
                .expect("bindings lock")
                .iter()
                .map(|(n, p)| row(n, p))
                .collect())
        }
        fn agent_start(
            &self,
            name: &str,
            _kind: &str,
            pane_id: &str,
            _args: &[String],
        ) -> std::result::Result<AgentInfo, BackendError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            let mut bindings = self.bindings.lock().expect("bindings lock");
            if bindings.iter().any(|(n, _)| n == name) {
                return Err(taken(name));
            }
            bindings.push((name.to_string(), pane_id.to_string()));
            Ok(row(name, pane_id))
        }
        fn agent_rename(
            &self,
            target: &str,
            new_name: Option<&str>,
        ) -> std::result::Result<(), BackendError> {
            let Some(new_name) = new_name else {
                return Ok(());
            };
            let mut bindings = self.bindings.lock().expect("bindings lock");
            for (n, p) in bindings.iter_mut() {
                if p == target {
                    *n = new_name.to_string();
                }
            }
            self.renames
                .lock()
                .expect("renames lock")
                .push((target.to_string(), new_name.to_string()));
            Ok(())
        }
    }

    /// bd-s91y, the bead's fence: recover's respawn call shape — the exact
    /// `start_agent_with_retry_dyn` invocation `cmd_recover`'s Respawn arm
    /// makes — must FREE the pane's own dead binding and really restart the
    /// agent. Pre-fix the loop reported success WITHOUT restarting, because
    /// the registry short-circuit matched the stale row the refused
    /// `agent.start` had just failed to replace: asserted as one refused start
    /// + one rename + one successful start.
    #[test]
    fn recover_frees_a_taken_name() {
        let mux = NameMux::new(&[("flywheel-demo-oc", "wA:p1")]);
        let agent = start_agent_with_retry_dyn_profile(
            &mux,
            "flywheel-demo-oc",
            "opencode",
            "wA:p1",
            crate::seat_setup::SeatLaunch::for_tests(vec![]),
            LaunchCtx::default(),
        )
        .expect("recover's respawn must free its own stale binding and restart");
        assert_eq!(agent.pane_id, "wA:p1");
        assert_eq!(
            mux.starts(),
            2,
            "one refused start + one retry after the clear — never a 30-attempt burn"
        );
        assert_eq!(
            mux.renames(),
            vec![("wA:p1".to_string(), "flywheel-demo-oc-stale-1".to_string())],
            "the dead binding is freed with the bounded stale label"
        );
    }

    /// bd-s91y: a name held by ANOTHER pane's binding refuses in one read —
    /// never rename a stranger, never burn ~90s — and names the real holder.
    #[test]
    fn recover_refuses_a_foreign_holder_without_burning_the_budget() {
        let mux = NameMux::new(&[("flywheel-demo-oc", "wA:p9")]);
        let started = std::time::Instant::now();
        let err = start_agent_with_retry_dyn_profile(
            &mux,
            "flywheel-demo-oc",
            "opencode",
            "wA:p1",
            crate::seat_setup::SeatLaunch::for_tests(vec![]),
            LaunchCtx::default(),
        )
        .expect_err("a foreign holder is a refusal, not a retry");
        let msg = err.to_string();
        assert!(
            msg.contains("wA:p9"),
            "the refusal must name the real holder: {msg}"
        );
        assert!(
            msg.contains("will not rename a stranger"),
            "the refusal must say WHY it did not clear the name: {msg}"
        );
        assert_eq!(
            mux.starts(),
            1,
            "one start attempt — the 3s-per-attempt burn is gone"
        );
        assert!(
            mux.renames().is_empty(),
            "a foreign holder's binding must never be renamed"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the refusal is immediate (no retry sleep ran): {:?}",
            started.elapsed()
        );
    }

    /// The pure split: only the pane's OWN binding may be freed; every other
    /// shape refuses (an unreadable/absent binding included).
    #[test]
    fn taken_name_action_frees_only_the_panes_own_binding() {
        assert_eq!(
            taken_name_action(Some("flywheel-demo-oc"), "flywheel-demo-oc", 3),
            TakenNameAction::FreeOwnBinding {
                label: "flywheel-demo-oc-stale-3".into()
            }
        );
        for binding in [None, Some("other-agent"), Some("flywheel-demo-o")] {
            assert_eq!(
                taken_name_action(binding, "flywheel-demo-oc", 1),
                TakenNameAction::ForeignHolder,
                "binding {binding:?} is not this pane's own"
            );
        }
    }

    /// A scripted `TakenNameOps`: the sequence of `agent.start` outcomes, the
    /// pane's binding, the visible holder, and an ordered call log. Lets a
    /// fence drive [`start_agent_with_taken_name_clear`] branch by branch —
    /// including the restore path, which needs a retry that fails for a reason
    /// OTHER than the name.
    struct ScriptedOps {
        /// Popped per `agent_start`: `None` = accepted, `Some(code)` = refusal.
        starts: Mutex<Vec<Option<&'static str>>>,
        binding: Option<String>,
        holder: Option<String>,
        calls: Mutex<Vec<String>>,
    }

    impl ScriptedOps {
        fn new(
            starts: Vec<Option<&'static str>>,
            binding: Option<&str>,
            holder: Option<&str>,
        ) -> Self {
            Self {
                starts: Mutex::new(starts.into_iter().rev().collect()),
                binding: binding.map(str::to_string),
                holder: holder.map(str::to_string),
                calls: Mutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("calls lock").clone()
        }
    }

    impl TakenNameOps for ScriptedOps {
        fn start_agent(
            &mut self,
            _name: &str,
            _kind: &str,
            _pane_id: &str,
            _args: &[String],
        ) -> std::result::Result<AgentInfo, BackendError> {
            self.calls.lock().expect("calls lock").push("start".into());
            let next = self
                .starts
                .lock()
                .expect("starts lock")
                .pop()
                .expect("start_agent called more times than scripted");
            match next {
                None => Ok(row("flywheel-demo-oc", "wA:p1")),
                Some(code) => Err(BackendError {
                    code: BackendErrorCode::Other(code.into()),
                    message: format!("scripted {code}"),
                }),
            }
        }
        fn pane_binding(&mut self, _pane_id: &str) -> Option<String> {
            self.calls
                .lock()
                .expect("calls lock")
                .push("pane_binding".into());
            self.binding.clone()
        }
        fn holder_pane(&mut self, _name: &str) -> Option<String> {
            self.calls
                .lock()
                .expect("calls lock")
                .push("holder_pane".into());
            self.holder.clone()
        }
        fn rename_pane(
            &mut self,
            _pane_id: &str,
            label: &str,
        ) -> std::result::Result<(), BackendError> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(format!("rename:{label}"));
            Ok(())
        }
    }

    /// The clear path is one read of the pane's OWN binding: no holder scan.
    /// (Fresh-eyes fix — the holder shaped nothing but the refusal message.)
    #[test]
    fn successful_clear_reads_only_the_panes_own_binding() {
        let mut ops = ScriptedOps::new(
            vec![Some("agent_name_taken"), None],
            Some("flywheel-demo-oc"),
            Some("wA:p9"),
        );
        let outcome = start_agent_with_taken_name_clear(
            &mut ops,
            "flywheel-demo-oc",
            "opencode",
            "wA:p1",
            &[],
            1,
        );
        assert!(
            matches!(outcome, StartAttempt::Started),
            "the retry lands: {outcome:?}"
        );
        assert_eq!(
            ops.calls(),
            vec![
                "start".to_string(),
                "pane_binding".to_string(),
                "rename:flywheel-demo-oc-stale-1".to_string(),
                "start".to_string(),
            ],
            "one binding read, one free, one retry — and no holder scan"
        );
    }

    /// A free that does not buy a start is UNDONE: the pane gets its own name
    /// back instead of being left renamed for the rest of the caller's loop
    /// (measured live, where the retry answered `agent_pane_busy`). The caller
    /// still sees the retry's real error.
    #[test]
    fn failed_retry_restores_the_renamed_binding() {
        let mut ops = ScriptedOps::new(
            vec![Some("agent_name_taken"), Some("agent_pane_busy")],
            Some("flywheel-demo-oc"),
            None,
        );
        let outcome = start_agent_with_taken_name_clear(
            &mut ops,
            "flywheel-demo-oc",
            "opencode",
            "wA:p1",
            &[],
            1,
        );
        match outcome {
            StartAttempt::NotTaken(e) => assert_eq!(
                e.code().as_str(),
                "agent_pane_busy",
                "the caller must see the retry's own error"
            ),
            other => panic!("expected the retry's error to reach the caller, got {other:?}"),
        }
        assert_eq!(
            ops.calls(),
            vec![
                "start".to_string(),
                "pane_binding".to_string(),
                "rename:flywheel-demo-oc-stale-1".to_string(),
                "start".to_string(),
                "rename:flywheel-demo-oc".to_string(),
            ],
            "the free is transactional: the binding comes back when the retry fails"
        );
    }

    /// The refusal branch reads the holder FOR THE MESSAGE and renames nothing.
    #[test]
    fn foreign_refusal_names_the_holder_and_renames_nothing() {
        let mut ops = ScriptedOps::new(vec![Some("agent_name_taken")], None, Some("wA:p9"));
        match start_agent_with_taken_name_clear(
            &mut ops,
            "flywheel-demo-oc",
            "opencode",
            "wA:p1",
            &[],
            1,
        ) {
            StartAttempt::Refused(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("wA:p9"),
                    "the refusal must name the holder: {msg}"
                );
                assert!(
                    msg.contains("will not rename a stranger"),
                    "the refusal must say why it did not clear the name: {msg}"
                );
            }
            other => panic!("a foreign holder must refuse, got {other:?}"),
        }
        assert_eq!(
            ops.calls(),
            vec![
                "start".to_string(),
                "pane_binding".to_string(),
                "holder_pane".to_string()
            ],
            "the holder is read for the message only — never a rename"
        );
    }

    /// ADR-0003: the taken-name check reads the CODE. A different code whose
    /// message merely mentions `agent_name_taken` must not classify — that
    /// string-matching is what the refactor removed.
    #[test]
    fn taken_name_error_classifies_on_the_code_never_the_message() {
        assert!(is_taken_name_error(&taken("flywheel-demo-oc")));
        let lookalike = BackendError {
            code: BackendErrorCode::Other("invalid_agent_name".into()),
            message: "agent_name_taken is a different code".into(),
        };
        assert!(
            !is_taken_name_error(&lookalike),
            "message text must never classify a backend error"
        );
    }

    /// Wiring (bd-s91y): the recovery exists ONCE and every start door uses it
    /// — spawn's dead-shell verify plus both retry loops, the dyn one being
    /// `cmd_recover`'s respawn path. Each door's body is bounded at the next
    /// door so a later door's call cannot satisfy an earlier door's check (the
    /// older tripwire slice ran to EOF).
    #[test]
    fn every_start_door_routes_through_the_shared_recovery() {
        let src = include_str!("../main.rs");
        let doors = [
            "verify_or_respawn_pane",
            "start_agent_with_retry_profile",
            "start_agent_with_retry_dyn_profile",
        ];
        let mut bounds: Vec<usize> = doors
            .iter()
            .map(|d| crate::tripwire::find_fn(src, d))
            .collect();
        bounds.push(src.len());
        for (door, w) in doors.iter().zip(bounds.windows(2)) {
            let body = &src[w[0]..w[1]];
            assert!(
                body.contains("start_agent_with_taken_name_clear"),
                "{door} must route agent.start through the shared taken-name recovery"
            );
            assert!(
                !body.contains("format!(\"{name}-stale-{attempts}\")"),
                "{door} must not mint a raw stale label (hc's 32-char cap)"
            );
        }
    }
}

#[cfg(test)]
mod agent_mail_name_tests {
    use super::*;
    use crate::{
        WantToken, resolve_agent_default, resolve_mail_target, resolve_mail_target_registry,
        terminal_mail_name, to_want_token, utf8_path, valid_pair,
    };
    use std::path::PathBuf;

    /// 193.1: a non-UTF-8 path converts to an actionable ERROR (never a
    /// panic, never silent lossy corruption) — the hc/mail wire protocols
    /// are UTF-8, so a non-UTF-8 path is a clear failure.
    #[test]
    fn utf8_path_rejects_non_utf8_with_error() {
        use std::ffi::OsString;
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt;
        let bad = PathBuf::from(OsString::from_vec(vec![0x66, 0xFF, 0x6F, 0x6F]));
        #[cfg(not(unix))]
        let bad = PathBuf::from("plain-utf8");
        let err = utf8_path(&bad, "test path").unwrap_err();
        assert!(
            err.to_string().contains("not valid UTF-8"),
            "actionable error: {err:#}"
        );
        let good = PathBuf::from("/tmp/flywheel-utf8-ok");
        assert_eq!(
            utf8_path(&good, "test path").unwrap(),
            "/tmp/flywheel-utf8-ok"
        );
    }

    /// The mapping is deterministic: same terminal name → same adjective+noun,
    /// every call (and across machines — no randomness, no time).
    #[test]
    fn mapping_is_deterministic() {
        let a = terminal_mail_name("flywheel-flywheel-oc");
        let b = terminal_mail_name("flywheel-flywheel-oc");
        assert_eq!(a, b);
        assert_eq!(a, terminal_mail_name("flywheel-flywheel-oc"));
    }

    /// The output is a whitelist pair: a VALID_ADJECTIVES member + a
    /// VALID_NOUNS member, total length >= 5. This is the REAL gate — it is
    /// what makes `terminal_mail_name` idempotent (a mapped pin passes back
    /// through `valid_pair`), and bd-odc proved off-shape pairs like
    /// FrostDolphin are rejected.
    #[test]
    fn mapping_produces_valid_agent_mail_name() {
        for name in [
            "flywheel-flywheel-oc",
            "flywheel-hachiko-pi2",
            "flywheel-toron-gk3",
            "oc",
            "pi",
            "gk",
        ] {
            let m = terminal_mail_name(name);
            let lower = m.to_ascii_lowercase();
            assert!(
                lower.len() >= 5,
                "{name} -> '{m}' too short for normalize_agent_name (>=5)"
            );
            let adjectives = [
                "red",
                "blue",
                "green",
                "golden",
                "sapphire",
                "turquoise",
                "emerald",
                "crimson",
                "frosty",
                "misty",
                "stormy",
                "swift",
                "quiet",
                "bold",
                "calm",
                "bright",
                "dark",
                "wild",
                "silent",
                "gentle",
                "rustic",
                "noble",
                "proud",
                "amber",
                "coral",
                "azure",
                "teal",
                "topaz",
                "violet",
                "pearl",
                "ruby",
                "jade",
                "ivory",
                "indigo",
                "lilac",
                "fuchsia",
                "maroon",
                "navy",
                "olive",
                "sage",
                "scarlet",
                "silver",
                "copper",
                "bronze",
                "beige",
                "cream",
                "peach",
                "plum",
                "sunny",
                "foggy",
                "hazy",
                "cloudy",
                "rainy",
                "snowy",
                "icy",
                "mossy",
                "sandy",
                "gray",
                "black",
                "white",
                "brown",
                "pink",
                "yellow",
                "orange",
                "chartreuse",
                "lavender",
                "magenta",
                "rose",
                "cobalt",
                "tan",
            ];
            let nouns = [
                "stone",
                "lake",
                "creek",
                "pond",
                "mountain",
                "hill",
                "snow",
                "castle",
                "river",
                "forest",
                "valley",
                "canyon",
                "meadow",
                "prairie",
                "desert",
                "island",
                "cliff",
                "cave",
                "glacier",
                "waterfall",
                "spring",
                "stream",
                "reef",
                "dune",
                "ridge",
                "peak",
                "gorge",
                "marsh",
                "brook",
                "glen",
                "grove",
                "fern",
                "hollow",
                "basin",
                "cove",
                "bay",
                "harbor",
                "coast",
                "shore",
                "bluff",
                "knoll",
                "summit",
                "plateau",
                "dog",
                "cat",
                "bear",
                "fox",
                "wolf",
                "deer",
                "elk",
                "moose",
                "otter",
                "beaver",
                "badger",
                "lynx",
                "puma",
                "squirrel",
                "rabbit",
                "hare",
                "mouse",
                "mink",
                "seal",
                "horse",
                "lion",
                "tiger",
                "panther",
                "leopard",
                "jaguar",
                "coyote",
                "bison",
                "ox",
                "hawk",
                "eagle",
                "owl",
                "falcon",
                "raven",
                "heron",
                "crane",
                "finch",
                "robin",
                "sparrow",
                "duck",
                "goose",
                "swan",
                "dove",
                "wren",
                "jay",
                "lark",
                "kite",
                "condor",
                "osprey",
                "pelican",
                "gull",
                "tern",
                "stork",
                "ibis",
                "cardinal",
                "oriole",
                "thrush",
                "trout",
                "salmon",
                "bass",
                "pike",
                "carp",
                "turtle",
                "frog",
                "pine",
                "oak",
                "maple",
                "birch",
                "cedar",
                "willow",
                "aspen",
                "elm",
                "orchid",
                "lotus",
                "ivy",
                "tower",
                "bridge",
                "forge",
                "mill",
                "barn",
                "gate",
                "anchor",
                "lantern",
                "beacon",
                "compass",
                "horizon",
                "spire",
                "chapel",
                "citadel",
                "fortress",
            ];
            let adj_ok = adjectives.iter().any(|a| {
                lower
                    .strip_prefix(a)
                    .is_some_and(|rest| nouns.contains(&rest) && !rest.is_empty())
            });
            assert!(
                adj_ok,
                "{name} -> '{m}' must be a VALID_ADJECTIVES+VALID_NOUNS pair"
            );
        }
    }

    /// The mapping spreads across the tables (not all names collapse to one
    /// adjective+noun) — collisions are harmless but rare is better.
    #[test]
    fn mapping_has_spread() {
        let names = [
            "flywheel-flywheel-oc",
            "flywheel-flywheel-oc2",
            "flywheel-hachiko-pi",
            "flywheel-hachiko-pi2",
            "flywheel-toron-gk",
            "flywheel-toron-gk2",
            "flywheel-chiebukuro-oc",
            "flywheel-chiebukuro-pi",
            "flywheel-chiebukuro-gk",
        ];
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for n in names {
            seen.insert(terminal_mail_name(n));
        }
        assert!(
            seen.len() >= 6,
            "expected spread across adjective+noun pairs, got {} unique: {seen:?}",
            seen.len()
        );
    }

    /// Idempotency: a name already shaped as a whitelist pair maps to ITSELF
    /// — re-mapping a mapped name must be a no-op, not a second hash into a
    /// DIFFERENT pair (the reverse-mapping gap: send paths that receive a
    /// mail identity must never re-map it).
    #[test]
    fn mapping_is_idempotent_on_valid_pairs() {
        for name in [
            "TopazOx",
            "SapphireOwl",
            "CoralFinch",
            "MistyCardinal",
            "AzurePine",
        ] {
            assert_eq!(
                terminal_mail_name(name),
                name,
                "{name} must pass through unchanged"
            );
        }
    }

    /// The shared splitter returns the canonical PascalCase form and rejects
    /// anything that is not a whitelist pair (regardless of input case).
    #[test]
    fn valid_pair_splits_and_canonicalizes() {
        let adjs = ["topaz", "sapphire"];
        let nouns = ["ox", "owl"];
        assert_eq!(
            valid_pair("TopazOx", &adjs, &nouns),
            Some("TopazOx".to_string())
        );
        assert_eq!(
            valid_pair("sapphireowl", &adjs, &nouns),
            Some("SapphireOwl".to_string())
        );
        assert_eq!(
            valid_pair("topazowl", &adjs, &nouns),
            Some("TopazOwl".to_string())
        );
        assert_eq!(
            valid_pair("topaz", &adjs, &nouns),
            None,
            "adjective alone is invalid"
        );
        assert_eq!(
            valid_pair("ox", &adjs, &nouns),
            None,
            "noun alone is invalid"
        );
        assert_eq!(valid_pair("flywheel-flywheel-oc", &adjs, &nouns), None);
        assert_eq!(valid_pair("", &adjs, &nouns), None);
    }

    /// An hc agent name maps to its identity; anything already a valid
    /// identity (or a bare short like "oc") passes through untouched.
    #[test]
    fn resolve_mail_target_maps_plane_names_and_passes_through_others() {
        assert_eq!(
            resolve_mail_target("flywheel-flywheel-oc"),
            terminal_mail_name("flywheel-flywheel-oc")
        );
        assert_eq!(resolve_mail_target("TopazOx"), "TopazOx");
        assert_eq!(resolve_mail_target("oc"), "oc");
        assert_eq!(resolve_mail_target(""), "");
    }

    /// bd-mail-hyphen-loud-3r20 (GS-028 NEW-2): ONLY hc-shaped names hash.
    /// Channel-shaped input (`steer-<ch>`) and hyphenated typos pass through
    /// so the server rejects them honestly instead of misrouting to a random
    /// adjective+noun pin. Crew pane names still map.
    #[test]
    fn resolve_mail_target_hyphen_only_plane_shapes_hash() {
        assert_eq!(resolve_mail_target("steer-abc123"), "steer-abc123");
        assert_eq!(resolve_mail_target("my-channel"), "my-channel");
        assert_eq!(
            resolve_mail_target("not-a-hc-name-at-all"),
            "not-a-hc-name-at-all"
        );
        assert_eq!(
            resolve_mail_target("flywheel-toron-oc"),
            terminal_mail_name("flywheel-toron-oc")
        );
        assert_eq!(
            resolve_mail_target("crew-plan-coder"),
            terminal_mail_name("crew-plan-coder")
        );
        assert_eq!(resolve_mail_target("TopazOx"), "TopazOx");
    }

    /// bd-627z.4 GATE: the spawn-registry pin wins over the pure hash —
    /// two resolves of the SAME agent return the SAME identity, the pin
    /// survives a reload (daemon-restart equivalent), and an unpinned agent
    /// falls back to the deterministic hash mapping (still stable).
    #[test]
    fn registry_pin_is_deterministic_and_survives_reload() {
        let _g = crate::config::lock_env();
        let dir = std::env::temp_dir().join(format!("fw-reg-pin-{}", uuid::Uuid::new_v4()));
        unsafe { std::env::set_var("XDG_STATE_HOME", &dir) };

        let project = "/tmp/fw-regpin-proj";
        let entries = vec![
            state::SpawnEntry::with_mail_identity(
                "w3:p1",
                "flywheel-fw-regpin-oc2",
                "DustySparrow",
            ),
            state::SpawnEntry::with_mail_identity("w3:p2", "flywheel-fw-regpin-oc3", "RoseDune"),
        ];
        state::save_spawn_registry(project, &entries).expect("save");

        assert_eq!(
            resolve_mail_target_registry(project, "flywheel-fw-regpin-oc2"),
            "DustySparrow"
        );
        assert_eq!(
            resolve_mail_target_registry(project, "flywheel-fw-regpin-oc2"),
            "DustySparrow"
        );
        assert_eq!(
            resolve_mail_target_registry(project, "flywheel-fw-regpin-oc3"),
            "RoseDune"
        );

        let entries2 = state::load_spawn_registry(project);
        assert_eq!(entries2.len(), 2);
        assert_eq!(
            resolve_mail_target_registry(project, "flywheel-fw-regpin-oc2"),
            "DustySparrow",
            "binding persists across reloads"
        );

        let hashed = resolve_mail_target_registry(project, "flywheel-fw-regpin-gk");
        assert_eq!(
            resolve_mail_target_registry(project, "flywheel-fw-regpin-gk"),
            hashed,
            "fallback is stable"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-aseq regression: a registered slug whose PIN diverges from the
    /// deterministic hash mapping resolves to the PIN — the send-shaped
    /// chokepoint addresses the inbox the agent actually reads, never the
    /// parallel hash-mapped one.
    #[test]
    fn registered_slug_resolves_to_pin_not_hash_mapping() {
        let _g = crate::config::lock_env();
        let dir = std::env::temp_dir().join(format!("fw-aseq-{}", uuid::Uuid::new_v4()));
        unsafe { std::env::set_var("XDG_STATE_HOME", &dir) };

        let project = "/tmp/fw-aseq-proj";
        let entries = vec![state::SpawnEntry::with_mail_identity(
            "w:p",
            "flywheel-fw-aseq-oc2",
            "TanFern",
        )];
        state::save_spawn_registry(project, &entries).expect("save");

        let pin = resolve_mail_target_registry(project, "flywheel-fw-aseq-oc2");
        assert_eq!(pin, "TanFern");
        assert_ne!(
            resolve_mail_target("flywheel-fw-aseq-oc2"),
            pin,
            "precondition: hash mapping diverges from the pinned identity"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// review-fix F7: bare shorts resolve to the spawned terminal name; concrete
    /// names pass through unchanged.
    #[test]
    fn resolve_agent_default_expands_shorts_and_passes_concrete() {
        assert_eq!(
            resolve_agent_default("hachiko", "oc"),
            "flywheel-hachiko-oc"
        );
        assert_eq!(
            resolve_agent_default("hachiko", "pi"),
            "flywheel-hachiko-pi"
        );
        assert_eq!(
            resolve_agent_default("hachiko", "gk"),
            "flywheel-hachiko-gk"
        );
        assert_eq!(
            resolve_agent_default("hachiko", "flywheel-hachiko-oc2"),
            "flywheel-hachiko-oc2"
        );
        let mapped = terminal_mail_name("flywheel-hachiko-oc");
        assert_eq!(resolve_agent_default("hachiko", &mapped), mapped);
        assert_eq!(resolve_agent_default("hachiko", "w1:p1"), "w1:p1");
        assert_eq!(resolve_agent_default("hachiko", ""), "");
    }

    /// bd-bwf: full terminal names shown by `flywheel list` must NOT be
    /// double-wrapped. Bare shorts expand; concrete names stay exact
    /// (WantToken.broaden=false) so a full name never drags in oc2.
    #[test]
    fn to_want_token_passes_through_full_names() {
        assert_eq!(
            to_want_token("toron", "flywheel-toron-oc"),
            WantToken {
                name: "flywheel-toron-oc".into(),
                broaden: false,
                short: None,
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "flywheel-toron-oc2"),
            WantToken {
                name: "flywheel-toron-oc2".into(),
                broaden: false,
                short: None,
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "oc2"),
            WantToken {
                name: "flywheel-toron-oc2".into(),
                broaden: false,
                short: Some("oc".into()),
                ordinal: 2,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "oc1"),
            WantToken {
                name: "flywheel-toron-oc".into(),
                broaden: false,
                short: Some("oc".into()),
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "pi2"),
            WantToken {
                name: "flywheel-toron-pi2".into(),
                broaden: false,
                short: Some("pi".into()),
                ordinal: 2,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "gk1"),
            WantToken {
                name: "flywheel-toron-gk".into(),
                broaden: false,
                short: Some("gk".into()),
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "2"),
            WantToken {
                name: "flywheel-toron-2".into(),
                broaden: false,
                short: Some("2".into()),
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "oc"),
            WantToken {
                name: "flywheel-toron-oc".into(),
                broaden: true,
                short: Some("oc".into()),
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "pi"),
            WantToken {
                name: "flywheel-toron-pi".into(),
                broaden: true,
                short: Some("pi".into()),
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "w1:p1"),
            WantToken {
                name: "w1:p1".into(),
                broaden: false,
                short: None,
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", ""),
            WantToken {
                name: String::new(),
                broaden: false,
                short: None,
                ordinal: 1,
                pane: None,
            }
        );
    }

    /// bd-send-crew-addressable-7sjo (GS-028 NEW-1): composed crew pane names
    /// (`crew-<workflow>-<role>[N]`) are concrete — they pass through exact
    /// with no broadening, never wrapped to `flywheel-<base>-crew-...`.
    #[test]
    fn to_want_token_send_crew_names_pass_through() {
        assert_eq!(
            to_want_token("toron", "crew-plan-coder"),
            WantToken {
                name: "crew-plan-coder".into(),
                broaden: false,
                short: None,
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "crew-wave-swarm-coder2"),
            WantToken {
                name: "crew-wave-swarm-coder2".into(),
                broaden: false,
                short: None,
                ordinal: 1,
                pane: None,
            }
        );
        assert_eq!(
            to_want_token("toron", "  crew-plan-coder  "),
            WantToken {
                name: "crew-plan-coder".into(),
                broaden: false,
                short: None,
                ordinal: 1,
                pane: None,
            }
        );
    }

    /// bd-enov (F3): the briefing dirt preflight names uncommitted ADRs from
    /// `git status --porcelain` and ignores unrelated dirt.
    #[test]
    fn uncommitted_decision_docs_names_adrs_only() {
        let porcelain = " M docs/decisions/0032-swarm-dispatch.md\n\
                         M src/main.rs\n\
                         ?? docs/decisions/0033-new.md\n\
                         R  docs/old.md -> docs/decisions/0034-renamed.md\n\
                         M docs/guides/reservations.mdx\n";
        assert_eq!(
            uncommitted_decision_docs(porcelain),
            vec![
                "docs/decisions/0032-swarm-dispatch.md".to_string(),
                "docs/decisions/0033-new.md".to_string(),
                "docs/decisions/0034-renamed.md".to_string(),
            ]
        );
        assert_eq!(
            uncommitted_decision_docs(" M src/main.rs\n"),
            [] as [String; 0]
        );
        assert_eq!(uncommitted_decision_docs(""), [] as [String; 0]);
    }
}

#[cfg(test)]
mod plane_gate_tests {
    use super::cmd_add;

    /// A typo'd backend must refuse at the plane gate BEFORE the add effect
    /// row is journaled. The hc arm dials the socket directly (bypassing the
    /// factory), so without the gate `FLYWHEEL_BACKEND=nonsense` silently
    /// added panes through hc.
    #[test]
    fn add_refuses_an_unknown_backend_before_journaling() {
        let _g = crate::config::lock_env();
        let prev = std::env::var_os("FLYWHEEL_BACKEND");
        unsafe { std::env::set_var("FLYWHEEL_BACKEND", "nonsense") };
        let cfg = crate::config::Config::default();
        let out = cmd_add(&cfg, "typo-probe", super::AddOpts::default());
        unsafe {
            match &prev {
                Some(v) => std::env::set_var("FLYWHEEL_BACKEND", v),
                None => std::env::remove_var("FLYWHEEL_BACKEND"),
            }
        }
        let err = out.expect_err("a typo'd backend must refuse");
        assert!(
            err.to_string().contains("unknown multiplexer backend"),
            "names the typo: {err}"
        );
        assert!(
            !crate::state::project_log_path("typo-probe").exists(),
            "the gate must run before the effect journal writes a row"
        );
    }
}

#[cfg(test)]
mod consent_gate_tests {

    #[test]
    fn dry_run_carries_needs_consent_for_unregistered() {
        use std::collections::BTreeMap;
        let reg = crate::models::ModelRegistry {
            models: BTreeMap::new(),
            slots: Default::default(),
            user_keys: Default::default(),
            defaults: None,
        };
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let items = super::spawn_items_from_plan(vec![("pi".to_string(), 1)], None);
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &crate::preferences::PreferenceSet::new(),
            "test",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "totally-unknown-9z",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let item = plan
            .needs_consent
            .iter()
            .find(|item| item.reason == crate::swarm_plan::ConsentReason::Unregistered)
            .expect("unregistered ask needs sign-off, so consent is required");
        assert_eq!(item.field, "model");
    }

    #[test]
    fn dry_run_ordinary_model_leaves_no_consent() {
        use std::collections::BTreeMap;
        let reg = crate::models::ModelRegistry {
            models: BTreeMap::new(),
            slots: Default::default(),
            user_keys: Default::default(),
            defaults: None,
        };
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let items = super::spawn_items_from_plan(vec![("pi".to_string(), 1)], None);
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &crate::preferences::PreferenceSet::new(),
            "test",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        assert!(
            plan.needs_consent.is_empty(),
            "no ask, no consent: {:?}",
            plan.needs_consent
        );
    }
}

#[cfg(test)]
mod prefer_spawn_tests {
    use std::collections::BTreeMap;

    fn test_registry() -> crate::models::ModelRegistry {
        let mut models = BTreeMap::new();
        for key in ["a/m", "b/m"] {
            models.insert(
                key.to_string(),
                crate::models::ModelEntry {
                    caps: vec![],
                    fallback: None,
                    ..Default::default()
                },
            );
        }
        crate::models::ModelRegistry {
            models,
            slots: Default::default(),
            user_keys: Default::default(),
            defaults: None,
        }
    }

    fn test_prefs(rows: &[(&str, &str, Option<&str>)]) -> crate::preferences::PreferenceSet {
        let mut prefs = crate::preferences::PreferenceSet::new();
        for (key, value, project) in rows {
            let scope = match project {
                Some(p) => crate::preferences::Scope::Project(p.to_string()),
                None => crate::preferences::Scope::Always,
            };
            prefs.set(
                key.parse().expect("pref key parses"),
                value.to_string(),
                scope,
            );
        }
        prefs
    }

    fn bare_pi() -> Vec<crate::SpawnItem> {
        super::spawn_items_from_plan(vec![("pi".to_string(), 1)], None)
    }

    /// A preference model with no `--model` gives plan `from == preference`
    /// AND the launch primitive carries that same model (one resolution).
    #[test]
    fn prefer_spawn_model_from_preference() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = test_prefs(&[("pi.model", "a/m", None)]);
        let items = bare_pi();
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.from, crate::swarm_plan::Provenance::Preference);
        assert_eq!(f.value, "a/m");
        // Acceptance 4: the remembered preference IS the answer, so the next
        // session must not ask again — a Preference field is never a consent
        // item (only Jev, blocked, and over-budget/cap rows are).
        assert!(
            !plan
                .needs_consent
                .iter()
                .any(|c| c.seat == plan.seats[0].role && c.field == "model"),
            "a remembered preference suppresses the question: {:?}",
            plan.needs_consent
        );
        let ask = super::prefer_bare_inputs(&prefs, &items[0], "probe", "", "");
        let (m, from) = ask.model.clone().expect("preference resolves");
        assert_eq!(
            (m.as_ask(), from),
            ("a/m", crate::swarm_plan::Provenance::Preference)
        );
        let kind = crate::prefer_kind(&cfg, &items[0], &catalog, &reg, &prefs, "probe")
            .expect("kind resolves");
        assert_eq!(kind, plan.seats[0].harness);
        let (eff_model, eff_provider) = ask
            .model
            .map(|(m, _)| (m, ask.provider))
            .unwrap_or_else(|| (crate::models::ModelChoice::parse(""), String::new()));
        let (args, env) = crate::bare_model_launch(
            &kind,
            &eff_model,
            &eff_provider,
            ask.effort.as_ref().map(|(e, _)| e.as_str()),
        )
        .expect("launch builds");
        let carries =
            args.iter().any(|a| a == &f.value) || env.as_deref() == Some(f.value.as_str());
        let honoured = matches!(f.status, crate::swarm_plan::FieldStatus::Honored);
        assert_eq!(
            honoured, carries,
            "plan delivery must equal launch carriage: {f:?} vs ({args:?}, {env:?})"
        );
    }

    /// The profile launch resolves the same model the plan computed.
    #[test]
    fn prefer_spawn_launch_matches_plan_profile() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let mut catalog = crate::profile::ProfileCatalog::default();
        catalog.profiles.insert(
            "coder".to_string(),
            crate::profile::Profile {
                harness: "pi".into(),
                model: "b/m".into(),
                ..Default::default()
            },
        );
        let prefs = test_prefs(&[("coder.model", "a/m", None)]);
        let items = vec![crate::SpawnItem {
            short: "coder".into(),
            count: 1,
            kind: None,
            profile: Some("coder".into()),
        }];
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.from, crate::swarm_plan::Provenance::Preference);
        assert_eq!(f.value, "a/m");
        let p = catalog.get("coder").expect("profile resolves");
        let (shadow, model_ask, _) = super::prefer_shadow_profile(&prefs, &items[0], p, "probe");
        assert_eq!(
            model_ask,
            Some(("a/m".to_string(), crate::swarm_plan::Provenance::Preference))
        );
        let kind = crate::prefer_kind(&cfg, &items[0], &catalog, &reg, &prefs, "probe")
            .expect("kind resolves");
        assert_eq!(kind, plan.seats[0].harness);
        let launched = crate::profile_launch_plan(&kind, &shadow, None).expect("launch builds");
        assert_eq!(
            launched.model, f.value,
            "launch must resolve the planned model"
        );
    }

    /// A user `--model` flows through the same resolution into plan and launch.
    #[test]
    fn prefer_spawn_launch_matches_plan_user_override() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = test_prefs(&[("pi.model", "a/m", None)]);
        let items = bare_pi();
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "b/m",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.from, crate::swarm_plan::Provenance::User);
        assert_eq!(f.value, "b/m");
        let ask = super::prefer_bare_inputs(&prefs, &items[0], "probe", "b/m", "");
        let (m, from) = ask.model.clone().expect("user ask resolves");
        assert_eq!(
            (m.as_ask(), from),
            ("b/m", crate::swarm_plan::Provenance::User)
        );
        let kind = crate::prefer_kind(&cfg, &items[0], &catalog, &reg, &prefs, "probe")
            .expect("kind resolves");
        assert_eq!(kind, plan.seats[0].harness);
        let (eff_model, eff_provider) = ask
            .model
            .map(|(m, _)| (m, ask.provider))
            .unwrap_or_else(|| (crate::models::ModelChoice::parse(""), String::new()));
        let (args, env) = crate::bare_model_launch(
            &kind,
            &eff_model,
            &eff_provider,
            ask.effort.as_ref().map(|(e, _)| e.as_str()),
        )
        .expect("launch builds");
        assert!(
            args.iter().any(|a| a == &f.value) || env.as_deref() == Some(f.value.as_str()),
            "launch must carry the planned model"
        );
    }

    /// A user `--model` beats the preference (`from: user`).
    #[test]
    fn prefer_spawn_user_model_wins() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = test_prefs(&[("pi.model", "a/m", None)]);
        let items = bare_pi();
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "b/m",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.from, crate::swarm_plan::Provenance::User);
        assert_eq!(f.value, "b/m");
    }

    /// The preference beats the profile model.
    #[test]
    fn prefer_spawn_beats_profile() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let mut catalog = crate::profile::ProfileCatalog::default();
        catalog.profiles.insert(
            "coder".to_string(),
            crate::profile::Profile {
                harness: "pi".into(),
                model: "b/m".into(),
                ..Default::default()
            },
        );
        let prefs = test_prefs(&[("coder.model", "a/m", None)]);
        let items = vec![crate::SpawnItem {
            short: "coder".into(),
            count: 1,
            kind: None,
            profile: Some("coder".into()),
        }];
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.from, crate::swarm_plan::Provenance::Preference);
        assert_eq!(f.value, "a/m");
    }

    /// A project preference beats an always preference for that project only.
    #[test]
    fn prefer_spawn_project_beats_always() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = test_prefs(&[
            ("pi.model", "a/m", None),
            ("pi.model", "b/m", Some("probe")),
        ]);
        let items = bare_pi();
        let scoped = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        assert_eq!(
            scoped.seats[0].model.as_ref().expect("model field").value,
            "b/m"
        );
        let other = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "other",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = other.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.from, crate::swarm_plan::Provenance::Preference);
        assert_eq!(f.value, "a/m");
    }

    /// `*` applies when no exact role is set.
    #[test]
    fn prefer_spawn_wildcard_applies() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = test_prefs(&[("*.model", "a/m", None)]);
        let items = bare_pi();
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.from, crate::swarm_plan::Provenance::Preference);
        assert_eq!(f.value, "a/m");
    }

    /// An unregistered preferred model gets the consent reason `unregistered`,
    /// the same as a user ask.
    #[test]
    fn prefer_spawn_unregistered_model_consent() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = test_prefs(&[("pi.model", "ghost-9z", None)]);
        let items = bare_pi();
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let item = plan
            .needs_consent
            .iter()
            .find(|i| i.seat == "pi" && i.field == "model")
            .expect("unregistered preference needs consent");
        assert_eq!(item.reason, crate::swarm_plan::ConsentReason::Unregistered);
    }

    /// A preferred effort lands on the seat with `from: preference`.
    #[test]
    fn prefer_spawn_effort_from_preference() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let mut catalog = crate::profile::ProfileCatalog::default();
        catalog.profiles.insert(
            "coder".to_string(),
            crate::profile::Profile {
                harness: "pi".into(),
                model: "b/m".into(),
                ..Default::default()
            },
        );
        let prefs = test_prefs(&[("coder.effort", "slow", None)]);
        let items = vec![crate::SpawnItem {
            short: "coder".into(),
            count: 1,
            kind: None,
            profile: Some("coder".into()),
        }];
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].effort.as_ref().expect("effort field");
        assert_eq!(f.from, crate::swarm_plan::Provenance::Preference);
        assert_eq!(f.value, "slow");
    }

    /// A preferred harness applies to a profile item; a bare item ignores it.
    #[test]
    fn prefer_spawn_harness_for_profile() {
        let reg = test_registry();
        let cfg = crate::config::Config::default();
        let mut catalog = crate::profile::ProfileCatalog::default();
        catalog.profiles.insert(
            "coder".to_string(),
            crate::profile::Profile {
                harness: "pi".into(),
                model: "b/m".into(),
                ..Default::default()
            },
        );
        let prefs = test_prefs(&[
            ("coder.harness", "opencode", None),
            ("pi.harness", "opencode", None),
        ]);
        let items = vec![crate::SpawnItem {
            short: "coder".into(),
            count: 1,
            kind: None,
            profile: Some("coder".into()),
        }];
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        assert_eq!(plan.seats[0].harness, "opencode");
        let bare = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &bare_pi(),
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        assert_ne!(
            bare.seats[0].harness, "opencode",
            "harness preference is profile-only"
        );
    }

    /// A corrupt preferences file fails loud, naming the path.
    #[test]
    fn prefer_spawn_corrupt_file_fails_loud() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("preferences.toml");
        std::fs::write(&path, "[unclosed").expect("write corrupt file");
        let err = super::load_spawn_preferences(&path).expect_err("corrupt file must fail");
        let msg = format!("{err:?}");
        assert!(
            msg.contains(&path.display().to_string()),
            "error names the path: {msg}"
        );
    }
}

#[cfg(test)]
mod plan_gate_tests {
    use crate::swarm_plan::{
        ConsentItem, ConsentReason, Field, FieldStatus, Plan, Provenance, Seat,
    };

    fn field(value: &str, from: Provenance, status: FieldStatus) -> Field {
        Field {
            value: value.to_string(),
            from,
            status,
            registry: None,
            was: None,
        }
    }

    fn seat_with_model(role: &str, harness: &str, model: Option<Field>) -> Seat {
        Seat {
            role: role.to_string(),
            count: 1,
            harness: harness.to_string(),
            model,
            effort: None,
            mode: None,
            phase: None,
            placement: "pane".to_string(),
        }
    }

    fn consent(seat: &str, field: &str, reason: ConsentReason) -> ConsentItem {
        ConsentItem {
            seat: seat.to_string(),
            field: field.to_string(),
            reason,
        }
    }

    fn jev_plan() -> Plan {
        let mut plan = Plan::new("swarm");
        plan.seats.push(seat_with_model(
            "coder",
            "pi",
            Some(field("a/m", Provenance::Jev, FieldStatus::Honored)),
        ));
        plan.needs_consent = vec![consent("coder", "model", ConsentReason::Jev)];
        plan
    }

    /// An empty consent set launches.
    #[test]
    fn plan_gate_empty_consent_launches() {
        let plan = Plan::new("swarm");
        assert!(matches!(
            super::plan_gate(&plan, false),
            super::PlanGate::Launch
        ));
        assert!(matches!(
            super::plan_gate(&plan, true),
            super::PlanGate::Launch
        ));
    }

    /// A Jev item without `--yes` asks.
    #[test]
    fn plan_gate_jev_without_yes_asks() {
        let plan = jev_plan();
        match super::plan_gate(&plan, false) {
            super::PlanGate::Ask { consent, .. } => {
                assert!(
                    consent
                        .iter()
                        .any(|l| l.contains("coder") && l.contains("model"))
                );
            }
            super::PlanGate::Launch => panic!("Jev ask without --yes must ask"),
        }
    }

    /// A Jev item with `--yes` launches.
    #[test]
    fn plan_gate_jev_with_yes_launches() {
        let plan = jev_plan();
        assert!(matches!(
            super::plan_gate(&plan, true),
            super::PlanGate::Launch
        ));
    }

    /// Unregistered plus `--yes` launches.
    #[test]
    fn plan_gate_unregistered_with_yes_launches() {
        let mut plan = jev_plan();
        plan.needs_consent = vec![consent("coder", "model", ConsentReason::Unregistered)];
        assert!(matches!(
            super::plan_gate(&plan, true),
            super::PlanGate::Launch
        ));
    }

    /// Blocked plus `--yes` asks, and the lines name the remedy.
    #[test]
    fn plan_gate_blocked_with_yes_asks_and_names_remedy() {
        let mut plan = Plan::new("swarm");
        plan.seats.push(seat_with_model(
            "coder",
            "agy",
            Some(field(
                "agy/some-model",
                Provenance::User,
                FieldStatus::Blocked {
                    remedy: "pick another harness".into(),
                },
            )),
        ));
        plan.needs_consent = vec![consent("coder", "model", ConsentReason::Blocked)];
        match super::plan_gate(&plan, true) {
            super::PlanGate::Ask { blocked, .. } => {
                assert!(
                    blocked.iter().any(|l| l.contains("pick another harness")),
                    "remedy named: {blocked:?}"
                );
            }
            super::PlanGate::Launch => panic!("blocked with --yes must still ask"),
        }
    }

    /// crew-max without `--yes` asks.
    #[test]
    fn plan_gate_crew_max_without_yes_asks() {
        let mut plan = Plan::new("swarm");
        plan.needs_consent = vec![consent("crew", "count", ConsentReason::CrewMax)];
        assert!(matches!(
            super::plan_gate(&plan, false),
            super::PlanGate::Ask { .. }
        ));
    }

    /// Ported: the ask names the seat, the field and the `--yes` hint, and
    /// never names `plan apply` (ADR-0022 D5: the verb is `flywheel swarm apply`).
    #[test]
    fn plan_gate_names_items_and_hint() {
        let plan = jev_plan();
        match super::plan_gate(&plan, false) {
            super::PlanGate::Ask { consent, .. } => {
                assert!(
                    consent
                        .iter()
                        .any(|l| l.contains("coder") && l.contains("model"))
                );
                assert!(consent.iter().any(|l| l.contains("--yes")));
                assert!(
                    !consent.iter().any(|l| l.contains("plan apply")),
                    "no live verb is called `plan apply`: {consent:?}"
                );
            }
            super::PlanGate::Launch => panic!("must ask without --yes"),
        }
    }

    /// Ported: every blocked seat field is named with its remedy.
    #[test]
    fn plan_gate_blocked_names_every_blocked_seat_field() {
        let mut plan = Plan::new("swarm");
        plan.seats.push(seat_with_model(
            "coder",
            "agy",
            Some(field(
                "agy/some-model",
                Provenance::User,
                FieldStatus::Blocked {
                    remedy: "pick another harness".into(),
                },
            )),
        ));
        plan.seats.push(seat_with_model(
            "reviewer",
            "pi",
            Some(field("x", Provenance::Slot, FieldStatus::Honored)),
        ));
        plan.needs_consent = vec![consent("coder", "model", ConsentReason::Blocked)];
        match super::plan_gate(&plan, true) {
            super::PlanGate::Ask { blocked, .. } => {
                assert!(
                    blocked
                        .iter()
                        .any(|l| l.contains("coder") && l.contains("model"))
                );
                assert!(blocked.iter().any(|l| l.contains("pick another harness")));
            }
            super::PlanGate::Launch => panic!("one blocked field refuses"),
        }
    }
}

#[cfg(test)]
mod plan_patch_spawn_tests {
    fn herm_registry() -> crate::models::ModelRegistry {
        let mut models = std::collections::BTreeMap::new();
        for key in ["a/m", "b/m", "gm9zprobe"] {
            models.insert(
                key.to_string(),
                crate::models::ModelEntry {
                    caps: vec![],
                    fallback: None,
                    ..Default::default()
                },
            );
        }
        crate::models::ModelRegistry {
            models,
            slots: Default::default(),
            user_keys: Default::default(),
            defaults: None,
        }
    }

    fn jev_item() -> crate::swarm_plan::ConsentItem {
        crate::swarm_plan::ConsentItem {
            seat: "coder".to_string(),
            field: "model".to_string(),
            reason: crate::swarm_plan::ConsentReason::Jev,
        }
    }

    fn blocked_item() -> crate::swarm_plan::ConsentItem {
        crate::swarm_plan::ConsentItem {
            seat: "coder".to_string(),
            field: "model".to_string(),
            reason: crate::swarm_plan::ConsentReason::Blocked,
        }
    }

    fn drafting() -> toron_core::kernel::MachineState<
        crate::elm::plan_statechart::PlanState,
        crate::elm::plan_statechart::PlanContext,
    > {
        toron_core::kernel::MachineState::at(
            crate::elm::plan_statechart::PlanState::Drafting,
            crate::elm::plan_statechart::PlanContext {
                yes: false,
                needs_consent: vec![],
                jev_degraded: false,
            },
        )
    }

    /// The real chart walks Resolved -> Patch -> Drafting -> Resolve -> Confirmed.
    #[test]
    fn plan_patch_machine_path_reaches_confirmed() {
        let machine = crate::elm::plan_statechart::build_plan_machine();
        let out = machine.step_state(
            &drafting(),
            &crate::elm::plan_statechart::PlanEvent::Resolve {
                needs_consent: vec![jev_item()],
                jev: crate::elm::plan_statechart::JevOutcome::Ok,
            },
        );
        assert_eq!(
            out.configuration.primary(),
            Some(&crate::elm::plan_statechart::PlanState::AwaitingConsent)
        );
        let awaiting = toron_core::kernel::MachineState::at(
            crate::elm::plan_statechart::PlanState::AwaitingConsent,
            crate::elm::plan_statechart::PlanContext {
                yes: false,
                needs_consent: vec![jev_item()],
                jev_degraded: false,
            },
        );
        let out = machine.step_state(
            &awaiting,
            &crate::elm::plan_statechart::PlanEvent::Patch {
                fields: vec!["model".to_string()],
            },
        );
        assert_eq!(
            out.configuration.primary(),
            Some(&crate::elm::plan_statechart::PlanState::Drafting)
        );
        let out = machine.step_state(
            &drafting(),
            &crate::elm::plan_statechart::PlanEvent::Resolve {
                needs_consent: vec![],
                jev: crate::elm::plan_statechart::JevOutcome::Ok,
            },
        );
        assert_eq!(
            out.configuration.primary(),
            Some(&crate::elm::plan_statechart::PlanState::Confirmed)
        );
    }

    /// ...and a still-blocked second Resolve stays in AwaitingConsent.
    #[test]
    fn plan_patch_machine_path_stays_awaiting() {
        let machine = crate::elm::plan_statechart::build_plan_machine();
        let out = machine.step_state(
            &drafting(),
            &crate::elm::plan_statechart::PlanEvent::Resolve {
                needs_consent: vec![jev_item()],
                jev: crate::elm::plan_statechart::JevOutcome::Ok,
            },
        );
        assert_eq!(
            out.configuration.primary(),
            Some(&crate::elm::plan_statechart::PlanState::AwaitingConsent)
        );
        let awaiting = toron_core::kernel::MachineState::at(
            crate::elm::plan_statechart::PlanState::AwaitingConsent,
            crate::elm::plan_statechart::PlanContext {
                yes: false,
                needs_consent: vec![jev_item()],
                jev_degraded: false,
            },
        );
        let out = machine.step_state(
            &awaiting,
            &crate::elm::plan_statechart::PlanEvent::Patch {
                fields: vec!["model".to_string()],
            },
        );
        assert_eq!(
            out.configuration.primary(),
            Some(&crate::elm::plan_statechart::PlanState::Drafting)
        );
        let gated = toron_core::kernel::MachineState::at(
            crate::elm::plan_statechart::PlanState::Drafting,
            crate::elm::plan_statechart::PlanContext {
                yes: true,
                needs_consent: vec![],
                jev_degraded: false,
            },
        );
        let out = machine.step_state(
            &gated,
            &crate::elm::plan_statechart::PlanEvent::Resolve {
                needs_consent: vec![blocked_item()],
                jev: crate::elm::plan_statechart::JevOutcome::Ok,
            },
        );
        assert_eq!(
            out.configuration.primary(),
            Some(&crate::elm::plan_statechart::PlanState::AwaitingConsent),
            "blocked stays blocked even with --yes"
        );
    }

    /// A patched plan through the gate launches when nothing asks: the
    /// codex base is blocked (codex carries no model argv), the pi-patched
    /// plan built from the same overrides launches.
    #[test]
    fn plan_patch_gated_after_apply() {
        let _g = crate::config::lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cfg_home = dir.path().join("config");
        std::fs::create_dir_all(cfg_home.join("flywheel")).expect("config dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg_home) };
        let reg = herm_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let items = super::spawn_items_from_plan(vec![("codex".to_string(), 1)], None);
        let base = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "a/m",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        assert!(
            matches!(super::plan_gate(&base, false), super::PlanGate::Ask { .. }),
            "codex base is blocked"
        );
        let patches = vec![crate::swarm_plan::parse_patch("codex.harness=pi").expect("parses")];
        let overrides = super::patch_role_overrides(&patches);
        let patched = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "a/m",
                bare_provider: "",
                overrides: &overrides,
            },
        )
        .expect("patched plan builds");
        assert!(matches!(
            super::plan_gate(&patched, false),
            super::PlanGate::Launch
        ));
    }

    fn plan_probe_prefs(rows: &[(&str, &str, Option<&str>)]) -> crate::preferences::PreferenceSet {
        let mut prefs = crate::preferences::PreferenceSet::new();
        for (key, value, project) in rows {
            let scope = match project {
                Some(p) => crate::preferences::Scope::Project(p.to_string()),
                None => crate::preferences::Scope::Always,
            };
            prefs.set(
                key.parse().expect("pref key parses"),
                value.to_string(),
                scope,
            );
        }
        prefs
    }

    /// Unknown seats fail at the coverage gate naming the valid roles: the
    /// plan is built from the same overrides the gate checks.
    #[test]
    fn plan_patch_unknown_seat_names_valid_roles() {
        let reg = herm_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let items = super::spawn_items_from_plan(
            vec![("pi".to_string(), 1), ("opencode".to_string(), 1)],
            None,
        );
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let err = crate::swarm_plan::validate_patch(
            &plan,
            &crate::swarm_plan::parse_patch("ghost.harness=pi").expect("parses"),
        )
        .expect_err("unknown seat fails");
        assert!(
            err.contains("pi") && err.contains("opencode"),
            "names valid seats: {err}"
        );
    }

    /// A harness patch re-filters the model through the real resolvers and
    /// clears that consent entry: the codex base is blocked, patched to pi
    /// the same user ask is honored and the gate launches.
    #[test]
    fn plan_patch_harness_refilters_model_and_clears_consent() {
        let reg = herm_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let items = super::spawn_items_from_plan(vec![("codex".to_string(), 1)], None);
        let base = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "a/m",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let bm = base.seats[0].model.as_ref().expect("model field");
        assert_eq!(bm.value, "a/m", "re-filter never swaps the value");
        assert_eq!(
            bm.from,
            crate::swarm_plan::Provenance::User,
            "user-sourced stays user"
        );
        assert!(
            matches!(bm.status, crate::swarm_plan::FieldStatus::Blocked { .. }),
            "blocked on codex: {bm:?}"
        );
        let patches = vec![crate::swarm_plan::parse_patch("codex.harness=pi").expect("parses")];
        let overrides = super::patch_role_overrides(&patches);
        let out = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "a/m",
                bare_provider: "",
                overrides: &overrides,
            },
        )
        .expect("patched plan builds");
        assert_eq!(out.seats[0].harness, "pi");
        let m = out.seats[0].model.as_ref().expect("model field");
        assert_eq!(m.value, "a/m", "re-filter never swaps the value");
        assert_eq!(
            m.from,
            crate::swarm_plan::Provenance::User,
            "user-sourced stays user"
        );
        assert!(
            matches!(m.status, crate::swarm_plan::FieldStatus::Honored),
            "re-filtered on pi: {m:?}"
        );
        assert!(
            out.needs_consent.is_empty(),
            "that consent entry is gone: {:?}",
            out.needs_consent
        );
    }

    /// A model patch beats the standing preference and is recorded as the
    /// user's own ask: the base plan resolves from preference, the patched
    /// plan is from user with recomputed unregistered consent.
    #[test]
    fn plan_patch_model_beats_preference_as_user() {
        let reg = herm_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = plan_probe_prefs(&[("pi.model", "a/m", None)]);
        let items = super::spawn_items_from_plan(vec![("pi".to_string(), 1)], None);
        let base = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let b = base.seats[0].model.as_ref().expect("model field");
        assert_eq!(b.from, crate::swarm_plan::Provenance::Preference);
        assert_eq!(b.value, "a/m");
        let patches = vec![crate::swarm_plan::parse_patch("pi.model=z").expect("parses")];
        let overrides = super::patch_role_overrides(&patches);
        let out = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &overrides,
            },
        )
        .expect("patched plan builds");
        let m = out.seats[0].model.as_ref().expect("model field");
        assert_eq!(m.value, "z");
        assert_eq!(m.from, crate::swarm_plan::Provenance::User);
        assert_eq!(
            out.needs_consent.len(),
            1,
            "consent recomputed: {:?}",
            out.needs_consent
        );
        assert!(matches!(
            out.needs_consent[0].reason,
            crate::swarm_plan::ConsentReason::Unregistered
        ));
    }

    /// An invalid-for-harness model stays user-sourced and turns blocked:
    /// patching pi to codex keeps the ask, names codex in the remedy, and
    /// records blocked consent.
    #[test]
    fn plan_patch_invalid_stays_user_and_blocks() {
        let reg = herm_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let items = super::spawn_items_from_plan(vec![("pi".to_string(), 1)], None);
        let patches = vec![crate::swarm_plan::parse_patch("pi.harness=codex").expect("parses")];
        let overrides = super::patch_role_overrides(&patches);
        let out = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "a/m",
                bare_provider: "",
                overrides: &overrides,
            },
        )
        .expect("patched plan builds");
        assert_eq!(out.seats[0].harness, "codex");
        let m = out.seats[0].model.as_ref().expect("model field");
        assert_eq!(m.value, "a/m", "never silently swapped");
        assert_eq!(m.from, crate::swarm_plan::Provenance::User);
        match &m.status {
            crate::swarm_plan::FieldStatus::Blocked { remedy } => {
                assert!(
                    remedy.contains("codex"),
                    "remedy names the harness: {remedy}"
                );
            }
            other => panic!("expected blocked, got {other:?}"),
        }
        assert_eq!(out.needs_consent.len(), 1);
        assert!(matches!(
            out.needs_consent[0].reason,
            crate::swarm_plan::ConsentReason::Blocked
        ));
    }

    /// Other seats (and their consent) are untouched by a patch on the real
    /// path: the unpatched role keeps its value, provenance, and consent.
    #[test]
    fn plan_patch_leaves_other_seats_untouched() {
        let reg = herm_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let items = super::spawn_items_from_plan(
            vec![("pi".to_string(), 1), ("opencode".to_string(), 1)],
            None,
        );
        let base = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "qz-9z",
                bare_provider: "",
                overrides: &std::collections::BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let patches = vec![crate::swarm_plan::parse_patch("pi.model=z").expect("parses")];
        let overrides = super::patch_role_overrides(&patches);
        let out = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "qz-9z",
                bare_provider: "",
                overrides: &overrides,
            },
        )
        .expect("patched plan builds");
        let m = out.seats[0].model.as_ref().expect("model field");
        assert_eq!(m.value, "z");
        assert_eq!(out.seats[1].harness, base.seats[1].harness);
        assert_eq!(out.seats[1].role, base.seats[1].role);
        let m2 = out.seats[1].model.as_ref().expect("opencode model");
        let b2 = base.seats[1].model.as_ref().expect("opencode model before");
        assert_eq!(m2.value, b2.value);
        assert_eq!(m2.from, b2.from);
        assert!(
            out.needs_consent.iter().any(|i| i.seat == "opencode"
                && matches!(i.reason, crate::swarm_plan::ConsentReason::Unregistered)),
            "opencode consent intact: {:?}",
            out.needs_consent
        );
    }

    /// Two patches apply in order through one plan build: the harness
    /// sticks and the later model wins, both from the user.
    #[test]
    fn plan_patch_two_patches_apply_in_order() {
        let reg = herm_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let items = super::spawn_items_from_plan(vec![("codex".to_string(), 1)], None);
        let patches = vec![
            crate::swarm_plan::parse_patch("codex.harness=pi").expect("parses"),
            crate::swarm_plan::parse_patch("codex.model=z").expect("parses"),
        ];
        let overrides = super::patch_role_overrides(&patches);
        let out = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "a/m",
                bare_provider: "",
                overrides: &overrides,
            },
        )
        .expect("patched plan builds");
        let m = out.seats[0].model.as_ref().expect("model field");
        assert_eq!(out.seats[0].harness, "pi", "first patch stuck");
        assert_eq!(m.value, "z", "second patch wins");
        assert_eq!(m.from, crate::swarm_plan::Provenance::User);
    }

    /// A role patch re-resolves EVERY seat of that role, not just the
    /// first: two pi seats both carry the patched model from the user.
    #[test]
    fn plan_patch_role_patches_every_seat() {
        let reg = herm_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let items = super::spawn_items_from_plan(
            vec![
                ("pi".to_string(), 1),
                ("pi".to_string(), 1),
                ("opencode".to_string(), 1),
            ],
            None,
        );
        let patches = vec![crate::swarm_plan::parse_patch("pi.model=b/m").expect("parses")];
        let overrides = super::patch_role_overrides(&patches);
        let out = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &overrides,
            },
        )
        .expect("patched plan builds");
        let mut patched = 0;
        for s in out.seats.iter().filter(|s| s.role == "pi") {
            let m = s.model.as_ref().expect("model field");
            assert_eq!(m.value, "b/m", "every pi seat re-resolves");
            assert_eq!(m.from, crate::swarm_plan::Provenance::User);
            patched += 1;
        }
        assert_eq!(patched, 2, "both pi seats patched, not just the first");
        let r = out
            .seats
            .iter()
            .find(|s| s.role == "opencode")
            .expect("opencode seat");
        // bd-iu00a: a bare open seat now carries harness-default by default.
        // The patch must not leak into it as from:user — that is the real
        // 'untouched' contract.
        assert_eq!(
            r.model.as_ref().expect("model field").value,
            crate::models::HARNESS_DEFAULT,
            "other roles unchanged by the patch: {:?}",
            r.model
        );
        assert_eq!(
            r.model.as_ref().expect("model field").from,
            crate::swarm_plan::Provenance::HarnessDefault
        );
    }

    /// Rework defect 1: a model patch must reach the launch argv/env through
    /// the real builders, not just the gated plan. pi rides argv, opencode
    /// rides the env pin; the plan says from:user + honored for both.
    #[test]
    fn plan_patch_launch_argv_matches_plan() {
        let _g = crate::config::lock_env();
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cfg_home = dir.path().join("config");
        std::fs::create_dir_all(cfg_home.join("flywheel")).expect("config dir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg_home) };
        let reg = herm_registry();
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let items = super::spawn_items_from_plan(
            vec![
                ("pi".to_string(), 1),
                ("opencode".to_string(), 1),
                ("grok".to_string(), 1),
            ],
            None,
        );
        let pi_item = items.iter().find(|i| i.short == "pi").expect("pi item");
        let oc_item = items
            .iter()
            .find(|i| i.short == "opencode")
            .expect("opencode item");
        let gk_item = items.iter().find(|i| i.short == "grok").expect("grok item");
        let patches = vec![
            crate::swarm_plan::parse_patch("pi.model=b/m").expect("parses"),
            crate::swarm_plan::parse_patch("opencode.model=a/m").expect("parses"),
            crate::swarm_plan::parse_patch("grok.model=gm9zprobe").expect("parses"),
            crate::swarm_plan::parse_patch("grok.mode=read-only").expect("parses"),
            crate::swarm_plan::parse_patch("pi.mode=turbo").expect("parses"),
        ];
        let overrides = super::patch_role_overrides(&patches);
        let plan = super::build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "probe",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &overrides,
            },
        )
        .expect("plan builds");
        // grok uses a bare id: no provider to strip on either registry, so the
        // plan and the launch agree byte-for-byte.
        for (role, value) in [("pi", "b/m"), ("opencode", "a/m"), ("grok", "gm9zprobe")] {
            let seat = plan.seats.iter().find(|s| s.role == role).expect("seat");
            let m = seat.model.as_ref().expect("model field");
            assert_eq!(m.value, value, "patched value in plan");
            assert_eq!(m.from, crate::swarm_plan::Provenance::User);
            assert!(
                matches!(m.status, crate::swarm_plan::FieldStatus::Honored),
                "patched model honored, got {:?} for {role}",
                m.status
            );
        }
        // grok mode: read-only is honored and rides argv.
        let gk = plan
            .seats
            .iter()
            .find(|s| s.role == "grok")
            .expect("grok seat");
        let gk_mode = gk.mode.as_ref().expect("grok mode field");
        assert_eq!(gk_mode.value, "read-only");
        assert_eq!(gk_mode.from, crate::swarm_plan::Provenance::User);
        assert!(
            matches!(gk_mode.status, crate::swarm_plan::FieldStatus::Honored),
            "grok read-only mode honored, got {:?}",
            gk_mode.status
        );
        // pi mode: an undeployable mode is not honored and rides nothing.
        let pi = plan.seats.iter().find(|s| s.role == "pi").expect("pi seat");
        let pi_mode = pi.mode.as_ref().expect("pi mode field");
        assert_eq!(pi_mode.value, "turbo");
        assert!(
            !matches!(pi_mode.status, crate::swarm_plan::FieldStatus::Honored),
            "pi turbo mode must not be honored, got {:?}",
            pi_mode.status
        );
        // pi: the patched value rides argv through the real builder.
        let ask_pi = super::prefer_bare_inputs(&prefs, pi_item, "probe", "", "");
        let (model_pi, provider_pi, effort_pi) =
            super::patched_bare_launch(&overrides, "pi", ask_pi);
        assert_eq!(model_pi.as_ask(), "b/m");
        let (mut args, pi_pin) =
            crate::bare_model_launch("pi", &model_pi, &provider_pi, effort_pi.as_deref())
                .expect("pi launches");
        assert!(
            args.iter().any(|a| a == "b/m"),
            "patched model reaches pi argv: {args:?}"
        );
        assert_eq!(pi_pin, None, "pi rides argv, no env pin");
        let pi_mode_argv = super::patched_mode_argv(&overrides, "pi", "pi");
        assert!(
            pi_mode_argv.is_empty(),
            "undeployable pi mode rides nothing: {pi_mode_argv:?}"
        );
        args.extend(pi_mode_argv);
        assert!(
            !args.iter().any(|a| a == "--permission-mode"),
            "no mode flag reaches pi argv: {args:?}"
        );
        // opencode: the patched value rides the env pin, not argv.
        let ask_oc = super::prefer_bare_inputs(&prefs, oc_item, "probe", "", "");
        let (model_oc, provider_oc, _) = super::patched_bare_launch(&overrides, "opencode", ask_oc);
        assert_eq!(model_oc.as_ask(), "a/m");
        let (oc_args, oc_pin) = crate::bare_model_launch("opencode", &model_oc, &provider_oc, None)
            .expect("opencode launches");
        assert!(
            oc_args.is_empty(),
            "opencode takes no model argv: {oc_args:?}"
        );
        assert_eq!(
            oc_pin.as_deref(),
            Some("a/m"),
            "patched model reaches opencode env pin"
        );
        // grok: the patched model rides argv and the read-only mode flag joins it.
        let ask_gk = super::prefer_bare_inputs(&prefs, gk_item, "probe", "", "");
        let (model_gk, provider_gk, effort_gk) =
            super::patched_bare_launch(&overrides, "grok", ask_gk);
        assert_eq!(model_gk.as_ask(), "gm9zprobe");
        let (mut gk_args, gk_pin) =
            crate::bare_model_launch("grok", &model_gk, &provider_gk, effort_gk.as_deref())
                .expect("grok launches");
        assert!(
            gk_args.iter().any(|a| a == "gm9zprobe"),
            "patched model reaches grok argv: {gk_args:?}"
        );
        assert_eq!(gk_pin, None, "grok rides argv, no env pin");
        let gk_mode_argv = super::patched_mode_argv(&overrides, "grok", "grok");
        assert_eq!(
            gk_mode_argv,
            vec!["--permission-mode".to_string(), "plan".to_string()],
            "grok read-only mode argv"
        );
        gk_args.extend(gk_mode_argv);
        assert!(
            gk_args.iter().any(|a| a == "--permission-mode"),
            "patched mode reaches grok argv: {gk_args:?}"
        );
    }
}

#[cfg(test)]
mod resolver_property_tests {
    use crate::swarm_plan::{FieldStatus, Provenance};
    use std::collections::BTreeMap;

    const HARNESSES: [&str; 8] = [
        "opencode",
        "pi",
        "grok",
        "codex",
        "claude",
        "fx",
        "antigravity",
        "agy",
    ];

    fn herm_registry(with_slot: bool) -> crate::models::ModelRegistry {
        let mut models = BTreeMap::new();
        for key in ["a/m", "b/m"] {
            models.insert(
                key.to_string(),
                crate::models::ModelEntry {
                    caps: vec![],
                    fallback: None,
                    ..Default::default()
                },
            );
        }
        let mut slots = BTreeMap::new();
        if with_slot {
            slots.insert(
                "standard".to_string(),
                crate::models::SlotSpec {
                    model: "s/m".to_string(),
                    ..Default::default()
                },
            );
        }
        crate::models::ModelRegistry {
            models,
            slots,
            user_keys: Default::default(),
            defaults: None,
        }
    }

    fn test_prefs(pairs: &[(&str, &str)]) -> crate::preferences::PreferenceSet {
        let mut prefs = crate::preferences::PreferenceSet::new();
        for (key, value) in pairs {
            prefs.set(
                key.parse().expect("pref key parses"),
                value.to_string(),
                crate::preferences::Scope::Always,
            );
        }
        prefs
    }

    fn bare_item(kind: &str) -> crate::SpawnItem {
        crate::SpawnItem {
            short: kind.to_string(),
            count: 1,
            kind: Some(kind.to_string()),
            profile: None,
        }
    }

    /// V4: every bare harness carries the planned model iff its status is honored.
    #[test]
    fn resolver_v4_model_bare_matrix() {
        for h in HARNESSES {
            let reg = herm_registry(false);
            let cfg = crate::config::Config::default();
            let catalog = crate::profile::ProfileCatalog::default();
            let prefs = crate::preferences::PreferenceSet::new();
            let items = vec![bare_item(h)];
            let plan = super::build_dry_run_plan(
                &cfg,
                &catalog,
                &reg,
                &prefs,
                "probe",
                crate::cmd::spawn::PlanAsk {
                    items: &items,
                    bare_model: "totally-unknown-9z",
                    bare_provider: "",
                    overrides: &std::collections::BTreeMap::new(),
                },
            )
            .expect("plan builds");
            let f = plan.seats[0].model.as_ref().expect("model field");
            assert_eq!(f.from, Provenance::User, "user ask keeps User on {h}");
            let ask =
                super::prefer_bare_inputs(&prefs, &items[0], "probe", "totally-unknown-9z", "");
            let kind = crate::prefer_kind(&cfg, &items[0], &catalog, &reg, &prefs, "probe")
                .expect("kind resolves");
            assert_eq!(kind, h, "explicit kind wins on {h}");
            assert_eq!(
                kind, plan.seats[0].harness,
                "plan and launch agree on harness {h}"
            );
            let (m, _) = ask.model.clone().expect("user ask present");
            assert_eq!(
                m.as_ask(),
                f.value,
                "one resolution feeds plan and launch on {h}"
            );
            let (eff_model, eff_provider) = ask
                .model
                .map(|(m, _)| (m, ask.provider))
                .unwrap_or_else(|| (crate::models::ModelChoice::parse(""), String::new()));
            let (args, env) = crate::bare_model_launch(&kind, &eff_model, &eff_provider, None)
                .expect("launch builds");
            let honoured = matches!(f.status, FieldStatus::Honored);
            let carried =
                args.iter().any(|a| a == &f.value) || env.as_deref() == Some(f.value.as_str());
            assert_eq!(
                honoured, carried,
                "V4 no false green for model on {h}: {f:?} vs ({args:?}, {env:?})"
            );
        }
    }

    /// V4: every bare harness carries the preferred effort iff its status is honored.
    #[test]
    fn resolver_v4_effort_bare_matrix() {
        for h in HARNESSES {
            let reg = herm_registry(false);
            let cfg = crate::config::Config::default();
            let catalog = crate::profile::ProfileCatalog::default();
            let key = format!("{h}.effort");
            let prefs = test_prefs(&[(key.as_str(), "slow")]);
            let items = vec![bare_item(h)];
            let plan = super::build_dry_run_plan(
                &cfg,
                &catalog,
                &reg,
                &prefs,
                "probe",
                crate::cmd::spawn::PlanAsk {
                    items: &items,
                    bare_model: "a/m",
                    bare_provider: "",
                    overrides: &std::collections::BTreeMap::new(),
                },
            )
            .expect("plan builds");
            let f = plan.seats[0].effort.as_ref().expect("effort field");
            assert_eq!(
                f.from,
                Provenance::Preference,
                "preference fills effort on {h}"
            );
            assert_eq!(f.value, "slow", "preference value flows on {h}");
            let ask = super::prefer_bare_inputs(&prefs, &items[0], "probe", "a/m", "");
            let kind = crate::prefer_kind(&cfg, &items[0], &catalog, &reg, &prefs, "probe")
                .expect("kind resolves");
            let (eff_model, eff_provider) = ask
                .model
                .map(|(m, _)| (m, ask.provider))
                .unwrap_or_else(|| (crate::models::ModelChoice::parse(""), String::new()));
            let (args, _) = crate::bare_model_launch(
                &kind,
                &eff_model,
                &eff_provider,
                ask.effort.as_ref().map(|(e, _)| e.as_str()),
            )
            .expect("launch builds");
            let honoured = matches!(f.status, FieldStatus::Honored);
            let carried = args.iter().any(|a| a == "slow");
            assert_eq!(
                honoured, carried,
                "V4 no false green for effort on {h}: {f:?} vs {args:?}"
            );
        }
    }

    /// V4: the adapter reports honored for a mode iff its argv carries it.
    #[test]
    fn resolver_v4_mode_table() {
        for h in HARNESSES {
            for mode in ["read-only", "workspace-write"] {
                let (args, delivery) = crate::headless::mode_launch_args(h, mode);
                let f =
                    crate::swarm_plan::mode_field(h, Some((mode.to_string(), Provenance::User)))
                        .expect("mode field");
                let honoured = matches!(f.status, FieldStatus::Honored);
                let carried =
                    !args.is_empty() && matches!(delivery, crate::headless::ModeDelivery::Honored);
                assert_eq!(
                    honoured, carried,
                    "V4 mode {h}/{mode}: {f:?} vs ({args:?}, {delivery:?})"
                );
            }
        }
        assert_eq!(
            crate::headless::mode_launch_args("grok", "read-only").0,
            vec!["--permission-mode".to_string(), "plan".to_string()]
        );
        assert_eq!(
            crate::headless::mode_launch_args("pi", "read-only").0,
            vec!["--tools".to_string(), "read,grep,find,ls".to_string()]
        );
    }

    /// V4: the adapter reports honored for a phase iff its argv carries a native mechanic.
    #[test]
    fn resolver_v4_phase_table() {
        for h in HARNESSES {
            for phase in ["implement", "plan", "review"] {
                let (args, degraded) = crate::headless::phase_launch_args(h, phase);
                let f =
                    crate::swarm_plan::phase_field(h, Some((phase.to_string(), Provenance::User)))
                        .expect("phase field");
                let honoured = matches!(f.status, FieldStatus::Honored);
                assert_eq!(
                    honoured,
                    !args.is_empty() && !degraded,
                    "V4 phase {h}/{phase}: {f:?} vs ({args:?}, {degraded})"
                );
            }
        }
        assert_eq!(
            crate::headless::phase_launch_args("opencode", "implement").0,
            vec!["--agent".to_string(), "build".to_string()]
        );
        assert_eq!(
            crate::headless::phase_launch_args("antigravity", "plan").0,
            vec!["--mode".to_string(), "plan".to_string()]
        );
    }

    /// V7: user beats preference beats profile beats slot. Stage and Jev have
    /// no representation in the spawn path (no inputs carry them), so there
    /// is nothing below user/preference that could demote them — see REPORT.
    #[test]
    fn resolver_v7_precedence_table() {
        struct V7<'a> {
            cfg: &'a crate::config::Config,
            catalog: &'a crate::profile::ProfileCatalog,
            reg: &'a crate::models::ModelRegistry,
        }

        impl V7<'_> {
            fn check(
                &self,
                prefs: &crate::preferences::PreferenceSet,
                items: &[crate::SpawnItem],
                user: &str,
                expect: &str,
                expect_from: Provenance,
                case: &str,
            ) {
                let plan = super::build_dry_run_plan(
                    self.cfg,
                    self.catalog,
                    self.reg,
                    prefs,
                    "probe",
                    crate::cmd::spawn::PlanAsk {
                        items,
                        bare_model: user,
                        bare_provider: "",
                        overrides: &std::collections::BTreeMap::new(),
                    },
                )
                .expect("plan builds");
                let f = plan.seats[0].model.as_ref().expect("model field");
                assert_eq!(f.value, expect, "V7 value: {case}");
                assert_eq!(f.from, expect_from, "V7 provenance: {case}");
            }
        }
        let cfg = crate::config::Config::default();
        let mut catalog = crate::profile::ProfileCatalog::default();
        catalog.profiles.insert(
            "coder".to_string(),
            crate::profile::Profile {
                harness: "pi".to_string(),
                model: "b/m".to_string(),
                ..Default::default()
            },
        );
        let reg = herm_registry(true);
        let v7 = V7 {
            cfg: &cfg,
            catalog: &catalog,
            reg: &reg,
        };
        let coder = || crate::SpawnItem {
            short: "coder".to_string(),
            count: 1,
            kind: None,
            profile: Some("coder".to_string()),
        };
        v7.check(
            &test_prefs(&[("pi.model", "a/m")]),
            &[bare_item("pi")],
            "b/m",
            "b/m",
            Provenance::User,
            "user beats preference and slot",
        );
        v7.check(
            &test_prefs(&[("pi.model", "a/m")]),
            &[bare_item("pi")],
            "",
            "a/m",
            Provenance::Preference,
            "preference beats slot",
        );
        v7.check(
            &test_prefs(&[]),
            &[bare_item("pi")],
            "",
            crate::models::HARNESS_DEFAULT,
            Provenance::HarnessDefault,
            "bd-iu00a: the IMPLIED slot yields to harness-default; an explicit @slot still wins",
        );
        v7.check(
            &test_prefs(&[("coder.model", "a/m")]),
            &[coder()],
            "",
            "a/m",
            Provenance::Preference,
            "preference beats profile",
        );
        v7.check(
            &test_prefs(&[]),
            &[coder()],
            "",
            "b/m",
            Provenance::Profile,
            "profile wins with no user or preference",
        );
    }
}

#[cfg(test)]
fn model_ask(ask: &str) -> crate::models::ModelChoice {
    crate::models::ModelChoice::parse(ask)
}

#[cfg(test)]
mod harness_default_model_tests {
    use super::{
        build_dry_run_plan, model_ask, parse_role_patches, patch_role_overrides,
        prefer_bare_inputs, spawn_items_from_plan,
    };
    use crate::profile;
    use std::collections::BTreeMap;

    fn empty_registry() -> crate::models::ModelRegistry {
        crate::models::ModelRegistry {
            models: BTreeMap::new(),
            slots: Default::default(),
            user_keys: Default::default(),
            defaults: None,
        }
    }

    /// Slots AND a coupled default ARE configured, so a `harness-default` ask
    /// that fell through to the implied-slot chain would show up in the launch.
    fn slot_registry() -> crate::models::ModelRegistry {
        use crate::models::{ModelEntry, SlotSpec};
        let mut models = BTreeMap::new();
        for id in ["opencode/big-pickle", "pi/slot-standard"] {
            models.insert(id.to_string(), ModelEntry::default());
        }
        let mut slots = BTreeMap::new();
        slots.insert(
            "cheap".to_string(),
            SlotSpec {
                harness: "opencode".to_string(),
                model: "opencode/big-pickle".to_string(),
                ..Default::default()
            },
        );
        slots.insert(
            "standard".to_string(),
            SlotSpec {
                harness: "pi".to_string(),
                model: "pi/slot-standard".to_string(),
                ..Default::default()
            },
        );
        crate::models::ModelRegistry {
            models,
            slots,
            user_keys: Default::default(),
            defaults: None,
        }
    }

    /// bd-iu00a: a bare spawn of an open harness plans harness-default — no
    /// slot, no --model in argv, from: harness-default (not user).
    #[test]
    fn bare_open_harness_plans_harness_default() {
        let cfg = crate::config::Config::default();
        let reg = slot_registry();
        let catalog = profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        for (short, harness) in [("oc", "opencode"), ("pi", "pi")] {
            let items = spawn_items_from_plan(vec![(short.to_string(), 1)], None);
            let plan = build_dry_run_plan(
                &cfg,
                &catalog,
                &reg,
                &prefs,
                "test",
                crate::cmd::spawn::PlanAsk {
                    items: &items,
                    bare_model: "",
                    bare_provider: "",
                    overrides: &BTreeMap::new(),
                },
            )
            .expect("plan builds");
            let f = plan.seats[0].model.as_ref().expect("model field");
            assert_eq!(
                f.value,
                crate::models::HARNESS_DEFAULT,
                "{short}: bare plan"
            );
            assert_eq!(f.from, crate::swarm_plan::Provenance::HarnessDefault);
            let (args, env_pin) = crate::bare_model_launch(harness, &model_ask(&f.value), "", None)
                .expect("bare launch builds");
            assert!(args.is_empty(), "{short}: no --model: {args:?}");
            assert_eq!(env_pin, None, "{short}: no env pin");
        }
    }

    #[test]
    fn harness_default_plan_says_honored_and_the_launch_injects_nothing() {
        let cfg = crate::config::Config::default();
        let reg = slot_registry();
        let catalog = profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        for (short, harness) in [("oc", "opencode"), ("pi", "pi")] {
            let items = spawn_items_from_plan(vec![(short.to_string(), 1)], None);
            let plan = build_dry_run_plan(
                &cfg,
                &catalog,
                &reg,
                &prefs,
                "test",
                crate::cmd::spawn::PlanAsk {
                    items: &items,
                    bare_model: "harness-default",
                    bare_provider: "",
                    overrides: &BTreeMap::new(),
                },
            )
            .expect("plan builds");
            let f = plan.seats[0].model.as_ref().expect("model field");
            assert_eq!(
                f.value, "harness-default",
                "{short}: the plan names the choice"
            );
            assert_eq!(f.from, crate::swarm_plan::Provenance::User);
            assert_eq!(f.status, crate::swarm_plan::FieldStatus::Honored);
            let (args, env_pin) =
                crate::bare_model_launch(harness, &model_ask("harness-default"), "", None)
                    .expect("bare launch builds");
            assert!(
                args.is_empty(),
                "{short}: no model flag may reach the launch: {args:?}"
            );
            assert_eq!(env_pin, None, "{short}: no model env pin may be injected");
        }
    }

    #[test]
    fn harness_default_from_patch_reaches_the_same_place() {
        let cfg = crate::config::Config::default();
        let reg = empty_registry();
        let catalog = profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let items = spawn_items_from_plan(vec![("pi".to_string(), 1)], None);
        let patches =
            parse_role_patches(&["pi.model=harness-default".to_string()]).expect("patch parses");
        let overrides = patch_role_overrides(&patches);
        let plan = build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "test",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &overrides,
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.value, "harness-default");
        assert_eq!(f.from, crate::swarm_plan::Provenance::User);
        assert_eq!(f.status, crate::swarm_plan::FieldStatus::Honored);
        let ask = prefer_bare_inputs(&prefs, &items[0], "test", "", "");
        let (model, provider, effort) = super::patched_bare_launch(&overrides, "pi", ask);
        let (args, env_pin) = crate::bare_model_launch("pi", &model, &provider, effort.as_deref())
            .expect("patched launch builds");
        assert!(args.is_empty(), "patched default injects no argv: {args:?}");
        assert_eq!(env_pin, None, "patched default injects no env pin");
    }

    #[test]
    fn harness_default_profile_injects_nothing() {
        let opencode = crate::profile::Profile {
            harness: "opencode".into(),
            model: "harness-default".into(),
            ..Default::default()
        };
        let launch = crate::profile_launch_plan("opencode", &opencode, None)
            .expect("a harness-default profile launches");
        assert_eq!(
            launch.args,
            vec!["--standalone"],
            "no model/effort argv, only the opencode standalone switch"
        );
        assert_eq!(launch.env_model_pin, None, "no env pin");
        assert_eq!(
            launch.model, "harness-default",
            "the ask is recorded as the sentinel; spawn drops it (no model pin)"
        );

        let mut catalog = profile::ProfileCatalog::default();
        catalog
            .profiles
            .insert("coder".to_string(), opencode.clone());
        let items = spawn_items_from_plan(
            Vec::new(),
            Some(("coder", catalog.profiles.get("coder").unwrap(), 1)),
        );
        let plan = build_dry_run_plan(
            &crate::config::Config::default(),
            &catalog,
            &empty_registry(),
            &crate::preferences::PreferenceSet::new(),
            "test",
            crate::cmd::spawn::PlanAsk {
                items: &items,
                bare_model: "",
                bare_provider: "",
                overrides: &BTreeMap::new(),
            },
        )
        .expect("plan builds");
        let f = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(f.value, "harness-default");
        assert_eq!(f.from, crate::swarm_plan::Provenance::Profile);
        assert_eq!(f.status, crate::swarm_plan::FieldStatus::Honored);
    }
}

#[cfg(test)]
mod add_join_channel_tests {
    /// bd-ll2f2: both add paths join every new pin to the requested channels,
    /// exactly like `spawn --join-channel`.
    #[test]
    fn both_add_paths_join_channels() {
        let src = include_str!("spawn.rs");
        let needle = concat!("if !join_channels", ".is_empty() {");
        assert_eq!(
            src.matches(needle).count(),
            2,
            "hc and rex add must each join the new pins"
        );
    }
}

#[cfg(test)]
mod requested_spawn_flags_tests {
    use super::requested_spawn_flags;
    use crate::SpawnOpts;

    /// bd-gjtcw: the join hint must echo what was asked (`--oc 3`), never a
    /// guessed harness.
    #[test]
    fn echoes_the_requested_harness_counts_and_flags() {
        let mut opts = SpawnOpts::default();
        opts.counts.oc = Some(3);
        assert_eq!(requested_spawn_flags(&opts), "--oc 3");
        opts.kinds = vec![("coder".to_string(), 2)];
        assert_eq!(requested_spawn_flags(&opts), "--oc 3 --kind coder=2");
        opts.counts.oc = None;
        assert_eq!(requested_spawn_flags(&opts), "--kind coder=2");
        assert_eq!(requested_spawn_flags(&SpawnOpts::default()), "");
    }
}

#[cfg(test)]
mod dispatcher_workspace_tests {
    use super::*;

    fn ws(workspace_id: &str) -> hc::WorkspaceInfo {
        hc::WorkspaceInfo {
            workspace_id: workspace_id.to_string(),
            number: 1,
            label: "flywheel-chiebukuro".into(),
            focused: false,
            pane_count: 0,
            tab_count: 0,
            active_tab_id: String::new(),
            agent_status: toron_core::pane_types::AgentStatus::Unknown,
            cwd: None,
        }
    }

    #[test]
    fn dispatcher_workspace_keys_by_the_session_id() {
        assert_eq!(
            dispatcher_workspace(&ws("session:01a1d1e6"), "flywheel-chiebukuro"),
            "session:01a1d1e6",
            "the live session id is the key"
        );
        assert_eq!(
            dispatcher_workspace(&ws(""), "flywheel-chiebukuro"),
            "flywheel-chiebukuro",
            "the label survives only when the plane answers no id"
        );
    }
}

/// bd-koafr: `--assign pin=bd-a,bd-b` pairs for the spawn/add flags.
///
/// One assignment per pin; the value keeps the bead list verbatim (the boot
/// brief text names them all). Duplicate pins are refused: two boot briefs to
/// one pane would race the same `READY` turn.
pub(crate) fn parse_assign(pairs: &[String]) -> Result<std::collections::BTreeMap<String, String>> {
    let mut out = std::collections::BTreeMap::new();
    for pair in pairs {
        let Some((pin, beads)) = pair.split_once('=') else {
            anyhow::bail!("--assign wants pin=bead[,bead]: {pair}");
        };
        let pin = pin.trim();
        let beads: Vec<&str> = beads
            .split(',')
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .collect();
        if pin.is_empty() || beads.is_empty() {
            anyhow::bail!("--assign wants pin=bead[,bead]: {pair}");
        }
        for bead in &beads {
            if !bead.starts_with("bd-") {
                anyhow::bail!("--assign names a bead id (bd-…): {bead}");
            }
        }
        if out.insert(pin.to_string(), beads.join(",")).is_some() {
            anyhow::bail!("--assign names {pin} twice");
        }
    }
    Ok(out)
}

#[cfg(test)]
mod assign_tests {
    use super::parse_assign;

    #[test]
    fn assign_pairs_parse_one_per_pin_and_keep_the_bead_list() {
        let got = parse_assign(&["SlateHarbor=bd-a,bd-b".into(), "BoldBay=bd-c".into()])
            .expect("valid pairs");
        assert_eq!(
            got.get("SlateHarbor").map(String::as_str),
            Some("bd-a,bd-b")
        );
        assert_eq!(got.get("BoldBay").map(String::as_str), Some("bd-c"));
    }

    #[test]
    fn assign_refuses_malformed_duplicate_or_non_bead_input() {
        for bad in [
            vec!["no-equals".to_string()],
            vec!["=bd-a".to_string()],
            vec!["PinA=".to_string()],
            vec!["PinA=notabead".to_string()],
            vec!["PinA=bd-a".to_string(), "PinA=bd-b".to_string()],
        ] {
            assert!(parse_assign(&bad).is_err(), "must refuse {bad:?}");
        }
    }
}

/// bd-koafr: the `--dry-run --json` document. The assignment is a post-launch
/// action (it launches no seat), so it rides the envelope and the seat plan
/// stays byte-equal with `swarm plan`.
pub(crate) fn dry_run_doc(
    plan: &crate::swarm_plan::Plan,
    assign: &std::collections::BTreeMap<String, String>,
) -> serde_json::Value {
    if assign.is_empty() {
        serde_json::to_value(plan).unwrap_or(serde_json::Value::Null)
    } else {
        serde_json::json!({ "plan": plan, "assign": assign })
    }
}

#[cfg(test)]
mod dry_run_doc_tests {
    use super::dry_run_doc;

    #[test]
    fn the_assignment_rides_the_envelope_not_the_seat_plan() {
        let plan = crate::swarm_plan::Plan::new("swarm");
        let empty = dry_run_doc(&plan, &std::collections::BTreeMap::new());
        assert!(
            empty.get("assign").is_none(),
            "no assignment, plan-only doc"
        );
        assert_eq!(empty, serde_json::to_value(&plan).unwrap());
        let mut assign = std::collections::BTreeMap::new();
        assign.insert("SlateHarbor".to_string(), "bd-a,bd-b".to_string());
        let doc = dry_run_doc(&plan, &assign);
        assert_eq!(doc["assign"]["SlateHarbor"], "bd-a,bd-b");
        assert_eq!(
            doc["plan"],
            serde_json::to_value(&plan).unwrap(),
            "the seat plan is unchanged by an assignment"
        );
    }
}

/// bd-koafr: what `--assign` will brief. One entry per pin, carrying the boot
/// line text and the first bead for the brief's corr. Pure, so the witness
/// runs without mail or a pane.
pub(crate) fn planned_briefs(
    assign: &std::collections::BTreeMap<String, String>,
) -> Vec<(String, String, Option<String>)> {
    assign
        .iter()
        .map(|(pin, beads)| {
            let first = beads.split(',').next().map(str::to_string);
            (pin.clone(), crate::boot_prime_line_for(Some(beads)), first)
        })
        .collect()
}

/// bd-koafr: deliver the planned briefs through the crew-prompt door — the
/// brief id, the operator-typing guard, and the busy deferral are that door's.
pub(crate) fn dispatch_assignments(
    project: &str,
    assign: &std::collections::BTreeMap<String, String>,
    r#as: Option<&str>,
) -> Result<()> {
    if assign.is_empty() {
        return Ok(());
    }
    let cfg = crate::config::Config::load().unwrap_or_default();
    for (pin, text, bead) in planned_briefs(assign) {
        crate::cmd::crew::cmd_crew_prompt(
            &cfg,
            project,
            &pin,
            &text,
            r#as,
            false,
            bead.as_deref(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod planned_briefs_tests {
    use super::planned_briefs;

    /// bd-koafr: exactly one brief per assigned pin, and the text is the
    /// assignment variant of the boot line (names the bead, forbids triage).
    #[test]
    fn one_brief_per_assigned_pin_naming_its_beads() {
        let mut assign = std::collections::BTreeMap::new();
        assign.insert("SlateHarbor".to_string(), "bd-a,bd-b".to_string());
        assign.insert("BoldBay".to_string(), "bd-c".to_string());
        let briefs = planned_briefs(&assign);
        assert_eq!(briefs.len(), 2, "one brief per pin: {briefs:?}");
        let slate = briefs
            .iter()
            .find(|(pin, _, _)| pin == "SlateHarbor")
            .expect("slate brief");
        assert!(slate.1.contains("bd-a,bd-b"), "{}", slate.1);
        assert!(slate.1.contains("Do not read mail"), "{}", slate.1);
        assert_eq!(slate.2.as_deref(), Some("bd-a"), "corr is the first bead");
        assert!(planned_briefs(&std::collections::BTreeMap::new()).is_empty());
    }
}

#[cfg(test)]
mod acceptance1_harness_pair {
    use std::collections::BTreeMap;

    use super::{PlanAsk, build_dry_run_plan, spawn_items_from_plan};

    /// bd-ft30t: the acceptance text names the CLI spelling that exists today,
    /// while keeping the original spelling as history rather than erasing it.
    #[test]
    fn adr_0022_acceptance_text_uses_the_current_kind_spelling() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("docs/decisions/0022-swarm-plan-one-contract-from-intent-to-crew.md");
        let adr = std::fs::read_to_string(path).expect("ADR-0022 text");
        assert!(
            adr.contains("--kind gemini=1"),
            "the current gemini spelling must be in the acceptance"
        );
        assert!(
            adr.contains("--kind fx=1"),
            "the current fx spelling must be in the witness table"
        );
        assert!(
            adr.contains("--harness fx"),
            "the original spelling stays as history"
        );
    }

    fn registry() -> crate::models::ModelRegistry {
        use crate::models::ModelEntry;
        let mut models = BTreeMap::new();
        models.insert("agy/some-model".to_string(), ModelEntry::default());
        crate::models::ModelRegistry {
            models,
            slots: BTreeMap::new(),
            user_keys: Default::default(),
            defaults: None,
        }
    }

    /// ADR-0022 acceptance 1 (bd-6setu.10): one explicit-model ask is honored on
    /// agy, whose launch argv carries it, and BLOCKED on fx, which has no model
    /// flag at all. The plan says which is which; the argv is read from the
    /// launcher, not from the status.
    #[test]
    fn acceptance1_agy_honored_fx_blocked() {
        let cfg = crate::config::Config::default();
        let catalog = crate::profile::ProfileCatalog::default();
        let prefs = crate::preferences::PreferenceSet::new();
        let reg = registry();

        let items = spawn_items_from_plan(vec![("agy".to_string(), 1)], None);
        let plan = build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "test",
            PlanAsk {
                items: &items,
                bare_model: "agy/some-model",
                bare_provider: "",
                overrides: &BTreeMap::new(),
            },
        )
        .expect("agy plan builds");
        let field = plan.seats[0].model.as_ref().expect("model field");
        assert_eq!(
            field.status,
            crate::swarm_plan::FieldStatus::Honored,
            "agy honours an explicit model: {field:?}"
        );
        // A pane seat launches through interactive_model_plan, not the raw
        // headless argv helper. Both resolve to the same argv today; asserting
        // on the launcher keeps this witness on the path an agy seat uses.
        let launch = crate::headless::interactive_model_plan("agy", "agy/some-model", None);
        let args = launch.args();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--model" && w[1] == "agy/some-model"),
            "the interactive launch carries --model agy/some-model: {args:?}"
        );

        let items = spawn_items_from_plan(vec![("fx".to_string(), 1)], None);
        let plan = build_dry_run_plan(
            &cfg,
            &catalog,
            &reg,
            &prefs,
            "test",
            PlanAsk {
                items: &items,
                bare_model: "agy/some-model",
                bare_provider: "",
                overrides: &BTreeMap::new(),
            },
        )
        .expect("fx plan builds");
        let field = plan.seats[0].model.as_ref().expect("model field");
        match &field.status {
            crate::swarm_plan::FieldStatus::Blocked { remedy } => assert!(
                remedy.contains("fx"),
                "the remedy names the harness: {remedy}"
            ),
            other => panic!("fx takes no model flag, so the ask is blocked: {other:?}"),
        }
    }
}

#[cfg(test)]
mod e4gal_harness_row_tests {
    use super::with_recorded_harness;

    /// The registry row must carry the harness the pane was launched with.
    #[test]
    fn a_profileless_spawn_row_is_found_by_harness_of() {
        let _home = crate::config::test_state_home();
        let root = std::env::temp_dir().join(format!("fw-e4gal-{}", std::process::id()));
        let _override = crate::state::set_registry_root_override(root);

        let row = crate::state::SpawnEntry::with_mail_identity(
            "block:probe-pane",
            "AmberProbe",
            "AmberProbe",
        );
        assert!(
            row.harness.is_none(),
            "precondition: a profileless constructor leaves harness unset"
        );
        let row = with_recorded_harness(row, "opencode");
        crate::state::save_spawn_registry("e4gal-probe", &[row]).unwrap();

        assert_eq!(
            crate::pane_read::harness_of("e4gal-probe", "block:probe-pane"),
            "opencode",
            "the operator-typing guard must resolve the harness for this exact target pane"
        );
    }
}

#[cfg(test)]
mod add_model_launch_tests {
    use super::add_model_launch;

    #[test]
    fn add_model_reaches_the_launch_argv_for_a_flagged_harness() {
        let (args, env_pin) = add_model_launch("pi", Some("zai/glm-5.2")).expect("pi launch");
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--model" && w[1] == "zai/glm-5.2"),
            "the launched argv must carry the ask: {args:?}"
        );
        assert_eq!(env_pin, None);
    }

    #[test]
    fn add_model_reaches_the_pane_env_for_opencode() {
        let (args, env_pin) = add_model_launch("opencode", Some("opencode-go/deepseek-v4.1-flash"))
            .expect("opencode launch");
        assert!(
            !args.iter().any(|a| a == "--model"),
            "opencode's root rejects --model: {args:?}"
        );
        assert_eq!(
            env_pin.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash"),
            "the model must ride the pane env where argv cannot carry it"
        );
    }

    #[test]
    fn add_without_a_model_keeps_the_harness_default() {
        let (args, env_pin) = add_model_launch("pi", None).expect("no model");
        assert!(args.is_empty());
        assert_eq!(env_pin, None);
    }

    #[test]
    fn both_add_paths_wire_the_model_into_launch() {
        let src = include_str!("spawn.rs");
        for (name, body) in [
            ("rex", crate::tripwire::fn_body(src, "cmd_add_rex")),
            ("hc", crate::tripwire::fn_body(src, "cmd_add")),
        ] {
            assert!(
                body.contains("add_model_launch("),
                "{name} add must compute the model launch"
            );
            // bd-0jaqn: the model pin rides the SeatSetup, and the pane env
            // is built from the setup — no path pins the model itself.
            assert!(
                body.contains("env_model_pin: env_model_pin.clone()"),
                "{name} add must carry the model pin in its SeatInputs"
            );
            assert!(
                body.contains("setup.env_model_pin.as_deref()"),
                "{name} add must pin an env-delivered model from the setup"
            );
            assert!(
                !body.contains("apply_opencode_model_pin("),
                "{name} add must not pin the model itself; the setup path owns it"
            );
        }
    }
}

#[cfg(test)]
mod prepare_seat_events_tests {
    use super::{SeatEventsEffect, SeatEventsSpec, plan_seat_events, prepare_seat_events};
    use crate::harness_registry::{EventsClient, EventsPlugin};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    struct FakeMint {
        fail: bool,
        calls: std::cell::Cell<usize>,
    }

    impl FakeMint {
        fn ok() -> Self {
            Self {
                fail: false,
                calls: std::cell::Cell::new(0),
            }
        }
        fn failing() -> Self {
            Self {
                fail: true,
                calls: std::cell::Cell::new(0),
            }
        }
    }

    impl crate::events_tokens::TokenCli for FakeMint {
        fn mint(&self, _pin: &str, _project: &str, _ttl: u64) -> Result<String, String> {
            let n = self.calls.get();
            self.calls.set(n + 1);
            if self.fail {
                return Err("mint offline".to_string());
            }
            Ok(format!("secret-token-{n}"))
        }
        fn revoke(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn test_spec(state_dir: &std::path::Path, pin: &str, client: EventsClient) -> SeatEventsSpec {
        SeatEventsSpec {
            project: "proj".to_string(),
            pin: pin.to_string(),
            harness_session: None,
            client,
            state_dir: state_dir.to_path_buf(),
            data_home: PathBuf::from("/data"),
            toron_mcp_url: "http://127.0.0.1:18080/mcp".to_string(),
            opencode_plugin_package: "/data/mcp-events/opencode".to_string(),
            pi_operator_settings: Some(Ok(serde_json::json!({
                "model": "seat-model",
                "packages": ["npm:@sanity-labs/pi-mcp-events"],
            }))),
            delivery_log: None,
        }
    }

    /// Test-only setup mirroring what `flywheel spawn` derives (bd-0jaqn):
    /// gather the edge from the test env, honor the live-proof flag, derive.
    /// The spec under test comes from `setup.spec()`, never a parallel build.
    fn test_setup(
        state: &std::path::Path,
        kind: &str,
        project: &str,
        pin: &str,
        session: Option<&str>,
    ) -> crate::seat_setup::SeatSetup {
        let mut edge = crate::seat_setup::gather_edge(kind, state);
        if let Some(dir) = std::env::var("FLYWHEEL_TEST_DELIVERY_LOG_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
        {
            edge.delivery_log = Some(PathBuf::from(dir).join(format!(
                "{}-{}.jsonl",
                super::sanitize_seat_segment(project),
                super::sanitize_seat_segment(pin),
            )));
        }
        crate::seat_setup::derive(&crate::seat_setup::SeatInputs {
            project_slug: project.to_string(),
            pin: pin.to_string(),
            harness: kind.to_string(),
            mode: crate::seat_setup::SeatMode::Spawn,
            harness_session: session.map(str::to_string),
            env_model_pin: None,
            mail_identity: Some(pin.to_string()),
            plan_args: vec![],
            has_peer_prime: true,
            workspace: None,
            edge,
        })
        .expect("test setup derives")
    }

    /// Drive `prepare_seat_events` from a derived setup, the way every launch
    /// path does. Returns the clock the interpreter saw (unused by asserts).
    fn prepare_from_setup<C: crate::events_tokens::TokenCli>(
        cli: &C,
        setup: &crate::seat_setup::SeatSetup,
        pane_env: &mut BTreeMap<String, String>,
    ) {
        let now_us = chrono::Utc::now().timestamp_micros();
        super::prepare_seat_events(cli, &setup.spec(), now_us, pane_env);
    }

    /// bd-0jaqn addendum (RED without the HOME guard): with HOME unset,
    /// events preparation refuses to build seat paths and leaves the pane on
    /// the doorbell fallback — the pre-747e91ff fail-closed edge. No token
    /// is minted, no events env lands, and the seat still spawns (callers
    /// proceed after prepare either way).
    #[test]
    fn home_unset_skips_events_with_doorbell_fallback() {
        let _g = crate::config::lock_env();
        let state = crate::config::state_dir();
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::remove_var("HOME") };
        let setup = test_setup(&state, "opencode", "proj", "HomePin", Some("ses-home-1"));
        let cli = FakeMint::ok();
        let mut pane_env = BTreeMap::new();
        prepare_from_setup(&cli, &setup, &mut pane_env);
        assert_eq!(cli.calls.get(), 0, "no token is minted without HOME");
        assert!(
            !pane_env.keys().any(|k| k == "OPENCODE_CONFIG_CONTENT"
                || k == "MCP_EVENTS_CONFIG"
                || k == "PI_MCP_EVENTS_CONFIG"
                || k.starts_with("MCP_EVENTS_")
                || k == "FLYWHEEL_MCP_PIN"),
            "no events env rides the pane env without HOME: {pane_env:?}"
        );
        assert!(
            !crate::events_tokens::token_path(&state, "proj", "HomePin").is_file(),
            "no token file is minted without HOME"
        );
        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    #[test]
    fn delivery_log_flag_is_set_only_for_the_live_seat() {
        let fleet = test_spec(
            &PathBuf::from("/state"),
            "FleetPin",
            EventsClient::Plugin(EventsPlugin::OpencodeInline),
        );
        let has_flag = |spec: &SeatEventsSpec| {
            plan_seat_events(spec).iter().any(|effect| {
                matches!(
                    effect,
                    SeatEventsEffect::SetEnv {
                        key: "MCP_EVENTS_DELIVERY_LOG",
                        ..
                    }
                )
            })
        };
        assert!(!has_flag(&fleet), "a fleet seat never opts into the log");

        let mut live = fleet.clone();
        live.delivery_log = Some(PathBuf::from("/logs/proj-FleetPin.jsonl"));
        assert!(has_flag(&live), "the live proof seat opts in");
    }

    /// brief AmberGorge-1796307940412012: every seat with an events door
    /// carries its pin in the environment, so MCP Events channel hints name
    /// the exact --as instead of guessing the project.
    #[test]
    fn seat_events_plan_exports_the_seat_pin_for_every_door() {
        use crate::harness_registry::EventsPlugin;
        let state = PathBuf::from("/state");
        for client in [
            EventsClient::DaemonPump,
            EventsClient::Plugin(EventsPlugin::OpencodeInline),
            EventsClient::Plugin(EventsPlugin::AgyBridge),
            EventsClient::Plugin(EventsPlugin::ClaudePlugin {
                plugin_rel_dir: "p",
            }),
            EventsClient::Plugin(EventsPlugin::PiExtension),
        ] {
            let fx = plan_seat_events(&test_spec(&state, "SeatOne", client));
            assert!(
                fx.contains(&SeatEventsEffect::SetEnv {
                    key: "FLYWHEEL_MCP_PIN",
                    value: "SeatOne".to_string(),
                }),
                "a seated door names its pin: {fx:?}"
            );
        }
        assert!(
            plan_seat_events(&test_spec(&state, "SeatOne", EventsClient::None)).is_empty(),
            "no door means no env"
        );
    }

    /// bd-events-cross-pin-leak-oo2f0: the door carries the session flywheel
    /// minted, so the plugin resolves its own session instead of guessing.
    #[test]
    fn seat_events_plan_exports_the_seat_session_for_the_door() {
        use crate::harness_registry::EventsPlugin;
        let state = PathBuf::from("/state");
        let mut spec = test_spec(
            &state,
            "SeatOne",
            EventsClient::Plugin(EventsPlugin::OpencodeInline),
        );
        spec.harness_session = Some("ses_123".to_string());
        let fx = plan_seat_events(&spec);
        assert!(
            fx.contains(&SeatEventsEffect::SetEnv {
                key: "FLYWHEEL_SESSION_ID",
                value: "ses_123".to_string(),
            }),
            "a seated door names its session: {fx:?}"
        );
    }

    #[test]
    fn claude_seat_refuses_a_global_mcp_events_plugin() {
        let _g = crate::config::lock_env();
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".claude")).expect("claude dir");
        std::fs::write(
            home.join(".claude/settings.json"),
            r#"{"enabledPlugins":{"mcp-events@marketplace":true}}"#,
        )
        .expect("settings");
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("CLAUDE_CONFIG_DIR");
        }
        let err = super::claude_plugin_clash_for_kind("claude").expect_err("clash refused");
        assert!(
            err.contains("mcp-events@marketplace"),
            "the error names the clashing entry: {err}"
        );

        std::fs::write(
            home.join(".claude/settings.json"),
            r#"{"enabledPlugins":{"other@marketplace":true}}"#,
        )
        .expect("settings");
        assert!(
            super::claude_plugin_clash_for_kind("claude").is_ok(),
            "no same-name plugin means no clash"
        );
        assert!(
            super::claude_plugin_clash_for_kind("pi").is_ok(),
            "the check is claude-only"
        );
    }

    #[test]
    fn claude_seat_accepts_our_global_registration_but_still_refuses_strangers() {
        let _g = crate::config::lock_env();
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".claude")).expect("claude dir");
        // Our global registration: same marketplace name the installer writes,
        // pointed at this test's data home. A foreign entry with our prefix
        // but a different marketplace is still a clash.
        let ours = |path: &str| {
            format!(
                r#"{{"enabledPlugins":{{"mcp-events@flywheel":true}},"extraKnownMarketplaces":{{"flywheel":{{"source":{{"source":"directory","path":"{path}"}}}}}}}}"#
            )
        };
        let install = format!("{}/.local/share/mcp-events/claude", home.display());
        std::fs::create_dir_all(&install).expect("install root");
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("CLAUDE_CONFIG_DIR");
            std::env::set_var("XDG_DATA_HOME", home.join(".local/share"));
            std::env::set_var("FLYWHEEL_MCP_GLOBAL_PLUGINS", "1");
        }
        std::fs::write(home.join(".claude/settings.json"), ours(&install)).expect("settings");
        assert!(
            super::claude_plugin_clash_for_kind("claude").is_ok(),
            "our own global registration is not a clash"
        );
        std::fs::write(
            home.join(".claude/settings.json"),
            ours("/data/elsewhere/mcp-events/claude"),
        )
        .expect("settings");
        assert!(
            super::claude_plugin_clash_for_kind("claude").is_err(),
            "a foreign marketplace squatting our name still clashes"
        );
        unsafe {
            std::env::remove_var("FLYWHEEL_MCP_GLOBAL_PLUGINS");
        }
    }

    #[test]
    fn prepare_seat_events_plans_all_four_plugin_shapes_pure() {
        let state = PathBuf::from("/state");
        let expected_token = crate::events_tokens::token_path(&state, "proj", "SeatOne");

        // 1. opencode inline OPENCODE_CONFIG_CONTENT.plugins (supports payload: full + tokenFile)
        let oc = plan_seat_events(&test_spec(
            &state,
            "SeatOne",
            EventsClient::Plugin(EventsPlugin::OpencodeInline),
        ));
        assert_eq!(oc.len(), 4);
        assert_eq!(
            oc[0],
            SeatEventsEffect::EnsureToken {
                token_path: expected_token.clone()
            }
        );
        assert_eq!(
            oc[1],
            SeatEventsEffect::EnsureDir {
                path: PathBuf::from("/state/mcp-events/proj/SeatOne/state")
            }
        );
        let SeatEventsEffect::MergeOpencodePlugin { package, options } = &oc[2] else {
            panic!("expected MergeOpencodePlugin: {oc:?}");
        };
        assert_eq!(
            oc[3],
            SeatEventsEffect::SetEnv {
                key: "FLYWHEEL_MCP_PIN",
                value: "SeatOne".to_string(),
            },
            "the seat pin rides along for channel hints: {oc:?}"
        );
        assert_eq!(package, "/data/mcp-events/opencode");
        assert_eq!(options["payload"], "full");
        assert_eq!(
            options["stateDir"], "/state/mcp-events/proj/SeatOne/state",
            "the opencode seat always pins an explicit per-seat state dir, so an operator session in the same repo never resumes seat watches from the cwd-keyed default dir"
        );
        assert_eq!(options["servers"]["toron"]["transport"], "http");
        assert_eq!(
            options["servers"]["toron"]["url"],
            "http://127.0.0.1:18080/mcp"
        );
        assert_eq!(
            options["servers"]["toron"]["tokenFile"],
            expected_token.display().to_string()
        );
        let watches = options["watches"]
            .as_array()
            .expect("opencode watches array");
        assert_eq!(
            watches.len(),
            2,
            "opencode emits two disjoint watches (urgent steer + normal queue): {watches:?}"
        );
        assert_eq!(watches[0]["name"], "mail.addressed");
        assert_eq!(watches[0]["mode"], "push");
        assert_eq!(watches[0]["payload"], "full");
        assert_eq!(watches[0]["sessionDelivery"], "steer");
        assert_eq!(watches[0]["arguments"]["project"], "proj");
        assert_eq!(watches[0]["arguments"]["importance"], "urgent");
        assert_eq!(watches[1]["name"], "mail.addressed");
        assert_eq!(watches[1]["mode"], "push");
        assert_eq!(watches[1]["payload"], "full");
        assert_eq!(watches[1]["sessionDelivery"], "queue");
        assert_eq!(watches[1]["arguments"]["project"], "proj");
        assert_eq!(watches[1]["arguments"]["importance_not"], "urgent");
        assert!(
            watches[1]["arguments"].get("importance").is_none(),
            "the queue watch must not filter importance by equality"
        );

        // 2. agy: MCP_EVENTS_CONFIG + per-seat state/data dirs (supports payload: full + tokenFile)
        let agy = plan_seat_events(&test_spec(
            &state,
            "SeatOne",
            EventsClient::Plugin(EventsPlugin::AgyBridge),
        ));
        assert!(agy.contains(&SeatEventsEffect::EnsureDir {
            path: PathBuf::from("/state/mcp-events/proj/SeatOne/data")
        }));
        assert!(agy.contains(&SeatEventsEffect::SetEnv {
            key: "MCP_EVENTS_CONFIG",
            value: "/state/mcp-events/proj/SeatOne/mcp-events.json".to_string(),
        }));
        assert!(agy.contains(&SeatEventsEffect::SetEnv {
            key: "MCP_EVENTS_STATE_DIR",
            value: "/state/mcp-events/proj/SeatOne/state".to_string(),
        }));
        assert!(agy.contains(&SeatEventsEffect::SetEnv {
            key: "MCP_EVENTS_DATA_DIR",
            value: "/state/mcp-events/proj/SeatOne/data".to_string(),
        }));
        let Some(SeatEventsEffect::WriteJsonConfig { content, .. }) = agy
            .iter()
            .find(|e| matches!(e, SeatEventsEffect::WriteJsonConfig { .. }))
        else {
            panic!("expected WriteJsonConfig for agy");
        };
        assert_eq!(content["payload"], "full");
        assert_eq!(
            content["servers"]["toron"]["tokenFile"],
            expected_token.display().to_string()
        );

        // 3. claude: MCP_EVENTS_CONFIG + MCP_EVENTS_STATE_DIR, strict schema (no payload/tokenFile)
        let cc = plan_seat_events(&test_spec(
            &state,
            "SeatOne",
            EventsClient::Plugin(EventsPlugin::ClaudePlugin {
                plugin_rel_dir: "mcp-events/claude",
            }),
        ));
        assert!(cc.contains(&SeatEventsEffect::SetEnv {
            key: "MCP_EVENTS_CONFIG",
            value: "/state/mcp-events/proj/SeatOne/mcp-events.json".to_string(),
        }));
        assert!(cc.contains(&SeatEventsEffect::SetEnv {
            key: "MCP_EVENTS_STATE_DIR",
            value: "/state/mcp-events/proj/SeatOne/state".to_string(),
        }));
        assert!(
            !cc.iter().any(|e| matches!(
                e,
                SeatEventsEffect::SetEnv {
                    key: "MCP_EVENTS_DATA_DIR",
                    ..
                }
            )),
            "claude does not take MCP_EVENTS_DATA_DIR"
        );
        let Some(SeatEventsEffect::WriteJsonConfig { content, .. }) = cc
            .iter()
            .find(|e| matches!(e, SeatEventsEffect::WriteJsonConfig { .. }))
        else {
            panic!("expected WriteJsonConfig for claude");
        };
        assert!(
            content.get("payload").is_none(),
            "strict schema omits payload"
        );
        assert_eq!(
            content["servers"]["toron"]["tokenFile"],
            expected_token.display().to_string()
        );
        assert!(
            content["watches"][0].get("payload").is_none(),
            "strict schema omits watch payload"
        );
        let cc_watches = content["watches"].as_array().expect("claude watches");
        assert_eq!(cc_watches.len(), 2, "{cc_watches:?}");
        assert_eq!(cc_watches[0]["arguments"]["importance"], "urgent");
        assert_eq!(cc_watches[1]["arguments"]["importance_not"], "urgent");

        // 4. pi: PI_MCP_EVENTS_CONFIG, strict schema (no payload/tokenFile)
        let pi = plan_seat_events(&test_spec(
            &state,
            "SeatOne",
            EventsClient::Plugin(EventsPlugin::PiExtension),
        ));
        assert!(pi.contains(&SeatEventsEffect::SetEnv {
            key: "PI_MCP_EVENTS_CONFIG",
            value: "/state/mcp-events/proj/SeatOne/mcp-events.json".to_string(),
        }));
        // bd-events-plugin-pins-5h110: the Plugin(PiExtension) row owns its
        // seat settings and agent dir; the legacy apply path is not involved.
        assert!(
            pi.contains(&SeatEventsEffect::SetEnv {
                key: "PI_CODING_AGENT_DIR",
                value: "/state/pi-agents/proj/SeatOne".to_string(),
            }),
            "pi seat env must name its own agent dir: {pi:?}"
        );
        assert!(pi.contains(&SeatEventsEffect::EnsureDir {
            path: PathBuf::from("/state/pi-agents/proj/SeatOne"),
        }));
        assert!(
            pi.iter().any(|e| matches!(
                e,
                SeatEventsEffect::WritePiSeatSettings { plugin, .. }
                    if plugin == &PathBuf::from("/data/mcp-events/pi")
            )),
            "pi seat settings must name the pinned install: {pi:?}"
        );
        let Some(SeatEventsEffect::WriteJsonConfig { content, .. }) = pi
            .iter()
            .find(|e| matches!(e, SeatEventsEffect::WriteJsonConfig { .. }))
        else {
            panic!("expected WriteJsonConfig for pi");
        };
        assert!(
            content.get("payload").is_none(),
            "strict schema omits payload"
        );
        assert_eq!(
            content["servers"]["toron"]["tokenFile"],
            expected_token.display().to_string()
        );
        let pi_watches = content["watches"].as_array().expect("pi watches");
        assert_eq!(pi_watches.len(), 2, "{pi_watches:?}");
        assert_eq!(pi_watches[0]["arguments"]["importance"], "urgent");
        assert_eq!(pi_watches[1]["arguments"]["importance_not"], "urgent");
        assert!(
            pi_watches[0].get("sessionDelivery").is_none(),
            "pi strict schema forbids sessionDelivery"
        );

        // DaemonPump and doorbell-only None are the only non-plugin rows.
        assert_eq!(
            plan_seat_events(&test_spec(&state, "SeatOne", EventsClient::DaemonPump)),
            vec![
                SeatEventsEffect::EnsureToken {
                    token_path: expected_token
                },
                SeatEventsEffect::SetEnv {
                    key: "FLYWHEEL_MCP_PIN",
                    value: "SeatOne".to_string(),
                },
            ]
        );
        assert!(plan_seat_events(&test_spec(&state, "SeatOne", EventsClient::None)).is_empty());
    }

    #[test]
    fn prepare_seat_events_interpreter_writes_configs_dirs_and_env_for_all_plugins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state");
        let cli = FakeMint::ok();
        let now_us = 10_000_000;

        // opencode merges into existing OPENCODE_CONFIG_CONTENT
        let mut oc_env = BTreeMap::from([(
            "OPENCODE_CONFIG_CONTENT".to_string(),
            r#"{"model":"zai/glm-5.3"}"#.to_string(),
        )]);
        prepare_seat_events(
            &cli,
            &test_spec(
                &state,
                "OcSeat",
                EventsClient::Plugin(EventsPlugin::OpencodeInline),
            ),
            now_us,
            &mut oc_env,
        );
        let oc_doc: serde_json::Value =
            serde_json::from_str(&oc_env["OPENCODE_CONFIG_CONTENT"]).expect("valid oc json");
        assert_eq!(oc_doc["model"], "zai/glm-5.3");
        assert_eq!(
            oc_doc["plugins"][0]["options"]["servers"]["toron"]["tokenFile"],
            crate::events_tokens::token_path(&state, "proj", "OcSeat")
                .display()
                .to_string()
        );
        assert!(state.join("mcp-events/proj/OcSeat/state").is_dir());

        // agy: two seats get isolated state, data, and config paths
        let mut agy_a_env = BTreeMap::new();
        let mut agy_b_env = BTreeMap::new();
        prepare_seat_events(
            &cli,
            &test_spec(
                &state,
                "AgyA",
                EventsClient::Plugin(EventsPlugin::AgyBridge),
            ),
            now_us,
            &mut agy_a_env,
        );
        prepare_seat_events(
            &cli,
            &test_spec(
                &state,
                "AgyB",
                EventsClient::Plugin(EventsPlugin::AgyBridge),
            ),
            now_us,
            &mut agy_b_env,
        );
        assert_ne!(
            agy_a_env["MCP_EVENTS_CONFIG"],
            agy_b_env["MCP_EVENTS_CONFIG"]
        );
        assert_ne!(
            agy_a_env["MCP_EVENTS_DATA_DIR"],
            agy_b_env["MCP_EVENTS_DATA_DIR"]
        );
        assert_ne!(
            agy_a_env["MCP_EVENTS_STATE_DIR"],
            agy_b_env["MCP_EVENTS_STATE_DIR"]
        );
        assert!(std::path::Path::new(&agy_a_env["MCP_EVENTS_DATA_DIR"]).is_dir());
        let agy_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&agy_a_env["MCP_EVENTS_CONFIG"]).expect("read agy config"),
        )
        .expect("parse agy config");
        assert_eq!(agy_cfg["payload"], "full");

        // claude
        let mut cc_env = BTreeMap::new();
        prepare_seat_events(
            &cli,
            &test_spec(
                &state,
                "CcSeat",
                EventsClient::Plugin(EventsPlugin::ClaudePlugin {
                    plugin_rel_dir: "mcp-events/claude",
                }),
            ),
            now_us,
            &mut cc_env,
        );
        let cc_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&cc_env["MCP_EVENTS_CONFIG"]).expect("read cc config"),
        )
        .expect("parse cc config");
        assert!(cc_cfg.get("payload").is_none());
        assert!(cc_cfg["servers"]["toron"].get("tokenFile").is_some());
        assert_eq!(cc_cfg["watches"].as_array().expect("cc watches").len(), 2);

        // pi
        let mut pi_env = BTreeMap::new();
        prepare_seat_events(
            &cli,
            &test_spec(
                &state,
                "PiSeat",
                EventsClient::Plugin(EventsPlugin::PiExtension),
            ),
            now_us,
            &mut pi_env,
        );
        let pi_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&pi_env["PI_MCP_EVENTS_CONFIG"]).expect("read pi config"),
        )
        .expect("parse pi config");
        assert_eq!(pi_cfg["watches"][0]["name"], "mail.addressed");
        assert_eq!(pi_cfg["watches"].as_array().expect("pi watches").len(), 2);
        assert!(pi_cfg["servers"]["toron"].get("tokenFile").is_some());
        assert!(pi_cfg.get("payload").is_none());
    }

    #[test]
    fn prepare_seat_events_fails_open_on_mint_or_write_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state");

        // 1. Mint error -> fails open: leaves env untouched and writes no config file.
        let failing_cli = FakeMint::failing();
        let mut env = BTreeMap::from([("KEEP".to_string(), "1".to_string())]);
        prepare_seat_events(
            &failing_cli,
            &test_spec(
                &state,
                "FailSeat",
                EventsClient::Plugin(EventsPlugin::AgyBridge),
            ),
            10_000_000,
            &mut env,
        );
        assert_eq!(env, BTreeMap::from([("KEEP".to_string(), "1".to_string())]));
        assert!(
            !state
                .join("mcp-events/proj/FailSeat/mcp-events.json")
                .exists(),
            "failed mint must not write config"
        );

        // 2. Config/merge error -> fails open and rolls back env atomically.
        let ok_cli = FakeMint::ok();
        let mut bad_oc_env = BTreeMap::from([
            (
                "OPENCODE_CONFIG_CONTENT".to_string(),
                "{bad json".to_string(),
            ),
            ("KEEP".to_string(), "1".to_string()),
        ]);
        prepare_seat_events(
            &ok_cli,
            &test_spec(
                &state,
                "BadJsonSeat",
                EventsClient::Plugin(EventsPlugin::OpencodeInline),
            ),
            10_000_000,
            &mut bad_oc_env,
        );
        assert_eq!(bad_oc_env["OPENCODE_CONFIG_CONTENT"], "{bad json");
        assert_eq!(bad_oc_env["KEEP"], "1");

        // 3. Unwritable config dir (blocked by regular file) -> fails open with no env vars set.
        let blocked = state.join("mcp-events/proj/BlockedSeat");
        std::fs::create_dir_all(blocked.parent().expect("parent")).expect("mkdir");
        std::fs::write(&blocked, "not a dir").expect("write blocker");
        let mut agy_env = BTreeMap::from([("KEEP".to_string(), "1".to_string())]);
        prepare_seat_events(
            &ok_cli,
            &test_spec(
                &state,
                "BlockedSeat",
                EventsClient::Plugin(EventsPlugin::AgyBridge),
            ),
            10_000_000,
            &mut agy_env,
        );
        assert_eq!(
            agy_env,
            BTreeMap::from([("KEEP".to_string(), "1".to_string())]),
            "dir failure must leave pane_env clean for doorbell fallback"
        );
    }

    #[test]
    fn pi_settings_read_errors_fail_open_without_events_env() {
        let _g = crate::config::lock_env();
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state");
        let home = dir.path().join("home");
        let agent = home.join(".pi/agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("XDG_DATA_HOME", dir.path().join("data"));
            std::env::set_var("XDG_STATE_HOME", &state);
        }
        let cli = FakeMint::ok();

        let mut missing_env = BTreeMap::new();
        let missing_setup = test_setup(&state, "pi", "demo", "PiMissing", None);
        prepare_from_setup(&cli, &missing_setup, &mut missing_env);
        assert!(
            missing_env.contains_key("PI_MCP_EVENTS_CONFIG"),
            "a missing settings file means {{}} and still wires the door"
        );

        std::fs::write(agent.join("settings.json"), "{not json").expect("corrupt settings");
        let mut corrupt_env = BTreeMap::new();
        let corrupt_setup = test_setup(&state, "pi", "demo", "PiCorrupt", None);
        prepare_from_setup(&cli, &corrupt_setup, &mut corrupt_env);
        assert!(
            corrupt_env.is_empty(),
            "a corrupt settings file fails open with no events env: {corrupt_env:?}"
        );

        let mut claude_env = BTreeMap::new();
        let claude_setup = test_setup(&state, "claude", "demo", "CcCorrupt", Some("ses-cc-1"));
        prepare_from_setup(&cli, &claude_setup, &mut claude_env);
        assert!(
            claude_env.contains_key("MCP_EVENTS_CONFIG"),
            "a corrupt pi settings file must not cut events for claude: {claude_env:?}"
        );
    }

    #[test]
    fn prepare_seat_events_agy_gets_single_unfiltered_mail_watch() {
        let state = PathBuf::from("/state");
        let effects = plan_seat_events(&test_spec(
            &state,
            "AgyWatchSeat",
            EventsClient::Plugin(EventsPlugin::AgyBridge),
        ));
        let Some(SeatEventsEffect::WriteJsonConfig { content, .. }) = effects
            .iter()
            .find(|e| matches!(e, SeatEventsEffect::WriteJsonConfig { .. }))
        else {
            panic!("expected WriteJsonConfig for agy");
        };
        let watches = content["watches"]
            .as_array()
            .expect("agy watches must be a JSON array");
        assert_eq!(
            watches.len(),
            1,
            "agy-mcp-events gets exactly one unfiltered mail.addressed watch: {watches:?}"
        );
        let watch = &watches[0];
        assert_eq!(watch["id"], "mail-addressed");
        assert_eq!(watch["name"], "mail.addressed");
        assert_eq!(watch["mode"], "push");
        assert_eq!(watch["payload"], "full");
        assert_eq!(watch["arguments"], serde_json::json!({ "project": "proj" }));
        assert!(
            watch.get("sessionDelivery").is_none(),
            "agy-mcp-events watchConfigSchema is strictObject and forbids sessionDelivery: {watch:?}"
        );
    }

    #[test]
    fn queue_watch_matches_a_high_importance_mail() {
        use toron_core::events::Fact;
        use toron_core::events::dispatcher::match_subscription;
        use toron_core::events::store::Subscription;

        let effects = plan_seat_events(&test_spec(
            &PathBuf::from("/state"),
            "QueueSeat",
            EventsClient::Plugin(EventsPlugin::OpencodeInline),
        ));
        let Some(SeatEventsEffect::MergeOpencodePlugin { options, .. }) = effects
            .iter()
            .find(|e| matches!(e, SeatEventsEffect::MergeOpencodePlugin { .. }))
        else {
            panic!("expected MergeOpencodePlugin: {effects:?}");
        };
        let watch = &options["watches"][1];
        let sub = Subscription {
            id: "queue".into(),
            principal: "QueueSeat".into(),
            delivery: "push".into(),
            name: "mail.addressed".into(),
            args_hash: String::new(),
            args: watch["arguments"].clone(),
            cursor: 0,
            created_us: 0,
            expires_us: None,
            state: "active".into(),
        };
        let fact = Fact {
            id: "high-mail".into(),
            kind: 1059,
            subject_pin: Some("QueueSeat".into()),
            project: Some("proj".into()),
            importance: Some("high".into()),
            ..Fact::default()
        };
        assert!(
            match_subscription(&fact, &sub).is_some(),
            "a high-importance mail must reach the queue watch: {watch:?}"
        );
    }

    #[test]
    fn prepare_seat_events_opencode_live_registry_uses_plugin_with_two_watches() {
        let _home = crate::config::test_state_home();
        let state = crate::config::state_dir();
        let cli = FakeMint::ok();
        let mut env = BTreeMap::new();
        let live_setup = test_setup(
            &state,
            "opencode",
            "demo",
            "LiveOpencode",
            Some("ses-live-1"),
        );
        prepare_from_setup(&cli, &live_setup, &mut env);
        let token = crate::events_tokens::token_path(&state, "demo", "LiveOpencode");
        assert!(token.is_file(), "plugin path must mint the token file");
        let doc: serde_json::Value =
            serde_json::from_str(&env["OPENCODE_CONFIG_CONTENT"]).expect("valid opencode config");
        assert!(
            doc.get("experimental")
                .and_then(|e| e.get("mcp_events"))
                .is_none(),
            "the legacy experimental.mcp_events switch is gone after the flip"
        );
        assert!(
            doc.get("mcp")
                .and_then(|m| m.get("flywheel-events"))
                .is_none(),
            "the legacy flywheel-events stdio proxy is gone after the flip"
        );
        let plugins = doc["plugins"].as_array().expect("plugins array");
        let plugin = plugins
            .iter()
            .find(|p| {
                p["package"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("mcp-events/opencode"))
            })
            .expect("opencode-mcp-events plugin entry");
        // bd-34y2b: opencode resolves a bare path as an npm spec and silently
        // skips the plugin (no load marker), so the seat config must carry a
        // file:// URL for the installed copy.
        assert!(
            plugin["package"]
                .as_str()
                .is_some_and(|s| s.starts_with("file://")),
            "seat plugin package must be a file:// URL: {plugin}"
        );
        let options = &plugin["options"];
        assert_eq!(
            options["servers"]["toron"]["tokenFile"],
            token.display().to_string()
        );
        let watches = options["watches"].as_array().expect("watches array");
        assert_eq!(watches.len(), 2, "urgent + normal watches: {watches:?}");
        assert_eq!(watches[0]["id"], "mail-addressed-urgent");
        assert_eq!(watches[0]["arguments"]["importance"], "urgent");
        assert_eq!(watches[0]["sessionDelivery"], "steer");
        assert_eq!(watches[1]["id"], "mail-addressed-normal");
        assert_eq!(watches[1]["arguments"]["importance_not"], "urgent");
        assert!(
            watches[1]["arguments"].get("importance").is_none(),
            "the queue watch must not filter importance by equality"
        );
        assert_eq!(watches[1]["sessionDelivery"], "queue");
        for watch in watches {
            assert_eq!(watch["arguments"]["project"], "demo");
            assert_eq!(watch["payload"], "full");
        }
    }

    #[test]
    fn prepare_seat_events_claude_and_pi_live_registry_use_two_watches_without_session_delivery() {
        let _home = crate::config::test_state_home();
        let state = crate::config::state_dir();
        let cli = FakeMint::ok();
        for (kind, pin, key) in [
            ("claude", "LiveClaudePlugin", "MCP_EVENTS_CONFIG"),
            ("pi", "LivePiPlugin", "PI_MCP_EVENTS_CONFIG"),
        ] {
            let session = (kind == "claude").then_some("ses-live-2");
            let setup = test_setup(&state, kind, "demo", pin, session);
            let mut env = BTreeMap::new();
            prepare_from_setup(&cli, &setup, &mut env);
            assert!(env.contains_key(key), "{kind}: {env:?}");
            let token = crate::events_tokens::token_path(&state, "demo", pin);
            assert!(token.is_file(), "{kind}: token file");
            let raw = std::fs::read_to_string(&env[key]).expect("read plugin config");
            let cfg: serde_json::Value = serde_json::from_str(&raw).expect("parse plugin config");
            assert!(cfg.get("payload").is_none(), "{kind}: strict schema");
            assert_eq!(
                cfg["servers"]["toron"]["tokenFile"],
                token.display().to_string()
            );
            let watches = cfg["watches"].as_array().expect("watches");
            assert_eq!(watches.len(), 2, "{kind}: {watches:?}");
            assert_eq!(watches[0]["arguments"]["importance"], "urgent");
            assert_eq!(watches[1]["arguments"]["importance_not"], "urgent");
            assert!(
                watches[0].get("sessionDelivery").is_none(),
                "{kind}: strict schema"
            );
            assert!(
                watches[1].get("sessionDelivery").is_none(),
                "{kind}: strict schema"
            );
        }
    }

    #[test]
    fn prepare_seat_events_live_registry_stays_unswitched() {
        let _home = crate::config::test_state_home();
        let state = crate::config::state_dir();
        let cli = FakeMint::ok();

        let mut claude_env = BTreeMap::new();
        let claude_setup = test_setup(&state, "claude", "demo", "LiveClaude", Some("ses-live-3"));
        prepare_from_setup(&cli, &claude_setup, &mut claude_env);
        assert!(claude_env.contains_key("MCP_EVENTS_CONFIG"));
        assert!(claude_env.contains_key("MCP_EVENTS_STATE_DIR"));
        assert!(crate::events_tokens::token_path(&state, "demo", "LiveClaude").is_file());
        let cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&claude_env["MCP_EVENTS_CONFIG"]).expect("read claude config"),
        )
        .expect("parse claude config");
        let watches = cfg["watches"].as_array().expect("claude watches");
        assert_eq!(watches.len(), 2, "{watches:?}");
        assert_eq!(watches[0]["arguments"]["importance"], "urgent");
        assert_eq!(watches[1]["arguments"]["importance_not"], "urgent");

        let mut agy_a_env = BTreeMap::new();
        let agy_a_setup = test_setup(&state, "antigravity", "demo", "LiveAgyA", None);
        prepare_from_setup(&cli, &agy_a_setup, &mut agy_a_env);
        let mut agy_b_env = BTreeMap::new();
        let agy_b_setup = test_setup(&state, "agy", "demo", "LiveAgyB", None);
        prepare_from_setup(&cli, &agy_b_setup, &mut agy_b_env);
        for (pin, env) in [("LiveAgyA", &agy_a_env), ("LiveAgyB", &agy_b_env)] {
            assert!(env.contains_key("MCP_EVENTS_CONFIG"), "{pin}: {env:?}");
            assert!(env.contains_key("MCP_EVENTS_STATE_DIR"), "{pin}: {env:?}");
            assert!(env.contains_key("MCP_EVENTS_DATA_DIR"), "{pin}: {env:?}");
            let cfg_raw =
                std::fs::read_to_string(&env["MCP_EVENTS_CONFIG"]).expect("read agy config");
            let cfg: serde_json::Value = serde_json::from_str(&cfg_raw).expect("parse agy config");
            assert_eq!(cfg["payload"], "full");
            let watches = cfg["watches"].as_array().expect("watches array");
            assert_eq!(watches.len(), 1, "{pin}: {watches:?}");
            assert_eq!(
                watches[0]["arguments"],
                serde_json::json!({ "project": "demo" })
            );
            assert!(watches[0].get("sessionDelivery").is_none());
            assert!(crate::events_tokens::token_path(&state, "demo", pin).is_file());
        }
        assert_ne!(
            agy_a_env["MCP_EVENTS_CONFIG"],
            agy_b_env["MCP_EVENTS_CONFIG"]
        );
        assert_ne!(
            agy_a_env["MCP_EVENTS_STATE_DIR"],
            agy_b_env["MCP_EVENTS_STATE_DIR"]
        );
        assert_ne!(
            agy_a_env["MCP_EVENTS_DATA_DIR"],
            agy_b_env["MCP_EVENTS_DATA_DIR"]
        );
    }
}

#[cfg(test)]
mod claude_trust_tests {
    use super::{
        ClaudeTrustRefusal, check_claude_project_trust, claude_config_path, item_is_claude,
    };
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn claude_config_dir_overrides_home() {
        assert_eq!(
            claude_config_path(
                Some(PathBuf::from("/home/agent")),
                Some("/sandbox/config".into())
            ),
            PathBuf::from("/sandbox/config/.claude.json")
        );
        assert_eq!(
            claude_config_path(Some(PathBuf::from("/home/agent")), None),
            PathBuf::from("/home/agent/.claude.json")
        );
    }

    #[test]
    fn claude_gate_uses_canonical_harness_not_the_oc_alias() {
        let item = |short: &str, kind: Option<&str>| crate::SpawnItem {
            short: short.to_string(),
            count: 1,
            kind: kind.map(str::to_string),
            profile: None,
        };
        for opencode in ["oc", "opencode"] {
            assert!(!item_is_claude(&item(opencode, None)), "{opencode}");
        }
        assert!(!item_is_claude(&item("coder-profile", Some("opencode"))));
        for alias in ["claude", "cc", "claude-code"] {
            assert!(item_is_claude(&item(alias, None)), "{alias} short");
            assert!(
                item_is_claude(&item("profile", Some(alias))),
                "{alias} profile"
            );
        }
    }

    #[test]
    fn claude_trust_walks_ancestors_and_refuses_clearly() {
        let dir = tempfile::TempDir::new().unwrap();
        let config_path = dir.path().join("claude.json");
        let parent = dir.path().join("parent");
        let project_dir = parent.join("child");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(&config_path, json!({"projects": {}}).to_string()).unwrap();

        let refusal = check_claude_project_trust(&project_dir, &config_path).unwrap_err();
        assert_eq!(
            refusal,
            ClaudeTrustRefusal::Untrusted {
                project_dir: project_dir.clone()
            }
        );
        let message = refusal.to_string();
        assert!(
            message.contains(&project_dir.display().to_string()),
            "{message}"
        );
        assert!(message.contains("trust"), "{message}");

        // Claude honours an accepted trust record on a parent folder.
        let mut doc = json!({"projects": {}});
        doc["projects"][parent.to_string_lossy().as_ref()] =
            json!({"hasTrustDialogAccepted": true});
        std::fs::write(&config_path, doc.to_string()).unwrap();
        assert!(check_claude_project_trust(&project_dir, &config_path).is_ok());

        // Claude writes a false default entry for the child; a true ancestor
        // still covers it.
        doc["projects"][project_dir.to_string_lossy().as_ref()] =
            json!({"hasTrustDialogAccepted": false});
        std::fs::write(&config_path, doc.to_string()).unwrap();
        assert!(check_claude_project_trust(&project_dir, &config_path).is_ok());

        // A far ancestor's true record also counts.
        let mut far = json!({"projects": {}});
        far["projects"][dir.path().to_string_lossy().as_ref()] =
            json!({"hasTrustDialogAccepted": true});
        std::fs::write(&config_path, far.to_string()).unwrap();
        assert!(check_claude_project_trust(&project_dir, &config_path).is_ok());

        // No true record anywhere refuses.
        std::fs::write(&config_path, json!({"projects": {}}).to_string()).unwrap();
        assert!(check_claude_project_trust(&project_dir, &config_path).is_err());
    }

    #[test]
    fn claude_missing_or_broken_config_is_named_in_the_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let config_path = dir.path().join("claude.json");
        let project_dir = dir.path().join("scratch");

        let refusal = check_claude_project_trust(&project_dir, &config_path).unwrap_err();
        let message = refusal.to_string();
        assert!(
            message.contains(&config_path.display().to_string()),
            "{message}"
        );
        assert!(message.contains("cannot read Claude config"), "{message}");

        std::fs::write(&config_path, "{not json").unwrap();
        let refusal = check_claude_project_trust(&project_dir, &config_path).unwrap_err();
        assert!(matches!(
            refusal,
            ClaudeTrustRefusal::ConfigUnavailable { .. }
        ));
    }
}

#[cfg(test)]
mod add_taken_names_tests {
    use crate::state::SpawnEntry;
    use crate::{add_taken_names, agent_name_n, free_spawn_ordinal};

    #[test]
    fn add_skips_live_pins() {
        let registry = vec![
            SpawnEntry::with_mail_identity("block:live-a", "flywheel-toron-oc", "SnowySparrow"),
            SpawnEntry::with_mail_identity("block:live-b", "flywheel-toron-oc2", "RedGlacier"),
            SpawnEntry::with_mail_identity("block:gone", "flywheel-toron-oc4", "OldPin"),
        ];
        let live = [
            (Some("crew-renamed"), "block:live-a"),
            (None, "block:live-b"),
            (Some("flywheel-toron-oc3"), "block:other-workspace"),
        ];
        let taken = add_taken_names(live, &registry);
        let ordinal = free_spawn_ordinal("toron", "oc", 1, &taken);
        assert_eq!(agent_name_n("toron", "oc", ordinal), "flywheel-toron-oc4");
        assert!(taken.contains("crew-renamed"));
        assert!(
            !taken.contains("flywheel-toron-oc4"),
            "a dead seat's name stays reusable"
        );
    }
}

/// bd-8hyom: spawn must not wipe arrive-bound rows. Spawn saved only its new
/// rows, so an arrive-bound captain (another session) lost its registry row
/// and crew done fell back to mail ("no live pane route").
#[cfg(test)]
mod spawn_registry_merge_tests {
    use super::merge_spawn_registry;
    use crate::state::SpawnEntry;

    fn live(ids: &[&str]) -> std::collections::HashSet<String> {
        ids.iter().map(|s| (*s).to_string()).collect()
    }

    fn panes(rows: &[SpawnEntry]) -> Vec<String> {
        rows.iter().map(|e| e.pane_id.clone()).collect()
    }

    #[test]
    fn merge_keeps_a_live_arrive_row_and_appends_fresh_seats() {
        let existing = vec![SpawnEntry::with_mail_identity(
            "block:captain",
            "PeachCreek",
            "PeachCreek",
        )];
        let fresh = vec![
            SpawnEntry::with_mail_identity("block:crew-a", "flywheel-p-oc", "GrayBluff"),
            SpawnEntry::with_mail_identity("block:crew-b", "flywheel-p-oc2", "SilverBrook"),
        ];
        let live_set = live(&["block:captain", "block:crew-a", "block:crew-b"]);
        let merged = merge_spawn_registry(existing, Some(&live_set), "rex", fresh);
        assert_eq!(
            panes(&merged),
            vec!["block:captain", "block:crew-a", "block:crew-b"],
            "the arrive-bound captain row must survive spawn"
        );
    }

    #[test]
    fn merge_reaps_dead_rows_and_fresh_rows_win_by_pane() {
        let existing = vec![
            SpawnEntry::with_mail_identity("block:gone", "flywheel-p-oc4", "OldPin"),
            SpawnEntry::with_mail_identity("block:stale", "flywheel-p-oc", "GrayBluff"),
        ];
        let fresh = vec![SpawnEntry::with_mail_identity(
            "block:stale",
            "flywheel-p-oc-new",
            "GrayBluff",
        )];
        let live_set = live(&["block:stale"]);
        let merged = merge_spawn_registry(existing, Some(&live_set), "rex", fresh);
        assert_eq!(
            panes(&merged),
            vec!["block:stale"],
            "dead rows go, and the fresh row replaces the stale same-pane row"
        );
        assert_eq!(merged[0].name, "flywheel-p-oc-new");
    }

    #[test]
    fn merge_keeps_every_row_when_the_plane_is_unreadable() {
        let existing = vec![SpawnEntry::with_mail_identity(
            "block:captain",
            "PeachCreek",
            "PeachCreek",
        )];
        let fresh = vec![SpawnEntry::with_mail_identity(
            "block:crew-a",
            "flywheel-p-oc",
            "GrayBluff",
        )];
        let merged = merge_spawn_registry(existing, None, "rex", fresh);
        assert_eq!(panes(&merged), vec!["block:captain", "block:crew-a"]);
    }

    /// bd-0jaqn gate 45 (RED without stale_spawn_rows): only the agent-less
    /// non-fresh row is stale. Fresh rows stay even before their agent
    /// registers; agent-live rows stay; empty-pane rows stay.
    #[test]
    fn stale_spawn_rows_names_only_agentless_nonfresh_seats() {
        use super::stale_spawn_rows;
        let agent = |pane: &str, pin: &str| SpawnEntry::with_mail_identity(pane, pin, pin);
        let registry = vec![
            agent("block:old", "RusticCitadel"),
            agent("block:new-a", "CreamCarp"),
            agent("block:new-b", "YellowMaple"),
            agent("block:live-old", "TealRidge"),
            agent("", "NoPane"),
        ];
        let fresh = live(&["block:new-a", "block:new-b"]);
        let agents = live(&["block:new-a", "block:new-b", "block:live-old"]);
        let stale: Vec<String> = stale_spawn_rows(&registry, &fresh, &agents)
            .iter()
            .map(|e| e.mail_identity.clone().unwrap_or_default())
            .collect();
        assert_eq!(
            stale,
            vec!["RusticCitadel".to_string()],
            "only the gone seat from the closed run is stale: {stale:?}"
        );
    }
}

#[cfg(test)]
mod throwaway_seat_dir_tests {
    use super::refuse_non_temp_seat_dir;
    use std::path::Path;

    #[test]
    fn live_projects_may_use_any_dir() {
        refuse_non_temp_seat_dir("flywheel", Path::new("/Users/op/workspace/flywheel")).unwrap();
    }

    #[test]
    fn throwaway_project_outside_temp_is_refused() {
        let err = refuse_non_temp_seat_dir(
            "e2e-killprobe",
            Path::new("/Users/op/workspace/e2e-killprobe"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("e2e-killprobe"), "{err}");
        assert!(err.contains("FLYWHEEL_ROOT"), "{err}");
    }

    #[test]
    fn throwaway_project_under_temp_is_allowed() {
        let dir = std::env::temp_dir().join("fw-root").join("e2e-ok");
        refuse_non_temp_seat_dir("e2e-ok", &dir).unwrap();
    }

    #[test]
    fn parent_segments_cannot_climb_out_of_temp() {
        let dir = std::env::temp_dir()
            .join("..")
            .join("home")
            .join("e2e-escape");
        assert!(refuse_non_temp_seat_dir("e2e-escape", &dir).is_err());
    }

    #[test]
    fn absolute_project_path_is_judged_by_its_last_segment() {
        assert!(
            refuse_non_temp_seat_dir(
                "/Users/op/workspace/e2e-abs",
                Path::new("/Users/op/workspace/e2e-abs")
            )
            .is_err()
        );
    }
}
