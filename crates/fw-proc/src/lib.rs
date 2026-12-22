//! Processes and panes for the `fw` conductor: pane backends, the `fw exec`
//! supervisor, harness adapters (claude, pi, opencode, relay, stub), the turn-end hook
//! decision and the brief file. Knows nothing of the reducer.
//!
//! Nothing here types into a pane: a pane gets argv, a status read, focus and
//! close. Prompts reach a harness as one short argv line or a turn-end hook.

pub mod brief;
pub mod exec;
pub mod harness;
pub mod hook;
pub mod pane;
pub mod relay;
pub mod stub;

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_string()).collect()
}
