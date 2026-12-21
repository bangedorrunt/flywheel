// governed-by: ADR-0039
//! bd-mdpfr: `flywheel integration install|uninstall|status`. Operator-run,
//! writes ONE owned trampoline entry per agent in the agent's REAL config dir.
//! Never run by spawn; the operator or captain runs it after the proof.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use clap::Subcommand;

use crate::config::Config;
use crate::integration::{CLAUDE_EVENTS, install_entries, status_of, uninstall_entries};

#[derive(clap::Args, Clone)]
pub(crate) struct IntegrationArgs {
    /// Harnesses to act on (default: all).
    pub(crate) harness: Vec<String>,
    /// Operator escape for the fleet-mutation guard.
    #[arg(long)]
    pub(crate) operator: bool,
    /// Treat this directory as HOME. Required to run under a temp HOME.
    #[arg(long)]
    pub(crate) root: Option<PathBuf>,
}

#[derive(Subcommand, Clone)]
pub(crate) enum IntegrationCmd {
    /// Install the owned trampoline entries. With --all, bring every
    /// harness present on this machine to a current state: plugin check,
    /// toron MCP entry, slash prompts and skills, hooks.
    Install {
        #[command(flatten)]
        args: IntegrationArgs,
        /// Every supported harness found on PATH or by its config dir.
        #[arg(long, conflicts_with = "harness")]
        all: bool,
        /// toron MCP URL written to harness configs (with --all).
        #[arg(long)]
        url: Option<String>,
    },
    /// Remove exactly the entries install added.
    Uninstall {
        #[command(flatten)]
        args: IntegrationArgs,
    },
    /// Report plugin, mcp, prompts and hooks per harness; exit 1 when any
    /// part of a present harness is stale or missing.
    Status {
        #[command(flatten)]
        args: IntegrationArgs,
    },
}

impl IntegrationCmd {
    pub(crate) fn args(&self) -> &IntegrationArgs {
        match self {
            Self::Install { args, .. } | Self::Uninstall { args } | Self::Status { args } => args,
        }
    }
}

/// Where the installer reads/writes. Pure data so tests exercise a temp HOME
/// without setting process env (bd-mdpfr).
#[derive(Clone, Debug, Default)]
pub(crate) struct IntegrationPaths {
    pub(crate) home: PathBuf,
}

impl IntegrationPaths {
    pub(crate) fn from_env() -> Self {
        Self {
            home: PathBuf::from(std::env::var("HOME").unwrap_or_default()),
        }
    }
}

fn agy_hooks(p: &IntegrationPaths) -> PathBuf {
    p.home.join(".gemini/config/hooks.json")
}

const PROMPT_TARGETS: &[(&str, &str)] = &[
    ("opencode", ".config/opencode/commands"),
    ("pi", ".pi/agent/prompts"),
    ("claude", ".claude/skills"),
    ("skills", ".agents/skills"),
];

/// The home-relative prompts dir this installer uses for `kind`, if any.
#[cfg(test)]
pub(crate) fn prompt_dir_for(kind: &str) -> Option<&'static str> {
    PROMPT_TARGETS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, sub)| *sub)
}

fn prompt_target(kind: &str, p: &IntegrationPaths) -> Option<(&'static str, PathBuf)> {
    let claude = crate::harness_registry::canonical(kind) == "claude";
    let canonical = match kind {
        "oc" => "opencode",
        _ if claude => "claude",
        other => other,
    };
    PROMPT_TARGETS
        .iter()
        .find(|(k, _)| *k == canonical)
        .map(|(k, sub)| (*k, p.home.join(sub)))
}

fn target(kind: &str, p: &IntegrationPaths) -> Option<PathBuf> {
    match crate::harness_registry::canonical(kind).as_str() {
        // bd-9os20: the Claude plugin is delivered per seat with
        // `--plugin-dir` by stack.sh + spawn, not by editing ~/.claude.
        "claude" => None,
        "antigravity" => Some(agy_hooks(p)),
        _ => None,
    }
}

