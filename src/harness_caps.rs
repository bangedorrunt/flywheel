//! Harness capability table (Phase 4b.3, bd-harness-caps-6r1x).
//!
//! One record per harness. A *supported* claim needs a witness name, or it is
//! not capability: the hook row's rule, applied to every mechanism. Every
//! unsupported mechanism names what the caller does instead, so a wake never
//! dies as a no-op — the caller gets [`WakeRoute::NoDoor`] and the fallback
//! (mail, digest, or an explicit refusal) is the channel.
//!
//! Every shipped product row is unverified for `hook`. Nothing here edits an
//! operator config or runs a harness.

/// Exact reason a hook may print. No payload is interpolated into it. The
/// script below spells the same text as a literal in a `&'static str` (a
/// `concat!` cannot fold a const), so this copy exists for the tests that
/// assert the script carries it.
#[cfg(test)]
pub const HOOK_REASON: &str = "urgent steer pending: call the toron next tool or run toron next";

const HOOK_START: &str = "# flywheel-supervisor-hook start";
const HOOK_END: &str = "# flywheel-supervisor-hook end";

/// What a caller does when a harness has no door for a mechanism.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// Toron mail. Needs no pane, so it reaches an unpokeable agent.
    Mail,
    /// Nothing stands in for it. The caller must refuse out loud.
    Explicit,
}

/// One optional mechanism for one harness. `supported: false` names the
/// fallback; `supported: true` names the witness that proves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub supported: bool,
    pub verified_by: Option<&'static str>,
    pub fallback: Fallback,
}

impl Capability {
    /// No door for this mechanism; the caller takes `fallback` instead.
    pub const fn unsupported(fallback: Fallback) -> Self {
        Self {
            supported: false,
            verified_by: None,
            fallback,
        }
    }

    /// The mechanism works and `verified_by` names the test that shows it.
    pub const fn supported(verified_by: &'static str) -> Self {
        Self {
            supported: true,
            verified_by: Some(verified_by),
            fallback: Fallback::Explicit,
        }
    }

    fn check(self, harness: &str, mechanism: &str) -> Result<(), String> {
        if self.supported && self.verified_by.is_none() {
            return Err(format!(
                "{harness}.{mechanism}: supported without a witness"
            ));
        }
        if !self.supported && self.verified_by.is_some() {
            return Err(format!(
                "{harness}.{mechanism}: unsupported claims a witness"
            ));
        }
        if self.supported && self.fallback != Fallback::Explicit {
            return Err(format!(
                "{harness}.{mechanism}: a supported mechanism has no fallback"
            ));
        }
        Ok(())
    }
}

/// One harness's capability record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessCaps {
    /// Canonical harness word.
    pub harness: &'static str,
    /// Hook command, if any. `None` means not capable.
    pub hook: Option<&'static str>,
    /// Who verified the hook. `None` with `hook: Some` is an error.
    pub verified_by: Option<&'static str>,
    /// Typing a prompt into the pane (the wake door).
    pub inject: Capability,
    /// Escape before the urgent line.
    pub interrupt: Capability,
    /// Delivering a steer without injecting it (the hook door).
    pub steer: Capability,
    /// Re-typing into a live pane after a stop.
    pub resume: Capability,
    /// A question the harness can answer in a structured field.
    pub structured_question: Capability,
    /// This harness serving its own MCP surface.
    pub mcp: Capability,
    /// Screen text proving the harness sits at a ready prompt (bd-el5j9).
    /// Used ONLY when the plane reports Unknown (harnesses that never send
    /// OSC 7501 state); `None` means no fallback — wait for the plane.
    /// A marker must be prompt-specific: a login wall or spinner must never
    /// match, or a stuck seat reads as ready.
    pub ready_screen_marker: Option<&'static str>,
}

impl HarnessCaps {
    /// `hook: Some` without `verified_by` is not a capable harness. Each
    /// capability carries the same rule, plus the fallback invariant.
    pub fn check(self) -> Result<(), String> {
        if self.hook.is_some() && self.verified_by.is_none() {
            return Err(format!(
                "{}: unverified harness cannot be marked capable",
                self.harness
            ));
        }
        for (name, cap) in [
            ("inject", self.inject),
            ("interrupt", self.interrupt),
            ("steer", self.steer),
            ("resume", self.resume),
            ("structured_question", self.structured_question),
            ("mcp", self.mcp),
        ] {
            cap.check(self.harness, name)?;
        }
        if self.steer.supported && !(self.hook.is_some() && self.verified_by.is_some()) {
            return Err(format!(
                "{}.steer: a steer door needs the verified hook row",
                self.harness
            ));
        }
        if self.ready_screen_marker.is_some_and(str::is_empty) {
            return Err(format!(
                "{}.ready_screen_marker: an empty marker matches everything",
                self.harness
            ));
        }
        Ok(())
    }
}

