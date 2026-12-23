//! Operator verbs that run beside the conductor: `up`, `doctor`, `plan`'s
//! local check, `status` text and the open-mode `gate`.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fw_core::weave;
use fw_git::gate::{self, Exec, Gate, TestCounter};
use fw_proc::harness::{Claude, Harness};
use fw_proc::pane::{PaneBackend, REX_MIN_API, Rex, Tmux};
use serde_json::Value;

use crate::config::{Config, HarnessKind, PaneKind};
use crate::proto::{Request, SOCKET, call};
use crate::{Cli, conductor};

/// Parse and check a plan as the conductor will (with fw.toml's verify for
/// tasks that name none); returns the goal texts beside it.
pub fn check_plan(
    text: &str,
    file: &Path,
    cfg: Option<&Config>,
) -> Result<BTreeMap<String, String>, String> {
    let mut plan = weave::parse(text).map_err(|e| format!("{}: {e}", file.display()))?;
    for t in &mut plan.tasks {
        if t.verify.is_none() {
            // Tree mode gates the group, not a task: its tests verify all.
            t.verify = cfg.and_then(|c| {
                if c.tree() {
                    Some(c.tree_checks().2)
                } else {
                    c.verify.clone()
                }
            });
        }
    }
    weave::check(&plan).map_err(|e| format!("{}: plan refused: {e}", file.display()))?;
    let dir = file.parent().unwrap_or(Path::new("."));
    Ok(plan
        .tasks
        .iter()
        .filter_map(|t| {
            let goal = std::fs::read_to_string(dir.join(format!("{}.md", t.id))).ok()?;
            Some((t.id.clone(), goal))
        })
        .collect())
}

pub fn print_status(v: &Value) {
    let tree = &v["tree"];
    if tree.is_object() {
        println!(
            "main {}  tree {} (group {}, {} waiting)  main has group {}",
            short(&v["main"]),
            tree["stage"].as_str().unwrap_or(""),
            tree["group"],
            tree["queue"],
            tree["main_group"]
        );
        if let Some(why) = tree["broken"].as_str() {
            println!("tree broken (fix it, then `fw retry`): {why}");
        }
    } else {
        println!(
            "main {}  fw/next {}  merged {} (main has {})",
            short(&v["main"]),
            short(&v["next"]),
            v["merged"],
            v["green"]
        );
    }
    for t in v["tasks"].as_array().into_iter().flatten() {
        if tree.is_object() {
            println!(
                "{:<16} {:<8} {:<8} launch {} returns {} {}:{}",
                t["id"].as_str().unwrap_or(""),
                t["phase"].as_str().unwrap_or(""),
                t["at"].as_str().unwrap_or("-"),
                t["epoch"],
                t["returns"],
                t["harness"].as_str().unwrap_or(""),
                t["model"].as_str().unwrap_or(""),
            );
            for task in t["tasks"].as_array().into_iter().flatten() {
                let why = task["why"].as_str().unwrap_or("");
                println!(
                    "  {:<14} {:<8} {}",
                    task["id"].as_str().unwrap_or(""),
                    task["state"].as_str().unwrap_or(""),
                    why.lines().next().unwrap_or("")
                );
            }
            continue;
        }
        let mut flags = Vec::new();
        for f in ["live", "paused", "parked"] {
            if t[f] == true {
                flags.push(f);
            }
        }
        println!(
            "{:<16} {:<10} slot {:<4} {}:{} attempts {} {}",
            t["id"].as_str().unwrap_or(""),
            t["phase"].as_str().unwrap_or(""),
            t["slot"].as_u64().map_or("-".into(), |s| s.to_string()),
            t["harness"].as_str().unwrap_or(""),
            t["model"].as_str().unwrap_or(""),
            t["attempts"],
            flags.join(",")
        );
    }
    for n in v["needs"].as_array().into_iter().flatten() {
        println!(
            "need {} from {} {}: {}",
            n["need"],
            n["from"].as_str().unwrap_or(""),
            routing(n),
            n["question"].as_str().unwrap_or("")
        );
    }
}

/// Where a need sits and when it moves: `to captain (captain rung; to you in
/// 9m 30s)`, or `to you (last rung)`.
pub fn routing(n: &Value) -> String {
    let to = n["to"].as_str().unwrap_or("");
    let rung = n["rung"].as_str().unwrap_or("");
    match (n["next"].as_str(), n["moves_in_s"].as_u64()) {
        (Some(next), Some(secs)) => format!(
            "to {to} ({rung} rung; to {next} in {}m {:02}s)",
            secs / 60,
            secs % 60
        ),
        _ => format!("to {to} (last rung)"),
    }
}

