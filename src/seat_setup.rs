//! One seat's launch, built once and launched from everywhere (bd-0jaqn).
//!
//! Every launch path (spawn hc/rex, relaunch, seat resume, resume-all via
//! resume) builds a [`SeatSetup`] from [`SeatInputs`] and launches only from
//! it. `derive` is pure: every env/clock/disk read happens at the edge
//! ([`gather_edge`], spawn's session mint) and rides in as data, so the four
//! paths cannot drift per field again.
//!
//! Spawn persists the setup in a pin-keyed sidecar; relaunch/resume load it.
//! Without a sidecar the legacy fallback derives from the registry entry
//! with the project slug (never the stem) and persists the result. A stem
//! that cannot be resolved to a slug is a loud refusal, not a stem guess.

use std::path::{Path, PathBuf};

/// Sidecar schema version. Bump when [`SeatSetup`] changes shape; `load`
/// treats anything else as legacy and re-derives instead of misreading it.
pub const SETUP_VERSION: u32 = 1;

/// Which launch the setup is derived for. Both modes agree on everything
/// except the launch argv: spawn runs the plan argv, resume re-runs the
/// recorded session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatMode {
    Spawn,
    Resume,
}

/// Edge-gathered inputs. Impure to collect ([`gather_edge`], spawn's session
/// mint), pure to derive from. `project_slug` is the CLI slug — callers
/// guarantee it is never the registry stem.
#[derive(Debug, Clone)]
pub struct SeatInputs {
    pub project_slug: String,
    pub pin: String,
    pub harness: String,
    pub mode: SeatMode,
    /// Freshly minted at spawn, recorded on relaunch/resume, hooked/captured
    /// session accepted as-is. `None` for harnesses without session ids.
    pub harness_session: Option<String>,
    pub env_model_pin: Option<String>,
    pub mail_identity: Option<String>,
    /// Spawn plan argv prefix (harness-agnostic part). Empty on resume.
    pub plan_args: Vec<String>,
    pub has_peer_prime: bool,
    pub workspace: Option<String>,
    pub edge: EdgeSnapshot,
}

/// Edge values shared by spawn and legacy derivation. Impure (env + disk);
/// everything downstream of this is pure.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EdgeSnapshot {
    pub state_dir: PathBuf,
    pub data_home: PathBuf,
    pub toron_mcp_url: String,
    pub opencode_plugin_package: String,
    pub pi_operator_settings: Option<Result<serde_json::Value, String>>,
    pub card_path: Option<PathBuf>,
    /// Resolved delivery-log path (spawn flag) or `None` (legacy reads the
    /// old seat sidecar when the slug is known).
    pub delivery_log: Option<PathBuf>,
}

/// The one value every launch path launches from. Persisted at spawn, loaded
/// by relaunch/resume, derived-with-slug on the legacy path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SeatSetup {
    pub version: u32,
    pub project_slug: String,
    /// Swarm label at spawn; `None` for legacy-derived setups whose spawn
    /// predates setup tracking.
    pub workspace: Option<String>,
    pub pin: String,
    pub harness: String,
    pub harness_session: Option<String>,
    pub env_model_pin: Option<String>,
    pub mail_identity: Option<String>,
    pub resume_supported: bool,
    /// Spawn launch argv (plan + plugin + card + session start).
    pub argv_launch: Vec<String>,
    /// Resume launch argv (standalone + resume flag + plugin + card).
    pub argv_resume: Vec<String>,
    pub edge: EdgeSnapshot,
}

impl SeatSetup {
    /// Rebuild the events spec from the stored edge snapshot. Same pure
    /// construction spawn used — the sidecar carries inputs, not wiring.
    pub fn spec(&self) -> crate::cmd::spawn::SeatEventsSpec {
        crate::cmd::spawn::SeatEventsSpec {
            project: self.project_slug.clone(),
            pin: self.pin.clone(),
            harness_session: self.harness_session.clone(),
            client: crate::harness_registry::events_client(&self.harness),
            state_dir: self.edge.state_dir.clone(),
            data_home: self.edge.data_home.clone(),
            toron_mcp_url: self.edge.toron_mcp_url.clone(),
            opencode_plugin_package: self.edge.opencode_plugin_package.clone(),
            pi_operator_settings: self.edge.pi_operator_settings.clone(),
            delivery_log: self.edge.delivery_log.clone(),
        }
    }

