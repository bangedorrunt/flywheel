// governed-by: ADR-0039
//! `flywheel integration install --all` and `flywheel integration status`: bring every
//! supported harness present on the machine to a current state, and report
//! each part (plugin, mcp, prompts, hooks) per harness.
//!
//! The decision is pure: `observe` reads, `decide` maps rows to actions, `perform`
//! writes. Every path derives from an injected [`Env`], so tests run against a
//! temp root and never see the real HOME.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::cmd::integration::IntegrationPaths;
use crate::harness_registry::{self, EventsClient, EventsPlugin};
use crate::integration::InstallStatus;

pub(crate) const DEFAULT_MCP_URL: &str = "http://127.0.0.1:18080/mcp";

/// Marketplace name this installer registers in the operator's Claude
/// settings. Distinct from any operator-curated marketplace so our entry
/// never collides with (or clobbers) theirs.
pub(crate) const CLAUDE_MARKETPLACE: &str = "flywheel";
/// Enabled-plugins key for the registration above: always this plugin id on
/// this marketplace. The spawn clash check exempts exactly this entry.
pub(crate) const CLAUDE_PLUGIN_ID: &str = "mcp-events@flywheel";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Plugin,
    Mcp,
    Prompts,
    Hooks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Presence {
    Present,
    Absent,
}

/// One harness the installer knows. Registry harnesses use their canonical
/// name; `omp` and `pa` take prompts only and are not in the registry.
pub(crate) struct Target {
    pub(crate) name: &'static str,
    pub(crate) cli: &'static str,
    pub(crate) config_dir: &'static str,
    pub(crate) prompts: Option<(&'static str, &'static str)>,
    pub(crate) mcp: bool,
    pub(crate) hooks: bool,
}

pub(crate) const TARGETS: &[Target] = &[
    Target {
        name: "opencode",
        cli: "opencode",
        config_dir: ".config/opencode",
        prompts: Some(("opencode", ".config/opencode/commands")),
        mcp: true,
        hooks: false,
    },
    Target {
        name: "pi",
        cli: "pi",
        config_dir: ".pi",
        prompts: Some(("pi", ".pi/agent/prompts")),
        mcp: true,
        hooks: false,
    },
    Target {
        name: "claude",
        cli: "claude",
        config_dir: ".claude",
        prompts: Some(("claude", ".claude/skills")),
        mcp: false,
        hooks: false,
    },
    Target {
        name: "antigravity",
        cli: "agy",
        config_dir: ".gemini",
        prompts: Some(("skills", ".agents/skills")),
        mcp: false,
        hooks: true,
    },
    Target {
        name: "codex",
        cli: "codex",
        config_dir: ".codex",
        prompts: Some(("skills", ".agents/skills")),
        mcp: false,
        hooks: true,
    },
    Target {
        name: "omp",
        cli: "omp",
        config_dir: ".omp",
        prompts: Some(("omp", ".omp/agent/prompts")),
        mcp: false,
        hooks: false,
    },
    Target {
        name: "pa",
        cli: "pa",
        config_dir: ".prime",
        prompts: Some(("pa", ".prime/agent/commands")),
        mcp: false,
        hooks: false,
    },
];

#[cfg(test)]
pub(crate) const NO_INTEGRATION: &[&str] = &[];

