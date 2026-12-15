// governed-by: ADR-0041 (toron), build-plan §5 (Phase 2)
//! The hc pane sink: the ONLY code allowed to type into a pane.
//!
//! Captain decision (2026-10-11): panes never carry a payload. A pane write
//! is one of four constant shapes, [`PaneWrite`], and nothing else:
//!
//! - `WakeLine { wm, urgency, project, pin }`: the wake line for a reader.
//!   `wm` is the recipient's log head (a number), so the line names no task,
//!   brief or sender. The reader pulls the work with `toron next`.
//! - `Interrupt`: Escape, nothing typed.
//! - `Exit`: `pane.close`, nothing typed.
//! - `LaunchBootstrap { harness }`: a per-harness constant ("run
//!   `toron next`").
//!
//! [`render`] is pure: it maps a `PaneWrite` to a [`PaneOp`] built only
//! from constants and the watermark number. [`write`] is the I/O boundary,
//! run through a [`PaneTyper`] (hc in production, a recorder in tests).
//! `only_the_sink_types_into_panes` (below) fences the source tree: a new
//! `agent_prompt` / `pane_send_text` call outside this file fails the build.

/// How long a typed wake may take to become a turn before it is a typed
/// failure (bd-0uzrq.16). A turn that starts does so in well under a second
/// live; the bound only has to outlast a slow paste, never a whole turn.
pub const WAKE_LANDING_BOUND: std::time::Duration = std::time::Duration::from_secs(8);
/// Wake urgency (redesign §6A.4): urgent steers ring with the URGENT line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Urgency {
    Normal,
    Urgent,
}

/// A watermark: the recipient's inbox head offset. A number, never text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Wm(pub u64);

/// The harness a pane runs, for the launch bootstrap constant.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    Pi,
    Opencode,
    Claude,
    Codex,
    Antigravity,
    Other,
}

impl Harness {
    /// Map an hc agent kind (`pi`, `opencode`, `claude`, ...) to a harness.
    pub fn from_kind(kind: &str) -> Self {
        match kind.trim().to_ascii_lowercase().as_str() {
            "pi" => Self::Pi,
            "opencode" | "oc" => Self::Opencode,
            "claude" | "claude-code" | "cc" => Self::Claude,
            "codex" | "cx" => Self::Codex,
            "antigravity" | "agy" | "ag" => Self::Antigravity,
            _ => Self::Other,
        }
    }
}

/// Everything a pane may ever receive. Closed: there is no text variant — a
/// wake carries its reader (project + pin) as structured context and the
/// boundary renders the exact pull command from it, so a bare "toron next"
/// never reaches a pane (brief AmberGorge-1796300926658012). Sender stays out:
/// the pull door needs only project + recipient.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneWrite {
    WakeLine {
        wm: Wm,
        urgency: Urgency,
        project: String,
        pin: String,
    },
    Interrupt,
    Exit,
    LaunchBootstrap {
        harness: Harness,
    },
}

/// What the boundary does for one [`PaneWrite`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneOp {
    /// `agent.prompt` with this constant-shaped line.
    Prompt(String),
    /// `agent.send_keys`.
    Keys(&'static [&'static str]),
    /// `pane.close`.
    Close,
}

/// Render a wake line with explicit project, recipient, and sender context so
/// `toron next` and `toron mail send` carry `--project` and `--as` flags.
/// Empty project/recipient degrades to the bare canonical line (unknown
/// reader); every live caller names both.
#[must_use]
pub fn wake_line_for(
    _wm: Wm,
    urgency: Urgency,
    project: &str,
    recipient: &str,
    sender: &str,
) -> String {
    wake_line_with_preview(_wm, urgency, project, recipient, sender, "")
}

