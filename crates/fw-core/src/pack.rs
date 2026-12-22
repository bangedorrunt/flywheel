//! The packer: ready tasks into crew sessions. One session takes tasks up to
//! about [`SESSION_LINES`] changed lines, tasks that share files first, so
//! small work gets one crew and more crews start only when the work is big.
//! A task whose unfinished `after` tasks all sit in one session follows them
//! there when it fits, and the crew does them in order. Weave's `gives` and
//! `needs` are ignored: the one tree has no contracts.

use crate::weave::TaskSpec;
use std::cmp::Reverse;
use std::collections::BTreeSet;

/// Changed lines one session takes: about 2.5 minutes of writing.
pub const SESSION_LINES: u32 = 450;
/// A task's size when the plan gives none.
pub const TASK_LINES: u32 = 150;

/// One crew session: its tasks in the order to do them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pack {
    pub tasks: Vec<String>,
    pub lines: u32,
    files: BTreeSet<String>,
}

#[must_use]
pub fn size(t: &TaskSpec) -> u32 {
    t.size.unwrap_or(TASK_LINES)
}

fn files(t: &TaskSpec) -> BTreeSet<String> {
    if t.paths.is_empty() {
        t.touches.iter().cloned().collect()
    } else {
        t.paths.clone()
    }
}

impl Pack {
    fn add(&mut self, t: &TaskSpec) {
        self.tasks.push(t.id.clone());
        self.lines += size(t);
        self.files.extend(files(t));
    }

    fn has(&self, id: &str) -> bool {
        self.tasks.iter().any(|t| t == id)
    }
}

/// Pack the tasks of `plan` that are not `done` and can start into as few
/// sessions as `limit` lines allow. A task bigger than `limit` gets one alone.
#[must_use]
pub fn pack(plan: &[TaskSpec], done: &BTreeSet<String>, limit: u32) -> Vec<Pack> {
    let todo: Vec<&TaskSpec> = plan.iter().filter(|t| !done.contains(&t.id)).collect();
    let mut ready: Vec<&TaskSpec> = todo
        .iter()
        .copied()
        .filter(|t| t.after.iter().all(|a| done.contains(a)))
        .collect();
    ready.sort_by_key(|t| Reverse(size(t)));
    let mut packs: Vec<Pack> = Vec::new();
    for t in ready {
        let own = files(t);
        let best = packs
            .iter_mut()
            .filter(|p| p.lines + size(t) <= limit)
            .max_by_key(|p| (p.files.intersection(&own).count(), p.lines));
        match best {
            Some(p) => p.add(t),
            None => {
                let mut p = Pack::default();
                p.add(t);
                packs.push(p);
            }
        }
    }
    loop {
        let follower = todo.iter().find_map(|t| {
            if packs.iter().any(|p| p.has(&t.id)) {
                return None;
            }
            let pre: Vec<&String> = t.after.iter().filter(|a| !done.contains(*a)).collect();
            let at = packs.iter().position(|p| pre.iter().all(|a| p.has(a)))?;
            (!pre.is_empty() && packs[at].lines + size(t) <= limit).then_some((at, *t))
        });
        let Some((at, t)) = follower else { break };
        packs[at].add(t);
    }
    packs
}
