//! The proposal's seven rules ("What always holds") as functions of one step
//! of the committer: the state before, the record, the state after and the
//! effects. [`check`] runs them all; the property tests call it after every
//! step and judge the world's side (main, the gate) themselves.

use super::{Answer, At, Crew, Effect, Event, Gate, Id, Record, Stage, State};

/// 1. Main is only ever a tree that passed the whole gate: main moves only
///    on a green gate (or a red whose tests all passed alone) of the open
///    group, and only from the group main was at.
#[must_use]
pub fn main_moves_on_green(before: &State, r: &Record, fx: &[Effect]) -> bool {
    fx.iter().all(|e| match e {
        Effect::Advance { group, from, .. } => {
            let green = match (&before.stage, &r.event) {
                (
                    Stage::Gating,
                    Event::Gated {
                        gate: Gate::Green, ..
                    },
                ) => true,
                (Stage::Rerunning { .. }, Event::Rerun { pass, .. }) => *pass,
                _ => false,
            };
            green && before.open.as_ref().map(|o| o.0) == Some(*group) && *from == before.main
        }
        _ => true,
    })
}

/// 2. A crew's work lands once, however often a call is repeated or the
///    conductor restarts: a landed program stays landed, a crew lands a
///    second program only after its check reopened it, and a landed crew is
///    never started again.
#[must_use]
pub fn lands_once(before: &State, r: &Record, after: &State, fx: &[Effect]) -> bool {
    let reopened = |c: Crew| matches!(r.event, Event::Reopen { crew, .. } if crew == c);
    before
        .answers
        .iter()
        .all(|(id, a)| *a != Answer::Landed || after.answers.get(id) == Some(a))
        && changed_to(before, after, |a| *a == Answer::Landed)
            .iter()
            .all(|id| before.at(id.crew) != Some(At::Landed))
        && before.crews.keys().all(|c| {
            before.at(*c) != Some(At::Landed) || after.at(*c) == Some(At::Landed) || reopened(*c)
        })
        && fx.iter().all(
            |e| !matches!(e, Effect::Launch { crew, .. } if after.at(*crew) == Some(At::Landed)),
        )
}

/// 3. A crew hears "landed" only if its work is on main: programs land only
///    when main's head names the open group, and then exactly its members.
#[must_use]
pub fn landed_means_on_main(before: &State, r: &Record, after: &State) -> bool {
    let new = changed_to(before, after, |a| *a == Answer::Landed);
    new.is_empty()
        || match (&r.event, &before.open) {
            (Event::Head { group: Some(g), .. }, Some((n, members))) => {
                let mut members = members.clone();
                members.sort_unstable();
                g == n && new == members
            }
            _ => false,
        }
}

/// 4. A program goes back only if it is wrong as the only change on main: it
///    did not fit main by itself, or it was red as the group's one member.
#[must_use]
pub fn back_only_alone(before: &State, r: &Record, after: &State) -> bool {
    changed_to(before, after, |a| matches!(a, Answer::Back(_)))
        .iter()
        .all(|id| {
            let why = &after.answers[id];
            let alone_red = before.open.as_ref().is_some_and(|(_, m)| m == &[*id]);
            match (&r.event, &before.stage) {
                (Event::Composed { alone, .. }, Stage::Composing { members, .. }) => {
                    members.contains(id)
                        && alone
                            .iter()
                            .any(|m| m.id == *id && Answer::Back(m.why.clone()) == *why)
                }
                (
                    Event::Gated {
                        gate: Gate::Red { why: w, tests },
                        ..
                    },
                    Stage::Gating,
                ) => alone_red && tests.is_empty() && Answer::Back(w.clone()) == *why,
                (Event::Rerun { pass: false, .. }, Stage::Rerunning { why: w }) => {
                    alone_red && Answer::Back(w.clone()) == *why
                }
                _ => false,
            }
        })
}

/// 5. A replaced session can send nothing, and what it had waiting is
///    withdrawn: every program waiting or on the tree is from its crew's
///    current session, and a send from an older one changes nothing.
#[must_use]
pub fn replaced_sends_nothing(r: &Record, after: &State, before: &State) -> bool {
    let current = |id: &Id| after.epoch(id.crew) == id.epoch;
    let old_send = matches!(&r.event, Event::Send { id, .. } if before.epoch(id.crew) != id.epoch);
    after.queue.iter().all(current)
        && after.open.iter().flat_map(|o| &o.1).all(current)
        && (!old_send || (after.queue == before.queue && after.answers == before.answers))
}

/// 6. Every program sent gets an answer: one that waits is queued or on the
///    tree, and every answer that changes is told to its crew.
#[must_use]
pub fn every_program_answered(before: &State, after: &State, fx: &[Effect]) -> bool {
    let open = |id: &Id| after.open.as_ref().is_some_and(|(_, m)| m.contains(id));
    after
        .answers
        .iter()
        .all(|(id, a)| *a != Answer::Waiting || after.queue.contains(id) || open(id))
        && after.answers.iter().all(|(id, a)| {
            before.answers.get(id) == Some(a)
                || fx.contains(&Effect::Tell {
                    id: *id,
                    answer: a.clone(),
                })
        })
}

/// 7. Two conductors cannot both write: a record from an older process, or
///    an `Opened` that is not newer, changes nothing and is refused.
#[must_use]
pub fn older_refused(before: &State, r: &Record, after: &State, fx: &[Effect]) -> bool {
    let older = match r.event {
        Event::Opened => r.by <= before.process,
        _ => r.by < before.process,
    };
    !older || (after == before && fx == [Effect::Fenced])
}

/// Every rule, by name. `before` must be the state the run had just before
/// `r` (the fold of every earlier record).
pub fn check(before: &State, r: &Record, after: &State, fx: &[Effect]) -> Result<(), String> {
    let rules = [
        ("main_moves_on_green", main_moves_on_green(before, r, fx)),
        ("lands_once", lands_once(before, r, after, fx)),
        (
            "landed_means_on_main",
            landed_means_on_main(before, r, after),
        ),
        ("back_only_alone", back_only_alone(before, r, after)),
        (
            "replaced_sends_nothing",
            replaced_sends_nothing(r, after, before),
        ),
        (
            "every_program_answered",
            every_program_answered(before, after, fx),
        ),
        ("older_refused", older_refused(before, r, after, fx)),
    ];
    match rules.iter().find(|(_, ok)| !ok) {
        Some((rule, _)) => Err(format!("{rule} broken by {r:?}")),
        None => Ok(()),
    }
}

/// Every program has a final answer (the end of a quiet run).
#[must_use]
pub fn all_answered(s: &State) -> bool {
    s.waiting() == 0 && s.queue.is_empty() && s.open.is_none()
}

fn changed_to(before: &State, after: &State, p: impl Fn(&Answer) -> bool) -> Vec<Id> {
    after
        .answers
        .iter()
        .filter(|(id, a)| p(a) && before.answers.get(id) != Some(*a))
        .map(|(id, _)| *id)
        .collect()
}
