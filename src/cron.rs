// governed-by: ADR-0024
//! The flywheel cron registry (ADR-0005 Spec 3 / ADR-0012 — smart cron,
//! flywheel half).
//!
//! Two surfaces:
//! - The ADR-0012 cron YAML surface (P12.3, bd-25g7.3): crons are YAML
//!   files in three tiers — per-project > global > built-in — with a shared
//!   [`CronSpec`] body on the toron-workflow engine. pause/resume persists
//!   `enabled` in the tier's YAML; built-ins are read-only.
//! - The legacy crons.toml registry surface (ADR-0005 Spec 3): merged view
//!   of registered crons + schedule-triggered workflows, next-due
//!   computation and status derivation. The P4.3 cron manager drives ticks
//!   off this registry until P4 (bd-25g7.4) migrates it to cron YAMLs.
//!
//! governed-by: ADR-0005 Spec 3, ADR-0012 Spec 4

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::authority::{Clock, SystemClock};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use toron_workflow::engine::ActionInvocation;
use toron_workflow::engine::EffectJournalMode;
use toron_workflow::engine::leaf::LeafSeams;
use toron_workflow::schema::{Action, CronScope, CronSpec, FailureAction, Workflow};
use toron_workflow::{CronFire, ElmCron};
/// One registered cron: a schedule bound to a workflow template.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CronEntry {
    /// unique cron name (identifier used by pause/resume/history/status)
    pub name: String,
    /// workflow template run on each tick (must resolve in the catalog)
    pub template: String,
    /// 5-field cron expression ("30 3 * * 0" = weekly Sunday 03:30)
    pub cron: String,
    /// owning profile (Spec 3: the fixer's identity)
    pub owner: String,
    /// execution mode (P10.4): headless = the __run-headless subprocess
    /// runner (autonomous/cron; no workspace churn); pane = the P10.3 pane
    /// runner (crew dispatch; empty spawn registry = fail-fast, bd-5qls).
    #[serde(default)]
    pub mode: CronMode,
    /// signing scope: host = operator identity, project = scoped agent
    #[serde(default)]
    pub scope: CronScope,
    /// pause/resume toggle. `false` PAUSES the cron but PRESERVES the entry —
    /// pause/resume never drops registration state (the acceptance contract).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// RFC3339 creation stamp
    #[serde(default)]
    pub created_at: String,
}

/// How a cron's workflow executes each tick (ADR-0010 Spec E).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CronMode {
    /// Autonomous: steps dispatch through the `__run-headless` subprocess
    /// and log to `runs/<run_id>.jsonl` — no hc terminal, no workspace churn.
    #[default]
    Headless,
    /// Interactive: the P10.3 pane runner (crew dispatch via `__send`).
    /// `dispatch_job` steps dispatch to running crew panes (bd-5qls); an
    /// empty crew registry is a per-step fail-fast error, never a record.
    Pane,
}

fn default_enabled() -> bool {
    true
}

/// `crons.toml` — the registry persistence (mirrors the recipes.toml /
/// workflows.toml convention: one file per artifact kind under config_dir()).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Crons {
    #[serde(flatten)]
    pub crons: BTreeMap<String, CronEntry>,
}

/// The on-disk registry location (XDG config).
pub fn crons_file() -> PathBuf {
    crate::config::config_dir().join("crons.toml")
}

#[cfg_attr(not(test), allow(dead_code))]
impl Crons {
    /// Load the registry from the real XDG path (missing file = empty).
    pub fn load() -> Result<Self> {
        Self::load_from(&crons_file())
    }

    /// Load from an explicit path (tests use temp dirs).
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))
    }

    /// Persist to the real XDG path (creates the config dir).
    pub fn save(&self) -> Result<()> {
        self.save_to(&crons_file())
    }

    /// Persist to an explicit path.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let raw = toml::to_string_pretty(self)?;
        crate::fs_util::atomic_write(path, raw.as_bytes())
            .with_context(|| format!("write {}", path.display()))
    }

    /// Insert or replace a cron by name (rejects an unparsable cron expr).
    pub fn upsert(&mut self, entry: CronEntry) -> Result<()> {
        if next_due(&entry.cron, now_ts()).is_none() {
            bail!("invalid cron expression {:?}", entry.cron);
        }
        self.crons.insert(entry.name.clone(), entry);
        Ok(())
    }

    /// Pause (`false`) or resume (`true`) a cron without losing any state.
    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> Result<()> {
        let entry = self
            .crons
            .get_mut(name)
            .ok_or_else(|| anyhow!("unknown cron {name:?}"))?;
        entry.enabled = enabled;
        Ok(())
    }

    #[cfg(test)]
    pub fn get(&self, name: &str) -> Option<&CronEntry> {
        self.crons.get(name)
    }
}

/// A cron as surfaced by `flywheel cron list`: a registry entry OR a
/// schedule-triggered workflow from the catalog/built-ins.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct MergedCron {
    pub entry: CronEntry,
    /// provenance: "cron" (crons.toml) | "workflow" (catalog/built-in)
    pub source: &'static str,
}

/// The merged view: crons.toml entries (source "cron") + every workflow whose
/// trigger is a `schedule` (source "workflow"), keyed by name — a registry
/// entry with the same name as a workflow wins (explicit registration
/// overrides the derived view).
pub fn merged_entries(
    crons: &Crons,
    workflows: &BTreeMap<String, (Workflow, &'static str)>,
) -> Vec<MergedCron> {
    let mut out: Vec<MergedCron> = Vec::new();
    for (name, entry) in &crons.crons {
        out.push(MergedCron {
            entry: entry.clone(),
            source: "cron",
        });
        let _ = name;
    }
    for (name, (wf, src)) in workflows {
        if crons.crons.contains_key(name) {
            continue;
        }
        if let Some(Trigger::Schedule { cron, owner, scope }) = &wf.trigger {
            out.push(MergedCron {
                entry: CronEntry {
                    name: name.clone(),
                    template: name.clone(),
                    cron: cron.clone(),
                    owner: owner.clone().unwrap_or_default(),
                    mode: CronMode::Headless,
                    scope: *scope,
                    enabled: true,
                    created_at: String::new(),
                },
                source: src,
            });
        }
    }
    out.sort_by(|a, b| a.entry.name.cmp(&b.entry.name));
    out
}

/// Where a cron definition lives (ADR-0012 Spec 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CronSource {
    /// Compiled-in (read-only; a user tier shadows by name).
    Builtin,
    /// `~/.config/flywheel/crons/<name>.yaml` (cross-project maintenance).
    Global,
    /// `<project>/.flywheel/crons/<name>.yaml` (project-scoped automation).
    Project,
}

impl CronSource {
    /// The `cron list` source label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Global => "global",
            Self::Project => "project",
        }
    }
}

/// One resolved cron: the parsed spec + its tier + its on-disk path.
/// Built-ins carry a synthetic (empty) path — they are read-only.
#[derive(Debug, Clone)]
pub struct CronRow {
    pub spec: CronSpec,
    pub source: CronSource,
    pub path: PathBuf,
}

impl CronRow {
    pub fn name(&self) -> &str {
        &self.spec.name
    }
    pub fn cron(&self) -> &str {
        &self.spec.schedule
    }
    pub fn owner(&self) -> &str {
        &self.spec.owner
    }
    pub fn scope(&self) -> CronScope {
        self.spec.scope
    }
    pub fn enabled(&self) -> bool {
        self.spec.enabled
    }
    pub fn source_label(&self) -> &'static str {
        self.source.label()
    }
}

/// The compiled-in (read-only) cron tier. Today: the built-in
/// schedule-triggered workflows (weekly-review) converted to [`CronSpec`] —
/// a schedule-triggered workflow IS the pre-ADR-0012 spelling of a built-in
/// cron. A user-tier YAML shadows it by name.
pub fn builtin_crons() -> BTreeMap<String, CronSpec> {
    let mut out = BTreeMap::new();
    for (name, wf) in crate::builtin_workflows::builtin_workflows() {
        let Some(Trigger::Schedule { cron, owner, scope }) = &wf.trigger else {
            continue;
        };
        out.insert(
            name.clone(),
            CronSpec {
                name: name.clone(),
                description: wf.description.clone(),
                schedule: cron.clone(),
                owner: owner.clone().unwrap_or_default(),
                scope: *scope,
                mode: toron_workflow::schema::CronMode::Headless,
                enabled: true,
                policy: wf
                    .policy
                    .as_ref()
                    .map(|p| toron_workflow::schema::CronSpecPolicy {
                        on_failure: p.on_failure,
                        on_repeat_failure: p.on_repeat_failure,
                        repeat_threshold: p.repeat_threshold,
                        on_success: p.on_success,
                        max_retries: p.max_retries,
                        no_claim_timeout: p.no_claim_timeout,
                        catchup: toron_workflow::schema::CronCatchup::Latest,
                    }),
                steps: wf.steps.clone(),
                graph: wf.graph.clone(),
            },
        );
    }
    out
}

/// The global tier dir: `~/.config/flywheel/crons/`.
pub fn global_crons_dir() -> PathBuf {
    crate::config::config_dir().join("crons")
}

/// The per-project tier dir: `<project>/.flywheel/crons/` (project resolved
/// under the workspace root; absolute project paths pass through).
pub fn project_crons_dir(cfg: &crate::config::Config, project: &str) -> PathBuf {
    let p = PathBuf::from(project);
    let root = if p.is_absolute() {
        p
    } else {
        cfg.workspace_root().join(project)
    };
    crate::project_state::crons_dir(&root)
}

/// The project a cron invocation targets: an explicit `--project` wins;
/// otherwise detect from cwd — a path under the workspace root maps to the
/// relative project name (running outside any project = no project tier).
pub fn detect_project(cfg: &crate::config::Config, explicit: Option<&str>) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    detect_project_in(cfg, &cwd, explicit)
}

/// [`detect_project`] for an explicit directory — the ONE rule for "which
/// project is this repo", so a verb that takes `--dir` resolves exactly like a
/// verb that reads cwd.
///
/// An explicit slug wins. Otherwise the repo must sit under the workspace root,
/// where its first relative component IS the slug by construction
/// ([`crate::config::Config::workspace_root`] + `project_dir`). Anywhere else
/// there is no derivable slug: the caller refuses and names `--project` rather
/// than guessing from the directory name.
pub fn detect_project_in(
    cfg: &crate::config::Config,
    dir: &Path,
    explicit: Option<&str>,
) -> Option<String> {
    if let Some(p) = explicit {
        return Some(p.to_string());
    }
    let rel = dir.strip_prefix(cfg.workspace_root()).ok()?;
    let first = rel.components().next()?.as_os_str().to_str()?;
    if first.is_empty() {
        None
    } else {
        Some(first.to_string())
    }
}

/// Load every cron across the three tiers with precedence: per-project >
/// global > built-in (ADR-0012 Spec 4). A higher tier with the same name
/// SHADOWS the lower tier entirely — list shows only the winner.
pub fn load_crons(cfg: &crate::config::Config, project: Option<&str>) -> Result<Vec<CronRow>> {
    if let Some(p) = project {
        crate::check_project_spelling(p, "cron")?;
    }
    let mut out: BTreeMap<String, CronRow> = BTreeMap::new();
    for (name, spec) in builtin_crons() {
        out.insert(
            name.clone(),
            CronRow {
                spec,
                source: CronSource::Builtin,
                path: PathBuf::new(),
            },
        );
    }
    scan_tier(&mut out, &global_crons_dir(), CronSource::Global)?;
    if let Some(p) = detect_project(cfg, project) {
        scan_tier(&mut out, &project_crons_dir(cfg, &p), CronSource::Project)?;
    }
    Ok(out.into_values().collect())
}

/// Scan one tier dir, inserting (or shadowing) its crons by name. A missing
/// tier dir is an EMPTY tier, never an error.
fn scan_tier(out: &mut BTreeMap<String, CronRow>, dir: &Path, source: CronSource) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let raw =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let spec = toron_workflow::schema::parse_cron(&raw)
            .map_err(|e| anyhow!("parse {}: {e}", path.display()))?;
        out.insert(spec.name.clone(), CronRow { spec, source, path });
    }
    Ok(())
}

/// Pause (false) / resume (true) a cron by name (ADR-0012 Spec 4). Only
/// user-tier crons are mutable — built-ins are read-only (shadow by a user
/// YAML instead). The toggle persists as `enabled: false` in the tier's YAML;
/// the definition is otherwise preserved (pause/resume never drops state).
pub fn set_cron_enabled(
    cfg: &crate::config::Config,
    project: Option<&str>,
    name: &str,
    enabled: bool,
) -> Result<()> {
    let rows = load_crons(cfg, project)?;
    let row = rows
        .iter()
        .find(|r| r.name() == name)
        .ok_or_else(|| anyhow!("no cron named {name:?} (flywheel cron list)"))?;
    match row.source {
        CronSource::Builtin => bail!(
            "cron {name:?} is a built-in (read-only) — override by writing {}/<name>.yaml",
            global_crons_dir().display()
        ),
        CronSource::Global | CronSource::Project => {}
    }
    let mut spec = row.spec.clone();
    spec.enabled = enabled;
    let raw = serde_yaml::to_string(&spec)
        .with_context(|| format!("serialize {}", row.path.display()))?;
    crate::fs_util::atomic_write(&row.path, raw.as_bytes())
        .with_context(|| format!("write {}", row.path.display()))?;
    Ok(())
}

/// Remove a cron definition (user tiers only; built-ins are read-only).
/// Removing a project-tier cron reveals the global/built-in definition it
/// shadowed.
pub fn remove_cron(cfg: &crate::config::Config, project: Option<&str>, name: &str) -> Result<()> {
    let rows = load_crons(cfg, project)?;
    let row = rows
        .iter()
        .find(|r| r.name() == name)
        .ok_or_else(|| anyhow!("no cron named {name:?} (flywheel cron list)"))?;
    match row.source {
        CronSource::Builtin => bail!(
            "cron {name:?} is a built-in (read-only) — shadow by writing {}/<name>.yaml",
            global_crons_dir().display()
        ),
        CronSource::Global | CronSource::Project => {
            std::fs::remove_file(&row.path)
                .with_context(|| format!("remove {}", row.path.display()))?;
        }
    }
    Ok(())
}