fn short(v: &Value) -> &str {
    let s = v.as_str().unwrap_or("");
    &s[..s.len().min(10)]
}

/// The light gate in the current repo, no conductor: every changed file is
/// claimed, so it checks the diff, the tree and the tests.
pub fn open_gate(cfg: Option<Config>, base: &str, verify: Option<&str>) -> Result<u8, String> {
    let top = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|e| e.to_string())?;
    let wt = String::from_utf8_lossy(&top.stdout).trim().to_string();
    if wt.is_empty() {
        return Err("fw gate runs inside a git repo".into());
    }
    let verify = verify
        .map(str::to_string)
        .or_else(|| cfg.as_ref().and_then(|c| c.verify.clone()))
        .ok_or("no verify command: pass --verify or set verify in fw.toml")?;
    let changed = Command::new("git")
        .args(["-C", &wt, "diff", "--name-only", &format!("{base}...HEAD")])
        .output()
        .map_err(|e| e.to_string())?;
    let claim = String::from_utf8_lossy(&changed.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    let tests = cfg
        .as_ref()
        .and_then(|c| c.tests.as_deref())
        .map_or_else(|| Ok(TestCounter::cargo()), TestCounter::regex)
        .map_err(|e| e.to_string())?;
    let exec = Exec {
        timeout: cfg
            .as_ref()
            .map_or(Duration::from_secs(900), Config::gate_timeout),
        env: Vec::new(),
        log: None,
        cancel: None,
    };
    let g = Gate {
        verify: &verify,
        exec: &exec,
        claim: &claim,
        tests: &tests,
        require_new_test: cfg.as_ref().is_none_or(|c| c.require_new_test),
    };
    let r = gate::gate(Path::new(&wt), base, &g).map_err(|e| e.to_string())?;
    if let Some(run) = r.last_run() {
        println!("{}", run.tail);
    }
    match &r.reason {
        None => {
            println!("gate green at {}", r.head);
            Ok(0)
        }
        Some(reason) => {
            println!("gate red: {reason}");
            Ok(1)
        }
    }
}

fn conductor_up(sock: &Path) -> bool {
    call(sock, &Request::Status, Duration::from_millis(200)).is_ok()
}

/// A pane to open: name, argv, env.
type Window = (String, Vec<String>, Vec<(String, String)>);

