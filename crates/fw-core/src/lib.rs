//! The `fw` conductor's pure core. No IO, no async, no clock, no randomness:
//! the runtime (`fw`) parses a plan, feeds events to [`step`] and performs the
//! effects it returns; their results come back as events. Replaying the event
//! log through `step` rebuilds the state after a restart.
//!
//! # Public API
//!
//! - [`weave::parse`]`(&str) -> Result<Plan, ParseError>`: read a Weave plan
//!   (`plan`, `default verify`, `roles`, `stage`, `task <id> [gives c..]
//!   [needs c..] [after t..] touches <globs> [verify "<cmd>"]
//!   [review always|never] [budget n] [returns <schema>]`; `on` rules are read
//!   past). The runtime fills each [`TaskSpec::paths`] from its `touches`
//!   globs against tracked files.
//! - [`weave::check`]`(&Plan) -> Result<(), PlanError>`: refuse a plan with a
//!   need that has no owner or two, a cycle in the chains + needs wait-for
//!   graph, or a task with no verify, budget or touches.
//! - [`Plan`], [`TaskSpec`], [`Role`], [`Review`]: the plan as data;
//!   [`Plan::top_tier`] is the build ladder's last rung.
//! - [`State::new`]`(slots, spare, top_tier)`: an empty run with `slots`
//!   process slots and `slots + spare` worktrees. Tasks arrive with
//!   [`Event::PlanAdded`] (the first stage and any later addition; the whole
//!   plan is re-checked and a refused addition changes nothing).
//! - [`step`]`(State, &Event) -> (State, Vec<Effect>)`: the reducer. Task ids
//!   are strings in the plan, interned to `u32` ([`State::task_id`],
//!   [`State::contract_id`]); heads and `fw/next` generations are opaque `u32`
//!   handles the runtime maps to shas; message ids are the runtime's.
//! - [`Event`]: what happened (process exits, turn ends with typed returns,
//!   caps, gate / review / batch results, rebase conflicts, pause, resume,
//!   restart, sends, needs, freezes, reopens, ticks, tree mode's landings,
//!   plan additions and amendments, checked first by
//!   [`State::amend_refused`]).
//! - [`Effect`]: what to do (launch with messages and a model tier, deliver at
//!   a turn boundary, interrupt, bounce, run gate / review / batch, end a
//!   process, fast-forward `fw/next`, advance main, reset `fw/next`,
//!   reprofile, escalate, notify the captain, you or a task).
//! - [`invariants`]: every rule as a `pub fn` named after its Spock property,
//!   and a [`invariants::Ledger`] that watches a run (the world's view of
//!   effects) and checks them all after each step.
//! - [`trace`]: export a run as JSONL in `spec/conductor`'s trace format.
//! - [`tree`]: phase 4's one tree. [`tree::step`]`(tree::State, &tree::Record)`
//!   is the committer as a fold of fw's event log (compose, gate, rerun alone,
//!   blame, advance, probe; a tree the machine broke waits for a retry; a
//!   landed crew whose tasks are still open is reopened), [`tree::rules`] its
//!   seven rules, [`tree::trace`] its export to `spec/onetree/one_tree.spock`.
//! - [`pack::pack`]`(&[TaskSpec], &done, limit) -> Vec<Pack>`: ready tasks into
//!   crew sessions of up to [`pack::SESSION_LINES`] lines (Weave `size`).

pub mod conductor;
pub mod invariants;
pub mod pack;
pub mod trace;
pub mod tree;
pub mod weave;

pub use conductor::{
    Amendment, ContractId, Effect, Event, Head, Merge, MsgId, Need, NeedId, NeedKind, Notice,
    Party, Phase, State, Task, TaskId, Why, step,
};
pub use weave::{ParseError, Plan, PlanError, Review, Role, TaskSpec, check, parse};
