# Sourced by scripts/verify-mutations.sh.
# bd-r07zr: a retired project must stop every dispatcher it owns and must
# leave a durable marker that lazy heal refuses to arm.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(
    bd_r07zr_retired_project_tests
    kill_retires_the_doorbell_only_when_the_last_seat_goes
)

mutation "M1 retire leaves no marker" \
    file=src/doorbell.rs \
    expect=retiring_a_project_stops_every_door_and_marks_the_project_retired \
    find=$'    mark_project_retired(state_dir, project)?;\n    let doors = project_dispatchers(state_dir, project);' \
    replace=$'    let doors = project_dispatchers(state_dir, project);'

mutation "M2 retire keeps a session door alive" \
    file=src/doorbell.rs \
    expect=retiring_a_project_stops_every_door_and_marks_the_project_retired \
    find=$'    for (ws, _) in &doors {\n        stop_and_wait(state_dir, ws)?;\n    }' \
    replace=$'    for (ws, _) in &doors {\n        let _ = ws;\n    }'

mutation "M3 lazy heal ignores the retired marker" \
    file=src/doorbell.rs \
    expect=a_retired_project_refuses_to_arm_a_dispatcher \
    find='    if project_retired(state_dir, project) {' \
    replace='    if false {'

mutation "M4 kill retires the doorbell on a single-seat kill" \
    file=src/main.rs \
    expect=kill_retires_the_doorbell_only_when_the_last_seat_goes \
    find='    reap_crews || config::registry_after_captain_death(registry, captain_pin, policy).is_empty()' \
    replace='    true'
