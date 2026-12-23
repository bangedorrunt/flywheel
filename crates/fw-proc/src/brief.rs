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

/// The brief of a crew session in tree mode: it reads the read-only checkout
/// of main and sends edit programs with `fw try`. A session may take several
/// tasks (the packer's choice), done in order. One checkout serves every
/// crew, so each session's brief has its own file, [`TreeBrief::path`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeBrief {
    /// The session's name: its file and its pane.
    pub name: String,
    pub tasks: Vec<TreeTask>,
    pub lessons: Vec<String>,
}

/// One task of a tree session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeTask {
    pub id: String,
    pub goal: String,
    pub acceptance: Vec<String>,
    /// Globs of the files the task may change; edits outside are refused.
    pub claim: Vec<String>,
    /// The command that decides the task is done, run on main once its
    /// work landed.
    pub verify: String,
}

const TREE_WORK: &str = r#"You read code; you never write files. This folder is a checkout of main that others' landed work appears in; sibling repos sit beside it. Read it as you like, but change nothing and run no cargo here: your file-editing tools are off. You answer with a program of edits. The conductor owns the only build tree: it puts your program on main, formats, runs clippy (-D warnings) and all tests, lands it, and answers `landed` or only what is wrong.

Every response you make re-reads everything before it, so make few: read everything you expect to need in one response with parallel calls (whole files are fine), then send every edit, tests included, in one call (Bash timeout 600000 ms):

```sh
fw try <<'PROGRAM'
@@ crates/x/src/y.rs
<<<<
old text, exact and unique in the file
====
new text
>>>>
<<<<
more edits to the same file, applied in order
====
...
>>>>
@@ crates/x/src/new.rs new
whole text of a new file
PROGRAM
```

Each old text is a short anchor copied from the code: one to a few whole lines, unique in its file. If the answer is not `landed`, the edits that fit are kept: send only the correction the same way.

- Try a command on main plus your program without landing: `fw run "<command>"` (add ` - <<'PROGRAM'` to send more edits with it).
- Stuck, or need a decision: `fw need help "<question>"`; it ends your turn and the answer resumes you.
- Add or extend a test for each task. Do not install anything and do not message anyone.
- A task is done when, after your work lands, its own verify passes on main and runs a test your work added or changed. `fw try` answers which tasks are still open and why; your session ends when every task is done.
"#;

impl TreeBrief {
    /// Where a session's brief lives, relative to the checkout.
    #[must_use]
    pub fn path(name: &str) -> String {
        format!(".fw/briefs/{name}.md")
    }

    /// Where a resumed session's notes live, relative to the checkout.
    #[must_use]
    pub fn resume_path(name: &str) -> String {
        format!(".fw/resume/{name}.md")
    }

    /// The crew's first prompt: one short line that points to its brief.
    #[must_use]
    pub fn first_prompt(name: &str) -> String {
        format!("Read {} and do it.", Self::path(name))
    }

    /// A resumed crew's prompt: one short line that points to its notes.
    #[must_use]
    pub fn resume_prompt(name: &str) -> String {
        format!("Read {} and continue.", Self::resume_path(name))
    }

    #[must_use]
    pub fn render(&self) -> String {
        let mut out = match self.tasks.as_slice() {
            [one] => format!("# Task `{}`\n", one.id),
            _ => format!(
                "# Session `{}`: {} tasks\n\nDo them in order. Send one program for all, or one per task as each is ready.\n",
                self.name,
                self.tasks.len()
            ),
        };
        for t in &self.tasks {
            let _ = write!(out, "\n## Task `{}`\n\n{}\n", t.id, t.goal.trim());
            list(&mut out, "Acceptance", &t.acceptance);
            let claim: Vec<String> = t.claim.iter().map(|g| format!("`{g}`")).collect();
            list(&mut out, "Files you may change", &claim);
            if !t.verify.is_empty() {
                let _ = write!(
                    out,
                    "\nDone when this passes on main and runs a test you added or changed: `{}`\n",
                    t.verify
                );
            }
        }
        section_list(&mut out, "Lessons from earlier tasks", &self.lessons);
        let _ = write!(out, "\n## How you work\n\n{TREE_WORK}");
        out
    }

    /// Write the brief into the checkout at `reader` and return its path.
    pub fn write(&self, reader: &Path) -> io::Result<PathBuf> {
        let path = reader.join(Self::path(&self.name));
        std::fs::create_dir_all(path.parent().expect("brief path has a parent"))?;
        std::fs::write(&path, self.render())?;
        Ok(path)
    }
}

/// A labelled list inside a task's section.
fn list(out: &mut String, label: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    let _ = write!(out, "\n{label}:\n\n");
    for item in items {
        let _ = writeln!(out, "- {}", item.trim());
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

    fn tree_task(id: &str) -> TreeTask {
        TreeTask {
            id: id.into(),
            goal: format!("Add the {id} module."),
            acceptance: vec![format!("{id} replays")],
            claim: vec![format!("crates/fw/src/{id}/**")],
            verify: format!("cargo test {id}"),
        }
    }

    #[test]
    fn tree_brief_sends_programs_and_has_its_own_file() {
        let brief = TreeBrief {
            name: "store".into(),
            tasks: vec![tree_task("store")],
            lessons: vec![],
        };
        let text = brief.render();
        for part in [
            "# Task `store`",
            "- store replays",
            "- `crates/fw/src/store/**`",
            "fw try <<'PROGRAM'",
            "fw run \"<command>\"",
            "fw need help",
            "file-editing tools are off",
            "Done when this passes on main and runs a test you added or changed: `cargo test store`",
            "your session ends when every task is done",
        ] {
            assert!(text.contains(part), "missing {part:?} in\n{text}");
        }
        assert!(!text.contains("## Lessons") && !text.contains("fw done"));
        let reader = tempfile::tempdir().unwrap();
        let path = brief.write(reader.path()).unwrap();
        assert_eq!(path, reader.path().join(".fw/briefs/store.md"));
        for prompt in [
            TreeBrief::first_prompt("store"),
            TreeBrief::resume_prompt("store"),
        ] {
            assert!(prompt.is_ascii() && !prompt.contains('\n'), "{prompt}");
        }
        assert_eq!(
            TreeBrief::first_prompt("store"),
            "Read .fw/briefs/store.md and do it."
        );
    }

    #[test]
    fn a_session_brief_lists_its_tasks_in_order() {
        let text = TreeBrief {
            name: "store+log".into(),
            tasks: vec![tree_task("store"), tree_task("log")],
            lessons: vec!["keep it small".into()],
        }
        .render();
        let at = |part: &str| {
            text.find(part)
                .unwrap_or_else(|| panic!("{part:?} in\n{text}"))
        };
        assert!(at("# Session `store+log`: 2 tasks") < at("## Task `store`"));
        assert!(at("## Task `store`") < at("## Task `log`"));
        assert!(at("- `crates/fw/src/log/**`") < at("## Lessons"));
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