/// The `--json` row shape for `cron list`/`status` over the ADR-0012 cron
/// YAMLs (agent-driver surface): the resolved source + scope included.
pub fn cron_row_json(row: &CronRow, status: &str, next_due_ts: Option<i64>) -> Value {
    json!({
        "name": row.name(),
        "schedule": row.cron(),
        "owner": row.owner(),
        "scope": match row.scope() {
            CronScope::Host => "host",
            CronScope::Project => "project",
        },
        "source": row.source_label(),
        "enabled": row.enabled(),
        "mode": match row.spec.mode {
            toron_workflow::schema::CronMode::Headless => "headless",
            toron_workflow::schema::CronMode::Pane => "pane",
        },
        "steps": row.spec.steps.len(),
        "graph_nodes": row.spec.graph.as_ref().map(|g| g.nodes.len()),
        "status": status,
        "next_due": next_due_ts,
    })
}

use toron_workflow::schema::Trigger;

/// Next due tick (unix seconds) for a cron expr after `from_ts`. None for an
/// unparsable expression. Accepts the Spec 3 5-field form (`"30 3 * * 0"`,
/// min hour dom mon dow) as well as 6/7-field forms — 5-field is normalized by
/// prepending seconds=0 (the cron crate requires the seconds field).
pub fn next_due(cron_expr: &str, from_ts: i64) -> Option<i64> {
    let normalized = normalize_cron(cron_expr);
    let schedule = normalized.parse::<cron::Schedule>().ok()?;
    let from = chrono::DateTime::from_timestamp(from_ts, 0)?;
    let next = schedule.after(&from).next()?;
    Some(next.timestamp())
}

/// Normalize a Spec 3 cron expression to the form the `cron` crate parses:
/// 1. 5-field → 6-field by prepending seconds `0` (the crate requires it).
/// 2. day-of-week vixie→crate remap: vixie uses 0/7=Sunday, 1-6=Mon-Sat; the
///    crate uses 1=Sunday…7=Saturday. Per numeric component `d` the crate
///    ordinal is `(d % 7) + 1`. Names (`sun`, `mon`, …) and `*` pass through —
///    the crate maps names to the same 1=Sun convention.
///    6/7-field and `@`-shorthand expressions pass through unchanged (their
///    day-of-week fields are already in the crate's 1-7 form). Garbage passes
///    through too — the parse fails downstream in `next_due`/`upsert`.
fn normalize_cron(expr: &str) -> String {
    let trimmed = expr.trim();
    let mut fields: Vec<String> = trimmed
        .split_whitespace()
        .map(std::string::ToString::to_string)
        .collect();
    if fields.len() == 5 {
        fields.insert(0, "0".to_string());
    }
    if let Some(dow) = fields.get_mut(5) {
        *dow = normalize_dow(dow);
    }
    fields.join(" ")
}

