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
pub const HOOK_REASON: &str = "urgent steer pending: run toron next";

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
    /// Delivering a wake through the harness's own server API (opencode v2
    /// `session.prompt`), not by typing into a TUI pane (bd-f888z).
    pub api: Capability,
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
            ("api", self.api),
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
        api: match crate::harness_registry::api_door(harness) {
            crate::harness_registry::ApiDoor::Supported { verified_by, .. } => {
                Capability::supported(verified_by)
            }
            crate::harness_registry::ApiDoor::None => Capability::unsupported(Fallback::Explicit),
        },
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
        api: Capability::unsupported(Fallback::Explicit),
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
    "#!/bin/sh\n# Urgent gate. Steer text is discarded and never typed.\ntoron next --urgent --peek >/dev/null 2>&1\ncode=$?\nif [ $code -eq 0 ]; then\necho urgent steer pending: run toron next >&2\nexit 2\nfi\nif [ $code -eq 1 ]; then\nexit 0\nfi\necho toron next degraded: run toron next to diagnose >&2\nexit 2\n"
}

/// What an urgent wake types. A capable harness with the block installed
/// keeps the urgent line and skips Interrupt. Anything else is today's
/// Interrupt plus the line. The doorbell still rings either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakePick {
    /// Hook denies the next tool call. Do not type Interrupt.
    Hook,
    /// Not capable, or the block is not installed. Interrupt plus the line.
    Interrupt,
}

/// `hook` and `verified_by` both set. An unverified row is not capable.
/// Unknown kinds are not capable.
pub fn capable(kind: &str) -> bool {
    row(kind).is_some_and(|r| r.hook.is_some() && r.verified_by.is_some())
}

/// The canonical row for a kind word. Aliases follow
/// `pane_write::Harness::from_kind`: `oc`/`opencode`, `gk`/`grok`, `pi`,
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

/// Interrupt unless this harness is capable and the hook block is installed.
pub fn interrupt_for(kind: &str, installed: bool) -> bool {
    !matches!(
        if capable(kind) && installed {
            WakePick::Hook
        } else {
            WakePick::Interrupt
        },
        WakePick::Hook
    )
}

/// Why a harness has no injection door, and what carries the message instead.
/// Every field is static: no kind word, pin, or payload is interpolated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoDoor {
    /// Canonical harness word, or `unknown` for a kind with no row.
    pub harness: &'static str,
    /// The mechanism that has no door.
    pub capability: &'static str,
    /// What the caller does instead.
    pub fallback: Fallback,
    /// One line naming the fix.
    pub reason: &'static str,
}

/// What a wake does for a harness. Pure; the caller owns the pane sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeRoute {
    /// Type the wake line. `interrupt` types Escape before it.
    Inject { interrupt: bool },
    /// Deliver through the harness's own server API into this session (bd-f888z).
    /// The caller must not type: `prompt(session, text, delivery, msg_id)`.
    Api { session: String },
    /// No injection door. The caller must not type: the fallback is the
    /// channel, and the wake is reported as skipped rather than as a no-op.
    NoDoor(NoDoor),
}

/// The one place a wake asks whether this harness can be poked.
///
/// A recorded row answers for itself. An UNRECORDED kind (no row: a legacy
/// registry entry with no harness field, or a kind nobody mapped yet) is
/// still an hc pane, and the sink types into any pane it manages — the kind
/// only picks the launch bootstrap. So the unrecorded default is today's
/// behavior, [`WakeRoute::Inject`], never a silent refusal: bd-9tkm. A row
/// that records `inject` unsupported is the only producer of
/// [`WakeRoute::NoDoor`], and it names the fallback.
#[cfg(test)]
pub fn wake_route(kind: &str, hook_installed: bool) -> WakeRoute {
    wake_route_for(kind, None, hook_installed)
}

/// A recorded harness session is a verified API door only when its shape
/// matches the harness that produced it (bd-f888z opencode `ses…`, bd-64qoy
/// antigravity `agy:<conversation>`). A bogus value cannot hijack the route.
pub fn api_session_valid(kind: &str, session: Option<&str>) -> bool {
    let crate::harness_registry::ApiDoor::Supported { session_prefix, .. } =
        crate::harness_registry::api_door(kind)
    else {
        return false;
    };
    session.is_some_and(|s| {
        let s = s.trim();
        s.starts_with(session_prefix) && s.len() > session_prefix.len()
    })
}