    /// This seat's toron read cursor in micros, resolved through the setup's
    /// own identity (pin) plus the host's workspace key. Never spends a
    /// registry stem. Observed by the doorbell-cursor test; the sweep reads
    /// the same value through `doorbell::pin_cursor_us`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn cursor_us(&self, state_dir: &Path, workspace: &str) -> Option<u64> {
        let ws = self.workspace.as_deref().unwrap_or(workspace);
        let st = crate::doorbell::load_wake_state(&wake_state_file(state_dir, ws));
        st.since_by_pin
            .get(&self.pin)
            .and_then(|stamp| doorbell_core::parse_rfc3339_micros(stamp).ok())
            .and_then(|us| u64::try_from(us).ok())
    }
}

/// bd-0jaqn gate 45: a harness launch argv that only a SeatSetup can build.
/// The field is private, and the only constructors take `&SeatSetup` — so a
/// harness-launch function that takes `SeatLaunch` cannot be called with
/// hand-rolled argv. A bare `opencode` joins the shared background service
/// and drops the seat's model pin and events plugin; this type makes that
/// unrepresentable at every retyped launch site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatLaunch(Vec<String>);

impl SeatLaunch {
    /// Fresh-spawn launch: the harness plan plus the private-server switch
    /// and the freshly minted session.
    pub(crate) fn spawn(setup: &SeatSetup) -> Self {
        Self(setup.argv_launch.clone())
    }

    /// Relaunch/resume/recover launch: the private server plus the recorded
    /// session id, never a fresh one.
    pub(crate) fn resume(setup: &SeatSetup) -> Self {
        Self(setup.argv_resume.clone())
    }

    pub(crate) fn into_argv(self) -> Vec<String> {
        self.0
    }

    /// Test-only backdoor for the tests that must feed exact argv (the
    /// poisoned-arg guard test, the taken-name retry tests). Production
    /// code cannot call this (`#[cfg(test)]`); the gate holds everywhere
    /// the compiler ships.
    #[cfg(test)]
    pub(crate) fn for_tests(argv: Vec<String>) -> Self {
        Self(argv)
    }
}

/// Fresh session id for a harness that picks its own (opencode, claude),
/// `None` for harnesses without session ids. Same mint spawn uses.
pub(crate) fn mint_session(harness: &str) -> Option<String> {
    crate::cmd::spawn::fresh_session_id(harness)
        .or_else(|| crate::captain_directory::capture_harness_session(harness))
}

/// Inputs for [`setup_for_spawn_plan`]: the profile plan plus the seat
/// identity a compose/drain/hop path already resolved. A struct (not nine
/// args) so the call sites stay readable.
pub(crate) struct SpawnPlanInputs {
    pub project_slug: String,
    pub pin: String,
    pub harness: String,
    pub plan_args: Vec<String>,
    pub env_model_pin: Option<String>,
    pub mail_identity: Option<String>,
    pub harness_session: Option<String>,
    pub workspace: Option<String>,
    pub persist_sidecar: bool,
}
/// Compose/crew-job launch (bd-0jaqn gate 45): derive a Spawn setup from a
/// profile plan the caller already resolved, minting a fresh session and
/// persisting the sidecar exactly like spawn does — the same construction,
/// so relaunch/resume/recover find this seat later. This is the conversion
/// for launch paths that predate SeatSetup (pane crew, spawn drain); they
/// launched plan argv with no session, no plugin/card args and no sidecar.
/// `has_peer_prime` is true: these paths dispatch missions out-of-band, so
/// no prime rides argv (and `needs_in_arg_prime` is false today anyway).
/// Fallback hops pass `persist_sidecar: false`: the pin keeps its primary
/// setup, and a transient fallback must never overwrite it (a persisted
/// fallback harness would make the next `setup_for_pin` refuse as mixed).
pub(crate) fn setup_for_spawn_plan(inputs: SpawnPlanInputs) -> anyhow::Result<SeatSetup> {
    let state_dir = crate::config::state_dir();
    let edge = gather_edge(&inputs.harness, &state_dir);
    let pin = inputs.pin.clone();
    let harness_session = inputs
        .harness_session
        .or_else(|| mint_session(&inputs.harness));
    let setup = derive(&SeatInputs {
        project_slug: inputs.project_slug,
        pin: pin.clone(),
        harness: inputs.harness,
        mode: SeatMode::Spawn,
        harness_session,
        env_model_pin: inputs.env_model_pin,
        mail_identity: inputs.mail_identity,
        plan_args: inputs.plan_args,
        has_peer_prime: true,
        workspace: inputs.workspace,
        edge,
    })?;
    if inputs.persist_sidecar
        && let Err(e) = persist(&state_dir, &setup)
    {
        eprintln!("flywheel: warn: cannot persist seat setup for {pin}: {e:#}");
    }
    Ok(setup)
}

