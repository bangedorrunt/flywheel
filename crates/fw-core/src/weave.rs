//! Weave: the plan language. A plan is a set of tasks; a task may *give*
//! contracts (frozen interfaces with a contract test), *need* contracts given
//! by others, build *after* other tasks' merged code, and claims paths. The
//! checker refuses a plan that could deadlock or leave a need with nobody to
//! answer it; the conductor runs accepted plans.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

/// Attempts a task gets when the plan names no `budget`.
pub const DEFAULT_BUDGET: u8 = 3;

/// When a reviewer from another model family reads the diff before merge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Review {
    /// Only while the builder is below the top of the ladder (a cheap model).
    #[default]
    Risky,
    Always,
    Never,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    /// The task id from the plan (`task <id>`).
    pub id: String,
    /// The `stage` the task was written under (recorded; ordering comes from
    /// `after` and `needs`).
    pub stage: u32,
    pub gives: Vec<String>,
    pub needs: Vec<String>,
    pub after: Vec<String>,
    /// Path globs as written in the plan.
    pub touches: Vec<String>,
    /// The claim: `touches` expanded by the runtime against tracked files
    /// (repo-relative). The conductor compares these sets, never globs.
    pub paths: BTreeSet<String>,
    pub verify: Option<String>,
    pub review: Review,
    pub budget: u8,
    /// Lines the task will change, as the plan guesses (`size <n>`); the
    /// packer fills sessions with it.
    pub size: Option<u32>,
    /// Name of the schema `fw done --json` must match.
    pub returns: Option<String>,
}

/// A `roles` line: `build pi flash > pi glm > claude sonnet` has three rungs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    pub name: String,
    pub rungs: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub name: Option<String>,
    pub default_verify: Option<String>,
    pub roles: Vec<Role>,
    pub tasks: Vec<TaskSpec>,
}