/// The API-aware route decision (bd-f888z, bd-64qoy). A harness with a
/// verified `api` door AND a well-shaped recorded session wakes through its
/// server API; otherwise the existing Inject/NoDoor decision stands.
pub fn wake_route_for(kind: &str, session: Option<&str>, hook_installed: bool) -> WakeRoute {
    let r = row(kind);
    let api_ok = r.is_some_and(|row| row.api.supported) && api_session_valid(kind, session);
    if api_ok {
        return WakeRoute::Api {
            session: session.expect("checked").trim().to_string(),
        };
    }
    route_for(r, kind, hook_installed)
}

/// The route for a real seat. A harness that runs its own server cannot be
/// reached through the shared-service CLI: the CLI resolves the background
/// service, boots a second runtime for the directory, and the seat's TUI never
/// sees the turn. Those seats take the pane door instead.
pub fn wake_route_for_seat(kind: &str, session: Option<&str>, hook_installed: bool) -> WakeRoute {
    if crate::harness_registry::standalone_arg(kind).is_some() {
        return route_for(row(kind), kind, hook_installed);
    }
    wake_route_for(kind, session, hook_installed)
}

/// The route the `__wake-api` probe reports and drives. It must be the
/// seat's route: a probe that rides the shared-service API for a standalone
/// seat proves a turn on the wrong server (bd-wake-lost-idle-seat-n5ijh
/// gate #5).
pub fn wake_route_for_probe(kind: &str, session: Option<&str>, hook_installed: bool) -> WakeRoute {
    wake_route_for_seat(kind, session, hook_installed)
}

/// The policy for one row, or for no row (see [`wake_route`]). Split out so a
/// test can drive a refusing row without shipping one.
pub fn route_for(row: Option<HarnessCaps>, kind: &str, hook_installed: bool) -> WakeRoute {
    match row {
        Some(r) if r.inject.supported => WakeRoute::Inject {
            interrupt: interrupt_for(kind, hook_installed),
        },
        Some(r) => WakeRoute::NoDoor(no_door(
            r.harness,
            "inject",
            r.inject.fallback,
            "this harness has no injection door: wake it through the fallback",
        )),
        None => WakeRoute::Inject { interrupt: true },
    }
}

const fn no_door(
    harness: &'static str,
    capability: &'static str,
    fallback: Fallback,
    reason: &'static str,
) -> NoDoor {
    NoDoor {
        harness,
        capability,
        fallback,
        reason,
    }
}

/// One line for a human or a log. Names the harness, the mechanism, the
/// fallback, and the fix — never a payload.
pub fn no_door_line(no_door: &NoDoor) -> String {
    let fallback = match no_door.fallback {
        Fallback::Mail => "mail",
        Fallback::Explicit => "nothing (refuse loudly)",
    };
    format!(
        "no {} door for harness {}: fall back to {fallback} ({})",
        no_door.capability, no_door.harness, no_door.reason
    )
}

/// True when `path` contains the marked block.
pub fn hook_installed(path: &std::path::Path) -> bool {
    std::fs::read_to_string(path)
        .map(|text| text.contains(HOOK_START) && text.contains(HOOK_END))
        .unwrap_or(false)
}

