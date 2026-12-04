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
    Parked,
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
        prompts: Some(("skills", ".agents/skills")),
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
    Target {
        name: "grok",
        cli: "grok",
        config_dir: ".grok",
        prompts: None,
        mcp: false,
        hooks: false,
    },
];

/// Registry harnesses the installer does not wire.
pub(crate) const PARKED: &[&str] = &["grok"];
#[cfg(test)]
pub(crate) const NO_INTEGRATION: &[&str] = &["fx"];

#[derive(Debug)]
pub(crate) struct Env {
    pub(crate) paths: IntegrationPaths,
    pub(crate) data_home: PathBuf,
    pub(crate) url: String,
    pub(crate) on_path: Option<fn(&str) -> bool>,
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
}

fn target(name: &str) -> Option<&'static Target> {
    TARGETS.iter().find(|t| t.name == name)
}

pub(crate) fn presence(name: &str, cli_on_path: bool, config_dir_exists: bool) -> Presence {
    if PARKED.contains(&name) {
        Presence::Parked
    } else if cli_on_path || config_dir_exists {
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
    resolve_env(
        root,
        var("HOME").as_deref(),
        var("XDG_DATA_HOME").as_deref(),
        var("CODEX_HOME").as_deref(),
        &temps,
        url,
    )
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

/// Plugins come from a build step, so a non-current plugin never becomes an
/// action here.
pub(crate) fn decide(rows: &[Row], env: &Env) -> Vec<Action> {
    let mut actions: Vec<Action> = Vec::new();
    for row in rows.iter().filter(|r| r.presence == Presence::Present) {
        let Some(t) = target(row.name) else { continue };
        for (part, st) in &row.parts {
            if *st == InstallStatus::Current {
                continue;
            }
            let action = match part {
                Part::Plugin => continue,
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

fn state_word(st: InstallStatus) -> &'static str {
    match st {
        InstallStatus::Current => "current",
        InstallStatus::Stale => "stale",
        InstallStatus::Missing => "missing",
    }
}

pub(crate) fn render_row(row: &Row) -> String {
    match row.presence {
        Presence::Absent => format!("{}: absent (skipped)", row.name),
        Presence::Parked => format!("{}: parked (skipped)", row.name),
        Presence::Present => {
            let cell = |part: Part| {
                row.parts
                    .iter()
                    .find(|(p, _)| *p == part)
                    .map_or("n/a", |(_, st)| state_word(*st))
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

fn revision_of(plugin_dir: &Path) -> Option<String> {
    std::fs::read_to_string(plugin_dir.join("dist/REVISION"))
        .ok()
        .map(|s| s.trim().to_string())
}

fn plugin_state(name: &str, env: &Env) -> Option<InstallStatus> {
    let EventsClient::Plugin(kind) = harness_registry::events_client(name) else {
        return None;
    };
    let data = &env.data_home;
    let built = match kind {
        EventsPlugin::ClaudePlugin { .. } => harness_registry::claude_plugin_path(data),
        EventsPlugin::PiExtension => harness_registry::pi_plugin_path(data),
        EventsPlugin::OpencodeInline => harness_registry::opencode_plugin_path(data),
        EventsPlugin::AgyBridge => data.join("flywheel/plugins/agy-mcp-events"),
    };
    let built_rev = revision_of(&built);
    let live_rev = matches!(kind, EventsPlugin::AgyBridge)
        .then(|| revision_of(&env.paths.home.join(".gemini/config/plugins/mcp-events")));
    Some(plugin_verdict(
        built_rev.as_deref(),
        live_rev.as_ref().map(Option::as_deref),
    ))
}

fn row_for(t: &'static Target, env: &Env) -> Result<Row> {
    let on_path = env.on_path.as_ref().is_some_and(|f| f(t.cli));
    let presence = presence(t.name, on_path, config_dir(t, env).is_dir());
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

fn report(rows: &[Row]) -> Vec<String> {
    let mut lines: Vec<String> = rows.iter().map(render_row).collect();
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
    fail_if_stale(report(&rows), &rows, "stale")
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
    }
}

pub(crate) fn install_all(env: &Env) -> Result<Vec<String>> {
    let before = observe(env, &[])?;
    let mut lines = Vec::new();
    for action in decide(&before, env) {
        lines.push(perform(env, &action)?);
    }
    let after = observe(env, &[])?;
    lines.extend(report(&after));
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
            data.join("flywheel/plugins/agy-mcp-events"),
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
                ".grok",
            ],
        );
    }

    #[test]
    fn presence_follows_cli_or_config_dir_and_parks_grok() {
        assert_eq!(presence("pi", true, false), Presence::Present);
        assert_eq!(presence("pi", false, true), Presence::Present);
        assert_eq!(presence("pi", false, false), Presence::Absent);
        assert_eq!(presence("grok", true, true), Presence::Parked);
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
        assert!(PARKED.iter().all(|p| TARGETS.iter().any(|t| t.name == *p)));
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
        assert!(
            lines.iter().any(|l| l.starts_with("grok: parked")),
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
        assert!(root.join(".omp/agent/prompts/loop-mode.md").is_file());
        assert!(root.join(".prime/agent/commands/open-mode.md").is_file());
        assert!(
            !root.join(".claude.json").exists(),
            "claude stays per-seat --plugin-dir"
        );
        assert!(
            !root.join(".grok/hooks").exists() && !root.join(".grok/config.toml").exists(),
            "grok is parked"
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
}
