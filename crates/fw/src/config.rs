//! `fw.toml`, read once at start. Paths are relative to the file's folder.
//!
//! ```toml
//! state = ".fw"              # conductor state: fw.db, fw.sock, slots, logs
//! mode = "slots"             # or "tree": crews read main and send programs to one tree
//! slots = 2                # harness processes at once
//! spare_worktrees = 1        # worktrees beyond `slots`: a parked task keeps its diff
//! pane = "tmux"              # or "rex", or "headless"
//! verify = "cargo test"      # for plan tasks with no verify of their own
//! proof = "cargo test --workspace"  # tree mode: the group's tests
//! format = "cargo fmt --all"   # tree mode, after each program and in the gate
//! lint = "cargo clippy --workspace --all-targets -- -D warnings"  # tree mode
//! gate_timeout = 900         # seconds
//! tests = 'ok: (\d+) tests'  # test counter regex; cargo's by default
//! require_new_test = true    # a pass counts only if a test the work adds or changes ran
//! build_cap_gb = 12
//! cap_wait = 3600            # seconds a capped crew waits when no reset time is known
//! notify = "notify-send fw \"$FW_NOTICE\""
//! push = "origin"            # remote main is pushed to; off when absent
//! captain = ["claude", "--model", "opus"]
//!
//! [[repo]]
//! name = "toron"
//! path = "."
//!
//! [roles]
//! build = ["opencode:opencode/deepseek-v4.1-flash-free", "pi:deepseek-v4.1-flash", "claude:sonnet"]
//! review = ["claude:haiku", "pi:deepseek-v4.1-flash"]
//!
//! [families]                 # optional: model id -> family, overrides the id rule
//! "my-finetune" = "anthropic"
//! ```

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::Duration;

use serde::Deserialize;

pub const FILE: &str = "fw.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneKind {
    Tmux,
    Rex,
    Headless,
}

/// How crews work: each in its own slot worktree, or all reading one
/// checkout of main and sending programs to the one build tree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Slots,
    Tree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessKind {
    Claude,
    Pi,
    Opencode,
    Relay,
    Stub,
}

/// One ladder entry, `harness:model`. A stub's model is its script path,
/// where `{task}` stands for the task id.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Rung {
    pub harness: HarnessKind,
    pub model: String,
}

impl Rung {
    pub fn harness_name(&self) -> &'static str {
        match self.harness {
            HarnessKind::Claude => "claude",
            HarnessKind::Pi => "pi",
            HarnessKind::Opencode => "opencode",
            HarnessKind::Relay => "relay",
            HarnessKind::Stub => "stub",
        }
    }
}

impl FromStr for Rung {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (h, model) = s
            .split_once(':')
            .ok_or_else(|| format!("rung `{s}` is not harness:model"))?;
        let harness = match h {
            "claude" => HarnessKind::Claude,
            "pi" => HarnessKind::Pi,
            "opencode" => HarnessKind::Opencode,
            "relay" => HarnessKind::Relay,
            "stub" => HarnessKind::Stub,
            _ => return Err(format!("unknown harness `{h}` in `{s}`")),
        };
        Ok(Rung {
            harness,
            model: model.to_string(),
        })
    }
}

