// governed-by: ADR-0015
// governed-by: ADR-0016
//! Injected host authority (P4). Resolve once at `main()`, thread down.
//! Call sites take `&HostAuthority`; env-mutating tests banned for new code.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct HostAuthority {
    #[allow(dead_code)]
    pub home: String,
    pub cwd: std::path::PathBuf,
    pub exe: std::path::PathBuf,
    /// Captured once so effect interpreters do not read ambient credentials.
    pub typesafe_api_key: Option<String>,
}

/// The ONE identity ladder.
///
/// `explicit` (`--as`) then `AGENT_NAME`. `TORON_AGENT`, `FLYWHEEL_MAIL_AS`,
/// and `[agent_mail].name` do not supply a pin. Toron's guard reads the same
/// two rungs, so the lease holder and the commit author stay one pin.
///
/// The ambient [`HostAuthority`] deliberately holds NO identity: a cached
/// answer is a second answer, and a cached answer is the one that drifts.
pub fn select_agent_identity(
    explicit: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(v) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(v.to_string());
    }
    env("AGENT_NAME")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Fleet-wide mutations (installing a binary, bouncing the live daemons) are
/// captain-only: a crew pin that changes the code under every other pane is how
/// a fleet ran mixed binaries (bd-0uzrq.6). `--operator` is the explicit escape,
/// and a shell outside every flywheel pane is the operator's own.
///
/// Inside a pane the caller is the seat its record names (architecture step
/// 3), never `AGENT_NAME`: a crew that sets or unsets that variable cannot
/// become the captain or the operator (bd-0uzrq.24).
pub fn guard_fleet_mutation(
    cfg: &crate::config::Config,
    project: Option<&str>,
    operator: bool,
    what: &str,
) -> anyhow::Result<()> {
    if operator {
        return Ok(());
    }
    let set = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let seat = set(crate::seat_record::SEAT_ENV);
    if seat.is_none() && set("FLYWHEEL_PANE").is_none() {
        return Ok(());
    }
    let Some(seat) = seat else {
        anyhow::bail!(
            "{what} is captain-only: this pane carries no seat; an operator passes --operator"
        );
    };
    let Some(record) = crate::seat_record::find(&crate::config::state_dir(), &seat, None)? else {
        anyhow::bail!(
            "{what} is captain-only: seat {seat} is not in the seat record; an operator passes --operator"
        );
    };
    let who = record.pin;
    let key = project.map(str::to_string).or_else(|| {
        std::env::current_dir()
            .ok()
            .and_then(|dir| crate::cron::detect_project_in(cfg, &dir, None))
            .or(Some(record.project))
    });
    let captain = key.as_deref().and_then(|p| crate::state::captain_pin(p, p));
    match captain {
        Some(captain) if captain == who => Ok(()),
        Some(captain) => anyhow::bail!(
            "{what} is captain-only: {who} is a crew pin (captain {captain}); pass --operator to override"
        ),
        None => anyhow::bail!(
            "{what} is captain-only: no captain is bound for {} and {who} is a crew pin; pass --operator to override",
            key.as_deref().unwrap_or("this directory")
        ),
    }
}

/// Wall-clock authority. Reducers never own or read this trait; effects use it
/// to stamp observations before sending time back as a message.
pub trait Clock: Send + Sync {
    fn now_unix(&self) -> u64;
    /// Nanosecond resolution, for ids that must differ WITHIN a second.
    /// Second resolution would collide two invocations in the same second
    /// and silently re-run a settled promise (bd-bvwf.4 resume contract).
    fn now_nanos(&self) -> u128 {
        u128::from(self.now_unix()) * 1_000_000_000
    }

    fn now_micros(&self) -> i64 {
        (self.now_nanos() / 1_000) as i64
    }
}

/// Monotonic authority for cooldowns and deadlines. It is intentionally
/// separate from wall time, which can jump during clock correction.
#[allow(dead_code)]
pub trait MonotonicClock: Send + Sync {
    fn now_millis(&self) -> u64;
}

#[derive(Debug, Default, Clone, Copy)]
#[allow(dead_code)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs())
    }

    fn now_nanos(&self) -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos())
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SystemMonotonicClock {
    origin: std::time::Instant,
}