#[derive(Debug)]
pub(crate) struct Env {
    pub(crate) paths: IntegrationPaths,
    pub(crate) data_home: PathBuf,
    pub(crate) url: String,
    pub(crate) on_path: Option<fn(&str) -> bool>,
    /// Global plugin registration (bd-k6cfk step 2). Off by default: install
    /// --all only converges the data-home builds and never writes operator
    /// plugin config, so a seat can never load both the global copy and its
    /// per-seat copy. Step 3 turns this on and removes per-seat injection.
    pub(crate) global_plugins: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) name: &'static str,
    pub(crate) presence: Presence,
    pub(crate) parts: Vec<(Part, InstallStatus)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Mcp(&'static str),
    Prompts { kind: &'static str, dir: PathBuf },
    Hooks(&'static str),
    Plugin(&'static str),
}

fn target(name: &str) -> Option<&'static Target> {
    TARGETS.iter().find(|t| t.name == name)
}

pub(crate) fn presence(cli_on_path: bool, config_dir_exists: bool) -> Presence {
    if cli_on_path || config_dir_exists {
        Presence::Present
    } else {
        Presence::Absent
    }
}

pub(crate) fn is_temp_home(home: &Path, temp_roots: &[PathBuf]) -> bool {
    temp_roots.iter().any(|root| home.starts_with(root))
}

pub(crate) fn resolve_env(
    root: Option<&Path>,
    home: Option<&str>,
    xdg_data_home: Option<&str>,
    codex_home: Option<&str>,
    temp_roots: &[PathBuf],
    url: Option<&str>,
) -> Result<Env> {
    let url = url.unwrap_or(DEFAULT_MCP_URL).to_string();
    if let Some(root) = root {
        return Ok(Env {
            paths: IntegrationPaths {
                home: root.to_path_buf(),
                codex_home: root.join(".codex"),
            },
            data_home: root.join(".local/share"),
            url,
            on_path: None,
            global_plugins: false,
        });
    }
    let home = home
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is unset"))?;
    if is_temp_home(&home, temp_roots) {
        bail!(
            "refusing to write under temp HOME {}; pass --root <dir> to confirm",
            home.display()
        );
    }
    let nonempty = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(PathBuf::from);
    Ok(Env {
        data_home: nonempty(xdg_data_home).unwrap_or_else(|| home.join(".local/share")),
        paths: IntegrationPaths {
            codex_home: nonempty(codex_home).unwrap_or_else(|| home.join(".codex")),
            home,
        },
        url,
        on_path: Some(crate::command_exists),
        // Tests construct Env through here and set the flag explicitly;
        // production flips it on in env_from_process.
        global_plugins: false,
    })
}

pub(crate) fn env_from_process(root: Option<&Path>, url: Option<&str>) -> Result<Env> {
    let var = |k: &str| std::env::var(k).ok();
    let mut temps = vec![
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/var/folders"),
        PathBuf::from("/private/var/folders"),
    ];
    temps.extend(std::env::temp_dir().canonicalize());
    let mut env = resolve_env(
        root,
        var("HOME").as_deref(),
        var("XDG_DATA_HOME").as_deref(),
        var("CODEX_HOME").as_deref(),
        &temps,
        url,
    )?;
    // Step 3 turns this on and removes per-seat injection in the same change.
    env.global_plugins = var("FLYWHEEL_MCP_GLOBAL_PLUGINS").is_some_and(|v| v == "1");
    Ok(env)
}

pub(crate) fn print_lines(lines: Result<Vec<String>>) -> Result<()> {
    for line in lines? {
        println!("{line}");
    }
    Ok(())
}

pub(crate) fn mcp_state(upsert_report: &str) -> InstallStatus {
    if upsert_report.contains("unchanged") {
        InstallStatus::Current
    } else if upsert_report.contains("added") {
        InstallStatus::Missing
    } else {
        InstallStatus::Stale
    }
}

/// `built` is the pinned build's revision in the data home. `live` is the
/// revision of a separate load path the harness reads (antigravity), or
/// `None` when the harness loads the build in place.
pub(crate) fn plugin_verdict(built: Option<&str>, live: Option<Option<&str>>) -> InstallStatus {
    let Some(built) = built else {
        return InstallStatus::Missing;
    };
    match live {
        None => InstallStatus::Current,
        Some(None) => InstallStatus::Missing,
        Some(Some(rev)) if rev == built => InstallStatus::Current,
        Some(Some(_)) => InstallStatus::Stale,
    }
}

pub(crate) fn stale_count(rows: &[Row]) -> usize {
    rows.iter()
        .filter(|r| r.presence == Presence::Present)
        .flat_map(|r| &r.parts)
        .filter(|(_, st)| *st != InstallStatus::Current)
        .count()
}

/// A non-current plugin becomes an action only when the data-home build
/// exists to register; a missing build stays stale and the final report
/// points at `stack.sh plugins`. The flag gate lives in observe: with the
/// flag off a present build reads Current, so no Plugin action is ever
/// emitted and nothing global is registered.
pub(crate) fn decide(rows: &[Row], env: &Env) -> Vec<Action> {
    let mut actions: Vec<Action> = Vec::new();
    for row in rows.iter().filter(|r| r.presence == Presence::Present) {
        let Some(t) = target(row.name) else { continue };
        for (part, st) in &row.parts {
            if *st == InstallStatus::Current {
                continue;
            }
            let action = match part {
                Part::Plugin => {
                    if plugin_build_present(t.name, env) {
                        Action::Plugin(t.name)
                    } else {
                        continue;
                    }
                }
                Part::Mcp => Action::Mcp(t.name),
                Part::Hooks => Action::Hooks(t.name),
                Part::Prompts => {
                    let Some((kind, rel)) = t.prompts else {
                        continue;
                    };
                    Action::Prompts {
                        kind,
                        dir: env.paths.home.join(rel),
                    }
                }
            };
            if !actions.contains(&action) {
                actions.push(action);
            }
        }
    }
    actions
}

/// True when the data-home install root for a harness has a stamped build.
/// perform() registers that build; without one it reports and leaves the
/// part stale so `install --all` fails loudly instead of writing pointers
/// at nothing.
fn plugin_build_present(name: &str, env: &Env) -> bool {
    let kind = match harness_registry::events_client(name) {
        EventsClient::Plugin(kind) => kind,
        _ => return false,
    };
    install_is_built(&install_root(&kind, &env.data_home))
}

fn state_word(st: InstallStatus) -> &'static str {
    match st {
        InstallStatus::Current => "current",
        InstallStatus::Stale => "stale",
        InstallStatus::Missing => "missing",
    }
}

pub(crate) fn render_row(row: &Row, global: bool) -> String {
    match row.presence {
        Presence::Absent => format!("{}: absent (skipped)", row.name),
        Presence::Present => {
            let cell = |part: Part| {
                row.parts
                    .iter()
                    .find(|(p, _)| *p == part)
                    .map_or("n/a", |(_, st)| {
                        if global && part == Part::Plugin && *st == InstallStatus::Current {
                            "registered+current"
                        } else {
                            state_word(*st)
                        }
                    })
            };
            format!(
                "{}: plugin={} mcp={} prompts={} hooks={}",
                row.name,
                cell(Part::Plugin),
                cell(Part::Mcp),
                cell(Part::Prompts),
                cell(Part::Hooks),
            )
        }
    }
}

fn config_dir(t: &Target, env: &Env) -> PathBuf {
    if t.name == "codex" {
        env.paths.codex_home.clone()
    } else {
        env.paths.home.join(t.config_dir)
    }
}

fn mcp_path(name: &str, env: &Env) -> Option<PathBuf> {
    let home = &env.paths.home;
    match name {
        "opencode" => Some(home.join(".config/opencode/opencode.json")),
        "pi" => Some(home.join(".pi/agent/mcp.json")),
        _ => None,
    }
}

fn upsert_mcp(name: &str, env: &Env, dry: bool) -> Result<String> {
    let path = mcp_path(name, env).ok_or_else(|| anyhow::anyhow!("no MCP config for {name}"))?;
    match name {
        "opencode" => crate::upsert_opencode_toron(&path, &env.url, dry),
        _ => crate::upsert_pi_toron(&path, &env.url, dry),
    }
}

/// Read a JSON object from disk, or start from an empty one when the file
/// is absent. A present-but-corrupt file is an error: silently replacing
/// operator config would destroy their entries.
fn read_json_object(path: &Path) -> Result<serde_json::Map<String, serde_json::Value>> {
    let Some(raw) = std::fs::read_to_string(path).ok() else {
        return Ok(serde_json::Map::new());
    };
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("{} is not JSON: {e}", path.display()))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("{} root must be a JSON object", path.display()))
}