/// Pure: assemble + validate + derive every launch value from inputs.
/// Env reads, clock reads and disk reads are the caller's job ([`gather_edge`]
/// and spawn's session mint); nothing here touches process state.
/// The events spec is assembled verbatim; `prepare_seat_events` interprets it
/// at launch (token ensure is clocked, the interpreter is fail-open).
pub fn derive(inputs: &SeatInputs) -> anyhow::Result<SeatSetup> {
    use crate::cmd::spawn::crew_card_args_for;
    use crate::harness_registry::{
        SessionResume, canonical, plugin_dir_args_with_data_home, session_resume, standalone_arg,
    };
    if inputs.project_slug.trim().is_empty() {
        anyhow::bail!("seat setup needs a project slug, never the registry stem");
    }
    if inputs.pin.trim().is_empty() {
        anyhow::bail!("seat setup needs a pin");
    }
    let harness = canonical(&inputs.harness);
    if harness.trim().is_empty() {
        anyhow::bail!("seat setup needs a harness");
    }
    let resume_kind = session_resume(&harness);
    let resume_supported = !matches!(resume_kind, SessionResume::Unsupported);
    let data_home = inputs.edge.data_home.to_string_lossy().into_owned();
    let plugin_args = plugin_dir_args_with_data_home(&harness, &data_home);
    let card_args = crew_card_args_for(&harness, inputs.edge.card_path.as_deref());

    // Resume argv comes from the shared resume_args core (standalone +
    // resume flag + id), plus the seat's plugin and crew card. The only
    // tolerated gap is a Spawn derive for RecordedId without an id yet:
    // spawn proceeds (mint no-ops there) and the later resume reports it.
    let mut argv_resume = Vec::new();
    if resume_supported {
        let missing_id = inputs
            .harness_session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
            && matches!(resume_kind, SessionResume::RecordedId { .. });
        if !(missing_id && matches!(inputs.mode, SeatMode::Spawn)) {
            argv_resume =
                crate::seat_resume::resume_args(&harness, inputs.harness_session.as_deref())?;
        }
        argv_resume.extend(plugin_args.clone());
        argv_resume.extend(card_args.clone());
    }

    // Launch argv. Spawn runs the plan; resume replays the resume argv.
    // Order mirrors the old spawn arms exactly: plan, plugin, card,
    // boot prime, standalone first, session start + id last.
    let argv_launch = match inputs.mode {
        SeatMode::Resume => argv_resume.clone(),
        SeatMode::Spawn => {
            let mut argv = inputs.plan_args.clone();
            argv.extend(plugin_args);
            argv.extend(card_args);
            if crate::needs_in_arg_prime(&harness) && !inputs.has_peer_prime {
                argv.push(crate::boot_prime_line());
            }
            if let SessionResume::ChosenId { start, .. } = resume_kind {
                if let Some(standalone) = standalone_arg(&harness)
                    && !argv.iter().any(|a| a == standalone)
                {
                    argv.insert(0, standalone.to_string());
                }
                argv.push(start.to_string());
                let id = inputs.harness_session.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "seat setup for {harness} needs a session id (freshly minted at spawn)"
                    )
                })?;
                argv.push(id.trim().to_string());
            }
            argv
        }
    };

    // Seat-identity env comes from the stored spec at launch
    // (`pane_env_for_launch` with setup.env_model_pin, then
    // `prepare_seat_events` on `setup.spec()`); the spec below is the
    // single source every path builds and launches from.
    // The events wiring lives in the stored edge and is rebuilt on demand
    // via `spec()` — one construction, no duplicated paths to drift.
    Ok(SeatSetup {
        version: SETUP_VERSION,
        project_slug: inputs.project_slug.clone(),
        workspace: inputs.workspace.clone(),
        pin: inputs.pin.clone(),
        harness,
        harness_session: inputs.harness_session.clone(),
        env_model_pin: inputs.env_model_pin.clone(),
        mail_identity: inputs.mail_identity.clone(),
        resume_supported,
        argv_launch,
        argv_resume,
        edge: inputs.edge.clone(),
    })
}