impl Default for SystemMonotonicClock {
    fn default() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

impl MonotonicClock for SystemMonotonicClock {
    fn now_millis(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FixedClock {
    pub now: u64,
}

impl Clock for FixedClock {
    fn now_unix(&self) -> u64 {
        self.now
    }
}

/// Fixed clock with a sub-second instant, for tests that assert millisecond
/// precision survives the seam.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub struct SubSecondFixedClock {
    pub now: u64,
    pub nanos: u128,
}

#[cfg(test)]
impl Clock for SubSecondFixedClock {
    fn now_unix(&self) -> u64 {
        self.now
    }

    fn now_nanos(&self) -> u128 {
        self.nanos
    }
}

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct FixedMonotonicClock {
    pub now: u64,
}

impl MonotonicClock for FixedMonotonicClock {
    fn now_millis(&self) -> u64 {
        self.now
    }
}

/// Resolved process dependencies passed to effect interpreters. New effectful
/// paths should accept this value rather than reading ambient process state.
#[derive(Clone)]
#[allow(dead_code)]
pub struct RuntimeAuthority {
    pub host: HostAuthority,
    pub clock: Arc<dyn Clock>,
    pub monotonic: Arc<dyn MonotonicClock>,
}

#[allow(dead_code)]
impl RuntimeAuthority {
    pub fn resolve() -> Self {
        Self {
            host: HostAuthority::resolve(),
            clock: Arc::new(SystemClock),
            monotonic: Arc::new(SystemMonotonicClock::default()),
        }
    }

    #[cfg(test)]
    pub fn for_test(home: &str, now: u64) -> Self {
        Self {
            host: HostAuthority::for_test(home),
            clock: Arc::new(FixedClock { now }),
            monotonic: Arc::new(FixedMonotonicClock { now }),
        }
    }

    pub fn now_unix(&self) -> u64 {
        self.clock.now_unix()
    }

    /// Wall time as a chrono `DateTime`, read from the INJECTED clock.
    ///
    /// bd-lf1u: a durable leaf that stamps DATA with a timestamp must not call
    /// `chrono::Utc::now()` — on replay the stamped value would differ from
    /// the original run's. This is the one conversion, so the clock read stays
    /// in the authority layer and the leaf keeps a single injected source.
    ///
    /// Second resolution is deliberate: this stamps evidence rows, not
    /// ordering keys. Anything needing sub-second distinctness uses
    /// `clock.now_nanos()` directly (see the `Clock` doc comment).
    pub fn now_datetime(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(self.clock.now_unix() as i64, 0)
            .unwrap_or(chrono::DateTime::UNIX_EPOCH)
    }
}

impl HostAuthority {
    /// Resolve process authority once per process. Cloning the snapshot is
    /// cheap; re-reading environment and process paths at each effect site is
    /// precisely the ambient-authority drift this seam prevents.
    pub fn resolve() -> Self {
        static RESOLVED: std::sync::OnceLock<HostAuthority> = std::sync::OnceLock::new();
        RESOLVED.get_or_init(Self::resolve_uncached).clone()
    }

    fn resolve_uncached() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("flywheel"));
        let typesafe_api_key = std::env::var("TYPESAFE_API_KEY")
            .ok()
            .filter(|key| !key.trim().is_empty());
        Self {
            home,
            cwd,
            exe,
            typesafe_api_key,
        }
    }

