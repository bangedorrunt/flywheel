# Sourced by scripts/verify-mutations.sh.
# bd-444rr: a stale plugin marker must fail verification instead of blessing
# a dead or foreign host as a connected client.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(events_proof::tests::v1_verifier_rejects_marker_with_no_live_host events_proof::tests::v1_verifier_rejects_marker_predating_the_seat)

mutation "M1 no-live-host gate removed" \
    file=src/events_proof.rs \
    expect=events_proof::tests::v1_verifier_rejects_marker_with_no_live_host \
    find=$'        bail!(\n            "{plugin} load marker {} names no live plugin host ({detail})",\n            marker_path.display()\n        );' \
    replace=$'        let _ = (&pid_alive, &ppid_alive, &detail);'

mutation "M2 stale-marker gate removed" \
    file=src/events_proof.rs \
    expect=events_proof::tests::v1_verifier_rejects_marker_predating_the_seat \
    find=$'        bail!(\n            "{plugin} load marker started {} predates the seat start — a stale host from a previous run, not this seat\'s live client",\n            started.to_rfc3339()\n        );' \
    replace=$'        let _ = started.to_rfc3339();'