impl Plan {
    /// Highest model tier: the `build` ladder's last rung (2 with no ladder).
    #[must_use]
    pub fn top_tier(&self) -> u8 {
        self.roles
            .iter()
            .find(|r| r.name == "build")
            .map_or(2, |r| {
                u8::try_from(r.rungs.len().saturating_sub(1)).unwrap_or(u8::MAX)
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanError {
    DuplicateTask(String),
    UnknownTask {
        task: String,
        after: String,
    },
    /// A need with no task that gives it.
    NoOwner {
        task: String,
        contract: String,
    },
    /// Two tasks give one contract: two owners for one decision.
    TwoOwners(String),
    /// The wait-for graph (chains plus need -> owner) has a cycle through or
    /// into these tasks: they could wait on each other forever.
    Cycle(Vec<String>),
    NoBudget(String),
    /// A task with no verify command could only pass on the worker's word.
    NoVerify(String),
    NoTouches(String),
    /// An amendment to a task that merged, finished or blocked.
    Closed(String),
    /// An amendment that leaves no attempt: the budget must exceed those spent.
    BudgetSpent {
        task: String,
        attempts: u8,
    },
    /// An amendment whose claim overlaps another active task's claim.
    Overlap {
        task: String,
        with: String,
    },
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateTask(t) => write!(f, "task `{t}` is defined twice"),
            Self::UnknownTask { task, after } => {
                write!(f, "task `{task}` comes after unknown task `{after}`")
            }
            Self::NoOwner { task, contract } => {
                write!(f, "task `{task}` needs `{contract}`, which no task gives")
            }
            Self::TwoOwners(c) => write!(f, "contract `{c}` is given by two tasks"),
            Self::Cycle(ts) => write!(f, "tasks wait on each other: {}", ts.join(", ")),
            Self::NoBudget(t) => write!(f, "task `{t}` has a zero budget"),
            Self::NoVerify(t) => write!(f, "task `{t}` has no verify command"),
            Self::NoTouches(t) => write!(f, "task `{t}` claims no paths (touches)"),
            Self::Closed(t) => write!(f, "task `{t}` already merged or ended; add a new task"),
            Self::BudgetSpent { task, attempts } => write!(
                f,
                "task `{task}` has spent {attempts} attempts; its budget must be more"
            ),
            Self::Overlap { task, with } => write!(
                f,
                "task `{task}` would claim paths active task `{with}` holds"
            ),
        }
    }
}

/// The checker: accepts exactly the plans where every task has a verify
/// command, a budget and path claims, every need has one owner, and the
/// wait-for graph is acyclic. Such plans cannot deadlock (property-tested).
pub fn check(plan: &Plan) -> Result<(), PlanError> {
    let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, t) in plan.tasks.iter().enumerate() {
        if ids.insert(&t.id, i).is_some() {
            return Err(PlanError::DuplicateTask(t.id.clone()));
        }
        if t.budget == 0 {
            return Err(PlanError::NoBudget(t.id.clone()));
        }
        if t.verify.as_deref().is_none_or(|v| v.trim().is_empty()) {
            return Err(PlanError::NoVerify(t.id.clone()));
        }
        if t.touches.is_empty() {
            return Err(PlanError::NoTouches(t.id.clone()));
        }
    }
    let mut owner: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, t) in plan.tasks.iter().enumerate() {
        for c in &t.gives {
            if owner.insert(c, i).is_some_and(|o| o != i) {
                return Err(PlanError::TwoOwners(c.clone()));
            }
        }
    }
    let mut edges: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); plan.tasks.len()];
    for (i, t) in plan.tasks.iter().enumerate() {
        for a in &t.after {
            let Some(&j) = ids.get(a.as_str()) else {
                return Err(PlanError::UnknownTask {
                    task: t.id.clone(),
                    after: a.clone(),
                });
            };
            edges[i].insert(j);
        }
        for c in &t.needs {
            match owner.get(c.as_str()) {
                None => {
                    return Err(PlanError::NoOwner {
                        task: t.id.clone(),
                        contract: c.clone(),
                    });
                }
                Some(&o) if o != i => {
                    edges[i].insert(o);
                }
                Some(_) => {}
            }
        }
    }
    // Kahn's algorithm; what is left forms or feeds a cycle.
    let mut indeg: Vec<usize> = edges.iter().map(BTreeSet::len).collect();
    let mut ready: VecDeque<usize> = (0..indeg.len()).filter(|i| indeg[*i] == 0).collect();
    while let Some(n) = ready.pop_front() {
        for (k, e) in edges.iter().enumerate() {
            if e.contains(&n) {
                indeg[k] -= 1;
                if indeg[k] == 0 {
                    ready.push_back(k);
                }
            }
        }
    }
    let stuck: Vec<String> = (0..indeg.len())
        .filter(|i| indeg[*i] > 0)
        .map(|i| plan.tasks[i].id.clone())
        .collect();
    if stuck.is_empty() {
        Ok(())
    } else {
        Err(PlanError::Cycle(stuck))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub msg: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.msg)
    }
}

const TASK_WORDS: [&str; 9] = [
    "gives", "needs", "after", "touches", "verify", "review", "budget", "size", "returns",
];

#[derive(PartialEq, Eq)]
enum Block {
    Top,
    Roles,
    Task,
    Skip,
}