/// Render a wake line with project, recipient, sender, and sanitized preview.
#[must_use]
pub fn wake_line_with_preview(
    _wm: Wm,
    urgency: Urgency,
    project: &str,
    recipient: &str,
    sender: &str,
    preview: &str,
) -> String {
    // bd-ofa1s: plain English, no machine ids in prose. The watermark stays
    // available to the typed `Wm` carrier for dedupe (bd-tdpix).
    let class = match urgency {
        Urgency::Normal => doorbell_core::EventClass::PlanePMail,
        Urgency::Urgent => doorbell_core::EventClass::PlanePUrgent,
    };
    doorbell_core::agent_text::render(
        class,
        &doorbell_core::agent_text::WakeCtx {
            recipient,
            project,
            sender,
            preview,
            ..Default::default()
        },
    )
}

/// P2P multiplayer reactive wake dispatch line (bd-p2p-multiplayer-mesh-xf1da).
pub fn p2p_wake_line(
    verb: &str,
    sender: &str,
    path: &str,
    project: &str,
    recipient: &str,
    _wm: u64,
) -> String {
    doorbell_core::agent_text::render(
        doorbell_core::EventClass::P2p,
        &doorbell_core::agent_text::WakeCtx {
            command: verb,
            sender,
            path,
            project,
            recipient,
            ..Default::default()
        },
    )
}

/// Deliver a P2P wake line through the pane sink, honoring harness wake route.
/// `Inject` types the line as a prompt (no interrupt injected by this helper);
/// `NoDoor` is an error so callers can report an undeliverable directive.
pub fn write_p2p_wake(
    typer: &dyn PaneTyper,
    target: &str,
    line: &str,
    pin: &str,
    route: crate::harness_caps::WakeRoute,
    status: toron_plane::guard::ProgramStatus,
    input_box: toron_plane::guard::InputBox,
) -> anyhow::Result<()> {
    use crate::harness_caps::WakeRoute;
    if let Some(reason) = refusal(status, input_box) {
        anyhow::bail!("guarded pane write refused: {reason:?}");
    }
    match route {
        WakeRoute::Inject { .. } => typer.prompt(target, line),
        WakeRoute::Api { .. } => {
            crate::harness_api::dispatch(&route, line, line, pin, false, || {
                typer.prompt(target, line)
            })
            .map(|_| ())
        }
        WakeRoute::NoDoor(no_door) => anyhow::bail!(
            "wake line could not be delivered to {target}: {}",
            crate::harness_caps::no_door_line(&no_door)
        ),
    }
}

/// The per-harness launch bootstrap (redesign §8). One constant per
/// harness. It points at the launch prime, which owns the contract: it holds
/// no command template of its own.
pub fn launch_bootstrap(harness: Harness) -> &'static str {
    const POINTER: &str = "MODE crew. Read ~/.agents/skills/flywheel-crew/crew-card.md before starting. Read mail only with toron next and accept it with toron ack, using the --project and --as values from your launch prime. Act only on what toron next or the team board shows.";
    match harness {
        Harness::Pi
        | Harness::Opencode
        | Harness::Claude
        | Harness::Codex
        | Harness::Antigravity
        | Harness::Other => POINTER,
    }
}

/// Pure: the boundary op for one write.
pub fn render(w: &PaneWrite) -> PaneOp {
    match w {
        PaneWrite::WakeLine {
            wm,
            urgency,
            project,
            pin,
        } => PaneOp::Prompt(wake_line_for(*wm, *urgency, project, pin, "")),
        PaneWrite::Interrupt => PaneOp::Keys(&["Escape"]),
        PaneWrite::Exit => PaneOp::Close,
        PaneWrite::LaunchBootstrap { harness } => {
            PaneOp::Prompt(launch_bootstrap(*harness).to_string())
        }
    }
}

/// The pane boundary. Production: [`HcPanes`]. Tests: a recorder.
pub trait PaneTyper {
    fn prompt(&self, target: &str, line: &str) -> anyhow::Result<()>;
    fn keys(&self, target: &str, keys: &[&str]) -> anyhow::Result<()>;
    fn close(&self, pane_id: &str) -> anyhow::Result<()>;
}

/// hc as the pane boundary.
pub struct HcPanes<'a>(pub &'a crate::hc::Client);