/// Read every edge value `derive` needs. One place, so relaunch/resume can
/// never re-derive with a different edge shape than spawn used.
pub fn gather_edge(kind: &str, state_dir: &Path) -> EdgeSnapshot {
    let home = std::env::var("HOME").unwrap_or_default();
    let data_home = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(&home).join(".local/share"));
    let toron_mcp_url = crate::cmd::spawn::normalize_toron_mcp_url(
        &std::env::var("TORON_MCP_URL").unwrap_or_default(),
    );
    let opencode_plugin_package = format!(
        "file://{}",
        crate::harness_registry::opencode_plugin_path(&data_home).display()
    );
    let pi_operator_settings = (crate::harness_registry::events_client(kind)
        == crate::harness_registry::EventsClient::Plugin(
            crate::harness_registry::EventsPlugin::PiExtension,
        ))
    .then(|| {
        let path = std::path::Path::new(&home).join(".pi/agent/settings.json");
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::json!({})),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    });
    let card_path = crate::cmd::spawn::default_crew_card_path();
    EdgeSnapshot {
        state_dir: state_dir.to_path_buf(),
        data_home,
        toron_mcp_url,
        opencode_plugin_package,
        pi_operator_settings,
        card_path,
        delivery_log: None,
    }
}

/// Pin-keyed sidecar: findable from resume with only the pin (no slug needed,
/// so the registry stem never enters the lookup). Segments use the same rule
/// as the events paths (single owner: `spawn::sanitize_seat_segment`).
pub fn sidecar_path(state_dir: &Path, pin: &str) -> PathBuf {
    state_dir.join("seat-setups").join(format!(
        "{}.json",
        crate::cmd::spawn::sanitize_seat_segment(pin)
    ))
}

/// Persist the setup. Overwrites atomically; the next launch loads it.
pub fn persist(state_dir: &Path, setup: &SeatSetup) -> anyhow::Result<()> {
    let path = sidecar_path(state_dir, &setup.pin);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(setup)?;
    crate::project_state::write_atomic(&path, json.as_bytes())
        .map_err(|e| anyhow::anyhow!("write seat setup {}: {e:?}", path.display()))
}

/// Load a persisted setup. `Ok(None)` when no sidecar exists or it cannot be
/// read as this version (legacy seat, foreign or corrupt file: warn and let
/// the caller re-derive instead of misreading it).
pub fn load(state_dir: &Path, pin: &str) -> anyhow::Result<Option<SeatSetup>> {
    let path = sidecar_path(state_dir, pin);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            eprintln!(
                "flywheel: warn: cannot read seat setup {}: {e:#}",
                path.display()
            );
            return Ok(None);
        }
    };
    let setup: SeatSetup = match serde_json::from_str(&raw) {
        Ok(setup) => setup,
        Err(e) => {
            eprintln!(
                "flywheel: warn: corrupt seat setup {} ({e}); re-deriving",
                path.display()
            );
            return Ok(None);
        }
    };
    if setup.version != SETUP_VERSION {
        eprintln!(
            "flywheel: warn: seat setup {} is v{}, this binary reads v{SETUP_VERSION}; re-deriving",
            path.display(),
            setup.version
        );
        return Ok(None);
    }
    if setup.pin != pin {
        eprintln!(
            "flywheel: warn: seat setup {} names {}; re-deriving",
            path.display(),
            setup.pin
        );
        return Ok(None);
    }
    Ok(Some(setup))
}

/// Where the spawn-time delivery log path was recorded for live-proof seats
/// (bd-0jaqn S17, gate 42): `delivery-log-path` inside the seat root. This is
/// the read half, moved here from the spawn edge; the write half died with
/// per-path derivation (the setup sidecar carries the path now).
fn legacy_delivery_log_path(state_dir: &Path, project: &str, pin: &str) -> std::path::PathBuf {
    state_dir
        .join("mcp-events")
        .join(crate::cmd::spawn::sanitize_seat_segment(project))
        .join(crate::cmd::spawn::sanitize_seat_segment(pin))
        .join("delivery-log-path")
}

/// Recover a seat's spawn-time delivery log without the live-proof flag, from
/// the sidecar a gate-42-era spawn wrote. A stale sidecar pointing at a
/// deleted dir reads as absent, so the plugin never logs into the void.
fn legacy_delivery_log(state_dir: &Path, slug: &str, pin: &str) -> Option<PathBuf> {
    let sidecar = legacy_delivery_log_path(state_dir, slug, pin);
    std::fs::read_to_string(&sidecar)
        .ok()
        .map(|s| std::path::PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .filter(|p| p.parent().is_some_and(|d| d.is_dir()))
}

/// Derive a setup from a registry entry with an explicit slug (never the
/// stem) plus fresh edge values. Used when no sidecar exists yet: first
/// relaunch/resume after this lands, then never again.
pub fn legacy(
    entry: &crate::state::SpawnEntry,
    slug: &str,
    state_dir: &Path,
    edge: &EdgeSnapshot,
) -> anyhow::Result<SeatSetup> {
    if slug.trim().is_empty() {
        anyhow::bail!("seat setup needs a project slug, never the registry stem");
    }
    let harness = entry
        .harness
        .clone()
        .filter(|h| !h.trim().is_empty())
        .ok_or_else(|| {
            let pin = entry.mail_identity.as_deref().unwrap_or("?");
            anyhow::anyhow!("seat {pin} recorded no harness")
        })?;
    let pin = entry
        .mail_identity
        .clone()
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("legacy seat has no mail identity to key on"))?;
    let mut edge = edge.clone();
    edge.state_dir = state_dir.to_path_buf();
    if edge.delivery_log.is_none() {
        edge.delivery_log = legacy_delivery_log(state_dir, slug, &pin);
    }
    let inputs = SeatInputs {
        project_slug: slug.to_string(),
        pin,
        harness,
        mode: SeatMode::Resume,
        harness_session: entry.harness_session.clone(),
        env_model_pin: entry.model_pin.clone(),
        mail_identity: entry.mail_identity.clone(),
        plan_args: vec![],
        has_peer_prime: false,
        workspace: None,
        edge,
    };
    derive(&inputs)
}