fn read_json(path: &Path) -> Result<serde_json::Value> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| anyhow::anyhow!("{} is not JSON: {e}", path.display()))
}

/// Copy `path` to `<path>.flywheel.bak` before its first edit. A backup that
/// exists already holds the original and stays.
pub(crate) fn backup_once(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".flywheel.bak");
    let bak = PathBuf::from(name);
    if !bak.exists() {
        std::fs::copy(path, &bak)
            .map_err(|e| anyhow::anyhow!("cannot back up {}: {e}", path.display()))?;
    }
    Ok(())
}

fn write_atomic(path: &Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.is_dir()
    {
        bail!("agent config dir {} does not exist", parent.display());
    }
    backup_once(path)?;
    let raw = serde_json::to_string_pretty(value)?;
    let tmp = path.with_extension("flywheel.tmp");
    std::fs::write(&tmp, raw)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn events_for(kind: &str) -> &'static [&'static str] {
    match crate::harness_registry::canonical(kind).as_str() {
        // bd-edva3: antigravity learns the conversation id from a
        // PreInvocation hook report, not from the spawner's environment.
        "antigravity" => &["PreInvocation", "Stop", "PostToolUse"],
        _ => CLAUDE_EVENTS,
    }
}

/// Write the trampoline entries for one hook harness. Returns the hooks file.
pub(crate) fn install_hooks(kind: &str, paths: &IntegrationPaths) -> Result<PathBuf> {
    let Some(path) = target(kind, paths) else {
        bail!("unsupported harness: {kind}");
    };
    let canonical = crate::harness_registry::canonical(kind);
    let mut config = if path.is_file() {
        read_json(&path)?
    } else {
        serde_json::json!({})
    };
    install_entries(&mut config, &canonical, events_for(kind));
    write_atomic(&path, &config)?;
    Ok(path)
}

pub(crate) fn hooks_file(kind: &str, paths: &IntegrationPaths) -> Option<PathBuf> {
    target(kind, paths)
}

/// Current only when the trampoline entries match.
pub(crate) fn hooks_state(
    kind: &str,
    paths: &IntegrationPaths,
) -> Result<crate::integration::InstallStatus> {
    let Some(path) = target(kind, paths) else {
        bail!("unsupported harness: {kind}");
    };
    let canonical = crate::harness_registry::canonical(kind);
    let config = if path.is_file() {
        read_json(&path)?
    } else {
        serde_json::Value::Null
    };
    Ok(status_of(&config, &canonical, events_for(kind)))
}

pub fn cmd_integration(cfg: &Config, cmd: IntegrationCmd) -> Result<()> {
    let operator = cmd.args().operator;
    crate::authority::guard_fleet_mutation(cfg, None, operator, "flywheel integration")?;
    match &cmd {
        IntegrationCmd::Install {
            args,
            all: true,
            url,
        } => {
            let env = crate::cmd::integration_all::env_from_process(
                args.root.as_deref(),
                url.as_deref(),
            )?;
            return crate::cmd::integration_all::print_lines(
                crate::cmd::integration_all::install_all(&env),
            );
        }
        IntegrationCmd::Status { args } => {
            let env = crate::cmd::integration_all::env_from_process(args.root.as_deref(), None)?;
            return crate::cmd::integration_all::print_lines(crate::cmd::integration_all::status(
                &env,
                &args.harness,
            ));
        }
        _ => {}
    }
    let harnesses: Vec<String> = if cmd.args().harness.is_empty() {
        vec!["claude".into(), "agy".into()]
    } else {
        cmd.args().harness.clone()
    };
    apply_integration(&cmd, &harnesses, &IntegrationPaths::from_env())
}