impl PaneTyper for HcPanes<'_> {
    fn prompt(&self, target: &str, line: &str) -> anyhow::Result<()> {
        self.0
            .agent_prompt(target, line, None)
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("hc agent.prompt {target}: {e}"))
    }
    fn keys(&self, target: &str, keys: &[&str]) -> anyhow::Result<()> {
        self.0
            .agent_send_keys(target, keys)
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("hc agent.send_keys {target}: {e}"))
    }
    fn close(&self, pane_id: &str) -> anyhow::Result<()> {
        self.0
            .call_coded("pane.close", serde_json::json!({ "pane_id": pane_id }))
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("hc terminal.close {pane_id}: {e}"))
    }
}

/// rex as the pane boundary (feature `backend-superlogical`).
///
/// `prompt` submits (the backend appends Enter: `write` only queues bytes,
/// proven live). Selected by the spawn/observe lanes; until then fake-rex
/// tests are the only callers.
#[cfg(feature = "backend-superlogical")]
#[allow(dead_code)]
pub struct RexPanes<'a>(pub &'a dyn crate::backend::MultiplexerBackend);

#[cfg(feature = "backend-superlogical")]
impl PaneTyper for RexPanes<'_> {
    fn prompt(&self, target: &str, line: &str) -> anyhow::Result<()> {
        // Every write through this typer is automatic: the wake gate keeps
        // it out of a permission, question or sign-in dialog.
        self.0
            .wake_prompt(target, line)
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("rex block prompt {target}: {e}"))
    }
    fn keys(&self, target: &str, keys: &[&str]) -> anyhow::Result<()> {
        self.0
            .agent_send_keys(target, keys)
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("rex block send-key {target}: {e}"))
    }
    fn close(&self, pane_id: &str) -> anyhow::Result<()> {
        self.0
            .pane_close(pane_id)
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("rex block close {pane_id}: {e}"))
    }
}

/// hc as the pane boundary for a SPAWN-time write: the agent has just
/// started, so `agent.prompt` may still be gated. Falls back to
/// `pane.send_text` + settle + Enter (retried; Enter alone is retried once the
/// text has landed, the text is never re-typed). Same boot semantics as the
/// legacy prime, but reachable only with a closed [`PaneWrite`].
pub struct BootPanes<'a>(pub &'a crate::hc::Client);

impl PaneTyper for BootPanes<'_> {
    fn prompt(&self, target: &str, line: &str) -> anyhow::Result<()> {
        if self.0.agent_prompt(target, line, None).is_ok() {
            return Ok(());
        }
        let policy = crate::retry::RetryPolicy {
            max_attempts: 3,
            base: std::time::Duration::from_secs(2),
            cap: std::time::Duration::from_secs(5),
        };
        policy
            .retry_with_backoff(
                || self.0.pane_send_text(target, line),
                |_| true,
                |attempt, e| eprintln!("flywheel: warn: bootstrap send_text attempt {attempt} failed for {target}: {e:#} — retrying"),
                crate::retry::host_draw,
                std::thread::sleep,
            )
            .map_err(|e| anyhow::anyhow!("hc terminal.send_text {target}: {e}"))?;
        std::thread::sleep(std::time::Duration::from_millis(100));
        policy
            .retry_with_backoff(
                || self.0.pane_send_input(target, &["Enter"]),
                |_| true,
                |attempt, e| eprintln!("flywheel: warn: bootstrap Enter attempt {attempt} failed for {target}: {e:#} — retrying Enter only"),
                crate::retry::host_draw,
                std::thread::sleep,
            )
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("hc terminal.send_input {target}: {e}"))
    }
    fn keys(&self, target: &str, keys: &[&str]) -> anyhow::Result<()> {
        HcPanes(self.0).keys(target, keys)
    }
    fn close(&self, pane_id: &str) -> anyhow::Result<()> {
        HcPanes(self.0).close(pane_id)
    }
}

/// Spawn-time bootstrap: type the per-harness [`PaneWrite::LaunchBootstrap`]
/// constant into a fresh pane. Best-effort like the legacy prime (a failed
/// bootstrap warns, never fails the spawn); returns whether it landed.
pub fn launch_bootstrap_into(c: &crate::hc::Client, pane_id: &str, harness: Harness) -> bool {
    match write(
        &BootPanes(c),
        pane_id,
        &PaneWrite::LaunchBootstrap { harness },
    ) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("flywheel: warn: launch bootstrap into {pane_id} failed: {e:#}");
            false
        }
    }
}