/// Load the setup for a pin, or derive-and-persist it when the seat predates
/// setup tracking. `stem` is the registry file stem (lookup key only);
/// `cli_slug` is the CLI project when the caller has one (relaunch), `None`
/// on resume. Entry's recorded session wins over a stale persisted one and
/// is persisted back. Anything unresolvable is a loud refusal, never a stem
/// guess and never a silent default.
pub fn setup_for_pin(
    state_dir: &Path,
    registry_root: &Path,
    stem: &str,
    entry: &crate::state::SpawnEntry,
    cli_slug: Option<&str>,
    edge: &EdgeSnapshot,
) -> anyhow::Result<SeatSetup> {
    let pin = entry
        .mail_identity
        .clone()
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("seat has no mail identity to key on"))?;
    if let Some(mut setup) = load(state_dir, &pin)? {
        if let Some(slug) = cli_slug
            && setup.project_slug != slug
        {
            eprintln!(
                "flywheel: warn: seat {pin} sidecar names {}, caller says {slug}; re-deriving",
                setup.project_slug
            );
            let setup = legacy(entry, slug, state_dir, edge)?;
            persist(state_dir, &setup)?;
            return Ok(setup);
        }
        let harness = entry
            .harness
            .clone()
            .filter(|h| !h.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("seat {pin} recorded no harness"))?;
        if crate::harness_registry::canonical(&harness) != setup.harness {
            anyhow::bail!(
                "seat {pin} changed harness (setup says {}, registry says {harness}); refusing to launch a mixed seat",
                setup.harness
            );
        }
        if let Some(recorded) = entry.harness_session.as_deref()
            && setup.harness_session.as_deref() != Some(recorded)
        {
            setup.harness_session = Some(recorded.to_string());
            persist(state_dir, &setup)?;
        }
        return Ok(setup);
    }
    let slug = match cli_slug {
        Some(slug) => slug.to_string(),
        None => resolve_slug_for_stem(registry_root, stem).ok_or_else(|| {
            anyhow::anyhow!(
                "seat {pin} predates setup tracking and its workspace key cannot be resolved to a project; relaunch the seat with an explicit project so its setup is derived and persisted"
            )
        })?,
    };
    let setup = legacy(entry, &slug, state_dir, edge)?;
    persist(state_dir, &setup)?;
    Ok(setup)
}

/// Resolve a registry stem back to its project slug by recomputing keys over
/// the workspace root's subdirectories. Exact match only (full-path hash is
/// recomputed, never guessed). A stem without the hashed suffix IS its slug
/// (the key function passes bare slugs through); a hashed stem with no
/// matching directory is unresolvable — the caller must refuse loudly.
pub fn resolve_slug_for_stem(root: &Path, stem: &str) -> Option<String> {
    if stem.trim().is_empty() {
        return None;
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        for child in entries.flatten() {
            let name = child.file_name().to_string_lossy().into_owned();
            if child.file_type().ok()?.is_dir()
                && crate::state::spawn_registry_key_with(root, &name) == stem
            {
                return Some(name);
            }
        }
    }
    // No contributor directory: a stem without the `{base}-{8hex}` shape is
    // the bare slug itself (key passthrough). Anything else is unresolvable.
    if !is_hashed_stem(stem) {
        return Some(stem.to_string());
    }
    None
}

fn is_hashed_stem(s: &str) -> bool {
    s.len() > 9
        && s.as_bytes()[s.len() - 9] == b'-'
        && s[s.len() - 8..].chars().all(|c| c.is_ascii_hexdigit())
}