/// Pure over an injected path map: the whole install/uninstall/status cycle a
/// temp-HOME test exercises without any process env (bd-mdpfr).
fn apply_integration(
    cmd: &IntegrationCmd,
    harnesses: &[String],
    paths: &IntegrationPaths,
) -> Result<()> {
    for kind in harnesses {
        if let Some((prompt_kind, dir)) = prompt_target(kind, paths) {
            match &cmd {
                IntegrationCmd::Install { .. } => {
                    let report =
                        crate::install_prompts_in(prompt_kind, &dir, &crate::state::now_iso())?;
                    for warn in &report.warnings {
                        eprintln!("flywheel: {warn}");
                    }
                    println!(
                        "prompts ({prompt_kind}): {} file(s) in {}",
                        report.written.len(),
                        dir.display()
                    );
                }
                IntegrationCmd::Status { .. } => {
                    let st = crate::prompt_install_status_in(prompt_kind, &dir);
                    println!("prompts ({prompt_kind}): {st:?} ({})", dir.display());
                }
                IntegrationCmd::Uninstall { .. } => {
                    println!(
                        "{prompt_kind}: prompts are managed via template files (no hooks to remove)"
                    );
                }
            }
            continue;
        }
        // A retired harness fails fast pointing at its successor (bd-xswbw).
        if let Some(why) = crate::harness_registry::retired(kind) {
            anyhow::bail!(
                "unsupported harness: {kind} is retired; {}",
                why.advice("--harness ")
            );
        }
        let Some(path) = target(kind, paths) else {
            bail!("unsupported harness: {kind}");
        };
        match &cmd {
            IntegrationCmd::Install { .. } => {
                install_hooks(kind, paths)?;
                println!("installed {kind} hooks at {}", path.display());
            }
            IntegrationCmd::Uninstall { .. } => {
                if !path.is_file() {
                    println!("{kind}: no config at {}", path.display());
                    continue;
                }
                let mut config = read_json(&path)?;
                let n = uninstall_entries(&mut config, &crate::harness_registry::canonical(kind));
                write_atomic(&path, &config)?;
                println!("removed {n} {kind} hook entry(ies)");
            }
            IntegrationCmd::Status { .. } => {
                let config = if path.is_file() {
                    read_json(&path)?
                } else {
                    serde_json::Value::Null
                };
                let state = status_of(
                    &config,
                    &crate::harness_registry::canonical(kind),
                    events_for(kind),
                );
                println!("{kind}: {state:?} ({})", path.display());
            }
        }
    }
    if cmd.args().harness.is_empty() {
        match &cmd {
            IntegrationCmd::Install { .. } => {
                let generated = crate::state::now_iso();
                for (kind, sub) in PROMPT_TARGETS {
                    let dir = paths.home.join(sub);
                    if dir.is_dir() || dir.parent().is_some_and(|p| p.is_dir()) {
                        let report = crate::install_prompts_in(kind, &dir, &generated)?;
                        for warn in &report.warnings {
                            eprintln!("flywheel: {warn}");
                        }
                        println!(
                            "prompts ({kind}): {} file(s) in {}",
                            report.written.len(),
                            dir.display()
                        );
                    }
                }
            }
            IntegrationCmd::Status { .. } => {
                for (kind, sub) in PROMPT_TARGETS {
                    let dir = paths.home.join(sub);
                    let st = crate::prompt_install_status_in(kind, &dir);
                    println!("prompts ({kind}): {st:?} ({})", dir.display());
                }
            }
            IntegrationCmd::Uninstall { .. } => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> (std::path::PathBuf, IntegrationPaths) {
        let home = std::env::temp_dir().join(format!("integration-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let paths = IntegrationPaths { home: home.clone() };
        (home, paths)
    }

    #[test]
    fn install_writes_under_temp_home_and_is_idempotent() {
        let (home, paths) = temp_paths("install");
        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        let harnesses = vec!["agy".into()];
        let install = IntegrationCmd::Install {
            args: IntegrationArgs {
                harness: vec![],
                operator: false,
                root: None,
            },
            all: false,
            url: None,
        };
        apply_integration(&install, &harnesses, &paths).unwrap();
        assert!(home.join(".gemini/config/hooks.json").is_file());
        // Install twice changes nothing.
        let before: Vec<_> = harnesses
            .iter()
            .map(|h| std::fs::read(target(h, &paths).unwrap()).unwrap())
            .collect();
        apply_integration(&install, &harnesses, &paths).unwrap();
        let after: Vec<_> = harnesses
            .iter()
            .map(|h| std::fs::read(target(h, &paths).unwrap()).unwrap())
            .collect();
        assert_eq!(before, after, "install twice is byte-identical");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn install_refuses_when_the_config_dir_is_missing() {
        let (home, paths) = temp_paths("refuse");
        // No .gemini/config dir created: install must refuse, not mkdir it.
        let install = IntegrationCmd::Install {
            args: IntegrationArgs {
                harness: vec!["agy".into()],
                operator: false,
                root: None,
            },
            all: false,
            url: None,
        };
        assert!(apply_integration(&install, &["agy".into()], &paths).is_err());
        assert!(!home.join(".gemini/config/hooks.json").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn uninstall_restores_and_status_tracks() {
        let (home, paths) = temp_paths("uninstall");
        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        let rex = serde_json::json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "rex session-start", "timeout": 5}]}]}});
        std::fs::write(agy_hooks(&paths), rex.to_string()).unwrap();
        let harnesses = vec!["agy".into()];
        let install = IntegrationCmd::Install {
            args: IntegrationArgs {
                harness: vec![],
                operator: false,
                root: None,
            },
            all: false,
            url: None,
        };
        apply_integration(&install, &harnesses, &paths).unwrap();
        let status = IntegrationCmd::Status {
            args: IntegrationArgs {
                harness: vec![],
                operator: false,
                root: None,
            },
        };
        apply_integration(&status, &harnesses, &paths).unwrap();
        let uninstall = IntegrationCmd::Uninstall {
            args: IntegrationArgs {
                harness: vec![],
                operator: false,
                root: None,
            },
        };
        apply_integration(&uninstall, &harnesses, &paths).unwrap();
        let restored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(agy_hooks(&paths)).unwrap()).unwrap();
        assert_eq!(restored, rex, "rex entry survives byte-for-byte");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn install_refreshes_prompts_when_parent_dirs_exist() {
        let (home, paths) = temp_paths("prompts");
        for dir in [
            ".gemini/config",
            ".config/opencode",
            ".pi/agent",
            ".agents",
            ".claude",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        let harnesses = vec!["agy".into()];
        let install = IntegrationCmd::Install {
            args: IntegrationArgs {
                harness: vec![],
                operator: false,
                root: None,
            },
            all: false,
            url: None,
        };
        apply_integration(&install, &harnesses, &paths).unwrap();
        for (kind, sub) in PROMPT_TARGETS {
            assert_eq!(
                crate::prompt_install_status_in(kind, &home.join(sub)),
                crate::integration::InstallStatus::Current,
                "{kind} prompts must be Current after install"
            );
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn install_and_status_accept_explicit_prompt_target() {
        let (home, paths) = temp_paths("explicit-prompt");
        std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
        let install = IntegrationCmd::Install {
            args: IntegrationArgs {
                harness: vec!["opencode".into()],
                operator: false,
                root: None,
            },
            all: false,
            url: None,
        };
        apply_integration(&install, &["opencode".into()], &paths).unwrap();
        assert_eq!(
            crate::prompt_install_status_in("opencode", &home.join(".config/opencode/commands")),
            crate::integration::InstallStatus::Current
        );
        let status = IntegrationCmd::Status {
            args: IntegrationArgs {
                harness: vec!["opencode".into()],
                operator: false,
                root: None,
            },
        };
        apply_integration(&status, &["opencode".into()], &paths).unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }
}
