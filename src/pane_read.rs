//! The pane read port (bd-0uzrq.3): one way to look at what a pane is showing.
//!
//! The wake path needs the input line before it types. The read lives behind
//! this trait so the guard is testable with a fake and so hc and rex answer the
//! same question — the same shape as `pane_write::PaneTyper` on the write side.

use crate::pane_screen::{InputLine, input_line_for_unknown_harness, input_line_for_with};

/// Read a pane's current screen tail.
pub trait PaneReader {
    fn tail(&self, pane_id: &str, lines: u32) -> Result<String, String>;
}

/// The production reader: whichever multiplexer the fleet is on.
pub struct PlaneReader<'a>(pub &'a dyn crate::backend::MultiplexerBackend);

impl PaneReader for PlaneReader<'_> {
    fn tail(&self, pane_id: &str, lines: u32) -> Result<String, String> {
        let value = self
            .0
            .agent_read(pane_id, "text", lines)
            .map_err(|e| format!("pane read {pane_id}: {e}"))?;
        value
            .get("text")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("pane read {pane_id}: no text in the reply"))
    }
}

/// hc answers with its own client call (its `Client` is not a `Backend`).
pub struct HcReader<'a>(pub &'a crate::hc::Client);

impl PaneReader for HcReader<'_> {
    fn tail(&self, pane_id: &str, lines: u32) -> Result<String, String> {
        self.0
            .agent_read(pane_id, "text", Some(lines))
            .map_err(|e| format!("pane read {pane_id}: {e}"))
    }
}

/// What the wake path may do with this pane, right now.
///
/// A pane we cannot read is a DEFER, not a type: the box may be holding the
/// operator's half-typed line, and an unreadable pane is exactly the case where
/// guessing corrupts their input.
pub fn gate(
    reader: &dyn PaneReader,
    harness: &str,
    pane_id: &str,
    project: &str,
    last_typed: Option<&str>,
) -> Result<InputLine, String> {
    let tail = reader.tail(pane_id, 0)?;
    let ours = own_text(project, pane_id, harness);
    let line = if harness.trim().is_empty() {
        input_line_for_unknown_harness(&tail, last_typed, &ours)
    } else {
        input_line_for_with(harness, &tail, last_typed, &ours)
    };
    Ok(line)
}

/// The peer-aware spawn prime, rendered at spawn into a fresh seat's box.
/// Its scrolled tail is flywheel's own text, not the operator's.
const PEER_PRIME_TEMPLATE: &str = include_str!("../integrations/peer-aware.md.tpl");

/// The lines flywheel itself types into a seat's pane: the boot prime, the
/// launch pointer, and the seat's identity prime. A box holding one of them is
/// flywheel's own pending text, never the operator's.
fn own_text(project: &str, pane_id: &str, harness: &str) -> Vec<String> {
    let mut ours = vec![
        "Boot ready check: reply exactly READY".to_string(),
        crate::pane_write::launch_bootstrap(crate::pane_write::Harness::from_kind(harness))
            .to_string(),
    ];
    let entry = crate::state::load_spawn_registry(project)
        .into_iter()
        .find(|e| e.pane_id == pane_id);
    if let Some(entry) = entry
        && let Some(pin) = entry.mail_identity.as_deref()
    {
        ours.push(format!(
            "MODE crew. You are {}; your mail pin is {pin} (project {project}).",
            entry.name
        ));
        ours.push(crate::doorbell::identity_prime(&entry.name, pin, project));
        ours.push(crate::peer_prompt_template(
            PEER_PRIME_TEMPLATE,
            &entry.name,
            pin,
            project,
        ));
    }
    ours
}

/// The harness a registered pane runs, or empty (unknown) when the pane has no
/// registry row.
pub fn harness_of(project: &str, pane_id: &str) -> String {
    crate::state::load_spawn_registry(project)
        .into_iter()
        .find(|e| e.pane_id == pane_id)
        .and_then(|e| e.harness)
        .unwrap_or_default()
}

/// The pin a pane serves, for the deferral message.
fn who(project: &str, pane_id: &str) -> String {
    crate::state::load_spawn_registry(project)
        .into_iter()
        .find(|e| e.pane_id == pane_id)
        .and_then(|e| e.mail_identity)
        .unwrap_or_else(|| pane_id.to_string())
}

/// The one refusal every door that types into a shared pane asks for
/// (bd-0uzrq.3). `Err` is the typed deferral the caller returns: the text is
/// NOT written, and mail stays queued for the next idle edge.
///
/// Urgency is deliberately absent: `--urgent` does not override the operator's
/// half-typed line.
pub fn defer_if_operator_typing(
    reader: &dyn PaneReader,
    harness: &str,
    pane_id: &str,
    project: &str,
) -> Result<(), String> {
    let pin = who(project, pane_id);
    let input = match gate(reader, harness, pane_id, project, None) {
        Ok(input) => input,
        // A door the operator asked for by hand keeps working on a plane that
        // cannot read panes: the status gate still refuses a busy pane, and the
        // send itself fails loud if the target is wrong. Background doors use
        // the strict form below.
        Err(_) => return Ok(()),
    };
    if crate::pane_screen::may_inject(input) {
        return Ok(());
    }
    if crate::pane_screen::wake_queued(input) {
        return Err(format!(
            "deferred: a wake line is already queued for {pin}; nothing was typed, and the mail stays queued"
        ));
    }
    Err(format!(
        "deferred: operator is typing in {pin}; nothing was typed, and the mail stays queued for the next idle edge"
    ))
}