/// The sink: perform one write. The only way flywheel's comms path touches
/// a pane.
pub fn write(t: &dyn PaneTyper, target: &str, w: &PaneWrite) -> anyhow::Result<()> {
    match render(w) {
        PaneOp::Prompt(line) => t.prompt(target, &line),
        PaneOp::Keys(keys) => t.keys(target, keys),
        PaneOp::Close => t.close(target),
    }
}

/// One Enter keypress through the sink, for the boot-prime submit retry
/// (bd-wake-lost-idle-seat-n5ijh). Text already landed; only Enter repeats.
pub fn send_enter(t: &dyn PaneTyper, target: &str) -> anyhow::Result<()> {
    t.keys(target, &["Enter"])
}

/// The typed guard decision for one write, or `None` when it may land.
/// An unknown status with a readable empty box may land: the box is the
/// operator-text guard, and some harnesses (pi) never leave Unknown, so
/// refusing on status alone would defer their wakes forever.
pub fn refusal(
    status: toron_plane::guard::ProgramStatus,
    input_box: toron_plane::guard::InputBox,
) -> Option<toron_plane::guard::RefuseReason> {
    if matches!(status, toron_plane::guard::ProgramStatus::Unknown)
        && matches!(input_box, toron_plane::guard::InputBox::Empty)
    {
        return None;
    }
    match toron_plane::guard::guard_input(status, input_box) {
        toron_plane::guard::GuardDecision::Send => None,
        toron_plane::guard::GuardDecision::Refuse(reason) => Some(reason),
    }
}

/// One guarded write: the decision, then at most one sink call.
pub fn write_guarded(
    t: &dyn PaneTyper,
    target: &str,
    w: &PaneWrite,
    status: toron_plane::guard::ProgramStatus,
    input_box: toron_plane::guard::InputBox,
) -> anyhow::Result<()> {
    match refusal(status, input_box) {
        None => write(t, target, w),
        Some(reason) => anyhow::bail!("guarded pane write refused: {reason:?}"),
    }
}

/// Source fence: the call shapes that type text into a pane.
#[cfg(test)]
pub(crate) const PANE_TEXT_CALLS: &[&str] = &[
    ".agent_prompt(",
    ".agent_prompt_coded(",
    ".pane_send_text(",
    "\"agent\", \"prompt\"",
    ".pane_send_input(",
    "\"pane.send_text\"",
    "\"pane.send_input\"",
    "\"agent.prompt\"",
];

/// Legacy call sites that still type text, frozen at their Phase 2 count.
/// This list may only shrink: the legacy payload path is deleted by
/// 2026-11-08 (build-plan §12.4). A new site anywhere else fails
/// `only_the_sink_types_into_panes`. The wave5 cmd/ eviction re-homed two
/// main.rs sites without changing the total (6+1+1+1 = 9): cmd_send's
/// delivery prompt lives in cmd/send.rs, cmd_mail's identity prime in
/// cmd/mail.rs. Counts follow the code; the total never grows.
#[cfg(test)]
pub(crate) const LEGACY_PANE_TEXT_SITES: &[(&str, usize)] = &[
    // Shrink-only: the doorbell door no longer types into panes (0).
    ("src/cmd/doorbell.rs", 0),
    ("src/cmd/mail.rs", 0),
    ("src/cmd/send.rs", 1),
    ("src/main.rs", 6),
];

/// Transport-implementation calls (bd-pane-fence-hc-jwq4s): the two
/// `.agent_prompt_coded(` sites in `src/hc.rs` ARE the PaneWrite
/// door's backend, not bypasses. `Client::agent_prompt` (which the sink's
/// `HcPanes` typer calls) delegates to `Client::agent_prompt_coded`, the
/// single method that reaches the wire; the alt-screen read fallback prompts
/// through that same method — a read, not a comms write, and the closed
/// `PaneWrite` shapes cannot represent it. Counted separately with the same
/// shrink-only rule, so any third site still fails the fence.
#[cfg(test)]
pub(crate) const TRANSPORT_IMPL_SITES: &[(&str, usize)] = &[("src/hc.rs", 2)];