    #[cfg(test)]
    pub fn for_test(home: &str) -> Self {
        Self {
            home: home.into(),
            cwd: std::path::PathBuf::from("/tmp/fw-test"),
            exe: std::path::PathBuf::from("flywheel"),
            typesafe_api_key: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_constructs_without_env_mutation() {
        let a = HostAuthority::for_test("/tmp/fw-home");
        assert_eq!(a.home, "/tmp/fw-home");
        assert!(a.typesafe_api_key.is_none());
    }

    #[test]
    fn resolve_never_panics_without_env() {
        let a = HostAuthority::resolve();
        assert_ne!(a.home, "");
    }

    #[test]
    fn runtime_authority_uses_injected_clock() {
        let authority = RuntimeAuthority::for_test("/tmp/fw-home", 42);
        assert_eq!(authority.now_unix(), 42);
        assert_eq!(authority.host.cwd, std::path::Path::new("/tmp/fw-test"));
        assert_eq!(authority.monotonic.now_millis(), 42);
    }

    /// Every site that answers "who am I" reads `--as` then `AGENT_NAME`.
    /// The old env names and the config name do not supply a pin.
    #[test]
    fn identity_ladder_is_shared_by_every_resolving_site() {
        let env = |k: &str| match k {
            "TORON_AGENT" => Some("ToronPin".to_string()),
            "FLYWHEEL_MAIL_AS" => Some("MailAsPin".to_string()),
            "AGENT_NAME" => Some("AgentNamePin".to_string()),
            _ => None,
        };
        assert_eq!(
            select_agent_identity(None, &env).as_deref(),
            Some("AgentNamePin")
        );
        assert_eq!(
            crate::comms_send::sender_token(None, &env).unwrap(),
            "AgentNamePin"
        );
        assert_eq!(
            crate::cmd::doorbell::resolve_as_pin(None, &env).as_deref(),
            Some("AgentNamePin")
        );
    }

    #[test]
    fn reservation_identity_selection_matches_guard_order() {
        let env = |k: &str| match k {
            "TORON_AGENT" => Some("Toron".into()),
            "FLYWHEEL_MAIL_AS" => Some("MailAs".into()),
            "AGENT_NAME" => Some("AgentName".into()),
            _ => None,
        };
        assert_eq!(
            select_agent_identity(Some("Explicit"), &env).as_deref(),
            Some("Explicit")
        );
        assert_eq!(
            select_agent_identity(None, &env).as_deref(),
            Some("AgentName")
        );
        let only_old = |k: &str| match k {
            "TORON_AGENT" => Some("Toron".into()),
            "FLYWHEEL_MAIL_AS" => Some("MailAs".into()),
            _ => None,
        };
        assert_eq!(select_agent_identity(None, &only_old), None);
        let blank = |k: &str| match k {
            "AGENT_NAME" => Some("  ".into()),
            _ => None,
        };
        assert_eq!(select_agent_identity(None, &blank), None);
        assert_eq!(select_agent_identity(None, &|_| None), None);
    }

    /// bd-lf1u: `now_datetime` must DERIVE from the injected clock, not from
    /// the ambient one.
    ///
    /// The leaf-body guard can only prove the leaf stopped calling
    /// `chrono::Utc::now()` directly. That is a source-shape fact, and it was
    /// proven insufficient here: rewriting `now_datetime` to call
    /// `SystemTime::now()` behind the injection point left every bd-lf1u test
    /// green, because the ambient read had simply moved one call away. So the
    /// property under test is behavioural — a fixed clock yields THAT instant,
    /// and two different fixed clocks yield two different values — which is
    /// what actually distinguishes injected time from wall time.
    #[test]
    fn bd_lf1u_now_datetime_derives_from_the_injected_clock() {
        let early = RuntimeAuthority::for_test("/tmp/fw-home", 1_000_000_000);
        let late = RuntimeAuthority::for_test("/tmp/fw-home", 1_700_000_000);

        let a = early.now_datetime();
        let b = late.now_datetime();

        assert_eq!(
            a.timestamp(),
            1_000_000_000,
            "now_datetime must return the injected instant, not the wall clock"
        );
        assert_eq!(b.timestamp(), 1_700_000_000);
        assert_ne!(
            a, b,
            "two injected clocks must produce two different timestamps; equal values \
             mean the injected clock is being ignored and ambient time is winning"
        );

        assert_eq!(
            a.timestamp() as u64,
            early.now_unix(),
            "now_datetime and now_unix must read the SAME clock"
        );

        assert_eq!(
            a.to_rfc3339(),
            "2001-09-09T01:46:40+00:00",
            "the conversion must be a real calendar conversion of the injected instant"
        );
    }
    /// A pane's seat as the seat record knows it, stamped on this process.
    fn enter_seat(project: &str, pin: &str) {
        let id = crate::seat_record::ensure(&crate::config::state_dir(), project, pin, None)
            .expect("seat record");
        unsafe {
            std::env::set_var("FLYWHEEL_PANE", "1");
            std::env::set_var(crate::seat_record::SEAT_ENV, id);
        }
    }

    fn leave_pane() {
        unsafe {
            std::env::remove_var("FLYWHEEL_PANE");
            std::env::remove_var(crate::seat_record::SEAT_ENV);
            std::env::remove_var("AGENT_NAME");
        }
    }

    /// bd-0uzrq.6: a crew seat may not replace the fleet's binary or bounce
    /// its daemons; the captain's seat, `--operator`, and the operator's own
    /// shell may. The seat record decides who the pane is, not AGENT_NAME.
    #[test]
    fn a_crew_seat_may_not_install_or_bounce_the_fleet() {
        let _g = crate::config::test_state_home();
        let cfg = crate::config::Config::default();
        let project = format!("fleet-guard-{}", std::process::id());
        let mailbox = crate::mail::comms_mailbox().expect("mailbox");
        let rt = crate::mail::runtime().expect("runtime");
        rt.block_on(mailbox.set_captain_alias(&project, "CaptainPin"))
            .expect("bind the captain");

        enter_seat(&project, "CrewPin");
        unsafe { std::env::set_var("AGENT_NAME", "CaptainPin") };
        let err = super::guard_fleet_mutation(&cfg, Some(&project), false, "stack install")
            .expect_err("a crew seat is refused, whatever AGENT_NAME says");
        assert!(
            format!("{err}").contains("CrewPin is a crew pin"),
            "the refusal names the seat's own pin: {err}"
        );
        super::guard_fleet_mutation(&cfg, Some(&project), true, "stack install")
            .expect("--operator may install");

        enter_seat(&project, "CaptainPin");
        super::guard_fleet_mutation(&cfg, Some(&project), false, "stack install")
            .expect("the captain's seat may install");

        // No captain bound for the project: nobody can vouch for the seat.
        let unowned = format!("fleet-guard-unowned-{}", std::process::id());
        enter_seat(&unowned, "CrewPin");
        let err = super::guard_fleet_mutation(&cfg, Some(&unowned), false, "doorbell stop")
            .expect_err("no captain means no crew permission");
        assert!(
            format!("{err}").contains("no captain is bound"),
            "the refusal names the missing captain: {err}"
        );

        leave_pane();
        unsafe { std::env::set_var("AGENT_NAME", "CrewPin") };
        super::guard_fleet_mutation(&cfg, Some(&project), false, "stack install")
            .expect("outside every pane is the operator's shell");
        leave_pane();
    }

    /// bd-0uzrq.24: a pane with no seat, or a seat the record does not know,
    /// does not inherit the operator's permission; `--operator` stays the one
    /// deliberate escape.
    #[test]
    fn a_pane_without_a_known_seat_may_not_mutate_the_fleet() {
        let _g = crate::config::test_state_home();
        let cfg = crate::config::Config::default();
        let project = format!("fleet-guard-pane-{}", std::process::id());
        assert!(
            std::env::var_os("FLYWHEEL_PANE").is_none()
                && std::env::var_os(crate::seat_record::SEAT_ENV).is_none(),
            "the sandbox scrubs a leaked pane"
        );
        unsafe { std::env::set_var("FLYWHEEL_PANE", "1") };
        let err = super::guard_fleet_mutation(&cfg, Some(&project), false, "stack install")
            .expect_err("a pane with no seat is refused");
        assert!(format!("{err}").contains("carries no seat"), "{err}");

        unsafe { std::env::set_var(crate::seat_record::SEAT_ENV, "seat_unknown") };
        let err = super::guard_fleet_mutation(&cfg, Some(&project), false, "stack install")
            .expect_err("an unknown seat is refused");
        assert!(format!("{err}").contains("not in the seat record"), "{err}");

        super::guard_fleet_mutation(&cfg, Some(&project), true, "stack install")
            .expect("--operator is the explicit escape, pane or not");
        leave_pane();
        super::guard_fleet_mutation(&cfg, Some(&project), false, "stack install")
            .expect("outside a pane is the operator's shell");
    }
    #[test]
    fn fixed_clock_now_micros_is_derived_from_the_injected_instant() {
        let clock = SubSecondFixedClock {
            now: 1_700_000_000,
            nanos: 1_700_000_000_987_654_321,
        };
        assert_eq!(clock.now_micros(), 1_700_000_000_987_654);
    }
}
