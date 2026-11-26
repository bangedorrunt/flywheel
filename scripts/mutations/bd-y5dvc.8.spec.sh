# Sourced by scripts/verify-mutations.sh. bd-y5dvc.8 (FC3).
# One mutation per needle family plus an ALLOW-count drift. All edits land in
# scanned production files, never in the fence or its fixture strings.

CARGO_ARGS=(-p flywheel --test host_clock_fence)
TEST_FILTER=(
    production_hosts_use_injected_clocks
    allowlist_counts_are_exact
    cron_pass_fire_decision_follows_the_held_clock
)

# SystemTime family: a new direct wall-clock read in a scanned file that has
# no SYSTEMTIME allowlist row.
mutation "FC3-R1  new SystemTime read is not allowlisted" \
    file=src/supervisor_host.rs \
    expect=production_hosts_use_injected_clocks \
    find='    chrono::Utc::now().timestamp_millis().max(0) as u64' \
    replace='    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64'

# Wrapper family: unix_now( is a direct read unless reached through '.'.
mutation "FC3-R2  new unix_now read is not allowlisted" \
    file=src/coalition.rs \
    expect=production_hosts_use_injected_clocks \
    find='            created_at: crate::state::now_iso(),
            status: "active".into(),' \
    replace='            created_at: crate::state::now_iso(),
            status: "active unix_now(".into(),'

# Utc::now family in a scanned file with no Utc allowlist row.
mutation "FC3-R3  new Utc::now read is not allowlisted" \
    file=src/coalition.rs \
    expect=production_hosts_use_injected_clocks \
    find='            created_at: crate::state::now_iso(),
            status: "active".into(),' \
    replace='            created_at: crate::state::now_iso(),
            status: "active Utc::now".into(),'

# Instant family in a scanned file with no Instant allowlist row.
mutation "FC3-R4  new Instant read is not allowlisted" \
    file=src/coalition.rs \
    expect=production_hosts_use_injected_clocks \
    find='            created_at: crate::state::now_iso(),
            status: "active".into(),' \
    replace='            created_at: crate::state::now_iso(),
            status: "active Instant::now".into(),'

# now_ms( wrapper family (not reached through '.').
mutation "FC3-R6  new now_ms read is not allowlisted" \
    file=src/coalition.rs \
    expect=production_hosts_use_injected_clocks \
    find='            created_at: crate::state::now_iso(),
            status: "active".into(),' \
    replace='            created_at: crate::state::now_iso(),
            status: "active now_ms(".into(),'

# now_unix( wrapper family (not reached through '.').
mutation "FC3-R7  new now_unix read is not allowlisted" \
    file=src/coalition.rs \
    expect=production_hosts_use_injected_clocks \
    find='            created_at: crate::state::now_iso(),
            status: "active".into(),' \
    replace='            created_at: crate::state::now_iso(),
            status: "active now_unix(".into(),'

# Counted ALLOW row must drift red when an allowed occurrence disappears.
mutation "FC3-R5  ALLOW count drifts when an allowed read disappears" \
    file=src/coalition.rs \
    expect=allowlist_counts_are_exact \
    find='            toron_core::nostr::Timestamp::now(),' \
    replace='            toron_core::nostr::Timestamp::from_secs(0),'

# The cron pass must take its instant from the held clock, not unix_ms().
mutation "FC3-R8  cron pass falls back to the wall clock" \
    file=src/cron.rs \
    expect=cron_pass_fire_decision_follows_the_held_clock \
    find='fn held_cron_ms(clock: &Arc<dyn Clock>) -> u64 {
    (clock.now_micros() / 1000) as u64
}' \
    replace='fn held_cron_ms(_clock: &Arc<dyn Clock>) -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}'
