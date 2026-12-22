//! `fw.toml`, read once at start. Paths are relative to the file's folder.
//!
//! ```toml
//! state = ".fw"              # conductor state: fw.db, fw.sock, slots, logs
//! slots = 2
//! pane = "tmux"              # or "headless"
//! verify = "cargo test"      # for plan tasks with no verify of their own
//! proof = "cargo test --workspace"
//! gate_timeout = 900         # seconds
//! tests = 'ok: (\d+) tests'  # test counter regex; cargo's by default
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
//! build = ["pi:deepseek-v4.1-flash", "claude:sonnet"]
//! review = ["claude:haiku", "pi:deepseek-v4.1-flash"]
//! ```

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde::Deserialize;

pub const FILE: &str = "fw.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneKind {
    Tmux,
    Headless,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessKind {
    Claude,
    Pi,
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
    #[serde(default = "default_slots")]
    pub slots: u8,
    #[serde(default = "default_pane")]
    pub pane: PaneKind,
    pub verify: Option<String>,
    pub proof: Option<String>,
    #[serde(default = "default_gate_timeout")]
    pub gate_timeout: u64,
    pub tests: Option<String>,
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
fn default_pane() -> PaneKind {
    PaneKind::Tmux
}
fn default_gate_timeout() -> u64 {
    900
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

    pub fn top_tier(&self) -> u8 {
        u8::try_from(self.roles.build.len() - 1).unwrap_or(u8::MAX)
    }

    pub fn rung(&self, tier: u8) -> &Rung {
        let last = self.roles.build.len() - 1;
        &self.roles.build[usize::from(tier).min(last)]
    }

    /// The first reviewer of another family (harness) than the builder.
    pub fn reviewer(&self, builder: &Rung) -> Option<&Rung> {
        self.roles
            .review
            .iter()
            .find(|r| r.harness != builder.harness)
    }

    pub fn gate_timeout(&self) -> Duration {
        Duration::from_secs(self.gate_timeout)
    }

    /// The stub script a rung names for `task`.
    pub fn stub_script(&self, rung: &Rung, task: &str) -> PathBuf {
        self.root.join(rung.model.replace("{task}", task))
    }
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
        assert_eq!(cfg.rung(5).model, "sonnet");
        assert_eq!(cfg.reviewer(cfg.rung(0)).unwrap().model, "haiku");
        assert_eq!(cfg.reviewer(cfg.rung(1)).unwrap().model, "flash");
        assert!("nope:x".parse::<Rung>().is_err());
        assert_eq!(Config::find(&root.join("a/b")), Some(root.join(FILE)));
    }
}