/// Start the conductor (unless one runs) and, with tmux or rex, the session:
/// the lead pane, the watch pane and a finished placeholder per slot until a
/// crew takes it.
pub fn up(cfg_path: &Path, fw: &Path) -> Result<u8, String> {
    let cfg = Config::load(cfg_path)?;
    slots_resolve(&cfg)?;
    std::fs::create_dir_all(&cfg.state).map_err(|e| e.to_string())?;
    let sock = cfg.state.join(SOCKET);
    if !conductor_up(&sock) {
        let log = std::fs::File::create(cfg.state.join("fw.log")).map_err(|e| e.to_string())?;
        Command::new(fw)
            .arg("--config")
            .arg(cfg_path)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            .process_group(0)
            .spawn()
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while !conductor_up(&sock) {
            if Instant::now() > deadline {
                return Err(format!(
                    "the conductor did not start; see {}",
                    cfg.state.join("fw.log").display()
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let (backend, have, session): (Box<dyn PaneBackend>, Vec<String>, String) = match cfg.pane {
        PaneKind::Headless => {
            println!("conductor running (headless); `fw watch` shows it");
            return Ok(0);
        }
        PaneKind::Tmux => {
            let tmux = Tmux::for_state_dir(&cfg.state);
            let (have, session) = (tmux.names(), tmux.session.clone());
            (Box::new(tmux), have, session)
        }
        PaneKind::Rex => {
            let rex = Rex::for_state_dir(&cfg.state);
            let have = rex.blocks().map_err(|e| format!("rex: {e}"))?;
            let have = have.into_iter().map(|(_, label)| label).collect();
            let session = rex.session.clone();
            (Box::new(rex), have, session)
        }
    };
    let state = cfg.state.display().to_string();
    let repo = &cfg.repos[0].path;
    let fw_s = fw.display().to_string();
    let cfg_s = cfg_path.display().to_string();
    let mut windows: Vec<Window> = Vec::new();
    let captain = cfg
        .captain
        .clone()
        .unwrap_or_else(|| vec![std::env::var("SHELL").unwrap_or_else(|_| "sh".into())]);
    if captain.first().is_some_and(|c| c == "claude") {
        Claude {
            bin: "claude".into(),
        }
        .install_hooks(repo, fw)
        .map_err(|e| e.to_string())?;
    }
    let env = vec![
        ("FW_STATE".to_string(), state),
        (
            fw_proc::hook::SESSION_ENV.to_string(),
            conductor::CAPTAIN.to_string(),
        ),
    ];
    windows.push(("lead".into(), captain, env));
    windows.push((
        "watch".into(),
        vec![fw_s, "--config".into(), cfg_s, "watch".into()],
        Vec::new(),
    ));
    for n in 0..cfg.worktrees() {
        let name = format!("slot-{n}");
        let idle = format!("{name}: idle until a crew takes it");
        windows.push((name, vec!["echo".into(), idle], Vec::new()));
    }
    for (name, argv, env) in windows {
        if !have.contains(&name) {
            backend
                .open(&name, repo, &argv, &env)
                .map_err(|e| format!("pane {name}: {e}"))?;
        }
    }
    if cfg.pane == PaneKind::Rex {
        println!("rex session ready: {session} (open it in the Rex app)");
        return Ok(0);
    }
    if std::io::stdin().is_terminal() && std::env::var_os("TMUX").is_none() {
        let err = Command::new("tmux")
            .args(["attach", "-t", &format!("={session}")])
            .exec();
        return Err(format!("tmux attach: {err}"));
    }
    println!("tmux session ready: tmux attach -t {session}");
    Ok(0)
}

/// Refuse a run whose slots could not build: a cargo path dependency that
/// resolves outside every configured repo of a slot.
pub fn slots_resolve(cfg: &Config) -> Result<(), String> {
    let outside = cfg.outside_path_deps();
    if outside.is_empty() {
        return Ok(());
    }
    Err(format!(
        "slots hold only the configured repos, and these path dependencies resolve outside them:\n  {}\n\
         List each repo they need as a [[repo]] in fw.toml (every slot then gets it side by side).",
        outside.join("\n  ")
    ))
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

fn tool(name: &str, args: &[&str]) -> bool {
    Command::new(name)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Check what a run needs; exit 1 when something required is missing.
pub fn doctor(cli: &Cli) -> u8 {
    let mut bad = 0u8;
    let mut line = |ok: bool, required: bool, what: String| {
        println!(
            "{} {what}",
            if ok {
                "ok  "
            } else if required {
                "FAIL"
            } else {
                "warn"
            }
        );
        if !ok && required {
            bad = 1;
        }
    };
    line(tool("git", &["--version"]), true, "git".into());
    let cfg = match cli.load() {
        Ok(cfg) => {
            line(
                true,
                true,
                format!(
                    "config ({} slots, {} worktrees)",
                    cfg.slots,
                    cfg.worktrees()
                ),
            );
            cfg
        }
        Err(e) => {
            line(false, true, format!("config: {e}"));
            return bad;
        }
    };
    for r in &cfg.repos {
        let ok = fw_git::rev(&r.path, "main").is_ok();
        line(ok, true, format!("repo {} has a main branch", r.name));
    }
    let outside = cfg.outside_path_deps();
    line(
        outside.is_empty(),
        true,
        "cargo path dependencies resolve inside a slot".into(),
    );
    for o in &outside {
        line(
            false,
            true,
            format!("{o}; list that repo as a [[repo]] in fw.toml"),
        );
    }
    match cfg.pane {
        PaneKind::Tmux => line(tool("tmux", &["-V"]), true, "tmux".into()),
        PaneKind::Rex => {
            line(on_path("rex"), true, "rex on PATH".into());
            let rev = Rex::for_state_dir(&cfg.state).api_revision();
            line(rev.is_ok(), true, "rex server answers".into());
            if let Ok(rev) = rev {
                line(
                    rev >= REX_MIN_API,
                    true,
                    format!("rex API revision {rev} (fw needs {REX_MIN_API} or later)"),
                );
            }
        }
        PaneKind::Headless => {}
    }
    for rung in cfg.roles.build.iter().chain(&cfg.roles.review) {
        if matches!(
            rung.harness,
            HarnessKind::Claude | HarnessKind::Pi | HarnessKind::Opencode
        ) {
            let bin = rung.harness_name();
            line(on_path(bin), true, format!("harness `{bin}` on PATH"));
        }
    }
    line(
        fw_git::env::nightly(&cfg.repos[0].path),
        false,
        "nightly toolchain (shared gate build folder)".into(),
    );
    line(
        conductor_up(&cfg.state.join(SOCKET)),
        false,
        "conductor running".into(),
    );
    bad
}