/// The background form (doorbell ring, mail wake): these will be retried, so a
/// pane we cannot read is a deferral — the box may be holding operator text and
/// guessing costs them their line.
pub fn defer_if_operator_typing_strict(
    reader: &dyn PaneReader,
    harness: &str,
    pane_id: &str,
    project: &str,
) -> Result<(), String> {
    let pin = who(project, pane_id);
    let input = gate(reader, harness, pane_id, project, None).map_err(|e| {
        format!(
            "deferred: cannot read {pin}'s pane ({e}); nothing was typed, and the mail stays queued"
        )
    })?;
    if crate::pane_screen::may_inject(input) {
        return Ok(());
    }
    if crate::pane_screen::wake_queued(input) {
        return Err(format!(
            "deferred: a wake line is already queued for {pin}; nothing was typed, and the mail stays queued"
        ));
    }
    Err(format!(
        "deferred: operator is typing in {pin}; nothing was typed, and the mail stays queued for the next idle edge"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Result<String, String>);

    impl PaneReader for Fixed {
        fn tail(&self, _pane_id: &str, _lines: u32) -> Result<String, String> {
            self.0.clone()
        }
    }

    fn opencode_fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/pane-screens/opencode/{name}.txt",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture")
    }

    /// bd-0uzrq.3: the box holds the operator's half-typed line, so the door
    /// refuses with the pin named and writes nothing.
    #[test]
    fn a_typed_box_defers_with_the_pin_named() {
        let typed = opencode_fixture("partial-input");
        let err = defer_if_operator_typing(&Fixed(Ok(typed)), "opencode", "block:1", "read-probe")
            .expect_err("operator text must defer");
        assert!(err.starts_with("deferred: operator is typing in "), "{err}");
        assert!(err.contains("nothing was typed"), "{err}");
    }

    /// An unrecorded harness over typed text must defer, not inject.
    #[test]
    fn an_unknown_harness_defers_when_the_box_holds_operator_text() {
        let screen = opencode_fixture("partial-input");
        let err = defer_if_operator_typing(&Fixed(Ok(screen)), "", "block:probe", "e4gal-probe")
            .expect_err("an unknown harness over typed text must defer, not inject");
        assert!(err.starts_with("deferred: "), "{err}");
    }

    /// bd-8wdgn: a box holding OUR OWN queued wake line is not operator typing.
    /// It still defers, but it says so - the operator never touched the box.
    #[test]
    fn a_queued_wake_line_defers_with_its_own_message() {
        let wake = opencode_fixture("wake-line-queued");
        for err in [
            defer_if_operator_typing(
                &Fixed(Ok(wake.clone())),
                "opencode",
                "block:1",
                "read-probe",
            ),
            defer_if_operator_typing_strict(
                &Fixed(Ok(wake.clone())),
                "opencode",
                "block:1",
                "read-probe",
            ),
        ] {
            let err = err.expect_err("a queued wake line must defer");
            assert!(
                err.starts_with("deferred: a wake line is already queued for "),
                "the message names the wake line, not the operator: {err}"
            );
            assert!(
                !err.contains("operator is typing"),
                "the operator is not typing: {err}"
            );
        }
    }

    /// An empty box (or a harness whose frame we do not know) passes.
    #[test]
    fn an_empty_box_does_not_defer() {
        let idle = opencode_fixture("idle-fresh");
        defer_if_operator_typing(&Fixed(Ok(idle)), "opencode", "block:1", "read-probe")
            .expect("an empty box is promptable");
        defer_if_operator_typing(&Fixed(Ok(String::new())), "codex", "block:1", "read-probe")
            .expect("an uncaptured harness never blocks");
    }

    /// A pane we cannot read is a deferral, not a guess.
    #[test]
    fn an_unreadable_pane_defers_only_the_background_doors() {
        defer_if_operator_typing(
            &Fixed(Err("socket closed".into())),
            "opencode",
            "block:1",
            "read-probe",
        )
        .expect("a door the operator asked for keeps working on an unreadable plane");
        let err = defer_if_operator_typing_strict(
            &Fixed(Err("socket closed".into())),
            "opencode",
            "block:1",
            "read-probe",
        )
        .expect_err("a background door must defer when it cannot read");
        assert!(err.starts_with("deferred: cannot read"), "{err}");
    }

    /// Replay an opencode input box holding `text`, wrapped the way the TUI
    /// wraps a long line, above the status footer.
    fn opencode_box_of(text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let mut screen = String::new();
        for row in chars.chunks(64) {
            screen.push_str("   ┃  ");
            screen.extend(row);
            screen.push('\n');
        }
        screen.push_str("   ┃\n");
        screen.push_str("   ┃  auto Hy4 flash Free · high\n");
        screen
    }

    fn seed_seat(pane_id: &str, name: &str, pin: &str) {
        crate::state::save_spawn_registry(
            "demo",
            &[crate::state::SpawnEntry::with_mail_identity(
                pane_id, name, pin,
            )],
        )
        .expect("seed the spawn registry");
    }

    /// bd-0jaqn: the seat's own identity prime, typed by spawn but not yet
    /// submitted (the Enter was lost), is not operator typing.
    #[test]
    fn an_unsubmitted_identity_prime_is_not_operator_text() {
        let _home = crate::config::test_state_home();
        seed_seat("block:1", "flywheel-demo-oc", "TestPin");
        let prime = crate::doorbell::identity_prime("flywheel-demo-oc", "TestPin", "demo");
        for err in [
            defer_if_operator_typing(
                &Fixed(Ok(opencode_box_of(&prime))),
                "opencode",
                "block:1",
                "demo",
            ),
            defer_if_operator_typing_strict(
                &Fixed(Ok(opencode_box_of(&prime))),
                "opencode",
                "block:1",
                "demo",
            ),
        ] {
            err.expect("flywheel's own launch prime is not operator typing");
        }
    }

    /// The box scrolls a long prime: only its tail is visible.
    #[test]
    fn a_scrolled_identity_prime_tail_is_not_operator_text() {
        let _home = crate::config::test_state_home();
        seed_seat("block:1", "flywheel-demo-oc", "TestPin");
        let prime = crate::doorbell::identity_prime("flywheel-demo-oc", "TestPin", "demo");
        let tail: String = prime
            .chars()
            .skip(prime.chars().count().saturating_sub(80))
            .collect();
        defer_if_operator_typing(
            &Fixed(Ok(opencode_box_of(&tail))),
            "opencode",
            "block:1",
            "demo",
        )
        .expect("a visible window of our own prime is still ours");
    }

    /// Gate rerun on 90c4f748 (matrix S2/S18): a FRESH idle opencode seat's
    /// box read as operator typing. Reproduced by capture: default spawn
    /// (peer-aware on) types the long peer template, and the scrolled tail
    /// left in the box is not a substring of the short identity prime or
    /// its head sentence, so the guard refused the wake. The empty 2.5.1
    /// box itself (no placeholder) classifies Empty — the prime is ours.
    #[test]
    fn a_scrolled_peer_prime_tail_is_not_operator_text() {
        let _home = crate::config::test_state_home();
        seed_seat("block:1", "flywheel-demo-oc", "TestPin");
        let tpl = std::fs::read_to_string(format!(
            "{}/integrations/peer-aware.md.tpl",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("peer template");
        let prime = crate::peer_prompt_template(&tpl, "flywheel-demo-oc", "TestPin", "demo");
        let tail: String = prime
            .chars()
            .skip(prime.chars().count().saturating_sub(160))
            .collect();
        for err in [
            defer_if_operator_typing(
                &Fixed(Ok(opencode_box_of(&tail))),
                "opencode",
                "block:1",
                "demo",
            ),
            defer_if_operator_typing_strict(
                &Fixed(Ok(opencode_box_of(&tail))),
                "opencode",
                "block:1",
                "demo",
            ),
        ] {
            err.expect("the scrolled peer prime tail is flywheel's own text");
        }
    }

    /// The launch pointer and the boot prime are flywheel's text too.
    #[test]
    fn a_pending_launch_bootstrap_or_boot_prime_is_not_operator_text() {
        for text in [
            crate::pane_write::launch_bootstrap(crate::pane_write::Harness::Opencode).to_string(),
            crate::boot_prime_line(),
        ] {
            defer_if_operator_typing(
                &Fixed(Ok(opencode_box_of(&text))),
                "opencode",
                "block:9",
                "demo",
            )
            .expect("flywheel's own boot text is not operator typing");
        }
    }

    /// The widened detector must not swallow a line that only looks like ours.
    #[test]
    fn a_prime_lookalike_still_defers() {
        let err = defer_if_operator_typing(
            &Fixed(Ok(opencode_box_of(
                "MODE crew. Please wake the seat after the build finishes.",
            ))),
            "opencode",
            "block:1",
            "demo",
        )
        .expect_err("a line that only starts like ours is still operator text");
        assert!(err.contains("operator is typing"), "{err}");
    }

    /// Every door that types into a shared pane asks the same guard: the
    /// captain-sent prompt, the two send paths, and the mail wake.
    #[test]
    fn pane_screen_every_prompt_door_asks_the_input_guard() {
        for file in [
            "src/cmd/crew.rs",
            "src/cmd/send.rs",
            "src/cmd/internal.rs",
            "src/mail_wake.rs",
        ] {
            let src = std::fs::read_to_string(format!("{}/{file}", env!("CARGO_MANIFEST_DIR")))
                .unwrap_or_else(|e| panic!("{file}: {e}"));
            assert!(
                src.contains("defer_if_operator_typing"),
                "{file} types into a pane without asking the operator-typing guard"
            );
        }
    }
}
