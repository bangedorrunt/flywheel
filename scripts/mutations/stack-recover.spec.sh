# Sourced by scripts/verify-mutations.sh.
# bd-0uzrq.9: no doorbell health endpoint means no stale hosts (success).

CARGO_ARGS=(-p flywheel --test stack_recover)
TEST_FILTER=(stack_recover_script_cases)

mutation "R1  absent legacy daemon treated as failure" \
    file=scripts/stack.sh \
    expect=stack_recover_script_cases \
    find=$'  # No health endpoint, no hosts to replace: the doorbell runs inside\n  # flywheel, so only an explicit DOORBELL_URL names a probe target.\n  # Absence is success, not failure.\n  health="$(curl -fsS --max-time 2 "$DOORBELL_URL/health" 2>/dev/null)" || {\n    echo "no doorbell health at $DOORBELL_URL; nothing to replace"\n    return 0\n  }\n' \
    replace=$'  # No health endpoint, no hosts to replace: the doorbell runs inside\n  # flywheel, so only an explicit DOORBELL_URL names a probe target.\n  # Absence is success, not failure.\n  health="$(curl -fsS --max-time 2 "$DOORBELL_URL/health" 2>/dev/null)" || {\n    echo "no doorbell health at $DOORBELL_URL; nothing to replace"\n    return 1\n  }\n'