/// The witnesses that prove the hc pane sink types what it renders. An
/// injection row names one of these; a harness an operator adds names its own.
const SINK_WITNESS: &str = "only_the_sink_types_into_panes";
const SINK_SHAPE_WITNESS: &str = "every_pane_write_renders_a_constant_shape";
#[cfg(test)]
const FAKE_WITNESS: &str = "fake_harness_denies_once_and_types_no_interrupt";

/// The capability shape every hc-driven harness carries: injection, interrupt
/// and resume go through the pane sink (whose witnesses are named), steer falls
/// back to mail because no product row has a verified hook, and neither
/// structured questions nor a harness MCP door exists in this repo — claiming
/// them would be a lie the caller acts on.
///
/// bd-6setu.1 (ADR-0022 D3): the harness LIST is the registry's; this is the
/// policy those rows carry. One name set, one shape, no second vocabulary.
fn hc_pane_caps(harness: &'static str) -> HarnessCaps {
    HarnessCaps {
        harness,
        hook: None,
        verified_by: None,
        inject: Capability::supported(SINK_WITNESS),
        interrupt: Capability::supported(SINK_SHAPE_WITNESS),
        steer: Capability::unsupported(Fallback::Mail),
        resume: Capability::supported(SINK_WITNESS),
        structured_question: Capability::unsupported(Fallback::Explicit),
        mcp: Capability::unsupported(Fallback::Explicit),
        ready_screen_marker: match harness {
            // Captured prompt: the input box names itself; a login wall
            // ("Waiting for approval") and spinners carry no such line.
            // Canonical name only: aliases resolve to it before this runs.
            "antigravity" => Some("? for shortcuts"),
            _ => None,
        },
    }
}

/// Every registry harness as a capability row, canonical order.
///
/// The enumeration surface: ADR-0022 V4 walks it, `row()` answers one name.
/// Test-only today — the product asks by name — and a non-test build is right
/// to say so, so it is gated rather than allowed.
#[cfg(test)]
#[must_use]
pub fn rows() -> Vec<HarnessCaps> {
    crate::harness_registry::REGISTRY
        .iter()
        .map(|s| hc_pane_caps(s.canonical))
        .collect()
}

/// The test-only fake harness: a verified hook row, so the hook doors have a
/// live witness. Never part of the product set.
#[cfg(test)]
const fn fake_caps() -> HarnessCaps {
    HarnessCaps {
        harness: "fake",
        hook: Some("pre_tool_use"),
        verified_by: Some(FAKE_WITNESS),
        inject: Capability::supported(FAKE_WITNESS),
        interrupt: Capability::supported(FAKE_WITNESS),
        steer: Capability::supported(FAKE_WITNESS),
        resume: Capability::supported(FAKE_WITNESS),
        structured_question: Capability::unsupported(Fallback::Explicit),
        mcp: Capability::unsupported(Fallback::Explicit),
        ready_screen_marker: None,
    }
}

/// Static hook body. Runs `toron next --urgent --peek` and branches on its
/// exit code: 0 (urgent) denies the tool call with [`HOOK_REASON`], 1
/// (none) allows it, 4 (ingest degraded) or any other code denies with a
/// degraded reason. Peek stdout is discarded so a steer body cannot reach
/// the pane. No field is interpolated; the only expansions are the peek
/// exit code (`$?` captured once, `$code` read).
pub fn hook_script() -> &'static str {
    "#!/bin/sh\n# Urgent gate. Steer text is discarded and never typed.\ntoron next --urgent --peek >/dev/null 2>&1\ncode=$?\nif [ $code -eq 0 ]; then\necho urgent steer pending: call the toron next tool or run toron next >&2\nexit 2\nfi\nif [ $code -eq 1 ]; then\nexit 0\nfi\necho toron next degraded: run toron next to diagnose >&2\nexit 2\n"
}