/// Wake-state file for a workspace. Single owner; `doorbell` delegates here.
pub fn wake_state_file(state_dir: &Path, workspace: &str) -> PathBuf {
    state_dir.join(format!("doorbell-wake-{workspace}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_edge(state_dir: &Path) -> EdgeSnapshot {
        EdgeSnapshot {
            state_dir: state_dir.to_path_buf(),
            data_home: state_dir.join("data"),
            toron_mcp_url: "http://127.0.0.1:18080/mcp".to_string(),
            opencode_plugin_package: "file:///tmp/fake-mcp-events".to_string(),
            pi_operator_settings: None,
            card_path: None,
            delivery_log: None,
        }
    }

    fn spawn_inputs(state_dir: &Path, session: &str) -> SeatInputs {
        SeatInputs {
            project_slug: "seatproj".to_string(),
            pin: "PinB".to_string(),
            harness: "opencode".to_string(),
            mode: SeatMode::Spawn,
            harness_session: Some(session.to_string()),
            env_model_pin: Some("openai/gpt-5.2".to_string()),
            mail_identity: Some("PinB".to_string()),
            plan_args: vec!["--session".to_string(), session.to_string()],
            has_peer_prime: true,
            workspace: Some("seatproj-ws".to_string()),
            edge: test_edge(state_dir),
        }
    }

    fn tmp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "flywheel-setup-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).expect("tmp root");
        root
    }

    /// bd-01q9d via the gate-45 mechanism: a rebind/derived spawn plan keeps
    /// the recorded session instead of minting a fresh one — the conversation
    /// is context. Breaks if `setup_for_spawn_plan` drops the recorded id.
    #[test]
    fn spawn_plan_keeps_the_recorded_session() {
        let setup = setup_for_spawn_plan(SpawnPlanInputs {
            project_slug: "seatproj".to_string(),
            pin: "PinS".to_string(),
            harness: "opencode".to_string(),
            plan_args: vec!["--standalone".to_string()],
            env_model_pin: None,
            mail_identity: Some("PinS".to_string()),
            harness_session: Some("ses-old-123".to_string()),
            workspace: None,
            persist_sidecar: false,
        })
        .expect("derive");
        for (name, argv) in [
            ("launch", &setup.argv_launch),
            ("resume", &setup.argv_resume),
        ] {
            assert!(
                argv.windows(2)
                    .any(|w| w[0] == "--session" && w[1] == "ses-old-123"),
                "{name} argv must reopen the recorded session: {argv:?}"
            );
        }
    }

    /// bd-0jaqn gate 45: the compiler gate. SeatLaunch builds only from a
    /// setup (private field, no other constructor): spawn carries the plan
    /// argv, resume carries the recorded-session argv, both private-server
    /// first. There is no way to spell a bare launch through this type.
    #[test]
    fn seat_launch_builds_only_from_a_setup() {
        let dir = tmp_root("seat-launch");
        let setup = derive(&spawn_inputs(&dir, "ses-b-1")).expect("derive");
        assert_eq!(SeatLaunch::spawn(&setup).into_argv(), setup.argv_launch);
        assert_eq!(SeatLaunch::resume(&setup).into_argv(), setup.argv_resume);
        assert_eq!(
            setup.argv_launch.first().map(String::as_str),
            Some("--standalone"),
            "spawn launches a private server: {:?}",
            setup.argv_launch
        );
        assert_eq!(
            setup.argv_resume.first().map(String::as_str),
            Some("--standalone"),
            "resume relaunches a private server: {:?}",
            setup.argv_resume
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-0jaqn: one value. Spawn-mode and resume-mode derivation from the
    /// same seat must agree on every launch field; only the launch argv
    /// differs (plan prefix vs resume flag), and the resume argv is identical.
    #[test]
    fn spawn_and_resume_modes_agree_field_by_field() {
        let dir = tmp_root("equiv");
        let spawn = spawn_inputs(&dir, "ses-b-1");
        let mut resume = spawn_inputs(&dir, "ses-b-1");
        resume.mode = SeatMode::Resume;
        resume.plan_args = vec![];
        let from_spawn = derive(&spawn).expect("spawn derive");
        let from_resume = derive(&resume).expect("resume derive");
        assert_eq!(from_spawn.project_slug, "seatproj");
        assert_eq!(from_spawn.pin, from_resume.pin);
        assert_eq!(from_spawn.harness, from_resume.harness);
        assert_eq!(
            from_spawn.harness_session, from_resume.harness_session,
            "the recorded session is the mint, byte for byte"
        );
        assert_eq!(from_spawn.env_model_pin, from_resume.env_model_pin);
        assert_eq!(
            from_spawn.argv_resume, from_resume.argv_resume,
            "both paths relaunch with the same argv"
        );
        assert_eq!(
            from_spawn.spec(),
            from_resume.spec(),
            "events wiring agrees"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-0jaqn: two seats in one project never share state. Relaunching B
    /// must not touch A's token, paths, delivery log or sidecar.
    #[test]
    fn two_seats_do_not_share_state() {
        let dir = tmp_root("isolation");
        let mut a = spawn_inputs(&dir, "ses-a-1");
        a.pin = "PinA".to_string();
        a.mail_identity = Some("PinA".to_string());
        let mut b = spawn_inputs(&dir, "ses-b-1");
        b.pin = "PinB".to_string();
        b.mail_identity = Some("PinB".to_string());
        let setup_a = derive(&a).expect("derive A");
        let setup_b = derive(&b).expect("derive B");
        assert_ne!(setup_a.harness_session, setup_b.harness_session);
        assert_ne!(
            setup_a.spec(),
            setup_b.spec(),
            "seat identity (pin, paths, delivery log) differs"
        );
        assert_eq!(setup_a.spec().project, "seatproj");
        assert_ne!(setup_a.spec().pin, setup_b.spec().pin);
        persist(&dir, &setup_a).expect("persist A");
        persist(&dir, &setup_b).expect("persist B");
        assert_ne!(sidecar_path(&dir, "PinA"), sidecar_path(&dir, "PinB"));
        let loaded_b = load(&dir, "PinB").expect("load B").expect("present");
        assert_eq!(loaded_b, setup_b, "B loads exactly what spawn derived");
        let loaded_a = load(&dir, "PinA").expect("load A").expect("present");
        assert_eq!(loaded_a, setup_a, "A untouched by B's persist");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fixture_entry() -> crate::state::SpawnEntry {
        let mut row = crate::state::SpawnEntry::profiled(
            "block:old-b",
            "flywheel-seatproj-oc2",
            "coder",
            "opencode",
            Some("PinB".to_string()),
        );
        row.harness_session = Some("ses-b-1".to_string());
        row.model_pin = Some("openai/gpt-5.2".to_string());
        row
    }

    /// bd-0jaqn legacy fallback: no sidecar yet, so derive from the registry
    /// entry with the slug (never the stem), then persist. The next load hits
    /// the sidecar.
    #[test]
    fn legacy_fallback_derives_from_entry_with_slug_then_persists() {
        let dir = tmp_root("legacy");
        let entry = fixture_entry();
        let edge = test_edge(&dir);
        let setup = legacy(&entry, "seatproj", &dir, &edge).expect("legacy derive");
        assert_eq!(setup.project_slug, "seatproj");
        assert_eq!(setup.harness_session.as_deref(), Some("ses-b-1"));
        assert_eq!(
            setup.spec().project,
            "seatproj",
            "events wiring names the slug"
        );
        assert_eq!(
            setup.env_model_pin.as_deref(),
            Some("openai/gpt-5.2"),
            "the recorded model pin survives"
        );
        persist(&dir, &setup).expect("persist legacy");
        let loaded = load(&dir, "PinB").expect("load").expect("present");
        assert_eq!(
            loaded, setup,
            "legacy result round-trips through the sidecar"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-0jaqn: an unresolvable stem is a loud refusal, never a stem guess.
    /// Guessing the stem as the slug strands the seat on phantom dirs.
    #[test]
    fn legacy_refuses_unresolvable_stem_without_guessing() {
        let dir = tmp_root("noguess");
        assert_eq!(
            resolve_slug_for_stem(&dir, "seatproj-deadbeef"),
            None,
            "a hashed stem with no contributor dir is unresolvable"
        );
        let entry = fixture_entry();
        let edge = test_edge(&dir);
        let err = setup_for_pin(&dir, &dir, "seatproj-deadbeef", &entry, None, &edge)
            .expect_err("legacy without slug or resolvable stem must refuse");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("PinB") && !msg.contains("seatproj-deadbeef"),
            "refusal names the pin and a remedy, never spends the stem: {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-0jaqn: a stem produced by the registry key inverts to its slug by
    /// recomputation over the workspace root. Exact match only; a bare slug
    /// with no hash suffix is already itself.
    #[test]
    fn resolve_slug_for_stem_round_trips_registry_key() {
        let root = tmp_root("invert");
        std::fs::create_dir_all(root.join("seatproj")).expect("ws dir");
        let stem = crate::state::spawn_registry_key_with(&root, "seatproj");
        assert_ne!(stem, "seatproj", "fixture must hash the stem");
        assert_eq!(
            resolve_slug_for_stem(&root, &stem),
            Some("seatproj".to_string())
        );
        assert_eq!(resolve_slug_for_stem(&root, "other-deadbeef"), None);
        assert_eq!(
            resolve_slug_for_stem(&root, "plainproj"),
            Some("plainproj".to_string()),
            "a bare slug with no hash suffix is already itself"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// bd-0jaqn gate 42, moved: a relaunch runs without the live-proof flag,
    /// but the seat keeps the delivery-log path spawn wired (now via the
    /// persisted setup instead of the delivery-log sidecar read).
    #[test]
    fn relaunch_without_the_flag_recovers_the_seats_delivery_log() {
        let dir = tmp_root("delivery");
        let logs = dir.join("delivery-logs");
        std::fs::create_dir_all(&logs).expect("logs dir");
        // Pre-setup seat: only the old delivery-log sidecar exists (what a
        // gate-42-era spawn wrote when the flag was set).
        let log_path = logs.join("seatproj-PinB.jsonl");
        let sidecar = legacy_delivery_log_path(&dir, "seatproj", "PinB");
        std::fs::create_dir_all(sidecar.parent().expect("parent")).expect("seat root");
        std::fs::write(&sidecar, log_path.to_string_lossy().as_bytes()).expect("old sidecar");
        let entry = fixture_entry();
        let edge = test_edge(&dir);
        let setup = legacy(&entry, "seatproj", &dir, &edge).expect("legacy derive");
        assert_eq!(
            setup.edge.delivery_log.as_deref(),
            Some(log_path.as_path()),
            "legacy recovers the spawn-time log path without the flag"
        );
        persist(&dir, &setup).expect("persist");
        // Fresh process, no flag: the loaded setup still logs to the file.
        let reloaded = load(&dir, "PinB").expect("load").expect("present");
        assert_eq!(
            reloaded.edge.delivery_log.as_deref(),
            Some(log_path.as_path()),
            "relaunch keeps the spawn-time log path"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-0jaqn: the seat's own cursor. The doorbell reads the pin's wake
    /// cursor through the setup's identity, never a caller-derived path.
    #[test]
    fn doorbell_cursor_comes_from_setup_identity() {
        let dir = tmp_root("cursor");
        let entry = fixture_entry();
        let edge = test_edge(&dir);
        let mut setup = legacy(&entry, "seatproj", &dir, &edge).expect("legacy derive");
        setup.workspace = Some("seatproj-ws".to_string());
        let wake = serde_json::json!({
            "since_by_pin": {"PinB": "2026-12-09T01:00:00.000000Z"}
        });
        std::fs::write(
            wake_state_file(&dir, "seatproj-ws"),
            serde_json::to_string(&wake).expect("wake json"),
        )
        .expect("write wake state");
        assert_eq!(
            wake_state_file(&dir, "seatproj-ws"),
            crate::doorbell::wake_state_file(&dir, "seatproj-ws"),
            "one owner for the wake-state path"
        );
        let got = setup
            .cursor_us(&dir, "seatproj-ws")
            .expect("cursor resolves through setup");
        assert_eq!(
            crate::doorbell::pin_cursor_us(&dir, "seatproj-ws", "PinB"),
            Some(got),
            "doorbell reads the same cursor the setup resolves"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-0jaqn: the hook-reported session wins over a stale persisted one
    /// and is persisted back, so relaunch reopens the live conversation.
    #[test]
    fn entry_session_wins_over_stale_setup_session() {
        let dir = tmp_root("refresh");
        let edge = test_edge(&dir);
        let mut entry = fixture_entry();
        entry.harness_session = None;
        let old = SeatInputs {
            project_slug: "seatproj".to_string(),
            pin: "PinB".to_string(),
            harness: "opencode".to_string(),
            mode: SeatMode::Spawn,
            harness_session: Some("ses-stale-0".to_string()),
            env_model_pin: None,
            mail_identity: Some("PinB".to_string()),
            plan_args: vec![],
            has_peer_prime: true,
            workspace: None,
            edge: test_edge(&dir),
        };
        persist(&dir, &derive(&old).expect("stale setup")).expect("persist stale");
        entry.harness_session = Some("ses-b-2".to_string());
        let setup = setup_for_pin(
            &dir,
            &dir,
            "seatproj-deadbeef",
            &entry,
            Some("seatproj"),
            &edge,
        )
        .expect("refresh");
        assert_eq!(
            setup.harness_session.as_deref(),
            Some("ses-b-2"),
            "the hook-reported session wins over the stale persisted one"
        );
        let reloaded = load(&dir, "PinB").expect("load").expect("present");
        assert_eq!(
            reloaded.harness_session.as_deref(),
            Some("ses-b-2"),
            "the win is persisted back"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