/// Parse a Weave plan:
///
/// ```text
/// plan <name>
/// default verify "<cmd>"
/// roles
///   <role> <harness> <model> [> <harness> <model>]..
/// stage <n>
///   task <id> [gives <c>..] [needs <c>..] [after <task>..] touches <glob>..
///             [verify "<cmd>"] [review always|never] [budget <n>] [size <lines>]
///             [returns <schema>]
/// on <fact> <action>      (read past: phase 4)
/// ```
///
/// A task's fields may continue on indented lines; `#` starts a comment.
/// `paths` is left empty for the runtime to fill from `touches`.
pub fn parse(src: &str) -> Result<Plan, ParseError> {
    let mut plan = Plan::default();
    let mut rows: Vec<(usize, u32, String)> = Vec::new();
    let mut block = Block::Top;
    let mut stage = 0;
    for (n, raw) in src.lines().enumerate() {
        let ln = n + 1;
        let line = raw.split('#').next().unwrap_or("");
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let indented = line.starts_with(char::is_whitespace);
        let first = t.split_whitespace().next().unwrap_or("");
        let err = |msg: String| ParseError { line: ln, msg };
        match first {
            "task" => {
                rows.push((ln, stage, t.to_string()));
                block = Block::Task;
            }
            _ if indented && block == Block::Task && TASK_WORDS.contains(&first) => {
                let row = &mut rows.last_mut().expect("in a task").2;
                row.push(' ');
                row.push_str(t);
            }
            _ if indented && block == Block::Roles => {
                let rest = t[first.len()..].trim();
                let rungs = rest
                    .split('>')
                    .map(|r| r.split_whitespace().collect::<Vec<_>>().join(" "))
                    .collect();
                plan.roles.push(Role {
                    name: first.to_string(),
                    rungs,
                });
            }
            _ if indented && block == Block::Skip => {}
            _ if indented => return Err(err(format!("unexpected indented line `{t}`"))),
            "plan" => {
                plan.name = Some(t["plan".len()..].trim().to_string());
                block = Block::Top;
            }
            "default" => {
                let rest = t["default".len()..].trim();
                let cmd = rest
                    .strip_prefix("verify")
                    .ok_or_else(|| err("expected `default verify \"<cmd>\"`".into()))?;
                plan.default_verify = Some(cmd.trim().trim_matches('"').to_string());
                block = Block::Top;
            }
            "roles" => block = Block::Roles,
            "stage" => {
                stage = t["stage".len()..]
                    .trim()
                    .parse()
                    .map_err(|_| err("stage needs a number".into()))?;
                block = Block::Top;
            }
            "on" => block = Block::Skip,
            _ => {
                return Err(err(format!(
                    "expected plan, default, roles, stage, task or on, found `{first}`"
                )));
            }
        }
    }
    for (ln, stage, row) in rows {
        plan.tasks
            .push(task_row(ln, stage, &row, plan.default_verify.as_ref())?);
    }
    Ok(plan)
}

fn task_row(
    ln: usize,
    stage: u32,
    row: &str,
    default_verify: Option<&String>,
) -> Result<TaskSpec, ParseError> {
    let err = |msg: String| ParseError { line: ln, msg };
    let words = tokens(row);
    let id = words
        .get(1)
        .filter(|w| !TASK_WORDS.contains(&w.as_str()))
        .ok_or_else(|| err("task needs an id".into()))?;
    let mut t = TaskSpec {
        id: id.clone(),
        stage,
        verify: default_verify.cloned(),
        budget: DEFAULT_BUDGET,
        ..TaskSpec::default()
    };
    let mut field = "";
    for w in &words[2..] {
        if TASK_WORDS.contains(&w.as_str()) {
            field = w;
            continue;
        }
        match field {
            "gives" => t.gives.push(w.clone()),
            "needs" => t.needs.push(w.clone()),
            "after" => t.after.push(w.clone()),
            "touches" => t.touches.push(w.clone()),
            "verify" => t.verify = Some(w.clone()),
            "budget" => t.budget = w.parse().map_err(|_| err(format!("bad budget `{w}`")))?,
            "size" => t.size = Some(w.parse().map_err(|_| err(format!("bad size `{w}`")))?),
            "returns" => t.returns = Some(w.clone()),
            "review" => {
                t.review = match w.as_str() {
                    "always" => Review::Always,
                    "never" => Review::Never,
                    _ => return Err(err("review is always or never".into())),
                };
            }
            _ => return Err(err(format!("unexpected `{w}`"))),
        }
        if matches!(field, "verify" | "budget" | "size" | "returns" | "review") {
            field = "";
        }
    }
    Ok(t)
}

/// Split on whitespace, keeping a "double quoted" run as one token.
fn tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for ch in line.chars() {
        match ch {
            '"' => {
                if quoted {
                    out.push(std::mem::take(&mut cur));
                }
                quoted = !quoted;
            }
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}
