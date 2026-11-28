# Sourced by scripts/verify-mutations.sh.
# bd-vg7wu: the pi verifier must report the pid stamped by the plugin's load
# marker. Dropping it leaves the live kill step with no pid to kill.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(pi_receipt_carries_the_live_load_marker_pid)

mutation "M1 pi receipt drops the marker pid" \
    file=src/events_proof.rs \
    expect=pi_receipt_carries_the_live_load_marker_pid \
    find=$'            path: legacy_file.display().to_string(),\n            pid: Some(pid),' \
    replace=$'            path: legacy_file.display().to_string(),\n            pid: None,'

mutation "M2 pi marker liveness ignored" \
    file=src/events_proof.rs \
    expect=pi_receipt_carries_the_live_load_marker_pid \
    find=$'    if !crate::daemon::process_alive(pid as u32) {\n        bail!("pi_extension load marker pid {pid} is not alive");' \
    replace=$'    if pid == u64::MAX {\n        bail!("pi_extension load marker pid {pid} is not alive");'
