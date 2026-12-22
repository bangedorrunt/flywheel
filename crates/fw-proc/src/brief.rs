//! The brief file `.fw/brief.md` in a slot. The brief never goes in argv:
//! the harness gets [`FIRST_PROMPT`], one short ASCII line that points here.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

/// The only first prompt a crew gets.
pub const FIRST_PROMPT: &str = "Read .fw/brief.md and do it.";

/// Where the brief lives, relative to the slot.
pub const BRIEF_PATH: &str = ".fw/brief.md";

/// Rule texts a brief carries at most.
pub const MAX_RULES: usize = 3;

/// Everything a crew needs to do one task.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Brief {
    pub task: String,
    pub goal: String,
    pub acceptance: Vec<String>,
    pub verify: String,
    /// The contract this task gives, as text.
    pub contract: Option<String>,
    /// The `returns` schema `fw done --json` must match.
    pub returns: Option<String>,
    /// Rule texts; only the first [`MAX_RULES`] are rendered.
    pub rules: Vec<String>,
    /// The spec step for stateful work.
    pub spec_step: Option<String>,
    pub lessons: Vec<String>,
}

impl Brief {
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = format!(
            "# Task `{}`\n\n## Goal\n\n{}\n",
            self.task,
            self.goal.trim()
        );
        section_list(&mut out, "Acceptance", &self.acceptance);
        let _ = write!(
            out,
            "\n## Verify\n\nThe conductor runs this in your slot after you finish; it must pass:\n\n```sh\n{}\n```\n",
            self.verify.trim()
        );
        if let Some(contract) = &self.contract {
            let _ = write!(out, "\n## Contract you give\n\n{}\n", contract.trim());
        }
        if let Some(spec) = &self.spec_step {
            let _ = write!(out, "\n## Spec first\n\n{}\n", spec.trim());
        }
        let rules: Vec<String> = self.rules.iter().take(MAX_RULES).cloned().collect();
        section_list(&mut out, "Rules", &rules);
        section_list(&mut out, "Lessons from earlier tasks", &self.lessons);
        out.push_str("\n## When you finish or get stuck\n\n");
        match &self.returns {
            Some(schema) => {
                let _ = write!(
                    out,
                    "- Done: commit your work, then run `fw done --json '<result>'` with a result matching:\n\n```json\n{}\n```\n",
                    schema.trim()
                );
            }
            None => out.push_str(
                "- Done: commit your work, then run `fw done --json '{\"summary\":\"<one line>\"}'`.\n",
            ),
        }
        out.push_str(
            "- Blocked: run `fw need decision <contract> \"<question>\"`, `fw need review` or `fw need help \"<what>\"`; it ends your turn and the answer resumes you.\n\
             - Messages for you arrive when your turn ends; `fw inbox` reads them.\n\
             - Stay inside your slot and the paths this task touches.\n",
        );
        out
    }

    /// Write the brief to `<slot>/.fw/brief.md` and return its path.
    pub fn write(&self, slot: &Path) -> io::Result<PathBuf> {
        let path = slot.join(BRIEF_PATH);
        std::fs::create_dir_all(path.parent().expect("brief path has a parent"))?;
        std::fs::write(&path, self.render())?;
        Ok(path)
    }
}

fn section_list(out: &mut String, title: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    let _ = write!(out, "\n## {title}\n\n");
    for item in items {
        let _ = writeln!(out, "- {}", item.trim());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Brief {
        Brief {
            task: "store".into(),
            goal: "Add the store module.".into(),
            acceptance: vec!["events replay".into()],
            verify: "cargo test -p fw store::".into(),
            contract: Some("trait Store { fn append(&self) }".into()),
            returns: Some("{\"summary\": \"string\"}".into()),
            rules: (1..=5).map(|i| format!("rule {i}")).collect(),
            spec_step: Some("Extend spec/store.spock first.".into()),
            lessons: vec!["WAL needs a busy timeout".into()],
        }
    }

    #[test]
    fn renders_every_part_and_caps_rules() {
        let text = full().render();
        for part in [
            "# Task `store`",
            "Add the store module.",
            "- events replay",
            "cargo test -p fw store::",
            "trait Store",
            "{\"summary\": \"string\"}",
            "Extend spec/store.spock first.",
            "- WAL needs a busy timeout",
            "fw need decision",
            "- rule 3",
        ] {
            assert!(text.contains(part), "missing {part:?} in\n{text}");
        }
        assert!(!text.contains("rule 4"));
    }

    #[test]
    fn minimal_brief_has_the_done_contract_and_no_empty_sections() {
        let text = Brief {
            task: "t".into(),
            goal: "g".into(),
            verify: "true".into(),
            ..Brief::default()
        }
        .render();
        assert!(text.contains("fw done --json '{\"summary\""));
        assert!(!text.contains("## Rules") && !text.contains("## Contract"));
    }

    #[test]
    fn writes_into_the_slot_and_first_prompt_is_one_ascii_line() {
        let slot = tempfile::tempdir().unwrap();
        let path = full().write(slot.path()).unwrap();
        assert_eq!(path, slot.path().join(".fw/brief.md"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), full().render());
        assert!(FIRST_PROMPT.is_ascii() && !FIRST_PROMPT.contains('\n'));
        assert!(FIRST_PROMPT.contains(BRIEF_PATH));
    }
}