impl TryFrom<String> for Rung {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoCfg {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Roles {
    pub build: Vec<Rung>,
    #[serde(default)]
    pub review: Vec<Rung>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_state")]
    pub state: PathBuf,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default = "default_slots")]
    pub slots: u8,
    #[serde(default = "default_spare")]
    pub spare_worktrees: u8,
    #[serde(default = "default_pane")]
    pub pane: PaneKind,
    pub verify: Option<String>,
    pub proof: Option<String>,
    /// Tree mode: rewrites code into canonical form (empty: none).
    pub format: Option<String>,
    /// Tree mode: the lint a group must pass.
    pub lint: Option<String>,
    #[serde(default = "default_gate_timeout")]
    pub gate_timeout: u64,
    pub tests: Option<String>,
    /// A gate (slots) or a task's completion check (tree) counts only if a
    /// test the work added or changed ran.
    #[serde(default = "default_true")]
    pub require_new_test: bool,
    #[serde(default = "default_build_cap")]
    pub build_cap_gb: u64,
    #[serde(default = "default_cap_wait")]
    pub cap_wait: u64,
    pub notify: Option<String>,
    pub push: Option<String>,
    pub captain: Option<Vec<String>>,
    #[serde(rename = "repo")]
    pub repos: Vec<RepoCfg>,
    pub roles: Roles,
    /// Model id -> family, overriding [`family_of`].
    #[serde(default)]
    pub families: HashMap<String, String>,
    /// The folder of `fw.toml`.
    #[serde(skip)]
    pub root: PathBuf,
}

fn default_state() -> PathBuf {
    PathBuf::from(".fw")
}
fn default_slots() -> u8 {
    2
}
fn default_spare() -> u8 {
    1
}
fn default_pane() -> PaneKind {
    PaneKind::Tmux
}
fn default_gate_timeout() -> u64 {
    900
}
fn default_true() -> bool {
    true
}
fn default_build_cap() -> u64 {
    12
}
fn default_cap_wait() -> u64 {
    3600
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let root = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if cfg.repos.is_empty() || cfg.roles.build.is_empty() || cfg.slots == 0 {
            return Err(format!(
                "{}: needs a [[repo]], a build ladder and at least one slot",
                path.display()
            ));
        }
        let top = cfg.roles.build.len() - 1;
        if let Some(r) = cfg.roles.build[..top]
            .iter()
            .find(|r| cfg.reviewer(r).is_none())
        {
            return Err(format!(
                "{}: a {}:{} build is reviewed, and no reviewer of another family is listed",
                path.display(),
                r.harness_name(),
                r.model
            ));
        }
        cfg.state = root.join(&cfg.state);
        for r in &mut cfg.repos {
            r.path = root.join(&r.path);
        }
        cfg.root = root;
        Ok(cfg)
    }

    /// `fw.toml` in `start` or the nearest folder above it.
    pub fn find(start: &Path) -> Option<PathBuf> {
        start
            .ancestors()
            .map(|d| d.join(FILE))
            .find(|p| p.is_file())
    }

    /// The slot worktree pool: process slots plus spares; none in tree mode.
    pub fn worktrees(&self) -> u8 {
        match self.mode {
            Mode::Slots => self.slots.saturating_add(self.spare_worktrees),
            Mode::Tree => 0,
        }
    }

    pub fn tree(&self) -> bool {
        self.mode == Mode::Tree
    }

    /// Tree mode's checks: format, lint and the group's tests (`proof`, else
    /// `verify`, else cargo's whole workspace).
    pub fn tree_checks(&self) -> (String, String, String) {
        let or = |v: &Option<String>, d: &str| v.clone().unwrap_or_else(|| d.to_string());
        (
            or(&self.format, "cargo fmt --all"),
            or(
                &self.lint,
                "cargo clippy --workspace --all-targets -- -D warnings",
            ),
            self.proof
                .clone()
                .or_else(|| self.verify.clone())
                .unwrap_or_else(|| "cargo test --workspace".into()),
        )
    }

    pub fn top_tier(&self) -> u8 {
        u8::try_from(self.roles.build.len() - 1).unwrap_or(u8::MAX)
    }

    pub fn rung(&self, tier: u8) -> &Rung {
        let last = self.roles.build.len() - 1;
        &self.roles.build[usize::from(tier).min(last)]
    }

    /// The family of a model: the `[families]` entry, else [`family_of`].
    pub fn family<'a>(&'a self, model: &'a str) -> &'a str {
        self.families
            .get(model)
            .map_or_else(|| family_of(model), String::as_str)
    }

    /// The first reviewer whose model is of another family than the builder's.
    pub fn reviewer(&self, builder: &Rung) -> Option<&Rung> {
        let family = self.family(&builder.model);
        self.roles
            .review
            .iter()
            .find(|r| self.family(&r.model) != family)
    }

    pub fn gate_timeout(&self) -> Duration {
        Duration::from_secs(self.gate_timeout)
    }

    /// The stub script a rung names for `task`.
    pub fn stub_script(&self, rung: &Rung, task: &str) -> PathBuf {
        self.root.join(rung.model.replace("{task}", task))
    }

    /// Cargo path dependencies in the configured repos' manifests on `main`
    /// that a slot cannot resolve: a slot holds `<slot>/<repo name>` for each
    /// configured repo, so a path must land inside one of them. One line per
    /// such dependency (or per repo that could not be read).
    pub fn outside_path_deps(&self) -> Vec<String> {
        let names: Vec<&str> = self.repos.iter().map(|r| r.name.as_str()).collect();
        let mut bad = Vec::new();
        for r in &self.repos {
            let files = match git_out(&r.path, &["ls-tree", "-r", "--name-only", "main"]) {
                Ok(f) => f,
                Err(e) => {
                    bad.push(format!("{}: {e}", r.name));
                    continue;
                }
            };
            for file in files
                .lines()
                .filter(|f| *f == "Cargo.toml" || f.ends_with("/Cargo.toml"))
            {
                let Ok(text) = git_out(&r.path, &["show", &format!("main:{file}")]) else {
                    continue;
                };
                let Ok(manifest) = text.parse::<toml::Table>() else {
                    bad.push(format!("{}/{file}: not valid TOML", r.name));
                    continue;
                };
                let dir =
                    Path::new(&r.name).join(Path::new(file).parent().unwrap_or(Path::new("")));
                for (dep, path) in path_deps(&manifest) {
                    let inside = slot_path(&dir.join(&path))
                        .and_then(|p| p.components().next().map(|c| c.as_os_str().to_owned()))
                        .is_some_and(|top| names.iter().any(|n| top == *n));
                    if !inside {
                        bad.push(format!(
                            "{}/{file}: path dependency `{dep}` = \"{path}\" resolves outside the slot",
                            r.name
                        ));
                    }
                }
            }
        }
        bad
    }
}