/// Write JSON back only when it changed, so a second install is byte-identical.
/// Always backs the file up once before the first edit.
fn write_json_if_changed(path: &Path, doc: &serde_json::Value) -> Result<bool> {
    let unchanged = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .is_some_and(|current| &current == doc);
    if unchanged {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::cmd::integration::backup_once(path)?;
    let tmp = path.with_extension("flywheel.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(doc)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(true)
}

/// Ensure a JSON array at `doc[key]` contains exactly one of our entries:
/// drop stale copies of ours (old install roots) plus anything `drop_extra`
/// names, keep every foreign entry, append ours when missing. Returns
/// (changed, added): unchanged means byte-identical on rewrite.
fn ensure_plugin_array_entry(
    doc: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    want: &str,
    drop_extra: impl Fn(&str) -> bool,
) -> Result<(bool, bool)> {
    let arr = doc
        .entry(key.to_string())
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    let Some(list) = arr.as_array_mut() else {
        anyhow::bail!("expected {key} to be an array");
    };
    let before: Vec<serde_json::Value> = list.clone();
    let mut seen_want = false;
    let mut next: Vec<serde_json::Value> = Vec::with_capacity(list.len() + 1);
    for item in list.drain(..) {
        let keep = match item.as_str() {
            None => true,
            Some(s) if strip_trailing_slash(s) == strip_trailing_slash(want) => {
                let first = !seen_want;
                seen_want = true;
                first
            }
            Some(s) => !(is_stale_ours_entry(s) || drop_extra(s)),
        };
        if keep {
            next.push(item);
        }
    }
    if !seen_want {
        next.push(serde_json::Value::String(want.to_string()));
    }
    let changed = next != before;
    *list = next;
    Ok((changed, !seen_want))
}

/// Upsert the opencode global plugin entry: a file:// URL in the "plugins"
/// array (the field live opencode.json and the per-seat merge both use; the
/// singular "plugin" key is the deprecated spelling).
fn upsert_opencode_plugin(home: &Path, root: &Path) -> Result<String> {
    let path = home.join(".config/opencode/opencode.json");
    let mut doc = read_json_object(&path)?;
    let (changed, added) = ensure_plugin_array_entry(
        &mut doc,
        "plugins",
        &format!("file://{}", root.display()),
        |_| false,
    )?;
    if changed {
        write_json_if_changed(&path, &serde_json::Value::Object(doc))?;
    }
    Ok(if !changed {
        format!("plugin (opencode): unchanged ({})", path.display())
    } else if added {
        format!("plugin (opencode): added ({})", path.display())
    } else {
        format!("plugin (opencode): updated ({})", path.display())
    })
}

/// Upsert the pi global extension: a plain path entry in the "packages"
/// array of ~/.pi/agent/settings.json (the shape pi seats already use).
fn upsert_pi_extension(home: &Path, root: &Path) -> Result<String> {
    let path = home.join(".pi/agent/settings.json");
    let mut doc = read_json_object(&path)?;
    // Same dedupe rule as the per-seat writer: drop the npm distribution
    // channel and any stale local path; keep everything else.
    let (changed, added) =
        ensure_plugin_array_entry(&mut doc, "packages", &root.display().to_string(), |s| {
            s.starts_with("npm:@sanity-labs/pi-mcp-events")
        })?;
    if changed {
        write_json_if_changed(&path, &serde_json::Value::Object(doc))?;
    }
    Ok(if !changed {
        format!("plugin (pi): unchanged ({})", path.display())
    } else if added {
        format!("plugin (pi): added ({})", path.display())
    } else {
        format!("plugin (pi): updated ({})", path.display())
    })
}

/// Recursively copy a directory tree, preserving symlinks as links.
fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    let mut entries: Vec<_> = std::fs::read_dir(src)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", src.display()))?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("cannot list {}: {e}", src.display()))?;
    entries.sort();
    for path in entries {
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("no file name in {}", path.display()))?;
        let target = dst.join(file_name);
        let file_type = std::fs::symlink_metadata(&path)
            .map_err(|e| anyhow::anyhow!("cannot stat {}: {e}", path.display()))?
            .file_type();
        if file_type.is_symlink() {
            let link = std::fs::read_link(&path)
                .map_err(|e| anyhow::anyhow!("cannot read link {}: {e}", path.display()))?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&link, &target)
                .map_err(|e| anyhow::anyhow!("cannot link {}: {e}", target.display()))?;
            #[cfg(not(unix))]
            std::fs::copy(&path, &target)
                .map_err(|e| anyhow::anyhow!("cannot copy {}: {e}", path.display()))?;
        } else if file_type.is_dir() {
            copy_dir_all(&path, &target)?;
        } else {
            std::fs::copy(&path, &target)
                .map_err(|e| anyhow::anyhow!("cannot copy {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// Sync the data-home agy build to the live load path, moving any replaced
/// copy aside under the data home (never deleted). Mirrors
/// scripts/plugin-pins.sh sync-home, which owns the operator-HOME wording
/// for the same copy.
fn sync_agy_live_copy(env: &Env, root: &Path) -> Result<String> {
    let live = env.paths.home.join(".gemini/config/plugins/mcp-events");
    let live_rev = revision_of(&live);
    let built_rev = revision_of(root);
    if live_rev.is_some() && live_rev == built_rev {
        return Ok(format!(
            "plugin (agy): live copy unchanged ({})",
            live.display()
        ));
    }
    if live.exists() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let backup = env
            .data_home
            .join("mcp-events-backups")
            .join(format!("{stamp}-{}", std::process::id()))
            .join("mcp-events");
        if let Some(parent) = backup.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&live, &backup).map_err(|e| {
            anyhow::anyhow!(
                "cannot move live agy copy aside to {}: {e}",
                backup.display()
            )
        })?;
    }
    if let Some(parent) = live.parent() {
        std::fs::create_dir_all(parent)?;
    }
    copy_dir_all(root, &live)?;
    Ok(format!(
        "plugin (agy): live copy synced @ {} ({})",
        built_rev.unwrap_or_default(),
        live.display()
    ))
}
/// Upsert the claude global registration: a local marketplace pointing at
/// the install root plus enabledPlugins for our entry. Never touches
/// ~/.claude.json; the marketplace and the enablement both live in
/// settings.json next to the operator's own entries.
fn upsert_claude_marketplace(home: &Path, root: &Path) -> Result<String> {
    let path = home.join(".claude/settings.json");
    let mut doc = read_json_object(&path)?;
    let mut changed_entries = 0usize;
    let marketplaces = doc
        .entry("extraKnownMarketplaces".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if let Some(table) = marketplaces.as_object_mut() {
        let ours = serde_json::json!({
            "source": {"source": "directory", "path": root.display().to_string()}
        });
        if table.get(CLAUDE_MARKETPLACE) != Some(&ours) {
            table.insert(CLAUDE_MARKETPLACE.to_string(), ours);
            changed_entries += 1;
        }
    }
    let enabled = doc
        .entry("enabledPlugins".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if let Some(table) = enabled.as_object_mut()
        && table.get(CLAUDE_PLUGIN_ID) != Some(&serde_json::json!(true))
    {
        table.insert(CLAUDE_PLUGIN_ID.to_string(), serde_json::json!(true));
        changed_entries += 1;
    }
    let wrote = if changed_entries > 0 {
        write_json_if_changed(&path, &serde_json::Value::Object(doc))?
    } else {
        false
    };
    Ok(if wrote {
        format!("claude marketplace registered ({})", path.display())
    } else {
        format!("claude marketplace unchanged ({})", path.display())
    })
}

fn revision_of(plugin_dir: &Path) -> Option<String> {
    std::fs::read_to_string(plugin_dir.join("dist/REVISION"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Install root owned by the mcp-events build for one plugin harness.
fn install_root(kind: &EventsPlugin, data_home: &Path) -> PathBuf {
    match kind {
        EventsPlugin::ClaudePlugin { .. } => harness_registry::claude_plugin_path(data_home),
        EventsPlugin::PiExtension => harness_registry::pi_plugin_path(data_home),
        EventsPlugin::OpencodeInline => harness_registry::opencode_plugin_path(data_home),
        EventsPlugin::AgyBridge => harness_registry::agy_plugin_path(data_home),
    }
}

fn install_is_built(root: &Path) -> bool {
    revision_of(root).is_some()
}

/// A legacy data-home address of ours that the new install root replaces.
/// Only our own layouts match: anything else belongs to the operator.
fn is_stale_ours_entry(value: &str) -> bool {
    value.contains("flywheel/plugins/") || value.contains("flywheel/extensions/")
}

fn strip_trailing_slash(value: &str) -> &str {
    value.trim_end_matches('/')
}

/// Operator config registration state for one harness: Missing means nothing
/// of ours is registered, Stale means our entry is present but points at the
/// old layout, Current means it points at this install root.
fn registered_json_entry(doc: &serde_json::Value, key: &str, want: &str) -> InstallStatus {
    let entries: Vec<&str> = doc
        .get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if entries
        .iter()
        .any(|e| strip_trailing_slash(e) == strip_trailing_slash(want))
    {
        return InstallStatus::Current;
    }
    if entries.iter().any(|e| is_stale_ours_entry(e)) {
        return InstallStatus::Stale;
    }
    InstallStatus::Missing
}

fn registered_claude(doc: &serde_json::Value, root: &Path) -> InstallStatus {
    let enabled = doc
        .get("enabledPlugins")
        .and_then(|v| v.as_object())
        .and_then(|o| o.get(CLAUDE_PLUGIN_ID))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let marketplace_ok = doc
        .get("extraKnownMarketplaces")
        .and_then(|v| v.get(CLAUDE_MARKETPLACE))
        .and_then(|v| v.get("source"))
        .and_then(|v| v.get("path"))
        .and_then(|v| v.as_str())
        .is_some_and(|p| Path::new(p.trim_end_matches('/')) == root);
    match (enabled, marketplace_ok) {
        (true, true) => InstallStatus::Current,
        (false, false) => InstallStatus::Missing,
        _ => InstallStatus::Stale,
    }
}

/// Operator config registration state for one harness: Missing means nothing
/// of ours is registered, Stale means our entry is present but points at the
/// old layout, Current means it points at this install root.
fn registered_state(name: &str, env: &Env, root: &Path) -> InstallStatus {
    let read_json = |path: PathBuf| -> Option<serde_json::Value> {
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
    };
    match name {
        "opencode" => match read_json(env.paths.home.join(".config/opencode/opencode.json")) {
            None => InstallStatus::Missing,
            Some(doc) => {
                registered_json_entry(&doc, "plugins", &format!("file://{}", root.display()))
            }
        },
        "pi" => match read_json(env.paths.home.join(".pi/agent/settings.json")) {
            None => InstallStatus::Missing,
            Some(doc) => registered_json_entry(&doc, "packages", &root.display().to_string()),
        },
        "claude" => match read_json(env.paths.home.join(".claude/settings.json")) {
            None => InstallStatus::Missing,
            Some(doc) => registered_claude(&doc, root),
        },
        _ => InstallStatus::Missing,
    }
}

fn plugin_state(name: &str, env: &Env) -> Option<InstallStatus> {
    let EventsClient::Plugin(kind) = harness_registry::events_client(name) else {
        return None;
    };
    let built = install_root(&kind, &env.data_home);
    if matches!(kind, EventsPlugin::AgyBridge) {
        // The live copy IS the registration: agy loads the synced copy.
        let live = revision_of(&env.paths.home.join(".gemini/config/plugins/mcp-events"));
        let built_rev = revision_of(&built);
        return Some(plugin_verdict(built_rev.as_deref(), Some(live.as_deref())));
    }
    if revision_of(&built).is_none() {
        return Some(InstallStatus::Missing);
    }
    if !env.global_plugins {
        // Step 3 turns global registration on. Until then only the data-home
        // build is required, so a present build reads Current and nothing is
        // ever registered: a seat can never load both the global copy and its
        // per-seat copy. (bd-k6cfk double-load guard, option b.)
        return Some(InstallStatus::Current);
    }
    Some(registered_state(name, env, &built))
}

fn row_for(t: &'static Target, env: &Env) -> Result<Row> {
    let on_path = env.on_path.as_ref().is_some_and(|f| f(t.cli));
    let presence = presence(on_path, config_dir(t, env).is_dir());
    let mut parts = Vec::new();
    if presence == Presence::Present {
        if let Some(st) = plugin_state(t.name, env) {
            parts.push((Part::Plugin, st));
        }
        if t.mcp {
            parts.push((Part::Mcp, mcp_state(&upsert_mcp(t.name, env, true)?)));
        }
        if let Some((kind, rel)) = t.prompts {
            parts.push((
                Part::Prompts,
                crate::prompt_install_status_in(kind, &env.paths.home.join(rel)),
            ));
        }
        if t.hooks {
            parts.push((
                Part::Hooks,
                crate::cmd::integration::hooks_state(t.name, &env.paths)?,
            ));
        }
    }
    Ok(Row {
        name: t.name,
        presence,
        parts,
    })
}

pub(crate) fn observe(env: &Env, only: &[String]) -> Result<Vec<Row>> {
    let wanted: Vec<String> = only
        .iter()
        .map(|n| harness_registry::canonical(n))
        .collect();
    for name in &wanted {
        if target(name).is_none() {
            bail!("unsupported harness: {name}");
        }
    }
    TARGETS
        .iter()
        .filter(|t| wanted.is_empty() || wanted.iter().any(|w| w == t.name))
        .map(|t| row_for(t, env))
        .collect()
}

fn report(rows: &[Row], global: bool) -> Vec<String> {
    let mut lines: Vec<String> = rows.iter().map(|r| render_row(r, global)).collect();
    let plugin_gap = rows
        .iter()
        .filter(|r| r.presence == Presence::Present)
        .flat_map(|r| &r.parts)
        .any(|(p, st)| *p == Part::Plugin && *st != InstallStatus::Current);
    if plugin_gap {
        lines.push(
            "plugin builds come from scripts/stack.sh plugins (or stack install)".to_string(),
        );
    }
    lines
}

fn fail_if_stale(mut lines: Vec<String>, rows: &[Row], what: &str) -> Result<Vec<String>> {
    let stale = stale_count(rows);
    if stale == 0 {
        return Ok(lines);
    }
    lines.push(format!("{stale} part(s) {what}"));
    bail!("{}", lines.join("\n"))
}

pub(crate) fn status(env: &Env, only: &[String]) -> Result<Vec<String>> {
    let rows = observe(env, only)?;
    fail_if_stale(report(&rows, env.global_plugins), &rows, "stale")
}

fn perform(env: &Env, action: &Action) -> Result<String> {
    match action {
        Action::Mcp(name) => {
            let path =
                mcp_path(name, env).ok_or_else(|| anyhow::anyhow!("no MCP config for {name}"))?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            crate::cmd::integration::backup_once(&path)?;
            upsert_mcp(name, env, false).map(|r| format!("mcp ({name}): {r}"))
        }
        Action::Prompts { kind, dir } => {
            let done = crate::install_prompts_in(kind, dir, &crate::state::now_iso())?;
            Ok(format!(
                "prompts ({kind}): {} file(s) in {}",
                done.written.len(),
                dir.display()
            ))
        }
        Action::Hooks(name) => {
            if let Some(parent) = crate::cmd::integration::hooks_file(name, &env.paths)
                .as_deref()
                .and_then(Path::parent)
            {
                std::fs::create_dir_all(parent)?;
            }
            let path = crate::cmd::integration::install_hooks(name, &env.paths)?;
            Ok(format!("hooks ({name}): {}", path.display()))
        }
        Action::Plugin(name) => {
            let kind =
                match harness_registry::events_client(harness_registry::canonical(name).as_str()) {
                    EventsClient::Plugin(kind) => kind,
                    _ => bail!("plugin registration needs a plugin harness: {name}"),
                };
            let root = install_root(&kind, &env.data_home);
            if revision_of(&root).is_none() {
                return Ok(format!(
                    "plugin ({name}): build missing at {} (run stack.sh plugins)",
                    root.display()
                ));
            }
            match kind {
                EventsPlugin::AgyBridge => sync_agy_live_copy(env, &root),
                EventsPlugin::OpencodeInline => upsert_opencode_plugin(&env.paths.home, &root),
                EventsPlugin::PiExtension => upsert_pi_extension(&env.paths.home, &root),
                EventsPlugin::ClaudePlugin { .. } => {
                    upsert_claude_marketplace(&env.paths.home, &root)
                }
            }
        }
    }
}

pub(crate) fn install_all(env: &Env) -> Result<Vec<String>> {
    let before = observe(env, &[])?;
    let mut lines = Vec::new();
    for action in decide(&before, env) {
        lines.push(perform(env, &action)?);
    }
    let after = observe(env, &[])?;
    lines.extend(report(&after, env.global_plugins));
    fail_if_stale(lines, &after, "still stale")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> (PathBuf, Env) {
        let root =
            std::env::temp_dir().join(format!("integration-all-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let env = resolve_env(Some(&root), None, None, None, &[], None).unwrap();
        (root, env)
    }

    fn mkdirs(root: &Path, dirs: &[&str]) {
        for d in dirs {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
    }

    fn build_plugins(env: &Env) {
        let data = &env.data_home;
        for built in [
            harness_registry::claude_plugin_path(data),
            harness_registry::pi_plugin_path(data),
            harness_registry::opencode_plugin_path(data),
            harness_registry::agy_plugin_path(data),
            env.paths.home.join(".gemini/config/plugins/mcp-events"),
        ] {
            std::fs::create_dir_all(built.join("dist")).unwrap();
            std::fs::write(built.join("dist/REVISION"), "abc123\n").unwrap();
        }
    }

    fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            entries.sort();
            for p in entries {
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push((p.clone(), std::fs::read(&p).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, &mut out);
        out
    }

    fn all_present(root: &Path) {
        mkdirs(
            root,
            &[
                ".config/opencode",
                ".pi/agent",
                ".claude",
                ".gemini/config",
                ".codex",
                ".omp",
                ".prime",
            ],
        );
    }

    #[test]
    fn presence_follows_cli_or_config_dir() {
        assert_eq!(presence(true, false), Presence::Present);
        assert_eq!(presence(false, true), Presence::Present);
        assert_eq!(presence(false, false), Presence::Absent);
    }

    #[test]
    fn temp_home_is_refused_unless_root_is_given() {
        let temps = [PathBuf::from("/tmp"), PathBuf::from("/var/folders")];
        assert!(is_temp_home(Path::new("/tmp/x/home"), &temps));
        assert!(is_temp_home(Path::new("/var/folders/ab/T/h"), &temps));
        assert!(!is_temp_home(Path::new("/Users/me"), &temps));
        let err = resolve_env(None, Some("/tmp/x/home"), None, None, &temps, None).unwrap_err();
        assert!(err.to_string().contains("--root"), "{err}");
        assert!(resolve_env(None, Some("/Users/me"), None, None, &temps, None).is_ok());
        assert!(
            resolve_env(
                Some(Path::new("/tmp/x/home")),
                None,
                None,
                None,
                &temps,
                None
            )
            .is_ok()
        );
    }

    #[test]
    fn every_registry_harness_is_wired_or_named_as_skipped() {
        for spec in harness_registry::REGISTRY {
            let wired = TARGETS.iter().any(|t| t.name == spec.canonical);
            let skipped = NO_INTEGRATION.contains(&spec.canonical);
            assert!(
                wired != skipped,
                "{} must be a target xor named as having no integration",
                spec.canonical
            );
        }
        for t in TARGETS {
            let in_registry = harness_registry::spec(t.name).is_some();
            assert!(
                in_registry || matches!(t.name, "omp" | "pa"),
                "{} is neither registry nor prompt-only",
                t.name
            );
        }
    }

    #[test]
    fn mcp_state_reads_the_upsert_report() {
        assert_eq!(mcp_state("pi unchanged"), InstallStatus::Current);
        assert_eq!(mcp_state("pi added (~/x)"), InstallStatus::Missing);
        assert_eq!(mcp_state("pi updated (~/x)"), InstallStatus::Stale);
    }

    #[test]
    fn plugin_verdict_needs_the_build_and_a_matching_live_copy() {
        assert_eq!(plugin_verdict(None, None), InstallStatus::Missing);
        assert_eq!(plugin_verdict(Some("a"), None), InstallStatus::Current);
        assert_eq!(
            plugin_verdict(Some("a"), Some(None)),
            InstallStatus::Missing
        );
        assert_eq!(
            plugin_verdict(Some("a"), Some(Some("b"))),
            InstallStatus::Stale
        );
        assert_eq!(
            plugin_verdict(Some("a"), Some(Some("a"))),
            InstallStatus::Current
        );
    }

    /// Each harness's prompts dir is spelled in three places (this table,
    /// `prompts_dir`, and the legacy installer); they must agree, or one entry
    /// point writes where the harness never looks (claude once got
    /// ~/.agents/skills, which Claude Code does not read).
    #[test]
    fn target_prompt_dirs_agree_with_prompts_dir() {
        let _g = crate::config::lock_env();
        let home = std::env::temp_dir().join(format!("fw-target-dirs-{}", std::process::id()));
        unsafe { std::env::set_var("HOME", &home) };
        for t in TARGETS {
            let Some((kind, rel)) = t.prompts else {
                continue;
            };
            assert_eq!(
                crate::prompts_dir(kind),
                Some(home.join(rel)),
                "{}: TARGETS and prompts_dir disagree",
                t.name
            );
            if let Some(legacy) = crate::cmd::integration::prompt_dir_for(t.name) {
                assert_eq!(legacy, rel, "{}: legacy installer disagrees", t.name);
            }
        }
        unsafe { std::env::remove_var("HOME") };
    }

    /// The claude copies are real Claude Code skills: one `<name>/SKILL.md`
    /// per mode whose frontmatter `name` matches the dir (that is the slash
    /// command), user-only invocation, and a description.
    #[test]
    fn claude_mode_skills_are_valid_claude_code_skills() {
        let root = std::env::temp_dir().join(format!("fw-claude-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let report = crate::install_prompts_in("claude", &root, "ts").unwrap();
        assert_eq!(report.written.len(), 3, "{:?}", report.written);
        for mode in ["open-mode", "swarm-mode", "loop-mode"] {
            let body = std::fs::read_to_string(root.join(mode).join("SKILL.md")).unwrap();
            let fm = body
                .strip_prefix("---\n")
                .and_then(|rest| rest.split_once("\n---\n"))
                .map(|(fm, _)| fm)
                .unwrap_or_else(|| panic!("{mode}: no frontmatter"));
            assert!(
                fm.lines().any(|l| l == format!("name: {mode}")),
                "{mode}: {fm}"
            );
            assert!(
                fm.lines().any(|l| l == "disable-model-invocation: true"),
                "{mode}: {fm}"
            );
            assert!(
                fm.lines().any(|l| l.starts_with("description: \"")),
                "{mode}: {fm}"
            );
        }
        assert_eq!(
            crate::prompt_install_status_in("claude", &root),
            InstallStatus::Current
        );
        std::fs::write(root.join("open-mode/SKILL.md"), "outdated").unwrap();
        assert_eq!(
            crate::prompt_install_status_in("claude", &root),
            InstallStatus::Stale,
            "an edited template must show the claude copy as stale"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn absent_harness_is_skipped_and_nothing_is_written() {
        let (root, env) = fixture("absent");
        let lines = install_all(&env).unwrap();
        assert!(
            snapshot(&root).is_empty(),
            "no harness present, no file written"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("pi: absent")),
            "{lines:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn install_all_converges_every_present_harness_and_second_run_changes_nothing() {
        let (root, env) = fixture("converge");
        all_present(&root);
        build_plugins(&env);
        install_all(&env).unwrap();

        let opencode: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(opencode["mcp"]["toron"]["url"], DEFAULT_MCP_URL);
        let pi: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join(".pi/agent/mcp.json")).unwrap())
                .unwrap();
        assert_eq!(pi["mcpServers"]["toron"]["protocol"], "2026-07-28");
        assert!(root.join(".codex/hooks.json").is_file());
        assert!(
            std::fs::read_to_string(root.join(".codex/config.toml"))
                .unwrap()
                .contains("hooks = true")
        );
        assert!(root.join(".gemini/config/hooks.json").is_file());
        assert!(
            root.join(".config/opencode/commands/open-mode.md")
                .is_file()
        );
        assert!(root.join(".agents/skills/swarm-mode/SKILL.md").is_file());
        for mode in ["open-mode", "swarm-mode", "loop-mode"] {
            assert!(
                root.join(format!(".claude/skills/{mode}/SKILL.md"))
                    .is_file(),
                "claude reads only ~/.claude/skills: /{mode} must land there"
            );
        }
        assert!(root.join(".omp/agent/prompts/loop-mode.md").is_file());
        assert!(root.join(".prime/agent/commands/open-mode.md").is_file());
        assert!(
            !root.join(".claude.json").exists(),
            "claude stays per-seat --plugin-dir"
        );

        let before = snapshot(&root);
        let rows = observe(&env, &[]).unwrap();
        assert_eq!(stale_count(&rows), 0, "{rows:?}");
        assert!(decide(&rows, &env).is_empty());
        install_all(&env).unwrap();
        assert_eq!(before, snapshot(&root), "second run is byte-identical");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn install_backs_up_a_config_once_before_the_first_edit() {
        let (root, env) = fixture("backup");
        all_present(&root);
        build_plugins(&env);
        let original = "{\"mcp\":{\"other\":{\"type\":\"remote\",\"url\":\"http://x\"}}}";
        let cfg = root.join(".config/opencode/opencode.json");
        std::fs::write(&cfg, original).unwrap();
        install_all(&env).unwrap();
        let bak = root.join(".config/opencode/opencode.json.flywheel.bak");
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), original);
        let edited: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
        assert_eq!(
            edited["mcp"]["other"]["url"], "http://x",
            "neighbours survive"
        );
        install_all(&env).unwrap();
        assert_eq!(
            std::fs::read_to_string(&bak).unwrap(),
            original,
            "backup keeps the first original"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn status_reports_every_part_and_fails_on_stale_until_install_runs() {
        let (root, env) = fixture("status");
        all_present(&root);
        build_plugins(&env);
        std::fs::write(
            root.join(".pi/agent/mcp.json"),
            "{\"mcpServers\":{\"toron\":{\"url\":\"http://old\",\"headers\":{\"Authorization\":\"Bearer SECRET-TOKEN\"}}}}",
        )
        .unwrap();
        let err = status(&env, &[]).expect_err("stale parts fail status");
        assert!(err.to_string().contains("stale"), "{err}");
        let rows = observe(&env, &[]).unwrap();
        let pi = rows.iter().find(|r| r.name == "pi").unwrap();
        let parts: Vec<Part> = pi.parts.iter().map(|(p, _)| *p).collect();
        assert_eq!(parts, vec![Part::Plugin, Part::Mcp, Part::Prompts]);
        let codex = rows.iter().find(|r| r.name == "codex").unwrap();
        assert!(codex.parts.iter().any(|(p, _)| *p == Part::Hooks));

        let lines = install_all(&env).unwrap();
        assert!(
            !lines.join("\n").contains("SECRET-TOKEN"),
            "no token in output"
        );
        let pi_cfg = std::fs::read_to_string(root.join(".pi/agent/mcp.json")).unwrap();
        assert!(
            pi_cfg.contains("SECRET-TOKEN"),
            "auth header survives the edit"
        );
        let lines = status(&env, &[]).unwrap();
        let pi_line = lines.iter().find(|l| l.starts_with("pi:")).unwrap();
        for part in ["plugin=current", "mcp=current", "prompts=current"] {
            assert!(pi_line.contains(part), "{pi_line}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_plugin_build_stays_stale_and_install_reports_it() {
        let (root, env) = fixture("noplugin");
        mkdirs(&root, &[".pi/agent"]);
        let err = install_all(&env).expect_err("unbuilt plugin cannot converge");
        assert!(err.to_string().contains("stale"), "{err}");
        assert!(
            root.join(".pi/agent/mcp.json").is_file(),
            "the other parts still converge"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn status_filters_to_the_named_harnesses() {
        let (root, env) = fixture("filter");
        all_present(&root);
        build_plugins(&env);
        install_all(&env).unwrap();
        let lines = status(&env, &["cc".to_string()]).unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("claude:"), "{lines:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn decide_emits_plugin_only_when_a_build_exists_to_register() {
        let (root, mut env) = fixture("decide-plugin");
        env.global_plugins = true;
        all_present(&root);
        let row = Row {
            name: "opencode",
            presence: Presence::Present,
            parts: vec![(Part::Plugin, InstallStatus::Missing)],
        };
        // No stamped build: nothing to register, so decide stays quiet and
        // the missing part fails the run with a pointer at stack.sh plugins.
        assert!(
            !decide(std::slice::from_ref(&row), &env)
                .iter()
                .any(|a| matches!(a, Action::Plugin(_)))
        );
        // With a stamped build the missing registration becomes an action.
        let built = harness_registry::opencode_plugin_path(&env.data_home);
        std::fs::create_dir_all(built.join("dist")).unwrap();
        std::fs::write(built.join("dist/REVISION"), "abc123\n").unwrap();
        assert!(
            decide(&[row], &env)
                .iter()
                .any(|a| matches!(a, Action::Plugin("opencode")))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn global_flag_off_registers_nothing_and_reports_build_state() {
        let (root, env) = fixture("flag-off");
        assert!(!env.global_plugins, "the flag defaults off");
        all_present(&root);
        build_plugins(&env);
        install_all(&env).unwrap();
        let opencode: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        assert!(
            opencode.get("plugins").is_none(),
            "flag off writes no global plugin entry: {opencode:?}"
        );
        assert!(
            !root.join(".claude/settings.json").exists(),
            "flag off creates no claude settings"
        );
        assert!(
            !root.join(".pi/agent/settings.json").exists(),
            "flag off creates no pi settings"
        );
        assert!(
            !root.join(".local/share/mcp-events-backups").exists(),
            "flag off moves nothing aside"
        );
        let rows = observe(&env, &[]).unwrap();
        let op = rows.iter().find(|r| r.name == "opencode").unwrap();
        assert!(
            op.parts
                .iter()
                .any(|(p, st)| *p == Part::Plugin && *st == InstallStatus::Current)
        );
        let lines = status(&env, &[]).unwrap();
        let op_line = lines.iter().find(|l| l.starts_with("opencode:")).unwrap();
        assert!(op_line.contains("plugin=current"), "{op_line}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn global_flag_registers_all_four_plugin_harnesses_idempotently() {
        let (root, mut env) = fixture("flag-on");
        env.global_plugins = true;
        all_present(&root);
        build_plugins(&env);
        install_all(&env).unwrap();

        let opencode: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        let want_oc = format!(
            "file://{}",
            env.data_home.join("mcp-events/opencode").display()
        );
        let plugins = opencode["plugins"].as_array().expect("plugins array");
        assert_eq!(
            plugins
                .iter()
                .filter(|v| v.as_str() == Some(want_oc.as_str()))
                .count(),
            1,
            "exactly one global entry: {plugins:?}"
        );

        let pi: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join(".pi/agent/settings.json")).unwrap())
                .unwrap();
        let want_pi = env.data_home.join("mcp-events/pi").display().to_string();
        let packages = pi["packages"].as_array().expect("packages array");
        assert!(
            packages
                .iter()
                .any(|v| v.as_str() == Some(want_pi.as_str()))
        );

        let claude: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            claude["enabledPlugins"]["mcp-events@flywheel"],
            serde_json::json!(true)
        );
        assert_eq!(
            claude["extraKnownMarketplaces"]["flywheel"]["source"]["source"],
            serde_json::json!("directory")
        );
        let market_path = claude["extraKnownMarketplaces"]["flywheel"]["source"]["path"]
            .as_str()
            .expect("marketplace path");
        assert_eq!(
            PathBuf::from(market_path),
            env.data_home.join("mcp-events/claude")
        );

        let live_rev =
            std::fs::read_to_string(root.join(".gemini/config/plugins/mcp-events/dist/REVISION"))
                .unwrap();
        assert_eq!(live_rev.trim(), "abc123");
        assert!(
            !root.join(".claude.json").exists(),
            "never write ~/.claude.json"
        );

        let lines = status(&env, &[]).unwrap();
        for name in ["opencode", "pi", "claude", "antigravity"] {
            let line = lines.iter().find(|l| l.starts_with(name)).unwrap();
            assert!(
                line.contains("plugin=registered+current"),
                "{name} reports registration: {line}"
            );
        }
        let before = snapshot(&root);
        install_all(&env).unwrap();
        assert_eq!(before, snapshot(&root), "second run is byte-identical");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn global_flag_keeps_operator_entries_and_repairs_stale_ours() {
        let (root, mut env) = fixture("flag-keep");
        env.global_plugins = true;
        all_present(&root);
        build_plugins(&env);
        let install = env.data_home.join("mcp-events/opencode");
        std::fs::write(
            root.join(".config/opencode/opencode.json"),
            serde_json::json!({
                "plugins": [
                    "file:///data/old/flywheel/plugins/opencode-mcp-events",
                    {"package": "other", "options": {}},
                    "file:///data/other/thing",
                ],
                "mcp": {},
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join(".pi/agent/settings.json"),
            serde_json::json!({"packages": ["npm:@sanity-labs/pi-mcp-events", "/opt/other"]})
                .to_string(),
        )
        .unwrap();
        install_all(&env).unwrap();
        let opencode: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        let plugins = opencode["plugins"].as_array().unwrap();
        assert!(
            plugins
                .iter()
                .any(|v| v == &serde_json::json!({"package": "other", "options": {}})),
            "foreign object entries survive: {plugins:?}"
        );
        assert!(
            plugins
                .iter()
                .any(|v| v == &serde_json::json!("file:///data/other/thing")),
            "foreign string entries survive: {plugins:?}"
        );
        assert!(
            !plugins
                .iter()
                .any(|v| v.as_str().is_some_and(|s| s.contains("flywheel/plugins"))),
            "stale ours entry is replaced, not kept: {plugins:?}"
        );
        assert_eq!(
            plugins
                .iter()
                .filter(|v| v.as_str() == Some(format!("file://{}", install.display()).as_str()))
                .count(),
            1,
            "exactly one current entry: {plugins:?}"
        );
        let pi: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join(".pi/agent/settings.json")).unwrap())
                .unwrap();
        let packages = pi["packages"].as_array().unwrap();
        assert!(
            packages
                .iter()
                .any(|v| v == &serde_json::json!("/opt/other"))
        );
        assert!(
            !packages.iter().any(|v| v
                .as_str()
                .is_some_and(|s| s.starts_with("npm:@sanity-labs/pi-mcp-events"))),
            "the npm distribution channel does not double-load: {packages:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn global_flag_missing_build_fails_stale_without_writing_plugins() {
        let (root, mut env) = fixture("flag-nobuild");
        env.global_plugins = true;
        mkdirs(&root, &[".config/opencode", ".pi/agent"]);
        let err = install_all(&env).expect_err("unbuilt plugin cannot converge");
        assert!(err.to_string().contains("stale"), "{err}");
        assert!(
            !root.join(".config/opencode/opencode.json").exists()
                || serde_json::from_str::<serde_json::Value>(
                    &std::fs::read_to_string(root.join(".config/opencode/opencode.json")).unwrap()
                )
                .map(|doc| doc.get("plugins").is_none())
                .unwrap_or(true),
            "no global plugin entry without a build"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registered_json_entry_distinguishes_missing_stale_and_current() {
        let doc = serde_json::json!({"plugins": ["file:///x/other"]});
        assert_eq!(
            registered_json_entry(&doc, "plugins", "file:///data/mcp-events/opencode"),
            InstallStatus::Missing
        );
        let doc =
            serde_json::json!({"plugins": ["file:///data/flywheel/plugins/opencode-mcp-events"]});
        assert_eq!(
            registered_json_entry(&doc, "plugins", "file:///data/mcp-events/opencode"),
            InstallStatus::Stale
        );
        let doc = serde_json::json!({"plugins": ["file:///data/mcp-events/opencode", "other"]});
        assert_eq!(
            registered_json_entry(&doc, "plugins", "file:///data/mcp-events/opencode"),
            InstallStatus::Current
        );
        let doc = serde_json::json!({"plugins": "not-an-array"});
        assert_eq!(
            registered_json_entry(&doc, "plugins", "file:///data/mcp-events/opencode"),
            InstallStatus::Missing
        );
    }

    #[test]
    fn registered_claude_needs_marketplace_and_enablement() {
        let root = PathBuf::from("/data/mcp-events/claude");
        assert_eq!(
            registered_claude(&serde_json::json!({}), &root),
            InstallStatus::Missing
        );
        let partial = serde_json::json!({"enabledPlugins": {"mcp-events@flywheel": true}});
        assert_eq!(registered_claude(&partial, &root), InstallStatus::Stale);
        let wrong = serde_json::json!({
            "enabledPlugins": {"mcp-events@flywheel": true},
            "extraKnownMarketplaces": {"flywheel": {"source": {"source": "directory", "path": "/elsewhere"}}},
        });
        assert_eq!(registered_claude(&wrong, &root), InstallStatus::Stale);
        let good = serde_json::json!({
            "enabledPlugins": {"mcp-events@flywheel": true, "other@x": false},
            "extraKnownMarketplaces": {"flywheel": {"source": {"source": "directory", "path": "/data/mcp-events/claude"}}},
        });
        assert_eq!(registered_claude(&good, &root), InstallStatus::Current);
    }
}