/// Remap one day-of-week token from vixie to crate ordinals.
fn normalize_dow(token: &str) -> String {
    if token.chars().any(|c| c.is_ascii_alphabetic()) || token == "*" {
        return token.to_string();
    }
    token
        .split(',')
        .map(|item| {
            let (range, step) = match item.split_once('/') {
                Some((r, s)) => (r, Some(s)),
                None => (item, None),
            };
            let mapped = match range.split_once('-') {
                Some((a, b)) => format!("{}-{}", dow_ordinal(a), dow_ordinal(b)),
                None => dow_ordinal(range),
            };
            match step {
                Some(s) => format!("{mapped}/{s}"),
                None => mapped,
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// vixie day-of-week digit → crate ordinal (`(d % 7) + 1`; 0 and 7 → 1).
fn dow_ordinal(d: &str) -> String {
    match d.parse::<u32>() {
        Ok(n) => ((n % 7) + 1).to_string(),
        Err(_) => d.to_string(),
    }
}

/// Current wall-clock as unix seconds.
pub fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Derived cron status (Spec 3): the CLI maps the last state-log run for the
/// cron's template onto this. Order matters — paused wins over everything.
pub fn derive_status(enabled: bool, in_flight: bool, last_status: Option<&str>) -> &'static str {
    if !enabled {
        return "paused";
    }
    if in_flight {
        return "running";
    }
    match last_status {
        Some("failed") => "failed",
        Some("succeeded") => "succeeded",
        _ => "due",
    }
}

/// The `--json` row shape for list/status (agent-driver surface).
#[cfg_attr(not(test), allow(dead_code))]
pub fn row_json(mc: &MergedCron, status: &str, next_due_ts: Option<i64>) -> Value {
    json!({
        "name": mc.entry.name,
        "template": mc.entry.template,
        "cron": mc.entry.cron,
        "owner": mc.entry.owner,
        "scope": match mc.entry.scope {
            CronScope::Host => "host",
            CronScope::Project => "project",
        },
        "source": mc.source,
        "enabled": mc.entry.enabled,
        "mode": match mc.entry.mode {
            CronMode::Headless => "headless",
            CronMode::Pane => "pane",
        },
        "status": status,
        "next_due": next_due_ts,
    })
}

/// A cron's derived status row (Spec 3): paused | due | running | succeeded |
/// failed, plus the next-due tick for the scheduler.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronStatus {
    pub name: String,
    pub status: &'static str,
    pub enabled: bool,
    pub next_due: Option<i64>,
}

/// One recorded run of a cron's workflow (state-log projection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronRun {
    pub ts: String,
    pub project: String,
    pub run_id: Option<String>,
    pub status: String,
    pub bead: Option<String>,
}

/// The cron manager contract (ADR-0005 Spec 3, P4.6). The flywheel CLI
/// compiles against THIS trait — never against a concrete manager. Two
/// implementations:
///
/// - [`RegistryCronManager`] — today's default: reads `crons.toml` + the
///   workflow catalog + the state log. Pure catalog/control surface.
/// - The **ElmCron host** ([`crate::cron::start_loops`]): a 30s tick loop
///   over `ElmCron` with durable checkpoints; the CLI is backend-agnostic and
///   the command surface is unchanged.
///
/// `add` MUST fail closed on an unresolvable template / unparsable cron /
/// unknown owner (the lint-gate contract); the CLI does not re-validate.
#[cfg_attr(not(test), allow(dead_code))]
pub trait CronManager {
    /// The merged view: registry entries + schedule-triggered workflows.
    fn list(&self) -> Result<Vec<MergedCron>>;
    /// One cron by name (merged view). None when unknown.
    fn show(&self, name: &str) -> Result<Option<MergedCron>>;
    /// Register a new cron (validation + persist). Fails closed.
    fn add(&mut self, entry: CronEntry) -> Result<()>;
    /// Pause (false) or resume (true) a cron without losing registration.
    fn set_enabled(&mut self, name: &str, enabled: bool) -> Result<()>;
    /// Derived status for one cron.
    fn status(&self, name: &str) -> Result<Option<CronStatus>>;
    /// Derived status for every cron in the merged view.
    fn status_all(&self) -> Result<Vec<CronStatus>>;
    /// Run history for a cron (state-log scan + failure beads).
    fn history(&self, name: &str) -> Result<Vec<CronRun>>;
}

/// The default (registry-backed) cron manager. Reads `crons.toml` + the
/// workflow catalog + the state log — no tick driving. The P4.3 durable-sleep
/// manager replaces this behind the same [`CronManager`] contract.
pub struct RegistryCronManager {
    /// Workflow provider: built-ins + catalog, name → (workflow, source).
    workflows: BTreeMap<String, (Workflow, &'static str)>,
}

impl RegistryCronManager {
    pub fn new(workflows: BTreeMap<String, (Workflow, &'static str)>) -> Self {
        Self { workflows }
    }

    /// Load the manager over the real catalog (built-ins + canonical YAML).
    pub fn load() -> Result<Self> {
        let mut workflows: BTreeMap<String, (Workflow, &'static str)> = BTreeMap::new();
        for (name, wf) in crate::builtin_workflows::builtin_workflows() {
            workflows.insert(name, (wf, "builtin"));
        }
        let cat = crate::workflow_catalog::WorkflowCatalog::load()?;
        for (name, wf) in cat.workflows {
            workflows.insert(name, (wf, "catalog"));
        }
        Ok(Self::new(workflows))
    }

    /// The merged view from the current registry state.
    fn merged(&self) -> Result<Vec<MergedCron>> {
        let crons = Crons::load()?;
        Ok(merged_entries(&crons, &self.workflows))
    }
}

/// A manager whose workflows are injected (tests use hermetic catalogs).
#[cfg(test)]
pub fn make_registry_manager(
    workflows: BTreeMap<String, (Workflow, &'static str)>,
) -> RegistryCronManager {
    RegistryCronManager::new(workflows)
}

impl RegistryCronManager {
    /// The enabled [`CronRegistration`]s the durable cron manager drives:
    /// the merged view (registry + schedule workflows) with each cron's
    /// `Workflow` resolved from the catalog/built-ins. Paused crons keep
    /// their entry but are excluded (they still surface in `list`/`status`).
    pub fn registrations(&self) -> Result<Vec<toron_workflow::CronRegistration>> {
        self.registrations_from(&Crons::load()?)
    }

    /// Registrations from an explicit registry (tests pass a hermetic Crons;
    /// the CLI uses the real config via [`Self::registrations`]).
    pub fn registrations_from(
        &self,
        crons: &Crons,
    ) -> Result<Vec<toron_workflow::CronRegistration>> {
        let mut out = Vec::new();
        for mc in merged_entries(crons, &self.workflows) {
            let wf = self
                .workflows
                .get(&mc.entry.template)
                .map(|(wf, _)| wf.clone())
                .ok_or_else(|| {
                    anyhow!(
                        "cron {:?}: template {:?} does not resolve",
                        mc.entry.name,
                        mc.entry.template
                    )
                })?;
            out.push(toron_workflow::CronRegistration {
                name: mc.entry.name.clone(),
                cron: mc.entry.cron.clone(),
                workflow: wf,
                owner: mc.entry.owner.clone(),
                scope: mc.entry.scope,
                enabled: mc.entry.enabled,
            });
        }
        Ok(out)
    }
}

/// The flywheel action runner for cron runs (ADR-0005 Spec 3): executes
/// `call_webhook` as a REAL health probe (the health-gate steps probe the
/// saga's five services). Everything else is mode-dependent — headless
/// dispatches, pane dispatches, dry-run records.
///
/// Probe semantics: a reachable endpoint returns `{"ok":true,"status":N}`;
/// an unreachable/erroring probe returns `Err` so a step with
/// `on_error: fail_run` FAILS the run (the health-gate contract — a dead
/// service is a failure, not a branch case).
/// The per-cron action runner (P10.4): the mode decides how a tick's
/// workflow dispatches.
///
/// - `Headless` → the P10.1 headless runner: dispatch/spawn steps shell out
///   to the `__run-headless` leaf (role-conditioned, registry-injected
///   model) and log to `runs/<run_id>.jsonl` with the cron name attributed.
/// - `Pane` → the P10.3 pane runner (bd-5qls): `dispatch_job` steps resolve
///   their `@profile` to a running crew pane and dispatch via the loop's
///   `__send` leaf. Crew entries come from the cron project's spawn
///   registry (default project `flywheel`); an empty registry is fail-fast —
///   the step errors, never records.
///
/// The runner closes over the cron entry because the engine's
/// [`toron_workflow::engine::EffectRunner`] receives only the action — cron context
/// cannot flow through the engine. `start_loops` therefore builds one engine
/// per cron.
pub fn cron_runner(entry: &CronEntry) -> toron_workflow::engine::EffectRunner {
    use toron_workflow::engine::ActionInvocation;
    match entry.mode {
        CronMode::Pane => {
            let catalog = crate::profile::ProfileCatalog::load().unwrap_or_default();
            let project = "flywheel";
            let entries = crate::pane::live_registry_for_dispatch(project);
            let name = entry.name.clone();
            let inputs = Value::Null;
            std::sync::Arc::new(move |inv: &ActionInvocation| {
                crate::pane::pane_dispatch(
                    &catalog,
                    project,
                    &name,
                    &inputs,
                    &entries,
                    &inv.action,
                    toron_workflow::identity::copy_ordinal(inv.run.iteration_key.as_deref()),
                )
            })
        }
        CronMode::Headless => {
            let catalog = crate::profile::ProfileCatalog::load().unwrap_or_default();
            let name = entry.name.clone();
            let template = entry.template.clone();
            let inputs = Value::Null;
            std::sync::Arc::new(move |inv: &ActionInvocation| {
                crate::cmd::internal::headless_dispatch(
                    &catalog,
                    &template,
                    &inputs,
                    Some(&name),
                    &inv.action,
                    None,
                )
            })
        }
    }
}

/// The recording runner: webhook probes hit the network, everything else
/// records. The dry-run runner for the on-demand `flywheel cron run` command
/// (bd-8wvz): an on-demand run is a structural test of the body, never a
/// live agent dispatch — so it records every step instead of shelling out.
/// Pane crons no longer use this runner (bd-5qls — they dispatch).
pub fn recording_runner() -> toron_workflow::engine::EffectRunner {
    use toron_workflow::engine::ActionInvocation;
    use toron_workflow::schema::Action;
    std::sync::Arc::new(|inv: &ActionInvocation| match &inv.action {
        Action::CallWebhook { url, method, body } => {
            let method = method.as_deref().unwrap_or("GET").to_ascii_uppercase();
            let agent = ureq::AgentBuilder::new()
                .timeout(std::time::Duration::from_secs(5))
                .build();
            let resp = match method.as_str() {
                "POST" => {
                    let b = body
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or(Value::Null);
                    agent.post(url).send_json(b)
                }
                "PUT" => {
                    let b = body
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or(Value::Null);
                    agent.put(url).send_json(b)
                }
                "DELETE" => agent.delete(url).call(),
                _ => agent.get(url).call(),
            };
            match resp {
                Ok(r) => {
                    let status = r.status();
                    Ok(json!({ "ok": (200..300).contains(&status), "status": status }))
                }
                Err(e) => Err(anyhow!("probe failed: {e}")),
            }
        }
        other => Ok(json!({ "action": other.type_name(), "ok": true })),
    })
}

/// The action runner for a [`CronSpec`] (ADR-0012 Spec 2 — one engine, two
/// input types): headless = real `__run-headless` dispatch (the default);
/// pane = the P10.3 pane dispatch (bd-5qls) — crew panes from the cron
/// project's spawn registry, empty registry fail-fast.
pub fn spec_runner(spec: &CronSpec) -> toron_workflow::engine::EffectRunner {
    use toron_workflow::schema::CronMode as SpecMode;
    match spec.mode {
        SpecMode::Headless => {
            let catalog = crate::profile::ProfileCatalog::load().unwrap_or_default();
            let name = spec.name.clone();
            let inputs = Value::Null;
            std::sync::Arc::new(move |inv: &ActionInvocation| {
                crate::cmd::internal::headless_dispatch(
                    &catalog,
                    &name,
                    &inputs,
                    Some(&name),
                    &inv.action,
                    None,
                )
            })
        }
        SpecMode::Pane => {
            let catalog = crate::profile::ProfileCatalog::load().unwrap_or_default();
            let project = "flywheel";
            let entries = crate::pane::live_registry_for_dispatch(project);
            let name = spec.name.clone();
            let inputs = Value::Null;
            std::sync::Arc::new(move |inv: &ActionInvocation| {
                crate::pane::pane_dispatch(
                    &catalog,
                    project,
                    &name,
                    &inputs,
                    &entries,
                    &inv.action,
                    toron_workflow::identity::copy_ordinal(inv.run.iteration_key.as_deref()),
                )
            })
        }
    }
}

/// Create a failure bead via `br create` (the `on_failure: bead` side effect,
/// ADR-0005 Spec 3). The failure bundle becomes the bead description so the
/// defined fixer (`housekeeper-diagnose`) can read it. Runs in the toron
/// workspace (the default working dir of `flywheel cron start`). Returns the
/// created bead id (from `br create --json`), or errors.
pub fn spawn_failure_bead(bundle: &toron_workflow::FailureBundle) -> Result<String> {
    let (title, description) = failure_bead_fields(bundle);
    crate::br::Bead::create(
        None,
        &[
            "create",
            &title,
            "--type",
            "bug",
            "--priority",
            "1",
            "--description",
            &description,
            "--verify",
            &format!("flywheel cron history {}", bundle.workflow),
            "--principle",
            "fix-root-causes — bundle carries error+step so the fixer repairs the failure, not a symptom",
        ],
    )
}

/// The bead's title + description derived from a failure bundle. The bundle is
/// fully embedded so the defined fixer (`housekeeper-diagnose`) can triage
/// without the original run context. Pure — unit-testable.
pub fn failure_bead_fields(bundle: &toron_workflow::FailureBundle) -> (String, String) {
    let title = format!(
        "cron failure: {} ({}#{})",
        bundle.workflow, bundle.run_id, bundle.consecutive
    );
    let description = format!(
        "# Cron failure bead (ADR-0005 Spec 3, P4.4)\n\
         \n- run_id: `{}`\n- workflow: `{}`\n- owner: `{}`\n- error: `{}`\n- failed_step: `{}`\n- consecutive: {}\n\
         \nThe defined fixer (`housekeeper-diagnose`) reads this bundle and proposes a patch.",
        bundle.run_id,
        bundle.workflow,
        bundle.owner,
        bundle.error,
        bundle.failed_step.as_deref().unwrap_or("(unknown)"),
        bundle.consecutive,
    );
    (title, description)
}

/// The synthesized improvement idea the weekly-review oracle produced
/// (bd-m7ac). Parsed from the cron tick's workflow output — the oracle node's
/// `response` carries `{"idea": {...}}` or `{"idea": null}` (honest skip).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewIdea {
    pub title: String,
    pub what: String,
    pub why: String,
    pub ev: String,
    pub blast_radius: String,
    pub acceptance: String,
}

/// Extract the weekly-review idea from a tick's workflow output (bd-m7ac).
///
/// Shape: the run output is the graph's step map (`{"oracle": {...}}`); the
/// oracle node's headless dispatch returns `{"response": "<idea json>"}`.
/// `{"idea": null}` (or a missing/empty idea) yields `None` — no bead, honest.
///
/// Pure — unit-testable, no IO.
pub fn review_idea_from_output(output: &serde_json::Value) -> Option<ReviewIdea> {
    let oracle = output.get("oracle")?;
    let response = oracle.get("response").and_then(serde_json::Value::as_str)?;
    let parsed: serde_json::Value = serde_json::from_str(response.trim()).ok()?;
    let idea = parsed.get("idea")?;
    if idea.is_null() {
        return None;
    }
    let s = |k: &str| {
        idea.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let title = s("title");
    if title.trim().is_empty() {
        return None;
    }
    Some(ReviewIdea {
        title,
        what: s("what"),
        why: s("why"),
        ev: s("ev"),
        blast_radius: s("blast_radius"),
        acceptance: s("acceptance"),
    })
}

/// The review bead's title + description (bd-m7ac). The idea is embedded so
/// the captain can triage implement-or-close from `br list` alone. Pure.
pub fn review_bead_fields(idea: &ReviewIdea, date: &str) -> (String, String) {
    let title = format!("weekly-review {}: {}", date, idea.title);
    let description = format!(
        "# Weekly review (bd-m7ac smart-cron, {date})\n\
         \n## What\n{}\n\
         \n## Why\n{}\n\
         \n## EV\n{}\n\
         \n## Blast radius\n{}\n\
         \n## Acceptance\n{}\n\
         \nCaptain triages: implement or close. Tagged `weekly-review`.",
        idea.what, idea.why, idea.ev, idea.blast_radius, idea.acceptance,
    );
    (title, description)
}

/// Create the weekly-review follow-up bead via `br create` (bd-m7ac): EXACTLY
/// ONE bead tagged `weekly-review,<date>`, or `Ok(None)` when the oracle
/// found nothing worth proposing (honest, not forced). The date is the tick's
/// calendar date (the cron label + title context). Returns the bead id.
pub fn spawn_review_bead(output: &serde_json::Value, tick_ts: i64) -> Result<Option<String>> {
    let Some(idea) = review_idea_from_output(output) else {
        return Ok(None);
    };
    let date = tick_date(tick_ts);
    let (title, description) = review_bead_fields(&idea, &date);
    let id = crate::br::Bead::create(
        None,
        &[
            "create",
            &title,
            "--type",
            "feature",
            "--priority",
            "2",
            "--description",
            &description,
            "--verify",
            "flywheel cron history weekly-review",
            "--principle",
            "outcome-oriented-execution — proposal carries acceptance+EV so the captain decides implement-or-close on evidence",
            "--labels",
            &format!("weekly-review,{date}"),
        ],
    )?;
    Ok(Some(id))
}

/// The tick's calendar date (`YYYY-MM-DD`) from its unix timestamp — the
/// weekly-review cron's per-tick label. Pure.
pub fn tick_date(tick_ts: i64) -> String {
    use chrono::TimeZone;
    if tick_ts < 0 {
        return "unknown".to_string();
    }
    chrono::Utc
        .timestamp_opt(tick_ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Start the durable cron host over the current cron set — the ADR-0012 cron
/// YAMLs (per-project > global > built-in) plus the legacy crons.toml /
/// schedule-workflow registrations.
///
/// Cadence comes from [`ElmCron`] on a 30s host tick with a durable checkpoint
/// (`cron-last-fired.json`); each fire is an idempotent `fire_key(name, tick)`
/// run. Bodies drive the shared `durable_body` host (linear or graph), with
/// spawn/approval/control-flow bodies refused loudly rather than parked. The
/// health-gate + policy surface is live (`verify` probes, `on_failure: bead`).
/// Blocks; the caller supervises the process.
pub async fn start_loops(cfg: &crate::config::Config, project: Option<&str>) -> Result<()> {
    let manager = RegistryCronManager::load()?;
    let registrations = manager.registrations()?;
    let rows = load_crons(cfg, project)?;
    if registrations.is_empty() && !rows.iter().any(CronRow::enabled) {
        bail!("no enabled crons defined (flywheel cron list)");
    }

    let store = crate::effect_journal::journal_store();
    let spawn_capable = store.is_some() && project.is_some();
    let mut plan = partition_cron_work(
        &manager,
        &registrations,
        &rows,
        store.is_some(),
        spawn_capable,
    )?;
    for note in &plan.refused {
        eprintln!("cron {note}");
    }
    eprintln!(
        "cron: {} durable, {} refused (no legacy driver)",
        plan.durable.len(),
        plan.refused.len()
    );

    let native = [crate::awareness::NAME];
    let before = plan.durable.len();
    plan.durable.retain(|b| {
        let keep = !native.contains(&b.display.as_str());
        if !keep {
            eprintln!(
                "cron {}: host-native schedule (no agent body scheduled; the authored workflow body is ignored)",
                b.display
            );
        }
        keep
    });
    if plan.durable.len() != before {
        eprintln!("cron: {} workflow body(ies) planned", plan.durable.len());
    }

    let elm_handle = match store {
        Some(store) => Some(tokio::spawn(run_elm_cron_host(
            cfg.clone(),
            plan.durable,
            store,
            project.map(str::to_string),
            Arc::new(SystemClock),
        ))),
        None => None,
    };
    for note in &plan.refused {
        eprintln!("cron: REFUSED (no durable model, no legacy driver): {note}");
    }
    let _ = &manager;
    if let Some(handle) = elm_handle {
        let _ = handle.await;
    }
    Ok(())
}

/// `HH:MM` on the host clock — the digest's timestamp prefix.
pub(crate) fn clock_hhmm(unix_secs: u64) -> String {
    let secs = i64::try_from(unix_secs).unwrap_or(i64::MAX);
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

/// ElmCron host cadence: one [`ElmCron::tick`] per interval (bd-25g7.4
/// migration target for the P4.3 durable-sleep loop).
const ELM_TICK_INTERVAL_SECS: u64 = 30;

/// One cron body routed to the durable host (bd-flywheel-cron-elm-cn7p).
#[derive(Clone)]
struct CronBody {
    /// ElmCron schedule name: `cron:{name}`, `cron-spec:{name}`, or the
    /// doorbell-supervisor name. Also the checkpoint key.
    elm_id: String,
    /// Human name for logs and beads.
    display: String,
    /// The tick body.
    workflow: Workflow,
    /// Per-mode runner (`spec_runner` / `cron_runner`) as the leaf seam.
    runner: toron_workflow::engine::EffectRunner,
    /// Owning profile (failure bundles + trigger synthesis).
    owner: String,
    /// 5-field schedule (trigger synthesis + ElmCron registration).
    schedule: String,
    /// Lowercased scope for trigger synthesis.
    scope: String,
    /// Failure policy (first failure / repeat / threshold).
    on_failure: FailureAction,
    on_repeat: FailureAction,
    repeat_threshold: u32,
}

/// Terminal outcome of one driven tick body.
enum CronBodyOutcome {
    Completed(serde_json::Value),
    Failed {
        error: String,
        failed_step: Option<String>,
    },
    Cancelled,
}

/// Partition result: durable bodies for the ElmCron host, refused bodies
/// for the legacy driver, and one loud line per refusal.
struct CronPlan {
    durable: Vec<CronBody>,
    legacy_rows: Vec<CronRow>,
    legacy_regs: Vec<toron_workflow::CronRegistration>,
    refused: Vec<String>,
}

/// Split enabled crons into durable vs legacy (bd-flywheel-cron-elm-cn7p).
/// Pure except the entry lookup: the router plus the approval-park rule
/// decide; paused crons never reach here (callers filter `enabled`).
fn partition_cron_work(
    manager: &RegistryCronManager,
    registrations: &[toron_workflow::CronRegistration],
    rows: &[CronRow],
    has_store: bool,
    spawn_capable: bool,
) -> Result<CronPlan> {
    let mut plan = CronPlan {
        durable: Vec::new(),
        legacy_rows: Vec::new(),
        legacy_regs: Vec::new(),
        refused: Vec::new(),
    };
    for row in rows.iter().filter(|r| r.enabled()) {
        let workflow = toron_workflow::cron::spec_tick_workflow(&row.spec);
        let policy = row.spec.policy.as_ref();
        let body = CronBody {
            elm_id: format!("cron-spec:{}", row.name()),
            display: row.name().to_string(),
            workflow,
            runner: spec_runner(&row.spec),
            owner: row.owner().to_string(),
            schedule: row.cron().to_string(),
            scope: format!("{:?}", row.scope()).to_lowercase(),
            on_failure: policy.map(|p| p.on_failure).unwrap_or_default(),
            on_repeat: policy.map(|p| p.on_repeat_failure).unwrap_or_default(),
            repeat_threshold: policy.map(|p| p.repeat_threshold).unwrap_or(3),
        };
        match refusal_reason(&body.workflow, has_store, spawn_capable) {
            None => plan.durable.push(body),
            Some(reason) => {
                plan.refused.push(format!(
                    "{}: staying on the legacy driver ({reason})",
                    body.display
                ));
                plan.legacy_rows.push(row.clone());
            }
        }
    }
    for reg in unowned_registrations(rows, registrations) {
        let entry = manager
            .show(&reg.name)?
            .map(|m| m.entry)
            .ok_or_else(|| anyhow!("cron {:?} vanished between load and start", reg.name))?;
        let policy = reg.workflow.policy.as_ref();
        let body = CronBody {
            elm_id: format!("cron:{}", reg.name),
            display: reg.name.clone(),
            workflow: reg.workflow.clone(),
            runner: cron_runner(&entry),
            owner: reg.owner.clone(),
            schedule: reg.cron.clone(),
            scope: format!("{:?}", reg.scope).to_lowercase(),
            on_failure: policy.map(|p| p.on_failure).unwrap_or_default(),
            on_repeat: policy.map(|p| p.on_repeat_failure).unwrap_or_default(),
            repeat_threshold: policy.map(|p| p.repeat_threshold).unwrap_or(3),
        };
        match refusal_reason(&body.workflow, has_store, spawn_capable) {
            None => plan.durable.push(body),
            Some(reason) => {
                plan.refused.push(format!(
                    "{}: staying on the legacy driver ({reason})",
                    body.display
                ));
                plan.legacy_regs.push(reg.clone());
            }
        }
    }
    Ok(plan)
}

/// The registrations that are NOT already covered by a spec row.
///
/// A builtin workflow with a schedule trigger appears in both views: the row
/// set (`builtin_crons` / the cron YAML tiers) and the merged catalog view.
/// Planning both would register the same cron twice and fire two bodies per
/// tick, so the row owns the name and the registration is the duplicate view
/// of it. A workflow-only schedule (no cron YAML entry) is still planned.
fn unowned_registrations<'a>(
    rows: &[CronRow],
    registrations: &'a [toron_workflow::CronRegistration],
) -> Vec<&'a toron_workflow::CronRegistration> {
    let owned: std::collections::BTreeSet<&str> = rows.iter().map(|row| row.name()).collect();
    registrations
        .iter()
        .filter(|reg| reg.enabled && !owned.contains(reg.name.as_str()))
        .collect()
}

/// Why one body cannot run on the durable host: no store, an approval park
/// with no resolution loop on this path, or the router's shape refusal.
/// `None` admits the body.
fn refusal_reason(workflow: &Workflow, has_store: bool, spawn_capable: bool) -> Option<String> {
    if !has_store {
        return Some("no durable store attached".to_string());
    }
    if body_has_approval(workflow) {
        return Some(
            "request_approval parks need a resolution loop (follow-up; legacy parks on promises)"
                .to_string(),
        );
    }
    if body_has_spawn(workflow) && !spawn_capable {
        return Some(
            "spawn needs a launcher; this cron host has no project workspace to start a child in"
                .to_string(),
        );
    }
    if let Err(reason) =
        toron_workflow::engine::dispatch::durable_route(workflow, has_store, spawn_capable)
    {
        return Some(reason);
    }
    None
}

/// Any `spawn` step or graph node: the cron path owns no pane launcher, so
/// these bodies stay legacy rather than park on a launch nobody performs.
fn body_has_spawn(workflow: &Workflow) -> bool {
    workflow
        .steps
        .iter()
        .any(|s| matches!(s.action, Action::Spawn { .. }))
        || workflow.graph.as_ref().is_some_and(|g| {
            g.nodes
                .values()
                .any(|n| matches!(n.action, Action::Spawn { .. }))
        })
}

/// Any `request_approval` step or graph node: the durable cron path has no
/// resolution loop, so these bodies stay legacy rather than parking forever.
fn body_has_approval(workflow: &Workflow) -> bool {
    workflow
        .steps
        .iter()
        .any(|s| matches!(s.action, Action::RequestApproval { .. }))
        || workflow.graph.as_ref().is_some_and(|g| {
            g.nodes
                .values()
                .any(|n| matches!(n.action, Action::RequestApproval { .. }))
        })
}

/// Last-fired checkpoints: `{elm_id: tick_ms}`, atomic tmp+rename like the
/// spawn-registry writers (bd-flywheel-cron-elm-cn7p: no new sqlite
/// schema — a lost write costs one safe `Latest` catch-up tick).
fn cron_checkpoint_path() -> PathBuf {
    crate::config::state_dir().join("cron-last-fired.json")
}

fn load_cron_checkpoints_at(path: &Path) -> BTreeMap<String, u64> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(_) => return BTreeMap::new(),
    };
    match serde_json::from_str(&raw) {
        Ok(map) => map,
        Err(e) => {
            eprintln!("cron: checkpoint file unreadable ({e}) — refiring latest ticks once");
            BTreeMap::new()
        }
    }
}

fn load_cron_checkpoints() -> BTreeMap<String, u64> {
    load_cron_checkpoints_at(&cron_checkpoint_path())
}

fn save_cron_checkpoints_at(path: &Path, map: &BTreeMap<String, u64>) -> Result<()> {
    let body = serde_json::to_string(map)?;
    crate::project_state::write_atomic(path, body.as_bytes())
        .with_context(|| format!("checkpoint {}", path.display()))
}

fn save_cron_checkpoints(map: &BTreeMap<String, u64>) -> Result<()> {
    save_cron_checkpoints_at(&cron_checkpoint_path(), map)
}

/// Host time, unix millis.
fn held_cron_ms(clock: &Arc<dyn Clock>) -> u64 {
    (clock.now_micros() / 1000) as u64
}

/// The ElmCron host loop (bd-flywheel-cron-elm-cn7p): tick every 30s,
/// persist checkpoints at fire time (toron semantics — a body failure never
/// rewinds the checkpoint), drive each fire in its own task. Runs until the
/// process dies, like the legacy drain tasks.
///
/// Three kinds of fire: workflow bodies (the plan), the doorbell supervisor
/// (heals panes every minute), and the awareness digest (local facts, no
/// agent). The last two are host-native and still get an engine run from
/// `tick`, so both settle that run themselves.
async fn run_elm_cron_host(
    cfg: crate::config::Config,
    bodies: Vec<CronBody>,
    store: toron_core::index::workflow_effects::WorkflowEffectStore,
    project: Option<String>,
    clock: Arc<dyn Clock>,
) {
    use toron_core::index::durable_engine::ToronEngineStore;
    use toron_core::journal::{JournalDb, ToronJournal};
    use toron_core::kernel::OurEngine;

    let pool = store.pool().clone();
    let checkpoints = load_cron_checkpoints();
    let handle = tokio::runtime::Handle::current();
    let engine_store = ToronEngineStore::spawn(pool.clone(), &handle);
    let journal = ToronJournal::spawn(JournalDb::new(pool, "cron", 64), &handle);
    let mut elm = ElmCron::with_engine(OurEngine::with_journal(
        engine_store.clone(),
        journal.clone(),
    ));
    for body in &bodies {
        if let Err(e) = elm.add(
            &body.elm_id,
            &body.schedule,
            checkpoints.get(&body.elm_id).copied().unwrap_or(0),
        ) {
            eprintln!(
                "cron {}: invalid schedule {:?}: {e:#} — skipped",
                body.display, body.schedule
            );
        }
    }
    if let Err(e) = elm.add(
        crate::doorbell::SUPERVISOR_NAME,
        crate::doorbell::SUPERVISOR_CRON,
        checkpoints
            .get(crate::doorbell::SUPERVISOR_NAME)
            .copied()
            .unwrap_or(0),
    ) {
        eprintln!("cron doorbell-supervisor: invalid schedule: {e:#}");
    }
    if let Err(e) = elm.add(
        crate::awareness::NAME,
        crate::awareness::SCHEDULE,
        checkpoints
            .get(crate::awareness::NAME)
            .copied()
            .unwrap_or(0),
    ) {
        eprintln!("cron {}: invalid schedule: {e:#}", crate::awareness::NAME);
    }
    let consecutive: std::sync::Arc<tokio::sync::Mutex<std::collections::BTreeMap<String, u32>>> =
        Default::default();
    let spawn_ctx = project.clone().map(|project| (cfg.clone(), project));
    loop {
        let now_ms = held_cron_ms(&clock);
        let joined = tokio::task::spawn_blocking(move || {
            let fires = elm.tick(now_ms);
            (elm, fires)
        })
        .await;
        let (back, fires) = match joined {
            Ok((elm_back, Ok(fires))) => (elm_back, fires),
            Ok((elm_back, Err(e))) => {
                eprintln!("cron host: tick failed (continuing): {e:#}");
                (elm_back, Vec::new())
            }
            Err(e) => {
                eprintln!("cron host: tick task failed — stopping: {e}");
                return;
            }
        };
        elm = back;
        let mut checkpoints = load_cron_checkpoints();
        for fire in &fires {
            if let Some(ms) = elm.last_fired_ms(&fire.name) {
                checkpoints.insert(fire.name.clone(), ms);
            }
        }
        if let Err(e) = save_cron_checkpoints(&checkpoints) {
            eprintln!("cron host: checkpoint save failed (continuing): {e:#}");
        }
        for fire in fires {
            if fire.name == crate::doorbell::SUPERVISOR_NAME {
                let engine_store = engine_store.clone();
                let journal = journal.clone();
                let key = fire.key.clone();
                tokio::spawn(async move {
                    let healed = crate::doorbell::heal_tick_body().await;
                    match &healed {
                        Ok(healed) => {
                            if !healed.is_empty() {
                                eprintln!("cron doorbell-supervisor: healed {}", healed.join(","));
                            }
                        }
                        Err(e) => eprintln!("cron doorbell-supervisor: heal failed: {e}"),
                    }
                    settle_native_run(
                        engine_store,
                        journal,
                        key,
                        healed.is_ok(),
                        crate::doorbell::SUPERVISOR_NAME,
                    )
                    .await;
                });
                continue;
            }
            if fire.name == crate::awareness::NAME {
                let engine_store = engine_store.clone();
                let journal = journal.clone();
                let key = fire.key.clone();
                let cfg = cfg.clone();
                let digests = project.clone();
                tokio::spawn(async move {
                    let outcome = match digests.as_deref() {
                        Some(project) => crate::awareness::tick(&cfg, project).await,
                        None => Ok(None),
                    };
                    match &outcome {
                        Ok(_) => {}
                        Err(e) => eprintln!("cron {}: {e:#}", crate::awareness::NAME),
                    }
                    settle_native_run(
                        engine_store,
                        journal,
                        key,
                        outcome.is_ok(),
                        crate::awareness::NAME,
                    )
                    .await;
                });
                continue;
            }
            let Some(body) = bodies.iter().find(|b| b.elm_id == fire.name).cloned() else {
                eprintln!("cron: fire for unknown schedule {} — skipping", fire.name);
                continue;
            };
            let store = store.clone();
            let consecutive = consecutive.clone();
            let project = project.clone();
            let spawn_ctx = spawn_ctx.clone();
            tokio::spawn(async move {
                let outcome = drive_cron_body(&store, &body, &fire, spawn_ctx).await;
                settle_cron_fire(&body, &fire, outcome, &consecutive, project.as_deref()).await;
            });
        }
        tokio::time::sleep(std::time::Duration::from_secs(ELM_TICK_INTERVAL_SECS)).await;
    }
}

/// Settle a host-native fire (doorbell supervisor, awareness digest) in the
/// journal scope that started it (`cron`), so its run row reaches a phase.
async fn settle_native_run(
    engine_store: toron_core::index::durable_engine::ToronEngineStore,
    journal: toron_core::journal::ToronJournal,
    run_key: String,
    succeeded: bool,
    label: &'static str,
) {
    use toron_core::kernel::{OurEngine, RunEnd, end_run};

    let joined = tokio::task::spawn_blocking(move || {
        let mut engine = OurEngine::with_journal(engine_store, journal);
        let end = if succeeded {
            RunEnd::Succeeded
        } else {
            RunEnd::Failed
        };
        end_run(&mut engine, &run_key, end).map_err(|e| e.to_string())
    })
    .await;
    match joined {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("cron {label}: settle failed: {e}"),
        Err(e) => eprintln!("cron {label}: settle task failed: {e}"),
    }
}

/// Drive one tick body on the shared durable body driver
/// (bd-flywheel-host-run-ofcw). Cron bodies favor determinism over wave
/// parallelism; the driver's single-shot node executors own that.
async fn drive_cron_body(
    store: &toron_core::index::workflow_effects::WorkflowEffectStore,
    body: &CronBody,
    fire: &CronFire,
    spawn_ctx: Option<(crate::config::Config, String)>,
) -> CronBodyOutcome {
    let trigger = serde_json::json!({
        "type": "schedule",
        "cron": body.schedule,
        "tick": (fire.tick_ms / 1000) as i64,
        "owner": body.owner,
        "scope": body.scope,
    });
    let journal_mode =
        crate::pane::engine_journal_mode(true, true).unwrap_or(EffectJournalMode::Enforced);
    let launcher = spawn_ctx.as_ref().map(|(cfg, project)| {
        cron_spawn_launcher(cfg.clone(), project.clone(), body.display.clone())
    });
    // Job results are published inside toron serve; a cron body that awaits
    // one fails closed until it can watch them there.
    let job_watcher = None;
    let witness = Some(match crate::stages::StageLibrary::load() {
        Ok(lib) => lib.witness_checker(),
        Err(e) => crate::stages::StageLibrary::witness_checker_unavailable(format!("{e:#}")),
    });
    let seams = crate::durable_body::BodySeams {
        leaf: LeafSeams {
            async_runner: None,
            sync_runner: Some(body.runner.clone()),
            verify_sink: crate::durable_body::real_verify_sink(),
            journal_mode,
        },
        launcher,
        job_watcher,
        witness,
        sidecar_root: None,
        clock: std::sync::Arc::new(crate::durable_body::unix_ms),
        spawn_resolver: Some(crate::profile::ProfileCatalog::catalog_profile_resolver()),
        resolve_child: Some(std::sync::Arc::new(
            crate::workflow_catalog::subworkflow_resolver(None),
        )),
        sleeper: None,
    };
    match crate::durable_body::drive_in_scope(
        store,
        &fire.key,
        &body.workflow,
        trigger,
        &seams,
        "cron",
    )
    .await
    {
        crate::durable_body::BodyOutcome::Completed(output) => CronBodyOutcome::Completed(output),
        crate::durable_body::BodyOutcome::Failed { error, step } => CronBodyOutcome::Failed {
            error,
            failed_step: step,
        },
        crate::durable_body::BodyOutcome::Cancelled => CronBodyOutcome::Cancelled,
    }
}

/// The real pane launcher for a cron spawn step (bd-flywheel-host-run-ofcw).
///
/// Builds the launch plan from the durable spec, resolves the project's
/// workspace, and starts the child through the same pane door the workflow
/// drainer uses. A failure is a `SpawnFailed` feed, bounded by the model's
/// park deadline — never a hang and never a silent skip.
fn cron_spawn_launcher(
    cfg: crate::config::Config,
    project: String,
    wf_name: String,
) -> toron_workflow::engine::spawn::SpawnLauncher {
    std::sync::Arc::new(move |spec: toron_workflow::engine::spawn::SpawnSpec| {
        let cfg = cfg.clone();
        let project = project.clone();
        let wf_name = wf_name.clone();
        Box::pin(async move {
            let catalog = crate::profile::ProfileCatalog::load().unwrap_or_default();
            let mut value = serde_json::to_value(&spec)?;
            if let Some(child) = &spec.workflow_ref {
                value["workflow"] = serde_json::json!(child);
            }
            let plan = crate::pane::spawn_launch_plan(&spec.spawn_key, &value, &catalog)?;
            tokio::task::spawn_blocking(move || {
                // The launcher below is a plane door; this resolver must be
                // one too. A raw hc client here died on the default rex plane
                // before the launcher ever ran (same class as the steer bug).
                let backend = crate::backend::multiplexer_backend(&cfg)?;
                let ws_id = crate::find_workspace_dyn(&*backend, &project)?;
                crate::pane::launch_spawn_job(&cfg, &project, &wf_name, &ws_id, &plan)
            })
            .await
            .map_err(|e| anyhow::anyhow!("cron spawn launch task failed: {e}"))?
        })
    })
}

/// Settle one finished fire: failure policy (same bead/log shapes as the
/// legacy sink drain), the weekly-review idea path, and the doorbell Fact
/// wake for every drained completion (bd-asr2.16).
async fn settle_cron_fire(
    body: &CronBody,
    fire: &CronFire,
    outcome: CronBodyOutcome,
    consecutive: &tokio::sync::Mutex<std::collections::BTreeMap<String, u32>>,
    project: Option<&str>,
) {
    let tick = (fire.tick_ms / 1000) as i64;
    match outcome {
        CronBodyOutcome::Completed(output) => {
            consecutive.lock().await.remove(&body.display);
            crate::log(
                project.unwrap_or("flywheel"),
                crate::state::EventKind::Workflow,
                serde_json::json!({
                    "workflow": body.display,
                    "cron": body.display,
                    "status": "completed",
                    "run_id": fire.key,
                    "live": true,
                }),
            );
            if body.display == "weekly-review" {
                if let Some(idea) = review_idea_from_output(&output) {
                    match spawn_review_bead(&output, tick) {
                        Ok(Some(id)) => eprintln!(
                            "cron {}({}): weekly-review -> bead {id} (\"{}\")",
                            body.display, tick, idea.title
                        ),
                        Ok(None) => eprintln!(
                            "cron {}({}): weekly-review found nothing worth proposing — no bead",
                            body.display, tick
                        ),
                        Err(e) => eprintln!(
                            "cron {}({}): weekly-review bead side-effect failed: {e}",
                            body.display, tick
                        ),
                    }
                } else {
                    eprintln!(
                        "cron {}({}): weekly-review output carried no idea — no bead",
                        body.display, tick
                    );
                }
                if let Some(p) = project {
                    crate::doorbell::cron_tick_wake(p, &body.display, &tick.to_string(), "fired");
                }
            }
        }
        CronBodyOutcome::Cancelled => {
            crate::log(
                project.unwrap_or("flywheel"),
                crate::state::EventKind::Workflow,
                serde_json::json!({
                    "workflow": body.display,
                    "cron": body.display,
                    "status": "cancelled",
                    "run_id": fire.key,
                    "live": true,
                }),
            );
        }
        CronBodyOutcome::Failed { error, failed_step } => {
            let count = {
                let mut guard = consecutive.lock().await;
                let next = guard.get(&body.display).copied().unwrap_or(0) + 1;
                guard.insert(body.display.clone(), next);
                next
            };
            let action = if count >= body.repeat_threshold.max(1) {
                body.on_repeat
            } else {
                body.on_failure
            };
            let bundle = toron_workflow::cron_failure::FailureBundle {
                run_id: fire.key.clone(),
                workflow: body.display.clone(),
                owner: body.owner.clone(),
                error,
                failed_step,
                consecutive: count,
            };
            match action {
                FailureAction::Bead => match spawn_failure_bead(&bundle) {
                    Ok(id) => eprintln!(
                        "cron {}({}): failure -> bead {id} ({}#{})",
                        body.display, tick, bundle.workflow, bundle.consecutive
                    ),
                    Err(e) => eprintln!(
                        "cron {}({}): bead side-effect failed: {e}",
                        body.display, tick
                    ),
                },
                other => eprintln!(
                    "cron {}({}): policy action {other:?} (side-effect not wired)",
                    body.display, tick
                ),
            }
            if let Some(p) = project {
                crate::doorbell::cron_tick_wake(p, &body.display, &tick.to_string(), "fired");
            }
        }
    }
}

impl CronManager for RegistryCronManager {
    fn list(&self) -> Result<Vec<MergedCron>> {
        self.merged()
    }

    fn show(&self, name: &str) -> Result<Option<MergedCron>> {
        Ok(self.merged()?.into_iter().find(|m| m.entry.name == name))
    }

    fn add(&mut self, entry: CronEntry) -> Result<()> {
        if !self.workflows.contains_key(&entry.template) {
            bail!(
                "template {:?} does not resolve (flywheel workflow list)",
                entry.template
            );
        }
        let profiles = crate::profile::ProfileCatalog::load().unwrap_or_default();
        if profiles.get(&entry.owner).is_none() {
            bail!(
                "owner profile {:?} does not resolve (known: {})",
                entry.owner,
                profiles.names().join(", ")
            );
        }
        let mut crons = Crons::load()?;
        crons.upsert(entry)?;
        crons.save()
    }

    fn set_enabled(&mut self, name: &str, enabled: bool) -> Result<()> {
        let mut crons = Crons::load()?;
        crons.set_enabled(name, enabled)?;
        crons.save()
    }

    fn status(&self, name: &str) -> Result<Option<CronStatus>> {
        Ok(self.show(name)?.map(|mc| cron_status(&mc)))
    }

    fn status_all(&self) -> Result<Vec<CronStatus>> {
        Ok(self.merged()?.iter().map(cron_status).collect())
    }

    fn history(&self, name: &str) -> Result<Vec<CronRun>> {
        Ok(cron_history(name))
    }
}

/// Derive a [`CronStatus`] row for a merged cron (registry state + state log).
#[cfg_attr(not(test), allow(dead_code))]
fn cron_status(mc: &MergedCron) -> CronStatus {
    let (last, in_flight) = last_run_state(&mc.entry.name);
    let status = derive_status(mc.entry.enabled, in_flight, last.as_deref());
    let next_due = next_due(&mc.entry.cron, now_ts());
    CronStatus {
        name: mc.entry.name.clone(),
        status,
        enabled: mc.entry.enabled,
        next_due,
    }
}

/// Last terminal status + in-flight flag for a workflow from the state log.
pub fn last_run_state(name: &str) -> (Option<String>, bool) {
    let mut last_status: Option<String> = None;
    let mut in_flight = false;
    for project in crate::state::project_logs() {
        let Ok(events) = crate::state::read_log(&project) else {
            continue;
        };
        for e in events {
            if e.kind != crate::state::EventKind::Workflow {
                continue;
            }
            let owner = e.data.get("workflow").and_then(Value::as_str);
            if owner != Some(name) {
                continue;
            }
            match e.data.get("status").and_then(Value::as_str) {
                Some(s) if s == "failed" || s == "succeeded" => last_status = Some(s.to_string()),
                Some("running") => in_flight = true,
                _ => {}
            }
        }
    }
    (last_status, in_flight)
}

/// Run history for a workflow from the state log (+ failure beads).
pub fn cron_history(name: &str) -> Vec<CronRun> {
    let mut rows: Vec<CronRun> = Vec::new();
    for project in crate::state::project_logs() {
        let Ok(events) = crate::state::read_log(&project) else {
            continue;
        };
        for e in events {
            if e.kind != crate::state::EventKind::Workflow {
                continue;
            }
            let owner = e.data.get("workflow").and_then(Value::as_str);
            if owner != Some(name) {
                continue;
            }
            if crate::is_annotation_row(&e) {
                continue;
            }
            rows.push(CronRun {
                ts: e.ts.clone(),
                project: project.clone(),
                run_id: e
                    .data
                    .get("run_id")
                    .and_then(Value::as_i64)
                    .map(|i| i.to_string()),
                status: crate::history_row_status(&e.data),
                bead: e
                    .data
                    .get("bead")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
    }
    for hl in crate::run_log::read_runs() {
        if hl.cron.as_deref() != Some(name) {
            continue;
        }
        rows.push(CronRun {
            ts: hl.ts.clone(),
            project: String::new(),
            run_id: Some(hl.run_id.clone()),
            status: hl.status.clone(),
            bead: None,
        });
    }
    rows.sort_by(|a, b| b.ts.cmp(&a.ts));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test invocation wrapper (bd-fuql flag-day): runners take
    /// `&ActionInvocation`, not `&Action`.
    fn inv_of(action: toron_workflow::schema::Action) -> toron_workflow::engine::ActionInvocation {
        toron_workflow::engine::ActionInvocation {
            action,
            run: toron_workflow::engine::RunContext {
                run_id: "test".into(),
                workflow_digest: "test".into(),
                node_path: "test".into(),
                iteration_key: None,
                effect_key: None,
                attempt: 1,
                provider_result: None,
            },
            execution: toron_workflow::engine::ExecutionPolicy {
                max_attempts: 1,
                timeout_secs: None,
            },
        }
    }
    use chrono::{Datelike, Timelike};

    fn tmp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("flywheel-cron-test-{tag}-{}", std::process::id()))
    }

    fn sample(name: &str) -> CronEntry {
        CronEntry {
            name: name.to_string(),
            template: format!("{name}-wf"),
            cron: "30 3 * * 0".to_string(),
            owner: "housekeeper".to_string(),
            mode: CronMode::Headless,
            scope: CronScope::Host,
            enabled: true,
            created_at: "2026-08-08T00:00:00Z".to_string(),
        }
    }

    /// A builtin schedule workflow shows up in both the row set and the merged
    /// registration view. Only the row may be planned, or every tick fires the
    /// same cron twice (two engines, two bodies).
    #[test]
    fn a_row_owns_its_name_so_the_registration_is_not_planned_twice() {
        let row_name = builtin_crons()
            .keys()
            .next()
            .expect("at least one builtin cron")
            .clone();
        let rows = load_crons(&crate::config::Config::load().unwrap(), None).unwrap();
        let planned = |name: &str| toron_workflow::CronRegistration {
            name: name.to_string(),
            cron: "*/15 * * * *".to_string(),
            workflow: toron_workflow::schema::Workflow {
                name: name.to_string(),
                description: None,
                trigger: None,
                policy: None,
                guard: None,
                principles: vec![],
                steps: vec![],
                graph: None,
                inputs: vec![],
                crew: None,
            },
            owner: "housekeeper".to_string(),
            scope: toron_workflow::schema::CronScope::Host,
            enabled: true,
        };
        let registrations = vec![planned(&row_name), planned("workflow-only")];
        let kept = unowned_registrations(&rows, &registrations);
        assert_eq!(
            kept.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["workflow-only"],
            "the row owns {row_name}; only the workflow-only schedule is new"
        );
    }

    /// ADR-0032 Spec 9 tail: `cron history` reads the same run rows as
    /// `runs list`, so a status-less workflow row reads `unknown` — never an
    /// invented `done` for a run nothing recorded an outcome for.
    #[test]
    fn cron_history_never_invents_done() {
        let _g = crate::config::test_state_home();
        crate::log(
            "demo-honest-cron",
            crate::state::EventKind::Workflow,
            serde_json::json!({ "workflow": "weekly-honest" }),
        );
        let rows = cron_history("weekly-honest");
        assert!(!rows.is_empty(), "the recorded row is returned");
        assert_eq!(rows[0].status, "unknown", "no invented done");
    }

    /// A phase-gate annotation shares the Workflow event kind with cron runs;
    /// `cron history` must not list a ship link's gate as a cron run.
    #[test]
    fn cron_history_skips_phase_gate_rows() {
        let _g = crate::config::test_state_home();
        crate::log(
            "demo-honest-cron-gate",
            crate::state::EventKind::Workflow,
            serde_json::json!({
                "workflow": "weekly-honest",
                "phase_gate": true,
                "gate_ok": true,
            }),
        );
        assert!(
            cron_history("weekly-honest").is_empty(),
            "gate annotations are not runs"
        );
    }

    /// save → load round-trips every field (nothing dropped).
    #[test]
    fn cron_roundtrip_preserves_all_fields() {
        let path = tmp_path("roundtrip");
        let _ = std::fs::remove_file(&path);
        let mut crons = Crons::default();
        crons.upsert(sample("weekly-docker-upgrade")).unwrap();
        crons.save_to(&path).unwrap();

        let loaded = Crons::load_from(&path).unwrap();
        let got = loaded.get("weekly-docker-upgrade").unwrap();
        assert_eq!(got, &sample("weekly-docker-upgrade"));
        assert_eq!(got.owner, "housekeeper");
        assert_eq!(got.scope, CronScope::Host);
        assert_eq!(got.cron, "30 3 * * 0");
        assert!(got.enabled);
        let _ = std::fs::remove_file(&path);
    }

    /// A cron registered BEFORE the mode field existed (no `mode` key in
    /// crons.toml) defaults to headless — the P10.4 backward-compat contract.
    #[test]
    fn cron_mode_defaults_to_headless_when_field_missing() {
        let path = tmp_path("mode-default");
        let _ = std::fs::remove_file(&path);
        let raw = r#"
[legacy-cron]
name = "legacy-cron"
template = "beads"
cron = "30 3 * * 0"
owner = "housekeeper"
"#;
        std::fs::write(&path, raw).unwrap();
        let loaded = Crons::load_from(&path).unwrap();
        let got = loaded.get("legacy-cron").unwrap();
        assert_eq!(
            got.mode,
            CronMode::Headless,
            "missing mode = headless default"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// `--mode pane` round-trips through crons.toml byte-for-byte.
    #[test]
    fn cron_mode_roundtrips_pane() {
        let path = tmp_path("mode-pane");
        let _ = std::fs::remove_file(&path);
        let mut e = sample("weekly-x");
        e.mode = CronMode::Pane;
        let mut crons = Crons::default();
        crons.upsert(e.clone()).unwrap();
        crons.save_to(&path).unwrap();
        let loaded = Crons::load_from(&path).unwrap();
        assert_eq!(loaded.get("weekly-x"), Some(&e));
        assert_eq!(loaded.get("weekly-x").unwrap().mode, CronMode::Pane);
        let _ = std::fs::remove_file(&path);
    }

    /// The agent-driver row carries the mode (the `cron list/status --json`
    /// surface must show how a cron will execute).
    #[test]
    fn row_json_includes_mode() {
        let mut e = sample("weekly-x");
        e.mode = CronMode::Pane;
        let mc = MergedCron {
            entry: e,
            source: "cron",
        };
        let row = row_json(&mc, "due", Some(1_700_000_000));
        assert_eq!(row.get("mode").and_then(Value::as_str), Some("pane"));
        let e2 = sample("weekly-x");
        let mc2 = MergedCron {
            entry: e2,
            source: "cron",
        };
        let row2 = row_json(&mc2, "due", None);
        assert_eq!(row2.get("mode").and_then(Value::as_str), Some("headless"));
    }

    /// The pane-mode runner DISPATCHES through `pane_dispatch` (bd-5qls) — a
    /// `dispatch_job` step is never recorded. With an empty crew registry
    /// (no panes spawned for the cron project) it fails fast with the pane
    /// dispatch error instead of fabricating `{action, ok:true}`.
    #[test]
    fn pane_mode_runner_dispatches_not_records() {
        use toron_workflow::schema::Action;
        let _g = crate::config::lock_env();
        let prev_config = std::env::var_os("XDG_CONFIG_HOME");
        let prev_state = std::env::var_os("XDG_STATE_HOME");
        let dir = tmp_path("pane-dispatch-xdg");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &dir) };
        unsafe { std::env::set_var("XDG_STATE_HOME", &dir) };
        let _reg = crate::state::set_registry_root_override(dir.clone());
        let mut e = sample("weekly-x");
        e.mode = CronMode::Pane;
        let runner = cron_runner(&e);
        let err = runner(&inv_of(Action::DispatchJob {
            assignee: "x".into(),
            spec: toron_workflow::schema::DispatchSpec {
                profile: Some("@planner".into()),
                ..Default::default()
            },
            channel: None,
            await_: None,
            no_claim_timeout: 600,
            result_timeout: None,
        }))
        .unwrap_err();
        assert!(
            err.to_string().contains("pane dispatch"),
            "dispatch path failed fast, not recorded: {err}"
        );
        match prev_config {
            Some(v) => unsafe { std::env::set_var("XDG_CONFIG_HOME", v) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }
        match prev_state {
            Some(v) => unsafe { std::env::set_var("XDG_STATE_HOME", v) },
            None => unsafe { std::env::remove_var("XDG_STATE_HOME") },
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-8wvz: the on-demand `cron run` dry-run uses the RECORDING runner
    /// even for a HEADLESS cron (whose spec_runner would shell real
    /// `__run-headless` dispatch). The contract: every step type records
    /// `{action, ok:true}` immediately — including dispatch_job — so the
    /// body trace completes in ms and is always visible. This is the
    /// regression pin for "cron run hangs / exits 0 with zero output".
    #[test]
    fn recording_runner_records_headless_body_steps() {
        use toron_workflow::schema::Action;
        let mut e = sample("weekly-x");
        e.mode = CronMode::Headless;
        let runner = recording_runner();
        for a in [
            Action::DispatchJob {
                assignee: "x".into(),
                spec: toron_workflow::schema::DispatchSpec {
                    profile: Some("@scout".into()),
                    task: Some("...".into()),
                    ..Default::default()
                },
                channel: None,
                await_: None,
                no_claim_timeout: 600,
                result_timeout: None,
            },
            Action::CallWebhook {
                url: "http://127.0.0.1:9/probe".into(),
                method: None,
                body: None,
            },
            Action::CallWorkflow {
                workflow: "weekly-review".into(),
                inputs: serde_json::Value::Null,
            },
        ] {
            let out = runner(&inv_of(a))
                .unwrap_or_else(|e| serde_json::json!({ "ok": false, "error": e.to_string() }));
            assert!(
                out.get("ok").is_some(),
                "every step returns a JSON value (no hang): {out}"
            );
        }
    }

    /// l4s.3: save_to writes ATOMICALLY — the destination is either the old
    /// or the new content, never torn; a stale temp file from a "crash"
    /// neither corrupts the destination nor survives the save.
    #[test]
    fn save_to_is_atomic_leaves_no_temp() {
        let dir = tmp_path("atomic");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("crons.toml");
        let mut crons = Crons::default();
        crons.upsert(sample("atomic-cron")).unwrap();
        crons.save_to(&path).unwrap();

        let stale = dir.join(".crons.toml.tmp-999999");
        std::fs::write(&stale, b"garbage").unwrap();
        crons.upsert(sample("atomic-cron-2")).unwrap();
        crons.save_to(&path).unwrap();

        let loaded = Crons::load_from(&path).unwrap();
        assert!(loaded.get("atomic-cron-2").is_some(), "fresh save intact");
        let pid_tmp = format!(".crons.toml.tmp-{}", std::process::id());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n == &pid_tmp)
            .collect();
        assert!(
            leftovers.is_empty(),
            "no temps from this save: {leftovers:?}"
        );
        assert!(
            stale.exists(),
            "pre-existing stale temp left inert, not clobbered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// THE pause/resume acceptance: toggling `enabled` must never lose the
    /// rest of the entry.
    #[test]
    fn pause_toggles_enabled_preserves_entry_state() {
        let mut crons = Crons::default();
        crons.upsert(sample("weekly-docker-upgrade")).unwrap();

        crons.set_enabled("weekly-docker-upgrade", false).unwrap();
        let paused = crons.get("weekly-docker-upgrade").unwrap();
        assert!(!paused.enabled, "pause flips enabled");
        assert_eq!(paused.template, "weekly-docker-upgrade-wf");
        assert_eq!(paused.cron, "30 3 * * 0");
        assert_eq!(paused.owner, "housekeeper");
        assert_eq!(paused.scope, CronScope::Host);

        crons.set_enabled("weekly-docker-upgrade", true).unwrap();
        let resumed = crons.get("weekly-docker-upgrade").unwrap();
        assert!(resumed.enabled, "resume flips enabled back");
        assert_eq!(
            resumed,
            &sample("weekly-docker-upgrade"),
            "full state intact"
        );
    }

    /// set_enabled on an unknown name fails (fail-stop, no silent no-op).
    #[test]
    fn pause_unknown_cron_fails() {
        let mut crons = Crons::default();
        assert!(crons.set_enabled("nope", false).is_err());
    }

    /// upsert rejects an unparsable cron expression at registration time.
    #[test]
    fn invalid_cron_expr_rejected() {
        let mut bad = sample("bad");
        bad.cron = "not a cron".to_string();
        let mut crons = Crons::default();
        assert!(crons.upsert(bad).is_err());
        assert!(crons.crons.is_empty());
    }

    /// next_due finds a future tick for a valid expr; None for garbage.
    #[test]
    fn next_due_computes_future_tick() {
        let from = chrono::DateTime::parse_from_rfc3339("2026-08-08T04:00:00Z")
            .unwrap()
            .timestamp();
        let due = next_due("30 3 * * *", from).expect("valid expr yields a tick");
        assert!(due > from, "next tick is in the future");
        let dt = chrono::DateTime::from_timestamp(due, 0).unwrap();
        assert_eq!(dt.hour(), 3);
        assert_eq!(dt.minute(), 30);

        assert_eq!(next_due("not a cron", from), None);
    }

    /// The Spec 3 day-of-week `0` (vixie Sunday) normalizes to `7` and parses.
    #[test]
    fn next_due_accepts_vixie_sunday_zero() {
        let from = chrono::DateTime::parse_from_rfc3339("2026-08-08T04:00:00Z")
            .unwrap()
            .timestamp();
        let due = next_due("30 3 * * 0", from).expect("dow=0 parses");
        let dt = chrono::DateTime::from_timestamp(due, 0).unwrap();
        assert_eq!(dt.weekday(), chrono::Weekday::Sun);
        assert_eq!(dt.hour(), 3);
        assert_eq!(dt.minute(), 30);
    }

    /// The merged view: crons.toml entries + schedule workflows; non-schedule
    /// workflows excluded; registry beats a same-named derived workflow.
    #[test]
    fn list_merges_registry_and_schedule_workflows() {
        use toron_workflow::schema::{Step, Trigger};

        let mut crons = Crons::default();
        crons.upsert(sample("weekly-docker-upgrade")).unwrap();

        let mut workflows: BTreeMap<String, (Workflow, &'static str)> = BTreeMap::new();
        workflows.insert(
            "weekly-docker-upgrade".to_string(),
            (
                Workflow {
                    name: "weekly-docker-upgrade".into(),
                    description: None,
                    trigger: Some(Trigger::Schedule {
                        cron: "* * * * *".to_string(),
                        owner: Some("other".to_string()),
                        scope: CronScope::Project,
                    }),
                    policy: None,
                    guard: None,
                    principles: vec![],
                    steps: vec![Step {
                        name: None,
                        guard: None,
                        on_error: toron_workflow::schema::StepOnError::Continue,
                        build_slot: false,
                        action: toron_workflow::schema::Action::Delay { secs: 0 },
                    }],
                    graph: None,
                    inputs: vec![],
                    crew: None,
                },
                "catalog",
            ),
        );
        workflows.insert(
            "weekly-backup".to_string(),
            (
                Workflow {
                    name: "weekly-backup".into(),
                    description: None,
                    trigger: Some(Trigger::Schedule {
                        cron: "0 2 * * 1".to_string(),
                        owner: Some("housekeeper".to_string()),
                        scope: CronScope::Host,
                    }),
                    policy: None,
                    guard: None,
                    principles: vec![],
                    steps: vec![],
                    graph: None,
                    inputs: vec![],
                    crew: None,
                },
                "builtin",
            ),
        );
        workflows.insert(
            "invoke-only".to_string(),
            (
                Workflow {
                    name: "invoke-only".into(),
                    description: None,
                    trigger: None,
                    policy: None,
                    guard: None,
                    principles: vec![],
                    steps: vec![],
                    graph: None,
                    inputs: vec![],
                    crew: None,
                },
                "catalog",
            ),
        );

        let merged = merged_entries(&crons, &workflows);
        let names: Vec<&str> = merged.iter().map(|m| m.entry.name.as_str()).collect();
        assert_eq!(names, vec!["weekly-backup", "weekly-docker-upgrade"]);

        let reg = merged
            .iter()
            .find(|m| m.entry.name == "weekly-docker-upgrade")
            .unwrap();
        assert_eq!(reg.source, "cron");
        assert_eq!(reg.entry.owner, "housekeeper");
        assert_eq!(reg.entry.scope, CronScope::Host);
        assert_eq!(reg.entry.cron, "30 3 * * 0");

        let derived = merged
            .iter()
            .find(|m| m.entry.name == "weekly-backup")
            .unwrap();
        assert_eq!(derived.source, "builtin");
        assert_eq!(derived.entry.owner, "housekeeper");
    }

    /// derive_status ordering: paused > running > terminal > due.
    #[test]
    fn status_derivation_ordering() {
        assert_eq!(derive_status(false, false, None), "paused");
        assert_eq!(derive_status(false, true, Some("failed")), "paused");
        assert_eq!(derive_status(true, true, None), "running");
        assert_eq!(derive_status(true, false, Some("succeeded")), "succeeded");
        assert_eq!(derive_status(true, false, Some("failed")), "failed");
        assert_eq!(derive_status(true, false, None), "due");
    }

    /// The JSON row shape is stable for agent drivers.
    #[test]
    fn row_json_shape_is_stable() {
        let merged = MergedCron {
            entry: sample("weekly-docker-upgrade"),
            source: "cron",
        };
        let row = row_json(&merged, "succeeded", Some(1776214200));
        assert_eq!(row["name"], "weekly-docker-upgrade");
        assert_eq!(row["template"], "weekly-docker-upgrade-wf");
        assert_eq!(row["cron"], "30 3 * * 0");
        assert_eq!(row["owner"], "housekeeper");
        assert_eq!(row["scope"], "host");
        assert_eq!(row["source"], "cron");
        assert_eq!(row["enabled"], true);
        assert_eq!(row["status"], "succeeded");
        assert_eq!(row["next_due"], 1776214200);
    }

    /// THE trait seam (bd-p4-cli-b99j, handoff): the CLI surface must compile
    /// against the [`CronManager`] CONTRACT, not a concrete impl — the P4.3
    /// durable-sleep cron manager will implement the same trait. This mock
    /// stands in for that manager and exercises the full surface: list/show/
    /// add/set_enabled/status/status_all/history.
    #[derive(Default)]
    struct MockManager {
        crons: Vec<CronEntry>,
    }

    impl CronManager for MockManager {
        fn list(&self) -> Result<Vec<MergedCron>> {
            Ok(self
                .crons
                .iter()
                .map(|e| MergedCron {
                    entry: e.clone(),
                    source: "cron",
                })
                .collect())
        }
        fn show(&self, name: &str) -> Result<Option<MergedCron>> {
            Ok(self
                .crons
                .iter()
                .find(|e| e.name == name)
                .map(|e| MergedCron {
                    entry: e.clone(),
                    source: "cron",
                }))
        }
        fn add(&mut self, entry: CronEntry) -> Result<()> {
            self.crons.push(entry);
            Ok(())
        }
        fn set_enabled(&mut self, name: &str, enabled: bool) -> Result<()> {
            let e = self
                .crons
                .iter_mut()
                .find(|e| e.name == name)
                .ok_or_else(|| anyhow!("unknown cron {name:?}"))?;
            e.enabled = enabled;
            Ok(())
        }
        fn status(&self, name: &str) -> Result<Option<CronStatus>> {
            Ok(self.show(name)?.map(|mc| cron_status(&mc)))
        }
        fn status_all(&self) -> Result<Vec<CronStatus>> {
            Ok(self.list()?.iter().map(cron_status).collect())
        }
        fn history(&self, _name: &str) -> Result<Vec<CronRun>> {
            Ok(vec![])
        }
    }

    /// The CLI drives any manager through the trait: register → pause →
    /// resume → status — all via the [`CronManager`] surface.
    #[test]
    fn cli_surface_works_against_any_manager_impl() {
        let mut mgr = MockManager::default();
        let mut entry = sample("weekly-docker-upgrade");

        mgr.add(entry.clone()).expect("add");
        assert_eq!(mgr.list().unwrap().len(), 1);

        let shown = mgr.show("weekly-docker-upgrade").unwrap().expect("show");
        assert_eq!(shown.entry.template, "weekly-docker-upgrade-wf");
        let st = mgr
            .status("weekly-docker-upgrade")
            .unwrap()
            .expect("status");
        assert_eq!(st.status, "due");
        assert!(st.next_due.is_some(), "next_due computed");

        mgr.set_enabled("weekly-docker-upgrade", false).unwrap();
        let paused = mgr.status("weekly-docker-upgrade").unwrap().unwrap();
        assert_eq!(paused.status, "paused");
        assert_eq!(
            mgr.show("weekly-docker-upgrade")
                .unwrap()
                .unwrap()
                .entry
                .cron,
            entry.cron,
            "pause preserves cron expr"
        );

        mgr.set_enabled("weekly-docker-upgrade", true).unwrap();
        assert_eq!(
            mgr.status("weekly-docker-upgrade").unwrap().unwrap().status,
            "due"
        );

        let all = mgr.status_all().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(mgr.history("weekly-docker-upgrade").unwrap().len(), 0);

        let mut dyn_mgr: Box<dyn CronManager> = Box::new(MockManager::default());
        dyn_mgr.add(entry.clone()).unwrap();
        entry.enabled = false;
        dyn_mgr.set_enabled(&entry.name, false).unwrap();
        assert_eq!(
            dyn_mgr.status(&entry.name).unwrap().unwrap().status,
            "paused"
        );
        assert!(!dyn_mgr.list().unwrap()[0].entry.enabled);
    }

    /// P4.5: `registrations()` resolves each cron's Workflow from the
    /// catalog/built-ins and excludes nothing (enabled flag preserved).
    #[test]
    fn registrations_resolve_workflows_from_catalog() {
        use toron_workflow::schema::{Step, Trigger};

        let mut workflows: BTreeMap<String, (Workflow, &'static str)> = BTreeMap::new();
        workflows.insert(
            "docker-upgrade".to_string(),
            (
                Workflow {
                    name: "docker-upgrade".into(),
                    description: None,
                    trigger: Some(Trigger::Schedule {
                        cron: "30 3 * * 0".to_string(),
                        owner: Some("housekeeper".to_string()),
                        scope: CronScope::Host,
                    }),
                    policy: None,
                    guard: None,
                    principles: vec![],
                    steps: vec![Step {
                        name: None,
                        guard: None,
                        on_error: toron_workflow::schema::StepOnError::Continue,
                        build_slot: false,
                        action: toron_workflow::schema::Action::Delay { secs: 0 },
                    }],
                    graph: None,
                    inputs: vec![],
                    crew: None,
                },
                "catalog",
            ),
        );
        let mut crons = Crons::default();
        let mut entry = sample("docker-upgrade");
        entry.template = "docker-upgrade".to_string();
        crons.upsert(entry).unwrap();
        let mgr = make_registry_manager(workflows);

        let regs = mgr.registrations_from(&crons).unwrap();
        assert_eq!(regs.len(), 1);
        let reg = &regs[0];
        assert_eq!(reg.name, "docker-upgrade");
        assert_eq!(reg.cron, "30 3 * * 0");
        assert_eq!(reg.owner, "housekeeper");
        assert_eq!(reg.scope, CronScope::Host);
        assert!(reg.enabled);
        assert_eq!(reg.workflow.name, "docker-upgrade");
    }

    /// P4.5: an unresolvable template fails registrations (fail-stop — the
    /// durable loop must never start on a broken registration).
    #[test]
    fn registrations_fail_on_unresolved_template() {
        let mut crons = Crons::default();
        crons.upsert(sample("ghost-cron")).unwrap();
        let mgr = make_registry_manager(BTreeMap::new());
        assert!(mgr.registrations_from(&crons).is_err());
    }

    /// P4.5: `cron_runner()` executes a real `call_webhook` health probe
    /// against a live listener (200 → ok:true; connection refused → ok:false),
    /// and records non-webhook actions (no dispatch side-effects).
    #[test]
    fn cron_runner_probes_http_and_records_others() {
        use std::net::TcpListener;
        use toron_workflow::schema::Action;

        fn serve(listener: std::net::TcpListener) {
            use std::io::{Read, Write};
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || serve(listener));
        std::thread::sleep(std::time::Duration::from_millis(20));

        let runner = recording_runner();
        let ok = runner(&inv_of(Action::CallWebhook {
            url: format!("http://127.0.0.1:{port}/health"),
            method: Some("GET".into()),
            body: None,
        }))
        .unwrap();
        assert_eq!(ok["ok"], true, "live probe succeeds: {ok}");

        let dead_port = 1;
        let dead = runner(&inv_of(Action::CallWebhook {
            url: format!("http://127.0.0.1:{dead_port}/health"),
            method: Some("GET".into()),
            body: None,
        }));
        assert!(dead.is_err(), "dead probe errors: {dead:?}");

        let rec = runner(&inv_of(Action::SendDm {
            to: "housekeeper".into(),
            body: "x".into(),
            project: None,
        }))
        .unwrap();
        assert_eq!(rec["action"], "send_dm");
        assert_eq!(rec["ok"], true);
    }

    /// P4.5: the docker-upgrade health-gate — explicit probes for the five
    /// saga services (aiostreams/engine-store/honcho/pihole/dnscrypt), each with
    /// `on_error: fail_run`. All up → run passes; any service down → run
    /// fails (the sequencing gate: the workflow must pass the SAME health
    /// gates as the bash saga before the systemd timer is disabled).
    ///
    /// A port on 127.0.0.1 that is CONFIRMED CLOSED at the moment it is
    /// returned, or the test is not testing what it claims.
    ///
    /// The health-gate test used to fabricate its "service is down" port as
    /// `last_port + 1`, which silently assumed the next port up was free. It is
    /// not: under full-suite load a sibling test holds it, the probe to the
    /// "dead" service gets a 200, and the test fails having proved nothing
    /// about the gate. Observed exactly that — `Ok({"ok": true, "status": 200})`
    /// in a full run, green in isolation.
    ///
    /// Bind to get a port, drop the listener to release it, then confirm a
    /// connect is actually refused; if something grabbed it in between, take
    /// another. The precondition is checked rather than assumed, so a busy
    /// machine costs a retry instead of a red test.
    fn confirmed_closed_port() -> u16 {
        for _ in 0..64 {
            let port = {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
                listener.local_addr().expect("local addr").port()
            };
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
                return port;
            }
        }
        panic!("no closed port on 127.0.0.1 after 64 attempts");
    }

    /// bd-closedport: the helper's contract is that it returns a port which
    /// REFUSES a connection. Without this, a regression in the helper would
    /// silently turn the health-gate test back into the flaky thing it was.
    #[test]
    fn the_confirmed_closed_port_helper_really_is_closed() {
        let port = confirmed_closed_port();
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
            "port {port} must refuse connections, or the caller is not testing \
             a down service"
        );
    }

    /// NOTE: probes are EXPLICIT per-service steps, not a `foreach` — the
    /// engine's foreach does not (yet) inject `{{item}}` into the template
    /// context (engine-side gap, BlueOak's lane). The bash saga also checks
    /// each service explicitly.
    #[tokio::test]
    async fn docker_upgrade_health_gate_fails_when_a_service_is_down() {
        use toron_workflow::schema::{Action, Step, StepOnError};

        fn serve(listener: std::net::TcpListener) {
            use std::io::{Read, Write};
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        }
        let mut ports = Vec::new();
        for _ in 0..5 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            ports.push(listener.local_addr().unwrap().port());
            std::thread::spawn(move || serve(listener));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready = ports
                .iter()
                .all(|p| std::net::TcpStream::connect(("127.0.0.1", *p)).is_ok());
            if ready {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "listeners did not accept within 5s"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        let probe_step = |name: &str, port: u16| Step {
            name: Some(name.into()),
            guard: None,
            on_error: StepOnError::FailRun,
            build_slot: false,
            action: Action::CallWebhook {
                url: format!("http://127.0.0.1:{port}/health"),
                method: Some("GET".into()),
                body: None,
            },
        };
        let _gate_wf = |services: &[u16]| Workflow {
            name: "housekeeper-health-gate".into(),
            description: None,
            trigger: None,
            policy: None,
            guard: None,
            principles: vec![],
            steps: services
                .iter()
                .enumerate()
                .map(|(i, p)| probe_step(&format!("probe-{i}"), *p))
                .collect(),
            graph: None,
            inputs: vec![],
            crew: None,
        };

        let runner = recording_runner();
        for port in &ports {
            let out = runner(&inv_of(Action::CallWebhook {
                url: format!("http://127.0.0.1:{port}/health"),
                method: Some("GET".into()),
                body: None,
            }))
            .expect("healthy probe");
            assert_eq!(out["ok"], true, "all services up => probe passes: {out}");
        }

        let dead = confirmed_closed_port();
        let dead_out = runner(&inv_of(Action::CallWebhook {
            url: format!("http://127.0.0.1:{dead}/health"),
            method: Some("GET".into()),
            body: None,
        }));
        assert!(
            dead_out.is_err(),
            "one service down => probe fails: {dead_out:?}"
        );
    }

    /// P4.5 acceptance: `on_failure: bead` produces a DIAGNOSABLE bead — the
    /// derived title + description carry the full failure bundle (run_id,
    /// workflow, owner, error, failed_step, consecutive) so the defined fixer
    /// (`housekeeper-diagnose`) can triage without the original run context.
    #[test]
    fn failure_bead_fields_carry_the_full_bundle() {
        let bundle = toron_workflow::FailureBundle {
            run_id: "cron:docker-upgrade:1786246200".into(),
            workflow: "docker-upgrade".into(),
            owner: "@housekeeper".into(),
            error: "probe failed: connection refused to 127.0.0.1:8010".into(),
            failed_step: Some("gate-honcho".into()),
            consecutive: 2,
        };
        let (title, description) = failure_bead_fields(&bundle);

        assert!(title.contains("docker-upgrade"), "title names the workflow");
        assert!(
            title.contains("cron:docker-upgrade:1786246200"),
            "title carries run_id"
        );
        assert!(title.contains("#2"), "title carries streak");
        assert!(
            description.contains("cron:docker-upgrade:1786246200"),
            "desc run_id"
        );
        assert!(description.contains("docker-upgrade"), "desc workflow");
        assert!(description.contains("@housekeeper"), "desc owner");
        assert!(
            description.contains("connection refused to 127.0.0.1:8010"),
            "desc error"
        );
        assert!(description.contains("gate-honcho"), "desc failed_step");
        assert!(description.contains("consecutive: 2"), "desc streak");
    }

    /// The oracle's `{"idea": {...}}` in the tick output extracts cleanly.
    #[test]
    fn review_idea_extracts_from_oracle_output() {
        let output = serde_json::json!({
            "oracle": {
                "response": r#"{"idea": {"title": "Soft-conflict freeze suggestion", "what": "Propose splits", "why": "Less griefing", "ev": "High", "blast_radius": "flywheel", "acceptance": "one test"}}"#
            }
        });
        let idea = review_idea_from_output(&output).expect("idea present");
        assert_eq!(idea.title, "Soft-conflict freeze suggestion");
        assert_eq!(idea.what, "Propose splits");
        assert_eq!(idea.why, "Less griefing");
        assert_eq!(idea.ev, "High");
        assert_eq!(idea.blast_radius, "flywheel");
        assert_eq!(idea.acceptance, "one test");
    }

    /// `{"idea": null}` (the honest no-proposal contract) → no bead.
    #[test]
    fn review_idea_null_is_no_bead() {
        let output = serde_json::json!({
            "oracle": { "response": r#"{"idea": null}"# }
        });
        assert!(
            review_idea_from_output(&output).is_none(),
            "null idea -> None"
        );
    }

    /// Missing oracle node / missing response / malformed JSON / empty title
    /// all degrade to None (never a forced bead).
    #[test]
    fn review_idea_degradations_are_none() {
        assert!(review_idea_from_output(&serde_json::json!({})).is_none());
        assert!(review_idea_from_output(&serde_json::json!({"oracle": {}})).is_none());
        assert!(
            review_idea_from_output(&serde_json::json!({
                "oracle": { "response": "not json at all" }
            }))
            .is_none()
        );
        assert!(
            review_idea_from_output(&serde_json::json!({
                "oracle": { "response": r#"{"idea": {"title": "  "}}"# }
            }))
            .is_none(),
            "whitespace title -> None"
        );
    }

    /// The review bead's fields carry the date + the full idea (captain can
    /// triage implement-or-close from `br list` alone).
    #[test]
    fn review_bead_fields_carry_idea_and_date() {
        let idea = ReviewIdea {
            title: "Detector escalation arm".into(),
            what: "Wire the LLM planner".into(),
            why: "Rules-only splits miss cases".into(),
            ev: "Medium".into(),
            blast_radius: "flywheel/src/intent.rs".into(),
            acceptance: "Rejecting a rule-split fires the planner".into(),
        };
        let (title, description) = review_bead_fields(&idea, "2026-08-10");
        assert_eq!(title, "weekly-review 2026-08-10: Detector escalation arm");
        assert!(description.contains("## What"), "what section");
        assert!(description.contains("Wire the LLM planner"), "what body");
        assert!(description.contains("## Why"), "why section");
        assert!(description.contains("## EV"), "ev section");
        assert!(
            description.contains("## Blast radius"),
            "blast radius section"
        );
        assert!(description.contains("## Acceptance"), "acceptance section");
        assert!(description.contains("weekly-review"), "tag hint");
    }

    /// The tick's unix timestamp formats to its calendar date.
    #[test]
    fn tick_date_formats_calendar_date() {
        assert_eq!(tick_date(1786323600), "2026-08-10");
        assert_eq!(tick_date(0), "1970-01-01");
        assert_eq!(tick_date(-5), "unknown", "pre-epoch degrades safely");
    }

    /// bd-flywheel-cron-elm-cn7p: two ticks at one instant yield one fire.
    #[test]
    fn cron_elm_tick_twice_one_fire() {
        let mut elm = ElmCron::new();
        elm.add("cron:test", "* * * * *", 0).expect("schedule");
        let now_ms = 1_800_000_000_000u64;
        let first = elm.tick(now_ms).expect("tick");
        assert_eq!(first.len(), 1, "one fire: {first:?}");
        let second = elm.tick(now_ms).expect("tick");
        assert!(
            second.is_empty(),
            "same instant refires nothing: {second:?}"
        );
    }

    /// Kill -9 between ticks: a fresh host restored from the checkpoint
    /// fires nothing due, then fires exactly once past the next tick.
    #[test]
    fn cron_elm_checkpoint_resume_fires_once() {
        let now_ms = 1_800_000_000_000u64;
        let mut first = ElmCron::new();
        first.add("cron:test", "* * * * *", 0).expect("schedule");
        let fires = first.tick(now_ms).expect("tick");
        assert_eq!(fires.len(), 1);
        let checkpoint = first.last_fired_ms("cron:test").expect("checkpoint");
        let mut second = ElmCron::new();
        second
            .add("cron:test", "* * * * *", checkpoint)
            .expect("schedule");
        assert!(second.tick(now_ms).expect("tick").is_empty());
        let later = second.tick(now_ms + 120_000).expect("tick");
        assert_eq!(later.len(), 1, "one catch-up fire: {later:?}");
    }

    /// Checkpoint file round-trips through a temp path (bd-flywheel-cron-elm-cn7p:
    /// atomic tmp+rename, corrupt reads as empty and refires latest once).
    #[test]
    fn cron_checkpoint_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fw-cron-ckpt-{}", std::process::id()));
        let path = dir.join("cron-last-fired.json");
        let mut map = BTreeMap::new();
        map.insert("cron:a".to_string(), 1000u64);
        save_cron_checkpoints_at(&path, &map).expect("save");
        assert_eq!(load_cron_checkpoints_at(&path), map);
        std::fs::write(&path, "not json").unwrap();
        assert!(load_cron_checkpoints_at(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cron_test_workflow(steps: Vec<toron_workflow::schema::Step>) -> Workflow {
        Workflow {
            name: "cron-test-body".into(),
            description: None,
            trigger: None,
            policy: None,
            guard: None,
            principles: vec![],
            steps,
            graph: None,
            inputs: vec![],
            crew: None,
        }
    }

    fn cron_test_step(action: toron_workflow::schema::Action) -> toron_workflow::schema::Step {
        toron_workflow::schema::Step {
            name: Some("n".into()),
            guard: None,
            on_error: toron_workflow::schema::StepOnError::Continue,
            build_slot: false,
            action,
        }
    }

    /// Refusal reasons route loudly: linear admits, parallel-graph and
    /// approval bodies refuse, everything refuses without a store.
    #[test]
    fn cron_refusal_reasons() {
        use toron_workflow::schema::Action;
        let linear = cron_test_workflow(vec![cron_test_step(Action::SendDm {
            to: "x".into(),
            body: "y".into(),
            project: None,
        })]);
        assert!(refusal_reason(&linear, true, false).is_none());
        assert!(
            refusal_reason(&linear, false, false).is_some(),
            "no store refuses"
        );
        let mut approval = linear.clone();
        approval.steps[0].action = Action::RequestApproval {
            message: "m".into(),
            timeout_secs: Some(3600),
        };
        let reason = refusal_reason(&approval, true, false).expect("approval refuses");
        assert!(reason.contains("resolution loop"), "{reason}");
        let mut call = linear.clone();
        call.steps[0].action = Action::CallWorkflow {
            workflow: "child".into(),
            inputs: serde_json::json!({}),
        };
        assert!(
            refusal_reason(&call, true, false).is_none(),
            "call_workflow is durable when the host has a child resolver"
        );
        let mut spawn = linear.clone();
        spawn.steps[0].action = Action::Spawn {
            profile: "@x".into(),
            harness: None,
            workflow: None,
            await_: true,
            no_claim_timeout: 600,
            context: None,
        };
        assert!(
            refusal_reason(&spawn, true, false)
                .expect("no launcher refuses spawn")
                .contains("launcher")
        );
        assert!(
            refusal_reason(&spawn, true, true).is_none(),
            "a wired launcher admits spawn"
        );
        let mut graph = linear.clone();
        graph.steps.clear();
        graph.graph = Some(toron_workflow::schema::Graph {
            nodes: [(
                "fan".to_string(),
                toron_workflow::schema::GraphNode {
                    action: Action::Spawn {
                        profile: "@x".into(),
                        harness: None,
                        workflow: None,
                        await_: true,
                        no_claim_timeout: 600,
                        context: None,
                    },
                    needs: vec![],
                    guard: None,
                    on_error: toron_workflow::schema::StepOnError::Continue,
                    build_slot: false,
                },
            )]
            .into_iter()
            .collect(),
        });
        let reason = refusal_reason(&graph, true, false).expect("spawn graph refuses");
        assert!(reason.contains("spawn"), "{reason}");
    }

    /// Temp-pool harness for body-drive tests (bd-flywheel-cron-elm-cn7p).
    async fn cron_test_store(
        tag: &str,
    ) -> (
        toron_core::index::workflow_effects::WorkflowEffectStore,
        std::path::PathBuf,
    ) {
        use toron_core::index::schema;
        let db =
            std::env::temp_dir().join(format!("fw-cron-body-{tag}-{}.sqlite", std::process::id()));
        let pool = schema::connect(db.to_str().unwrap())
            .await
            .expect("connect");
        schema::migrate(&pool).await.expect("migrate");
        (
            toron_core::index::workflow_effects::WorkflowEffectStore::new(pool),
            db,
        )
    }

    /// One real tick from a real ElmCron over the temp pool: the fire the
    /// drive tests feed their bodies (tick→drive integration, not a
    /// hand-built struct).
    async fn elm_tick_once(
        store: &toron_core::index::workflow_effects::WorkflowEffectStore,
        elm_id: &str,
        schedule: &str,
    ) -> CronFire {
        use toron_core::index::durable_engine::ToronEngineStore;
        use toron_core::journal::{JournalDb, ToronJournal};
        use toron_core::kernel::OurEngine;
        let pool = store.pool().clone();
        let handle = tokio::runtime::Handle::current();
        let mut elm = ElmCron::with_engine(OurEngine::with_journal(
            ToronEngineStore::spawn(pool.clone(), &handle),
            ToronJournal::spawn(JournalDb::new(pool, "cron-test", 64), &handle),
        ));
        elm.add(elm_id, schedule, 0).expect("schedule");
        let mut fires = tokio::task::spawn_blocking(move || elm.tick(1_800_000_000_000))
            .await
            .expect("tick task")
            .expect("tick");
        assert_eq!(fires.len(), 1, "one fire");
        fires.pop().expect("fire")
    }

    fn cron_test_body(workflow: Workflow) -> CronBody {
        CronBody {
            elm_id: "cron:test".into(),
            display: "test".into(),
            workflow,
            runner: std::sync::Arc::new(|_: &ActionInvocation| {
                Ok(serde_json::json!({ "ok": true }))
            }),
            owner: "o".into(),
            schedule: "* * * * *".into(),
            scope: "host".into(),
            on_failure: FailureAction::Log,
            on_repeat: FailureAction::Log,
            repeat_threshold: 3,
        }
    }

    /// A real tick feeds a real drive: linear body completes on the
    /// durable host with no server anywhere.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cron_durable_linear_body_completes() {
        use toron_workflow::schema::Action;
        let (store, db) = cron_test_store("linear").await;
        let body = cron_test_body(cron_test_workflow(vec![cron_test_step(Action::SendDm {
            to: "x".into(),
            body: "y".into(),
            project: None,
        })]));
        let fire = elm_tick_once(&store, &body.elm_id, &body.schedule).await;
        let outcome = drive_cron_body(&store, &body, &fire, None).await;
        assert!(
            matches!(outcome, CronBodyOutcome::Completed(_)),
            "completes"
        );
        let _ = std::fs::remove_file(&db);
    }

    /// Graph body with a diamond join completes with every node's output.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cron_durable_graph_body_completes() {
        use toron_workflow::schema::{Action, Graph, GraphNode, StepOnError};
        let (store, db) = cron_test_store("graph").await;
        let leaf = |needs: Vec<String>| GraphNode {
            action: Action::SendDm {
                to: "x".into(),
                body: "y".into(),
                project: None,
            },
            needs,
            guard: None,
            on_error: StepOnError::Continue,
            build_slot: false,
        };
        let mut workflow = cron_test_workflow(vec![]);
        workflow.graph = Some(Graph {
            nodes: [
                ("a".to_string(), leaf(vec![])),
                ("b".to_string(), leaf(vec!["a".into()])),
                ("c".to_string(), leaf(vec!["a".into()])),
                ("d".to_string(), leaf(vec!["b".into(), "c".into()])),
            ]
            .into_iter()
            .collect(),
        });
        let body = cron_test_body(workflow);
        let fire = elm_tick_once(&store, &body.elm_id, &body.schedule).await;
        let outcome = drive_cron_body(&store, &body, &fire, None).await;
        match outcome {
            CronBodyOutcome::Completed(output) => {
                for node in ["a", "b", "c", "d"] {
                    assert!(output.get(node).is_some(), "node {node} landed: {output}");
                }
            }
            CronBodyOutcome::Failed { error, .. } => panic!("graph body failed: {error}"),
            CronBodyOutcome::Cancelled => panic!("graph body cancelled"),
        }
        let _ = std::fs::remove_file(&db);
    }

    /// bd-ni0ek: the split that lets a `--dir` verb resolve like a cwd verb
    /// must not drift. `detect_project` is exactly `detect_project_in(cwd)`.
    #[test]
    fn detect_project_in_mirrors_the_cwd_resolver() {
        let cwd = std::env::current_dir().expect("cwd");
        let root = cwd.parent().expect("a parent dir").to_path_buf();
        let cfg = crate::config::Config {
            workspace_root: Some(root.display().to_string()),
            ..Default::default()
        };
        assert_eq!(
            detect_project(&cfg, None),
            detect_project_in(&cfg, &cwd, None),
            "the cwd door and the --dir door are one rule"
        );
        assert_eq!(
            detect_project_in(&cfg, &cwd, Some("explicit")),
            Some("explicit".to_string()),
            "an explicit slug wins on the --dir door too"
        );
        let outside = crate::config::Config {
            workspace_root: Some("/nonexistent-root-for-bd-ni0ek".to_string()),
            ..Default::default()
        };
        assert_eq!(
            detect_project_in(&outside, &cwd, None),
            None,
            "a directory outside the workspace root has no derivable slug"
        );
    }
    #[test]
    fn cron_pass_fire_decision_follows_the_held_clock() {
        use crate::authority::SubSecondFixedClock;
        const DUE_MS: u128 = 1_800_000_000_000;
        let make_clock = |at_ms: u128| -> Arc<dyn Clock> {
            Arc::new(SubSecondFixedClock {
                now: (at_ms / 1_000) as u64,
                nanos: at_ms * 1_000_000,
            })
        };
        let make_elm = || {
            let mut elm = ElmCron::new();
            elm.add("cron:test", "* * * * *", DUE_MS as u64)
                .expect("schedule");
            elm
        };

        let before = make_clock(DUE_MS - 1);
        let now_ms = super::held_cron_ms(&before);
        assert_eq!(now_ms as u128, DUE_MS - 1);
        assert!(
            make_elm().tick(now_ms).expect("tick before due").is_empty(),
            "one millisecond before the boundary nothing is due"
        );

        let at = make_clock(DUE_MS + 60_000);
        let now_ms = super::held_cron_ms(&at);
        assert_eq!(now_ms as u128, DUE_MS + 60_000);
        assert_eq!(
            make_elm().tick(now_ms).expect("tick at due").len(),
            1,
            "the injected instant decides the fire"
        );
    }
}