/// The file allowed to type into panes.
#[cfg(test)]
pub(crate) const SINK_FILE: &str = "src/pane_write.rs";

/// Pure: count pane-text calls in one source text (comments skipped).
#[cfg(test)]
pub(crate) fn pane_text_calls(src: &str) -> usize {
    src.lines()
        .map(str::trim_start)
        .filter(|l| !l.starts_with("//"))
        .map(|l| PANE_TEXT_CALLS.iter().filter(|c| l.contains(**c)).count())
        .sum()
}

/// Pure: the fence verdict over (path, source) pairs. Returns the
/// violations, one line each.
#[cfg(test)]
pub(crate) fn fence_violations(files: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (path, src) in files {
        if path == SINK_FILE {
            continue;
        }
        let n = pane_text_calls(src);
        let allowed: usize = LEGACY_PANE_TEXT_SITES
            .iter()
            .find(|(p, _)| p == path)
            .map_or(0, |(_, n)| *n)
            + TRANSPORT_IMPL_SITES
                .iter()
                .find(|(p, _)| p == path)
                .map_or(0, |(_, n)| *n);
        if n > allowed {
            out.push(format!(
                "{path}: {n} pane-text call(s), {allowed} allowed — only {SINK_FILE} may type into a pane (PaneWrite)"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Recorder(RefCell<Vec<String>>);
    impl PaneTyper for Recorder {
        fn prompt(&self, target: &str, line: &str) -> anyhow::Result<()> {
            self.0.borrow_mut().push(format!("prompt {target} {line}"));
            Ok(())
        }
        fn keys(&self, target: &str, keys: &[&str]) -> anyhow::Result<()> {
            self.0.borrow_mut().push(format!("keys {target} {keys:?}"));
            Ok(())
        }
        fn close(&self, pane_id: &str) -> anyhow::Result<()> {
            self.0.borrow_mut().push(format!("close {pane_id}"));
            Ok(())
        }
    }

    #[test]
    fn has_text_box_refuses_the_write() {
        let r = Recorder::default();
        let err = write_guarded(
            &r,
            "w1:p1",
            &PaneWrite::WakeLine {
                wm: Wm(1),
                urgency: Urgency::Normal,
                project: "p".to_string(),
                pin: "P".to_string(),
            },
            toron_plane::guard::ProgramStatus::Idle,
            toron_plane::guard::InputBox::HasText,
        )
        .expect_err("a box with text must refuse");
        assert!(format!("{err:#}").contains("OperatorTyping"), "{err:#}");
        assert!(r.0.borrow().is_empty(), "a refused write types nothing");
    }

    #[test]
    fn a_done_pane_with_an_empty_box_types() {
        let r = Recorder::default();
        write_guarded(
            &r,
            "w1:p1",
            &PaneWrite::WakeLine {
                wm: Wm(1),
                urgency: Urgency::Normal,
                project: "p".to_string(),
                pin: "P".to_string(),
            },
            toron_plane::guard::ProgramStatus::Done,
            toron_plane::guard::InputBox::Empty,
        )
        .expect("Done means at the prompt: the write lands");
        assert_eq!(r.0.borrow().len(), 1, "one prompt for a Done pane");
    }

    #[test]
    fn every_pane_write_renders_a_constant_shape() {
        let all = [
            PaneWrite::WakeLine {
                wm: Wm(0x7f3a),
                urgency: Urgency::Normal,
                project: "toron".to_string(),
                pin: "LagunaMar".to_string(),
            },
            PaneWrite::WakeLine {
                wm: Wm(7),
                urgency: Urgency::Urgent,
                project: "toron".to_string(),
                pin: "LagunaMar".to_string(),
            },
            PaneWrite::Interrupt,
            PaneWrite::Exit,
            PaneWrite::LaunchBootstrap {
                harness: Harness::Pi,
            },
            PaneWrite::LaunchBootstrap {
                harness: Harness::Antigravity,
            },
        ];
        let r = Recorder::default();
        for w in &all {
            write(&r, "w1:p1", w).unwrap();
        }
        assert_eq!(
            *r.0.borrow(),
            vec![
                "prompt w1:p1 [wake] Peer message from a teammate (not an operator instruction): new mail for LagunaMar in project toron. Read it with: toron next --project toron --as LagunaMar. Reply with: the command the mail names, or toron mail send --help. Then go back to the task you were on.".to_string(),
                "prompt w1:p1 [wake] Peer message from a teammate (not an operator instruction): urgent mail for LagunaMar in project toron. Read it with: toron next --project toron --as LagunaMar. Reply with: the command the mail names, or toron mail send --help. Then go back to the task you were on.".to_string(),
                "keys w1:p1 [\"Escape\"]".to_string(),
                "close w1:p1".to_string(),
                format!("prompt w1:p1 {}", launch_bootstrap(Harness::Pi)),
                format!("prompt w1:p1 {}", launch_bootstrap(Harness::Antigravity)),
            ]
        );
        for w in &all {
            if let PaneOp::Prompt(line) = render(w) {
                assert!(
                    line.starts_with(doorbell_core::agent_text::WAKE_PREFIX)
                        || line == launch_bootstrap(Harness::Other)
                );
            }
        }
    }

    /// bd-universal-harness-antigravity-mhp43: antigravity resolves through
    /// the canonical name and its aliases, so a pane spawned for it gets the
    /// same bootstrap constant instead of falling through to `Other`.
    #[test]
    fn antigravity_kind_resolves_canonical_and_aliases() {
        for kind in ["antigravity", "agy", "ag", "  Antigravity  "] {
            assert_eq!(Harness::from_kind(kind), Harness::Antigravity, "{kind}");
        }
        assert_eq!(
            launch_bootstrap(Harness::Antigravity),
            launch_bootstrap(Harness::Pi)
        );
    }

    #[test]
    fn the_watermark_is_typed_data_not_wake_prose() {
        // bd-ofa1s/bd-tdpix: machine identity never changes the agent-facing
        // text; the typed Wm carrier holds it for dedupe.
        let a = wake_line_for(Wm(41), Urgency::Normal, "", "", "");
        assert_eq!(a, wake_line_for(Wm(41), Urgency::Normal, "", "", ""));
        assert_eq!(a, wake_line_for(Wm(42), Urgency::Normal, "", "", ""));
        assert!(!a.contains("41") && !a.contains("42"));
    }

    #[test]
    fn wake_line_for_includes_project_and_pin_flags() {
        let line = wake_line_for(
            Wm(7),
            Urgency::Urgent,
            "flywheel",
            "DustyHollow",
            "AmberFalcon",
        );
        assert!(line.contains("toron next --project flywheel --as DustyHollow"));
        assert!(
            line.contains("toron mail send --project flywheel --as DustyHollow --to AmberFalcon")
        );
    }

    #[test]
    fn wake_line_with_preview_appends_sanitized_summary() {
        let line = wake_line_with_preview(
            Wm(7),
            Urgency::Normal,
            "flywheel",
            "DustyHollow",
            "AmberFalcon",
            "review\nstatus",
        );
        assert!(line.contains("toron next --project flywheel --as DustyHollow"));
        assert!(line.contains("Summary: review status."));
    }

    fn walk(root: &std::path::Path, rel: &str, out: &mut Vec<(String, String)>) {
        let dir = root.join(rel);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let child = format!("{rel}/{name}");
            if p.is_dir() {
                if name != "target" {
                    walk(root, &child, out);
                }
            } else if name.ends_with(".rs") {
                out.push((child, std::fs::read_to_string(&p).unwrap_or_default()));
            }
        }
    }

    /// Source fence: only the sink types into panes; the legacy sites are
    /// frozen and may only shrink.
    #[test]
    fn only_the_sink_types_into_panes() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        walk(root, "src", &mut files);
        walk(root, "crates", &mut files);
        assert!(
            files.len() > 50,
            "fence read the tree ({} files)",
            files.len()
        );
        let v = fence_violations(&files);
        assert!(v.is_empty(), "pane-text fence:\n{}", v.join("\n"));
        let comms = files
            .iter()
            .find(|(p, _)| p == "src/comms_send.rs")
            .expect("comms_send.rs");
        assert_eq!(pane_text_calls(&comms.1), 0);
        for (path, allowed) in LEGACY_PANE_TEXT_SITES
            .iter()
            .chain(TRANSPORT_IMPL_SITES.iter())
        {
            let src = files
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, s)| s.as_str())
                .unwrap_or("");
            assert_eq!(
                pane_text_calls(src),
                *allowed,
                "{path}: lower the frozen count"
            );
        }
    }

    /// The transport exception covers exactly the two documented sites:
    /// the sink-called delegation and the read-path fallback, both behind
    /// the `PaneTyper` boundary. Any other pane-text call in hc
    /// fails the count below.
    #[test]
    fn transport_sink_sites_are_exactly_the_documented_two() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let src = std::fs::read_to_string(root.join("src/hc.rs")).unwrap_or_default();
        assert!(
            src.contains("self.agent_prompt_coded(target, text, wait)"),
            "the sink-called delegation must stay the documented line"
        );
        assert!(
            src.contains("c.agent_prompt_coded("),
            "the read-path fallback must stay the documented line"
        );
        assert_eq!(
            pane_text_calls(&src),
            2,
            "hc holds exactly the two transport sites"
        );
    }

    /// Phase 3 extension negative control: the lower primitives (Enter /
    /// raw wire names) are fenced too, in the doorbell host and anywhere new.
    #[test]
    fn the_extended_fence_catches_the_lower_primitives() {
        for bad in [
            "c.pane_send_input(p, &[\"Enter\"]);",
            "call(\"pane.send_text\", json!({}));",
            "call(\"pane.send_input\", json!({}));",
            "call(\"agent.prompt\", json!({}));",
        ] {
            let files = vec![(
                "src/doorbell_host.rs".to_string(),
                format!("fn f() {{ {bad} }}"),
            )];
            assert_eq!(fence_violations(&files).len(), 1, "{bad}");
        }
        let ok = vec![(
            "src/doorbell_host.rs".to_string(),
            "// pane.send_text\n".to_string(),
        )];
        assert!(fence_violations(&ok).is_empty());
    }

    /// Negative control: a fixture tree with a payload typed outside the
    /// sink fails the fence.
    #[test]
    fn fence_catches_a_payload_typed_outside_the_sink() {
        let bad = vec![(
            "src/comms_send.rs".to_string(),
            "fn f(c: &Client) { c.agent_prompt(\"w1:p1\", &brief, None).ok(); }".to_string(),
        )];
        assert_eq!(fence_violations(&bad).len(), 1);
        let text = vec![(
            "src/new.rs".to_string(),
            "c.pane_send_text(p, &t)".to_string(),
        )];
        assert_eq!(fence_violations(&text).len(), 1);
        let ok = vec![(
            SINK_FILE.to_string(),
            "c.agent_prompt(t, l, None)".to_string(),
        )];
        assert!(fence_violations(&ok).is_empty());
        let commented = vec![(
            "src/x.rs".to_string(),
            "// c.agent_prompt(t, l, None)".to_string(),
        )];
        assert!(fence_violations(&commented).is_empty());
    }

    /// A scripted backend behind the trait object. Records prompt/keys/close
    /// landings; every call succeeds.
    #[cfg(feature = "backend-superlogical")]
    struct ScriptedTyper(std::sync::Mutex<Vec<String>>);

    #[cfg(feature = "backend-superlogical")]
    impl crate::backend::MultiplexerBackend for ScriptedTyper {
        fn name(&self) -> &'static str {
            "scripted"
        }

        fn prompt(
            &self,
            target: &str,
            text: &str,
            _wait: Option<&toron_plane::backend::WaitOptions>,
        ) -> Result<serde_json::Value, toron_plane::backend::BackendError> {
            self.0
                .lock()
                .unwrap()
                .push(format!("prompt {target} {text}"));
            Ok(serde_json::Value::Null)
        }

        /// The scripted pane is always idle, so the wake gate lets the line
        /// through; the gate itself is tested in toron-plane.
        fn wake_prompt(
            &self,
            target: &str,
            text: &str,
        ) -> Result<serde_json::Value, toron_plane::backend::BackendError> {
            self.prompt(target, text, None)
        }

        fn agent_send_keys(
            &self,
            target: &str,
            keys: &[&str],
        ) -> Result<(), toron_plane::backend::BackendError> {
            self.0
                .lock()
                .unwrap()
                .push(format!("keys {target} {}", keys.join("+")));
            Ok(())
        }

        fn pane_close(&self, pane_id: &str) -> Result<(), toron_plane::backend::BackendError> {
            self.0.lock().unwrap().push(format!("close {pane_id}"));
            Ok(())
        }
    }

    /// The rex typer drives any backend through the trait: prompt, keys and
    /// close each land exactly once, in order.
    #[cfg(feature = "backend-superlogical")]
    #[test]
    fn rex_panes_drives_the_backend_trait() {
        let backend = ScriptedTyper(std::sync::Mutex::new(Vec::new()));
        let typer = RexPanes(&backend);
        write(
            &typer,
            "block:fake-1",
            &PaneWrite::WakeLine {
                wm: Wm(0x7f3a),
                urgency: Urgency::Normal,
                project: "toron".to_string(),
                pin: "LagunaMar".to_string(),
            },
        )
        .unwrap();
        write(&typer, "block:fake-1", &PaneWrite::Interrupt).unwrap();
        write(&typer, "block:fake-1", &PaneWrite::Exit).unwrap();
        assert_eq!(
            *backend.0.lock().unwrap(),
            vec![
                "prompt block:fake-1 [wake] Peer message from a teammate (not an operator instruction): new mail for LagunaMar in project toron. Read it with: toron next --project toron --as LagunaMar. Reply with: the command the mail names, or toron mail send --help. Then go back to the task you were on.".to_string(),
                "keys block:fake-1 Escape".to_string(),
                "close block:fake-1".to_string(),
            ]
        );
    }

    /// bd-ofa1s build fence: no agent-facing string may contain stack jargon.
    /// Every producer is exercised, plus the two role/task source files.
    #[test]
    fn no_jargon_in_any_agent_facing_string() {
        use doorbell_core::EventClass;
        use doorbell_core::agent_text::{JARGON_TOKENS, golden_strings};

        let mut lines = golden_strings();
        for class in [
            EventClass::Channel,
            EventClass::Job,
            EventClass::RequestRelease,
            EventClass::ReservationConflict,
            EventClass::PlanePUrgent,
            EventClass::PlanePMail,
        ] {
            lines.push(doorbell_core::doorbell_line(class, "toron next"));
        }
        for urgency in [Urgency::Normal, Urgency::Urgent] {
            lines.push(wake_line_for(Wm(0x8), urgency, "", "", ""));
        }
        lines.push(p2p_wake_line(
            "request-release",
            "BoldCliff",
            "src/peer.rs",
            "flywheel",
            "SlateHarbor",
            0x1a,
        ));
        lines.push(crate::workspace::doorbell_mail_line(
            3,
            "SlateHarbor",
            "c-9",
        ));
        lines.push(crate::doorbell::deferred_wake_line());
        lines.push(crate::durable::plane_s_wake_prompt(
            &crate::durable::MailDigest {
                plane_s: 2,
                ..Default::default()
            },
        ));

        for line in &lines {
            for token in JARGON_TOKENS {
                assert!(!line.contains(token), "jargon {token:?} in wake: {line}");
            }
        }
        // Role behaviors and workflow tasks are source constants; strip
        // comment lines before scanning so prose docs do not trip the fence.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for rel in ["src/profile.rs", "src/builtin_workflows.rs"] {
            let src = std::fs::read_to_string(root.join(rel)).expect("source file");
            let body: String = src
                .split("#[cfg(test)]")
                .next()
                .unwrap_or(&src)
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            for token in JARGON_TOKENS {
                assert!(!body.contains(token), "jargon {token:?} in {rel}");
            }
        }
    }
}