/// The fixture and an operator override name the file here. Unset means
/// no hook file, so every pane keeps Interrupt.
pub fn installed_from_env() -> bool {
    std::env::var("FLYWHEEL_SUPERVISOR_HOOK_FILE")
        .ok()
        .is_some_and(|p| hook_installed(std::path::Path::new(&p)))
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

    #[test]
    fn an_unverified_harness_cannot_be_marked_capable() {
        let good = row("opencode").expect("opencode row");
        let bad = HarnessCaps {
            harness: "opencode",
            hook: Some("echo hi"),
            verified_by: None,
            ..good
        };
        assert!(bad.check().is_err(), "hook without a verifier");
        let unproven = HarnessCaps {
            inject: Capability {
                supported: true,
                verified_by: None,
                fallback: Fallback::Explicit,
            },
            ..good
        };
        assert!(
            unproven.check().is_err(),
            "a capability is claimed with no witness"
        );
        let fallback_missing = HarnessCaps {
            mcp: Capability {
                supported: true,
                verified_by: Some(SINK_WITNESS),
                fallback: Fallback::Mail,
            },
            ..good
        };
        assert!(
            fallback_missing.check().is_err(),
            "a supported capability names no fallback"
        );
        let src = include_str!("harness_caps.rs");
        let sink = include_str!("pane_write.rs");
        for row in rows().into_iter().chain(std::iter::once(fake_caps())) {
            row.check().unwrap_or_else(|e| panic!("{e}"));
            for cap in [row.inject, row.api, row.interrupt, row.steer, row.resume] {
                if let Some(witness) = cap.verified_by {
                    assert!(
                        src.contains(&format!("fn {witness}("))
                            || sink.contains(&format!("fn {witness}(")),
                        "{witness} is not a test in harness_caps.rs or pane_write.rs"
                    );
                }
            }
            match row.harness {
                // Every registry harness is an hc pane with no verified hook.
                _ if row.harness != "fake" => {
                    assert!(row.hook.is_none() && row.verified_by.is_none());
                    assert!(
                        row.inject.supported,
                        "{} is an hc pane and must stay injectable",
                        row.harness
                    );
                }
                _ => {
                    assert_eq!(row.hook, Some("pre_tool_use"));
                    let v = row.verified_by.expect("fake names its fixture");
                    assert!(
                        src.contains(&format!("fn {v}(")),
                        "{v} is not a test in this file"
                    );
                }
            }
        }
        assert!(!capable("opencode"));
        assert!(!capable("oc"));
        assert!(capable("fake"));
        assert!(interrupt_for("opencode", true));
        assert!(interrupt_for("fake", false), "no block, so interrupt stays");
        assert!(!interrupt_for("fake", true));
    }

    /// bd-harness-caps-6r1x + bd-9tkm: a row that records no injection door
    /// gets a typed no-door naming the fallback and the pane sink types
    /// nothing; an unrecorded kind is still an hc pane and still injects.
    /// Witness for opencode's `api` capability (bd-f888z): the API route is
    /// chosen ONLY with a valid session, and other harnesses never get it.
    #[test]
    fn opencode_wake_rides_the_session_api() {
        assert_eq!(
            wake_route_for("opencode", Some("ses-abc123"), false),
            WakeRoute::Api {
                session: "ses-abc123".into()
            }
        );
        assert_eq!(
            wake_route_for("oc", Some("ses-xyz"), false),
            WakeRoute::Api {
                session: "ses-xyz".into()
            }
        );
        // No recorded session -> Inject (never a silent NoDoor).
        assert_eq!(
            wake_route_for("opencode", None, false),
            WakeRoute::Inject { interrupt: true }
        );
        // A bogus session cannot hijack the route.
        assert_eq!(
            wake_route_for("opencode", Some("pane-1"), false),
            WakeRoute::Inject { interrupt: true }
        );
        // A harness without the api door never routes to the API.
        assert_eq!(
            wake_route_for("pi", Some("ses-abc"), false),
            WakeRoute::Inject { interrupt: true }
        );
    }

    /// bd-wake-lost-idle-seat-n5ijh: an opencode seat runs its own private
    /// server, so `opencode api` cannot reach it; the shared service would
    /// boot a second runtime and the seat would stay silent.
    #[test]
    fn a_standalone_seat_never_routes_to_the_shared_api() {
        assert_eq!(
            wake_route_for_seat("opencode", Some("ses-abc123"), false),
            WakeRoute::Inject { interrupt: true }
        );
        assert_eq!(
            wake_route_for_seat("oc", Some("ses-abc123"), false),
            WakeRoute::Inject { interrupt: true }
        );
        // A harness that does not own a server keeps its API door.
        assert_eq!(
            wake_route_for_seat("agy", Some("agy:conv-1"), false),
            WakeRoute::Api {
                session: "agy:conv-1".into()
            }
        );
    }

    /// bd-wake-lost-idle-seat-n5ijh gate #5: the probe must not report an
    /// API route for a standalone seat — the CLI would land on the shared
    /// service, which runs the turn headless while the seat stays idle.
    #[test]
    fn the_wake_api_probe_takes_the_seat_route() {
        assert_eq!(
            wake_route_for_probe("opencode", Some("ses-abc123"), false),
            WakeRoute::Inject { interrupt: true }
        );
        assert_eq!(
            wake_route_for_probe("agy", Some("agy:conv-1"), false),
            WakeRoute::Api {
                session: "agy:conv-1".into()
            }
        );
    }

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

    /// bd-64qoy: antigravity gets an API door only with a captured
    /// `agy:<conversation-id>`; an opencode-shaped session cannot hijack it.
    #[test]
    fn antigravity_wake_rides_the_agentapi() {
        assert_eq!(
            wake_route_for("agy", Some("agy:conv-42"), false),
            WakeRoute::Api {
                session: "agy:conv-42".into()
            }
        );
        assert_eq!(
            wake_route_for("antigravity", Some("ses-forged"), false),
            WakeRoute::Inject { interrupt: true }
        );
        assert_eq!(
            wake_route_for("antigravity", None, false),
            WakeRoute::Inject { interrupt: true }
        );
        assert!(!api_session_valid("antigravity", Some("agy:")));
        assert!(api_session_valid("antigravity", Some("agy:c1")));
    }

    #[test]
    fn wake_falls_back_when_harness_cannot_inject() {
        assert_eq!(
            wake_route("opencode", false),
            WakeRoute::Inject { interrupt: true }
        );
        assert_eq!(wake_route("oc", false), wake_route("opencode", false));
        for (alias, canonical) in [
            ("oc", "opencode"),
            ("gk", "grok"),
            ("cc", "claude"),
            ("claude-code", "claude"),
            ("cx", "codex"),
        ] {
            assert_eq!(
                row(alias).map(|r| r.harness),
                Some(canonical),
                "{alias} must resolve to the {canonical} row"
            );
        }
        assert_eq!(
            wake_route("fake", true),
            WakeRoute::Inject { interrupt: false },
            "the verified hook door keeps the ring and skips Interrupt"
        );

        for unrecorded in ["", "widget", "future-harness"] {
            assert_eq!(
                wake_route(unrecorded, false),
                WakeRoute::Inject { interrupt: true },
                "{unrecorded:?} is an hc pane, not a refusal"
            );
        }

        let refusing = HarnessCaps {
            inject: Capability::unsupported(Fallback::Mail),
            ..row("opencode").expect("opencode row")
        };
        let WakeRoute::NoDoor(no_door) = route_for(Some(refusing), "opencode", false) else {
            panic!("a row that records no door must not be typed into");
        };
        assert_eq!(no_door.harness, "opencode");
        assert_eq!(no_door.capability, "inject");
        assert_eq!(no_door.fallback, Fallback::Mail, "mail is the channel");
        assert!(
            no_door_line(&no_door).contains("fall back to mail"),
            "the line names the fallback: {}",
            no_door_line(&no_door)
        );

        let pane = WakeRec::default();
        let line = crate::pane_write::wake_line_for(
            crate::pane_write::Wm(7),
            crate::pane_write::Urgency::Normal,
            "",
            "",
            "",
        );
        let done = crate::inbox_ports::ring_wake(
            &pane,
            "w1:opencode",
            7,
            "",
            "",
            &line,
            toron_core::wake::Urgency::Urgent,
            route_for(Some(refusing), "opencode", false),
            crate::pane_screen::InputLine::Empty,
            toron_plane::guard::ProgramStatus::Idle,
        )
        .expect("a no-door route is not a sink failure");
        assert_eq!(done, crate::inbox_ports::RingDone::NoDoor(no_door));
        assert!(
            pane.lines().is_empty(),
            "nothing reaches a pane that records no door: {:?}",
            pane.lines()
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

    /// Fake harness: tool steps run the installed hook. An urgent peek
    /// denies once with the constant reason and types no Interrupt and no
    /// payload. `toron next` clears it. A non-capable kind still interrupts.
    #[test]
    fn fake_harness_denies_once_and_types_no_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("toron");
        std::fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$*\" = \"next --urgent --peek\" ]; then\n  if [ -f pending ]; then echo SECRET_DELTA_goal; exit 0; fi\n  exit 1\nfi\nif [ \"$*\" = \"next\" ]; then rm -f pending; exit 0; fi\nexit 1\n",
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

        let (code, stdout, stderr) = run_hook(dir.path());
        assert_eq!(code, 0, "no pending steer allows the tool: {stderr}");
        assert!(stdout.is_empty());
        let mut scroll = String::from("tool\n");

        std::fs::write(dir.path().join("pending"), "steer body\n").unwrap();
        let (code, stdout, stderr) = run_hook(dir.path());
        assert_eq!(code, 2, "{stderr}");
        assert_eq!(stderr.trim(), HOOK_REASON);
        assert!(
            !stdout.contains("SECRET") && !stderr.contains("SECRET"),
            "payload leaked: {stdout:?} {stderr:?}"
        );
        scroll.push_str("denied\n");
        assert!(!scroll.contains("Interrupt"));
        assert!(!scroll.contains("Escape"));

        let cleared = std::process::Command::new(dir.path().join("toron"))
            .arg("next")
            .current_dir(dir.path())
            .env_remove("TORON_MCP_URL")
            .status()
            .unwrap();
        assert!(cleared.success());
        let (code, _, _) = run_hook(dir.path());
        assert_eq!(code, 0, "after toron next the next tool proceeds");
        scroll.push_str("tool\n");
        assert_eq!(scroll.matches("denied").count(), 1);

        let pane = inbox_wake_recorder();
        crate::inbox_ports::ring_wake(
            &pane,
            "w1:fake",
            7,
            "",
            "",
            &crate::pane_write::wake_line_for(
                crate::pane_write::Wm(7),
                crate::pane_write::Urgency::Normal,
                "",
                "",
                "",
            ),
            toron_core::wake::Urgency::Urgent,
            wake_route("fake", true),
            crate::pane_screen::InputLine::Empty,
            toron_plane::guard::ProgramStatus::Idle,
        )
        .unwrap();
        crate::inbox_ports::ring_wake(
            &pane,
            "w1:pi",
            7,
            "",
            "",
            &crate::pane_write::wake_line_for(
                crate::pane_write::Wm(7),
                crate::pane_write::Urgency::Normal,
                "",
                "",
                "",
            ),
            toron_core::wake::Urgency::Urgent,
            wake_route("pi", true),
            crate::pane_screen::InputLine::Empty,
            toron_plane::guard::ProgramStatus::Idle,
        )
        .unwrap();
        let writes = pane.lines();
        let fake: Vec<_> = writes.iter().filter(|w| w.starts_with("w1:fake")).collect();
        let pi: Vec<_> = writes.iter().filter(|w| w.starts_with("w1:pi")).collect();
        assert!(
            fake.iter().all(|w| !w.contains("keys")),
            "capable hook types no Interrupt: {fake:?}"
        );
        assert!(
            fake.iter()
                .any(|w| w.to_ascii_lowercase().contains("urgent mail")),
            "the ring stays: {fake:?}"
        );
        assert_eq!(
            pi.iter().filter(|w| w.contains("keys")).count(),
            1,
            "a non-capable harness still interrupts once: {pi:?}"
        );
        assert!(uninstall_at(&hooks).is_ok());
        assert_eq!(
            std::fs::read_to_string(&hooks).unwrap(),
            "# operator hook: keep me\n"
        );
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

    fn inbox_wake_recorder() -> WakeRec {
        WakeRec::default()
    }

    #[derive(Default)]
    struct WakeRec(std::sync::Mutex<Vec<String>>);

    impl WakeRec {
        fn lines(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    impl crate::pane_write::PaneTyper for WakeRec {
        fn prompt(&self, target: &str, line: &str) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .push(format!("{target} prompt {line}"));
            Ok(())
        }
        fn keys(&self, target: &str, keys: &[&str]) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .push(format!("{target} keys {}", keys.join("+")));
            Ok(())
        }
        fn close(&self, target: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(format!("{target} close"));
            Ok(())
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