/// `hook` and `verified_by` both set. An unverified row is not capable.
/// Unknown kinds are not capable.
pub fn capable(kind: &str) -> bool {
    row(kind).is_some_and(|r| r.hook.is_some() && r.verified_by.is_some())
}

/// The canonical row for a kind word. Aliases follow
/// `pane_write::Harness::from_kind`: `oc`/`opencode`, `pi`,
/// `omp`, `claude`/`claude-code`/`cc`, `codex`/`cx`, `fake`. A kind nobody
/// mapped has no row.
pub fn row(kind: &str) -> Option<HarnessCaps> {
    // bd-6setu.1: the spelling vocabulary is the registry's (`canonical`), so
    // an alias added there answers here too.
    let name = crate::harness_registry::canonical(kind.trim());
    #[cfg(test)]
    if name == "fake" {
        return Some(fake_caps());
    }
    let found = crate::harness_registry::spec(&name).map(|s| hc_pane_caps(s.canonical));
    debug_assert!(
        found.is_none_or(|r| r.check().is_ok()),
        "the capability table's invariants hold in debug builds"
    );
    found
}

/// The ready-prompt marker for a harness, if it has one (bd-el5j9). Used
/// ONLY when the plane reports Unknown: a harness that never sends OSC
/// 7501 state still proves readiness through its screen.
pub fn ready_screen_marker(kind: &str) -> Option<&'static str> {
    row(kind).and_then(|r| r.ready_screen_marker)
}

/// Does this captured screen show the harness waiting at a prompt? The
/// marker is prompt-specific, so login walls and spinners never match.
pub fn screen_shows_ready(kind: &str, tail: &str) -> bool {
    ready_screen_marker(kind).is_some_and(|m| tail.contains(m))
}

/// True when `path` contains the marked block.
pub fn hook_installed(path: &std::path::Path) -> bool {
    std::fs::read_to_string(path)
        .map(|text| text.contains(HOOK_START) && text.contains(HOOK_END))
        .unwrap_or(false)
}

/// What launch does with the hook file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchHook {
    /// Not a capable harness, or no file was named.
    Skip,
    /// `FLYWHEEL_ALLOW_EXEC=0`. The file is untouched.
    Suppressed,
    /// The marked block is in the file.
    Installed,
    /// The write failed. The caller keeps Interrupt.
    Failed(String),
}

/// Write the marked block when `kind` is capable and `allow_exec` is set.
/// `Ok(false)` from a refused write is [`LaunchHook::Suppressed`].
pub fn plan_launch_hook(
    kind: &str,
    path: Option<&std::path::Path>,
    allow_exec: bool,
) -> LaunchHook {
    let Some(path) = path else {
        return LaunchHook::Skip;
    };
    if !capable(kind) {
        return LaunchHook::Skip;
    }
    if !allow_exec {
        return LaunchHook::Suppressed;
    }
    match install_at(path) {
        Ok(()) => LaunchHook::Installed,
        Err(e) => LaunchHook::Failed(e.to_string()),
    }
}

/// Append the marked block. A second call leaves the bytes alone.
pub fn install_at(path: &std::path::Path) -> std::io::Result<()> {
    let existing = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    let next = install_block(&existing);
    if next == existing {
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mode = std::fs::metadata(path).ok().map(|m| m.permissions());
    let tmp = path.with_extension("hook.tmp");
    std::fs::write(&tmp, next)?;
    std::fs::rename(&tmp, path)?;
    if let Some(mode) = mode {
        let _ = std::fs::set_permissions(path, mode);
    }
    Ok(())
}

/// Remove the marked block. Bytes outside it stay.
pub fn uninstall_at(path: &std::path::Path) -> std::io::Result<()> {
    let existing = std::fs::read_to_string(path)?;
    let next = uninstall_block(&existing);
    if next == existing {
        return Ok(());
    }
    let mode = std::fs::metadata(path).ok().map(|m| m.permissions());
    std::fs::write(path, next)?;
    if let Some(mode) = mode {
        let _ = std::fs::set_permissions(path, mode);
    }
    Ok(())
}

/// Drop the block named by `FLYWHEEL_SUPERVISOR_HOOK_FILE`, if that file
/// has one. Unset is a no-op. Called when a child exits and exec is allowed.
pub fn uninstall_if_configured() {
    let Ok(path) = std::env::var("FLYWHEEL_SUPERVISOR_HOOK_FILE") else {
        return;
    };
    let _ = uninstall_at(std::path::Path::new(&path));
}

/// One doctor line for a file. Missing and unreadable are "not installed".
pub fn doctor_line(path: Option<&std::path::Path>) -> &'static str {
    let installed = path.is_some_and(hook_installed);
    hook_report(installed)
}