/// `git -C dir args`, its stdout.
fn git_out(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Every `name = { path = "..." }` in a manifest's dependency tables: plain,
/// dev and build, under `[workspace]`, `[target.*]` and `[patch.*]`.
fn path_deps(manifest: &toml::Table) -> Vec<(String, String)> {
    fn scan<'a>(t: &'a toml::Table, tables: &mut Vec<&'a toml::Table>) {
        const KINDS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
        tables.extend(KINDS.iter().filter_map(|k| t.get(*k)?.as_table()));
    }
    let mut tables: Vec<&toml::Table> = Vec::new();
    scan(manifest, &mut tables);
    if let Some(w) = manifest.get("workspace").and_then(toml::Value::as_table) {
        scan(w, &mut tables);
    }
    for key in ["target", "patch"] {
        for sub in manifest
            .get(key)
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|t| t.values().filter_map(toml::Value::as_table))
        {
            scan(sub, &mut tables);
            if key == "patch" {
                tables.push(sub);
            }
        }
    }
    tables
        .into_iter()
        .flat_map(|t| t.iter())
        .filter_map(|(name, v)| Some((name.clone(), v.get("path")?.as_str()?.to_string())))
        .collect()
}

/// `p` with `.` and `..` folded away, relative to the slot folder; `None`
/// when it climbs out of the slot.
fn slot_path(p: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// The vendor that trained a model, from its id; an unknown id is its own family.
pub fn family_of(model: &str) -> &str {
    const RULES: &[(&str, &str)] = &[
        ("claude", "anthropic"),
        ("opus", "anthropic"),
        ("sonnet", "anthropic"),
        ("haiku", "anthropic"),
        ("fable", "anthropic"),
        ("deepseek-", "deepseek"),
        ("gemini-", "google"),
        ("gpt-", "openai"),
        ("o1-", "openai"),
        ("o3-", "openai"),
        ("kimi-", "moonshot"),
        ("glm-", "zhipu"),
    ];
    // `provider/model` (opencode) names the model last.
    let model = model.rsplit('/').next().unwrap_or(model);
    RULES
        .iter()
        .find(|(prefix, _)| model.starts_with(prefix))
        .map_or(model, |(_, family)| family)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_and_resolves_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(
            &path,
            "slots = 3\npane = \"headless\"\n[[repo]]\nname = \"app\"\npath = \".\"\n\
             [roles]\nbuild = [\"pi:flash\", \"claude:sonnet\"]\nreview = [\"claude:haiku\", \"pi:flash\"]\n",
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert_eq!(cfg.state, root.join(".fw"));
        assert_eq!(cfg.repos[0].path, root.join("."));
        assert_eq!(cfg.top_tier(), 1);
        assert_eq!(cfg.worktrees(), 4);
        assert_eq!(cfg.rung(5).model, "sonnet");
        assert_eq!(cfg.reviewer(cfg.rung(0)).unwrap().model, "haiku");
        assert_eq!(cfg.reviewer(cfg.rung(1)).unwrap().model, "flash");
        assert!("nope:x".parse::<Rung>().is_err());
        let oc: Rung = "opencode:opencode/glm-5.3-flash-free".parse().unwrap();
        assert_eq!(
            (oc.harness, oc.harness_name(), oc.model.as_str()),
            (
                HarnessKind::Opencode,
                "opencode",
                "opencode/glm-5.3-flash-free"
            )
        );
        assert_eq!(Config::find(&root.join("a/b")), Some(root.join(FILE)));
        assert_eq!(cfg.mode, Mode::Slots);
    }

    #[test]
    fn tree_mode_has_no_worktrees_and_default_checks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(
            &path,
            "mode = \"tree\"\nproof = \"cargo test -q\"\n[[repo]]\nname = \"app\"\npath = \".\"\n\
             [roles]\nbuild = [\"claude:opus\"]\n",
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        assert!(cfg.tree());
        assert_eq!(cfg.worktrees(), 0);
        let (format, lint, test) = cfg.tree_checks();
        assert_eq!(format, "cargo fmt --all");
        assert!(lint.contains("-D warnings"));
        assert_eq!(test, "cargo test -q");
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn repo(root: &Path, name: &str, files: &[(&str, &str)]) {
        let dir = root.join(name);
        for (f, text) in files {
            let path = dir.join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["add", "-A"]);
        git(
            &dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
            ],
        );
    }

    /// A workspace with path dependencies on sibling repos: each one that is
    /// not a configured repo is reported, wherever cargo would read it.
    #[test]
    fn path_dependencies_outside_the_slot_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        repo(
            root,
            "app",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/a\"]\n\
                     [workspace.dependencies]\nlib = { path = \"../lib/crates/lib\" }\n\
                     [dev-dependencies]\nother = { path = \"../other\" }\n\
                     [patch.crates-io]\nserde = { path = \"../vendor/serde\" }\n",
                ),
                (
                    "crates/a/Cargo.toml",
                    "[package]\nname = \"a\"\n[dependencies]\nb = { path = \"../b\" }\n\
                     [target.'cfg(unix)'.dependencies]\nlib2 = { path = \"../../../lib\" }\n",
                ),
            ],
        );
        repo(
            root,
            "lib",
            &[(
                "crates/lib/Cargo.toml",
                "[package]\nname = \"lib\"\n[dependencies]\nup = { path = \"../../../../x\" }\n",
            )],
        );
        let cfg_with = |repos: &str| {
            let path = root.join(FILE);
            std::fs::write(
                &path,
                format!("{repos}[roles]\nbuild = [\"claude:opus\"]\n"),
            )
            .unwrap();
            Config::load(&path).unwrap()
        };
        let one = cfg_with("[[repo]]\nname = \"app\"\npath = \"app\"\n");
        let found = one.outside_path_deps();
        let deps: Vec<&str> = found.iter().map(|l| l.split('`').nth(1).unwrap()).collect();
        assert_eq!(deps, ["other", "lib", "serde", "lib2"], "{found:#?}");
        assert!(
            found[1].starts_with("app/Cargo.toml: path dependency `lib` = \"../lib/crates/lib\"")
        );

        let two = cfg_with(
            "[[repo]]\nname = \"app\"\npath = \"app\"\n[[repo]]\nname = \"lib\"\npath = \"lib\"\n",
        );
        let found = two.outside_path_deps();
        let deps: Vec<&str> = found.iter().map(|l| l.split('`').nth(1).unwrap()).collect();
        assert_eq!(deps, ["other", "serde", "up"], "{found:#?}");
    }

    fn load(roles: &str) -> Result<Config, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(
            &path,
            format!("[[repo]]\nname = \"app\"\npath = \".\"\n{roles}"),
        )
        .unwrap();
        Config::load(&path)
    }

    #[test]
    fn families_from_model_ids() {
        for (model, family) in [
            ("claude-opus-5-5", "anthropic"),
            ("opus", "anthropic"),
            ("sonnet", "anthropic"),
            ("haiku", "anthropic"),
            ("fable", "anthropic"),
            ("deepseek-v4.1-flash", "deepseek"),
            ("gemini-3-pro", "google"),
            ("gpt-5", "openai"),
            ("o3-mini", "openai"),
            ("kimi-k2", "moonshot"),
            ("opencode/deepseek-v4.1-flash-free", "deepseek"),
            ("openrouter/anthropic/claude-sonnet-4", "anthropic"),
            ("glm-5", "zhipu"),
            ("mystery", "mystery"),
        ] {
            assert_eq!(family_of(model), family, "{model}");
        }
    }

    #[test]
    fn cross_harness_same_family_is_refused() {
        let err = load("[roles]\nbuild = [\"pi:claude-sonnet-4\", \"claude:opus\"]\nreview = [\"claude:haiku\"]\n")
            .unwrap_err();
        assert!(err.contains("pi:claude-sonnet-4"), "{err}");
    }

    #[test]
    fn same_harness_cross_family_is_accepted() {
        let cfg = load(
            "[roles]\nbuild = [\"relay:deepseek-v4.1-flash\", \"relay:opus\"]\n\
             review = [\"relay:deepseek-v4.1-flash\", \"relay:haiku\"]\n",
        )
        .unwrap();
        assert_eq!(cfg.reviewer(cfg.rung(0)).unwrap().model, "haiku");
        assert_eq!(
            cfg.reviewer(cfg.rung(1)).unwrap().model,
            "deepseek-v4.1-flash"
        );
    }

    #[test]
    fn families_table_overrides_the_rule() {
        let roles = "[roles]\nbuild = [\"pi:tuned\", \"claude:opus\"]\nreview = [\"claude:haiku\", \"pi:flash\"]\n";
        let cfg = load(roles).unwrap();
        assert_eq!(cfg.reviewer(cfg.rung(0)).unwrap().model, "haiku");
        let cfg = load(&format!("{roles}[families]\ntuned = \"anthropic\"\n")).unwrap();
        assert_eq!(cfg.family("tuned"), "anthropic");
        assert_eq!(cfg.reviewer(cfg.rung(0)).unwrap().model, "flash");
        let err = load(&format!(
            "{roles}[families]\ntuned = \"anthropic\"\nflash = \"anthropic\"\n"
        ))
        .unwrap_err();
        assert!(err.contains("pi:tuned"), "{err}");
    }
}