/// Append the marked hook block to `existing`. Does not touch other lines.
pub fn install_block(existing: &str) -> String {
    if existing.contains(HOOK_START) && existing.contains(HOOK_END) {
        return existing.to_string();
    }
    let mut out = String::new();
    out.push_str(existing);
    if !existing.is_empty() && !existing.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(HOOK_START);
    out.push('\n');
    out.push_str(hook_script());
    if !hook_script().ends_with('\n') {
        out.push('\n');
    }
    out.push_str(HOOK_END);
    out.push('\n');
    out
}

/// Remove the marked block. Text outside it is byte-identical.
pub fn uninstall_block(text: &str) -> String {
    let Some(start) = text.find(HOOK_START) else {
        return text.to_string();
    };
    let Some(rel) = text[start..].find(HOOK_END) else {
        return text.to_string();
    };
    let mut end = start + rel + HOOK_END.len();
    if text[end..].starts_with('\n') {
        end += 1;
    }
    let mut out = String::new();
    out.push_str(&text[..start]);
    out.push_str(&text[end..]);
    out
}

/// One doctor line. The loop doctor stays untouched: it talks to live
/// services, and this phase does not mark a harness capable.
pub fn hook_report(installed: bool) -> &'static str {
    if installed {
        "supervisor hook installed; production harnesses unverified"
    } else {
        "supervisor hook not installed; production harnesses unverified"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// bd-el5j9/bd-xswbw: agy's ready prompt carries a marker; a login wall
    /// does not. Both screens are real rex captures, not hand-written.
    #[test]
    fn agy_ready_marker_matches_only_the_prompt() {
        let ready = std::fs::read_to_string(format!(
            "{}/tests/fixtures/ready-screens/agy-ready.txt",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("captured agy ready screen");
        let wall = std::fs::read_to_string(format!(
            "{}/tests/fixtures/ready-screens/grok-login-wall.txt",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("captured grok login wall");
        assert_eq!(
            super::ready_screen_marker("agy"),
            Some("? for shortcuts"),
            "the marker names the agy prompt chrome"
        );
        assert!(super::ready_screen_marker("gemini").is_none());
        assert!(super::ready_screen_marker("opencode").is_none());
        assert!(
            super::screen_shows_ready("agy", &ready),
            "a ready agy prompt reads as ready"
        );
        assert!(
            !super::screen_shows_ready("agy", &wall),
            "a sign-in wall never reads as ready"
        );
        assert!(
            !super::screen_shows_ready("opencode", &ready),
            "a marker never fires for the wrong harness"
        );
        assert!(
            !super::screen_shows_ready("agy", ""),
            "an empty capture never reads as ready"
        );
    }

    #[test]
    fn the_hook_script_names_the_reason_and_does_not_interpolate_a_payload() {
        let s = hook_script();
        assert!(s.contains(HOOK_REASON));
        assert!(s.contains("toron next --urgent --peek"));
        assert!(!s.contains('{'), "no format payload");
        // The only expansions are the peek exit code; anything else is a payload.
        let scrubbed = s.replace("$?", "").replace("$code", "");
        assert!(!scrubbed.contains('$'), "no shell payload: {s}");
    }

    #[test]
    fn uninstall_removes_only_the_marked_block() {
        let before = "# operator hook: keep me\n";
        let after = "# operator hook: and me\n";
        let file = format!("{before}{}{after}", install_block(""));
        assert_eq!(uninstall_block(&file), format!("{before}{after}"));
        let fixture = "operator hook before\noperator hook after\n";
        assert_eq!(uninstall_block(&install_block(fixture)), fixture);
        assert_eq!(uninstall_block(fixture), fixture);
        assert_eq!(
            install_block(&install_block(fixture)),
            install_block(fixture)
        );
    }

    #[test]
    fn hook_report_names_install_and_never_a_capable_harness() {
        assert!(hook_report(false).contains("not installed"));
        assert!(hook_report(true).contains("installed"));
        assert!(hook_report(true).contains("production harnesses unverified"));
        assert!(!hook_report(true).contains("opencode"));
    }

    #[test]
    fn install_round_trip_leaves_the_operator_file_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks");
        let original = "# operator hook: keep me\nkeep-this-line\n";
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            plan_launch_hook("fake", Some(&path), false),
            LaunchHook::Suppressed
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            plan_launch_hook("opencode", Some(&path), true),
            LaunchHook::Skip
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            plan_launch_hook("fake", Some(&path), true),
            LaunchHook::Installed
        );
        let installed = std::fs::read_to_string(&path).unwrap();
        assert!(installed.contains(HOOK_REASON));
        assert!(installed.starts_with(original));
        uninstall_at(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(doctor_line(Some(&path)), hook_report(false));
    }

    fn run_hook(dir: &std::path::Path) -> (i32, String, String) {
        let script = std::fs::read_to_string(dir.join("hooks")).unwrap();
        let start = script.find(HOOK_START).unwrap() + HOOK_START.len();
        let end = script[start..].find(HOOK_END).unwrap() + start;
        let body = script[start..end].trim();
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(body)
            .current_dir(dir)
            .env("PATH", dir)
            .env_remove("TORON_MCP_URL")
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// Exit 4 (ingest degraded) must deny, never read as "no urgent": a
    /// degraded mail read that allows the tool lets the agent proceed on a
    /// lie. Only exit 1 allows; 0 denies urgent, 4/anything else denies
    /// degraded. Steer text stays discarded on every branch.
    #[test]
    fn hook_denies_on_degraded_exit_and_allows_only_on_exit_1() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("toron");
        std::fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$*\" = \"next --urgent --peek\" ]; then\n  read code < code\n  exit \"$code\"\nfi\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut p = std::fs::metadata(&stub).unwrap().permissions();
            p.set_mode(0o755);
            std::fs::set_permissions(&stub, p).unwrap();
        }
        let hooks = dir.path().join("hooks");
        std::fs::write(&hooks, "# operator hook: keep me\n").unwrap();
        assert_eq!(
            plan_launch_hook("fake", Some(&hooks), true),
            LaunchHook::Installed
        );
        let run = |code: &str| {
            std::fs::write(dir.path().join("code"), code).unwrap();
            run_hook(dir.path())
        };
        let (exit, stdout, stderr) = run("1\n");
        assert_eq!(exit, 0, "exit 1 (none) allows: {stderr}");
        assert!(stdout.is_empty() && stderr.is_empty());
        let (exit, stdout, stderr) = run("0\n");
        assert_eq!(exit, 2, "exit 0 (urgent) denies");
        assert_eq!(stderr.trim(), HOOK_REASON);
        assert!(stdout.is_empty());
        for degraded in ["4\n", "3\n"] {
            let (exit, stdout, stderr) = run(degraded);
            assert_eq!(exit, 2, "peek exit {degraded:?} must deny");
            assert!(stdout.is_empty(), "steer stays discarded");
            assert_ne!(stderr.trim(), HOOK_REASON);
            assert!(
                stderr.contains("toron next"),
                "degraded reason names toron next: {stderr:?}"
            );
        }
    }

    /// bd-6setu.1 (ADR-0022 D3): capability rows ARE the registry's harnesses.
    /// A harness added there is capability-known with no second list, and its
    /// aliases answer because the registry says they do.
    #[test]
    fn capability_rows_are_the_registry() {
        let rows = rows();
        let names: Vec<&str> = rows.iter().map(|r| r.harness).collect();
        let want: Vec<&str> = crate::harness_registry::REGISTRY
            .iter()
            .map(|s| s.canonical)
            .collect();
        assert_eq!(names, want, "one row per registry harness, canonical order");
        for spec in crate::harness_registry::REGISTRY {
            let r = row(spec.canonical).expect("a registry harness has a row");
            assert_eq!(r.harness, spec.canonical);
            for alias in spec.aliases {
                assert_eq!(
                    row(alias).map(|r| r.harness),
                    Some(spec.canonical),
                    "the registry alias {alias} answers here too"
                );
            }
        }
        assert!(row("widget").is_none(), "an unknown kind has no row");
    }
}
