#!/usr/bin/env bash
# bd-4z7mb follow-up: `e2e-live.sh --five --dry-run` must PRINT the plan and
# touch nothing. Fixtures only: a fake rex and cargo on PATH, a temp HOME/XDG,
# deny-shims so nothing can reach the operator's launchd/systemd even by mistake.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/e2e-live-dry.XXXXXX")"
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }
GUARD_ONLY=0
[ "${1:-}" != "--guard" ] || GUARD_ONLY=1

mkdir -p "$TMP/bin" "$TMP/home" "$TMP/xdg"
# Deny-shims first, so a dry run that tried to boot anything is caught loudly.
for shim in launchctl systemctl; do
    printf '#!/usr/bin/env bash\necho "SHIM %s $*" >>"$E2E_DRY_SHIM_LOG"\nexit 1\n' "$shim" >"$TMP/bin/$shim"
    chmod +x "$TMP/bin/$shim"
done
# Fake rex: records every call, and answers `new` with the REAL shape of
# `session.create`'s output (rex api describe session.create --json:
# session_id + initial_windows[{window_id, block_ids[]}]), so the parse below is
# witnessed against the contract rather than a guess.
printf '#!/usr/bin/env bash
echo "rex $*" >>"%s"
if [ "$1" = new ]; then
  cat <<JSON
{"session_id":"sess-abc123","initial_windows":[{"window_id":"win-1","block_ids":["blk-9"],"revision":1}]}
JSON
fi
# bd-0jaqn wake-B: the rename is verified against the session it was just
# created in (block ls -s <id> --json, real shape), so the fixture answers it.
if [ "$1" = block ] && [ "$2" = ls ]; then
  cat <<JSON
{"blocks":[{"block_id":"blk-9","label":"shell","creator_name":"com.superlogical.terminal","flavor":"com.superlogical.terminal.shell","host_id":"host-1","placement":"placed","window_id":"win-1","layer_id":"layer-1"}]}
JSON
fi
exit 0
' "$TMP/rex.log" >"$TMP/bin/rex"
chmod +x "$TMP/bin/rex"
printf '#!/usr/bin/env bash\necho "cargo $*" >>"%s"\nexit 0\n' "$TMP/cargo.log" >"$TMP/bin/cargo"
chmod +x "$TMP/bin/cargo"
# bd-833ya: a fake flywheel that records the cleanup verb and deregisters the
# throwaway project, so the witness can assert no project survives the run.
printf '#!/usr/bin/env bash
echo "flywheel $*" >>"%s"
if [ "$1" = kill ]; then
  rm -f "$XDG_STATE_HOME/flywheel/agents/$2.json"
fi
exit 0
' "$TMP/flywheel.log" >"$TMP/bin/flywheel"
chmod +x "$TMP/bin/flywheel"

# bd-833ya: a live project name must abort before any session is created.
guard_witness() {
    : >"$TMP/rex.log"
    : >"$TMP/flywheel.log"
    : >"$TMP/shims.log"
    local guard_out
    guard_out="$(HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg/config" XDG_DATA_HOME="$TMP/xdg/data" \
        XDG_STATE_HOME="$TMP/xdg/state" XDG_RUNTIME_DIR="$TMP/xdg/run" \
        E2E_DRY_SHIM_LOG="$TMP/shims.log" PATH="$TMP/bin:$PATH" \
        FLYWHEEL_LIVE_E2E=1 FLYWHEEL_LIVE_SESSION="guard-session" FLYWHEEL_LIVE_PIN="GuardPin" \
        FLYWHEEL_LIVE_PROJECT="flywheel" TORON_BIN="$TMP/bin/cargo" \
        bash "$ROOT/scripts/e2e-live-five.sh" --selftest 2>&1)" &&
        fail "a live project name must be refused: $guard_out"
    case "$guard_out" in
        *"FLYWHEEL_LIVE_PROJECT must be"*) ;;
        *) fail "the guard must name the refused variable: $guard_out" ;;
    esac
    [ ! -s "$TMP/rex.log" ] || fail "the guard must abort before any spawn: $(cat "$TMP/rex.log")"
    [ ! -s "$TMP/flywheel.log" ] || fail "the guard must never call flywheel kill: $(cat "$TMP/flywheel.log")"
    [ ! -s "$TMP/shims.log" ] || fail "the guard must never reach the supervisor tools: $(cat "$TMP/shims.log")"
    pass "a live project name is refused before any spawn or kill"
}

if [ "$GUARD_ONLY" = 1 ]; then
    guard_witness
    echo "ok"
    exit 0
fi

out="$(HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg/config" XDG_DATA_HOME="$TMP/xdg/data" \
    XDG_STATE_HOME="$TMP/xdg/state" XDG_RUNTIME_DIR="$TMP/xdg/run" \
    E2E_DRY_SHIM_LOG="$TMP/shims.log" \
    PATH="$TMP/bin:$PATH" \
    FLYWHEEL_LIVE_SESSION="dry-session" FLYWHEEL_LIVE_PIN="DryPin" \
    bash "$ROOT/scripts/e2e-live.sh" --five --dry-run 2>&1)" || fail "dry run must exit 0: $out"

for needle in "dry-session" "tests/live_adr0027_toron_flags.rs" "tests/live_collab_patterns.rs" \
    "tests/live_doorbell_operator_guard.rs" "tests/live_event_poll_parity.rs" \
    "tests/live_serialize_worktree.rs" "FLYWHEEL_LIVE_E2E=1" "receipt:"; do
    case "$out" in
        *"$needle"*) ;;
        *) fail "the dry run must print $needle: $out" ;;
    esac
done
pass "the dry run prints the session, the five suites, the env and the receipt"

[ ! -s "$TMP/rex.log" ] || fail "a dry run must never call rex: $(cat "$TMP/rex.log")"
pass "a dry run creates no session (rex was never called)"

[ ! -s "$TMP/shims.log" ] || fail "a dry run reached launchctl/systemctl: $(cat "$TMP/shims.log")"
pass "a dry run never reaches the supervisor tools"

# bd-live-five-project-split-qwxvt: the plan must carry the run's project
# everywhere it names one; the old literal e2e-live-five must not survive.
plan_out="$(HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg/config" XDG_DATA_HOME="$TMP/xdg/data" \
    XDG_STATE_HOME="$TMP/xdg/state" XDG_RUNTIME_DIR="$TMP/xdg/run" \
    E2E_DRY_SHIM_LOG="$TMP/shims.log" PATH="$TMP/bin:$PATH" \
    FLYWHEEL_LIVE_PROJECT="e2e-live-x" FLYWHEEL_LIVE_SESSION="dry-x-session" \
    bash "$ROOT/scripts/e2e-live-five.sh" --dry-run 2>&1)" \
    || fail "the project dry run must exit 0: $plan_out"
for needle in "arrive e2e-live-x" "spawn e2e-live-x" "swarm status e2e-live-x"; do
    case "$plan_out" in
        *"$needle"*) ;;
        *) fail "the plan must name the run project in '$needle': $plan_out" ;;
    esac
done
for verb in "arrive" "spawn" "swarm status"; do
    case "$plan_out" in
        *"$verb e2e-live-five"*) fail "the plan still names the old literal project in $verb: $plan_out" ;;
    esac
done
pass "the dry run names the run project in arrive, spawn and status, never the old literal"

# --only narrows the plan to the named suites, so a failed suite reruns alone.
only_env=(HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg/config" XDG_DATA_HOME="$TMP/xdg/data"
    XDG_STATE_HOME="$TMP/xdg/state" XDG_RUNTIME_DIR="$TMP/xdg/run"
    E2E_DRY_SHIM_LOG="$TMP/shims.log" PATH="$TMP/bin:$PATH"
    FLYWHEEL_LIVE_PROJECT="e2e-live-x" FLYWHEEL_LIVE_SESSION="dry-only-session")
only_out="$(env "${only_env[@]}" bash "$ROOT/scripts/e2e-live-five.sh" --dry-run \
    --only tests/live_comms_matrix.rs --only tests/live_events_delivery.rs 2>&1)" \
    || fail "the --only dry run must exit 0: $only_out"
for needle in "tests/live_comms_matrix.rs" "tests/live_events_delivery.rs"; do
    case "$only_out" in
        *"$needle"*) ;;
        *) fail "--only must keep $needle: $only_out" ;;
    esac
done
case "$only_out" in
    *"tests/live_collab_patterns.rs"*) fail "--only must drop the suites it does not name: $only_out" ;;
esac
pass "--only plans only the named suites"

if bad_out="$(env "${only_env[@]}" bash "$ROOT/scripts/e2e-live-five.sh" --dry-run \
    --only tests/live_no_such_suite.rs 2>&1)"; then
    fail "--only with an unknown suite must fail: $bad_out"
fi
case "$bad_out" in
    *"tests/live_no_such_suite.rs"*) ;;
    *) fail "--only must name the unknown suite: $bad_out" ;;
esac
pass "--only refuses a suite the gate does not run"

guard_witness


# bd-833ya: seed the throwaway project's registration and supervisor unit, so
# cleanup is witnessed to remove both on a run that tears down its session.
if [ "$(uname -s)" = Darwin ]; then
    unit_file="$TMP/home/Library/LaunchAgents/dev.flywheel.doorbell.e2e-live-five.plist"
else
    unit_file="$TMP/home/.config/systemd/user/flywheel-doorbell-e2e-live-five.service"
fi
mkdir -p "$TMP/xdg/state/flywheel/agents" "$(dirname "$unit_file")"
printf '[]\n' >"$TMP/xdg/state/flywheel/agents/e2e-live-five.json"
printf '<plist/>\n' >"$unit_file"

# --selftest drives the create + parse + teardown against the fake rex, so the
# session.create JSON parse is witnessed without a live server.
self_out="$(HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg/config" XDG_DATA_HOME="$TMP/xdg/data" \
    XDG_STATE_HOME="$TMP/xdg/state" XDG_RUNTIME_DIR="$TMP/xdg/run" \
    E2E_DRY_SHIM_LOG="$TMP/shims.log" PATH="$TMP/bin:$PATH" \
    FLYWHEEL_LAUNCHCTL=off \
    FLYWHEEL_LIVE_E2E=1 FLYWHEEL_LIVE_SESSION="self-session" TORON_BIN="$TMP/bin/cargo" \
    bash "$ROOT/scripts/e2e-live-five.sh" --selftest 2>&1)" || fail "selftest must exit 0: $self_out"
case "$self_out" in
    *"session=sess-abc123 block=blk-9"*) ;;
    *) fail "the parse must read session_id and the first block id: $self_out" ;;
esac
pass "session.create's JSON is parsed into the session and block ids"

grep -q "rex new self-session --json" "$TMP/rex.log" || fail "rex new must be by label: $(cat "$TMP/rex.log")"
grep -q "rex kill self-session" "$TMP/rex.log" || fail "the session must be torn down: $(cat "$TMP/rex.log")"
pass "the session is created by label and killed by label"

grep -q "flywheel kill e2e-live-five --force --force-working --reap-crews" "$TMP/flywheel.log" \
    || fail "cleanup must retire the throwaway project: $(cat "$TMP/flywheel.log")"
[ ! -e "$TMP/xdg/state/flywheel/agents/e2e-live-five.json" ] \
    || fail "the throwaway project must not survive the run"
pass "cleanup deregisters the throwaway project"

if [ "$(uname -s)" = Darwin ]; then
    supervisor_stop='launchctl bootout gui/.*/dev.flywheel.doorbell.e2e-live-five'
else
    supervisor_stop='systemctl --user disable --now flywheel-doorbell-e2e-live-five.service'
fi
grep -q "$supervisor_stop" "$TMP/shims.log" \
    || fail "cleanup must boot out the throwaway supervisor: $(cat "$TMP/shims.log")"
[ ! -e "$unit_file" ] \
    || fail "the throwaway supervisor unit must be removed"
pass "cleanup boots out and removes the throwaway doorbell unit"

mkdir -p "$TMP/bin-survivor"
cat >"$TMP/bin-survivor/launchctl" <<'SH'
#!/usr/bin/env bash
[ "$1" = list ] && echo "123 0 dev.flywheel.doorbell.e2e-live-five-${FLYWHEEL_RUN_ID:-self}"
exit 0
SH
chmod +x "$TMP/bin-survivor/launchctl"
if surv_out="$(HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg/config" XDG_DATA_HOME="$TMP/xdg/data" \
    XDG_STATE_HOME="$TMP/xdg/state" XDG_RUNTIME_DIR="$TMP/xdg/run" \
    E2E_DRY_SHIM_LOG="$TMP/shims.log" PATH="$TMP/bin-survivor:$TMP/bin:$PATH" \
    FLYWHEEL_LAUNCHCTL="$TMP/bin-survivor/launchctl" \
    FLYWHEEL_LIVE_E2E=1 FLYWHEEL_LIVE_SESSION="self-session" TORON_BIN="$TMP/bin/cargo" \
    bash "$ROOT/scripts/e2e-live-five.sh" --selftest 2>&1)"; then
    fail "a unit still loaded after teardown must fail the run: $surv_out"
fi
case "$surv_out" in
    *"survivors after teardown"*"dev.flywheel.doorbell.e2e-live-five"*) ;;
    *) fail "the survivor check must name the leftover unit: $surv_out" ;;
esac
pass "a unit that outlives teardown fails the run"

# bd-selftest-sees-other-runs-15q4b: a survivor under ANOTHER run's fw-run root
# is not ours; one under THIS run's root is.
cat >"$TMP/bin/e2e-live-five-decoy" <<'SH'
#!/bin/sh
sleep 60
SH
chmod +x "$TMP/bin/e2e-live-five-decoy"
self_run_id="run-id-$$"
self_tmp="$TMP/self-run"
other_root="$TMP/other-run/fw-run-other-$$"
mkdir -p "$other_root" "$self_tmp/fw-run-$self_run_id"
(cd "$other_root" && exec "$TMP/bin/e2e-live-five-decoy") &
other_pid=$!
sleep 0.2
if out="$(HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg/config" XDG_DATA_HOME="$TMP/xdg/data" \
    XDG_STATE_HOME="$TMP/xdg/state" XDG_RUNTIME_DIR="$TMP/xdg/run" \
    E2E_DRY_SHIM_LOG="$TMP/shims.log" PATH="$TMP/bin:$PATH" \
    FLYWHEEL_LAUNCHCTL=off FLYWHEEL_RUN_ID="$self_run_id" TMPDIR="$self_tmp" \
    FLYWHEEL_LIVE_E2E=1 FLYWHEEL_LIVE_SESSION="self-session" TORON_BIN="$TMP/bin/cargo" \
    bash "$ROOT/scripts/e2e-live-five.sh" --selftest 2>&1)"; then
    :
else
    kill "$other_pid" 2>/dev/null || true
    wait "$other_pid" 2>/dev/null || true
    fail "a survivor under another run's root must not fail the selftest: $out"
fi
kill "$other_pid" 2>/dev/null || true
wait "$other_pid" 2>/dev/null || true
pass "a survivor under another run's root is not ours"

mkdir -p "$self_tmp/fw-run-$self_run_id"
(cd "$self_tmp/fw-run-$self_run_id" && exec "$TMP/bin/e2e-live-five-decoy") &
own_pid=$!
sleep 0.2
if out="$(HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg/config" XDG_DATA_HOME="$TMP/xdg/data" \
    XDG_STATE_HOME="$TMP/xdg/state" XDG_RUNTIME_DIR="$TMP/xdg/run" \
    E2E_DRY_SHIM_LOG="$TMP/shims.log" PATH="$TMP/bin:$PATH" \
    FLYWHEEL_LAUNCHCTL=off FLYWHEEL_RUN_ID="$self_run_id" TMPDIR="$self_tmp" \
    FLYWHEEL_LIVE_E2E=1 FLYWHEEL_LIVE_SESSION="self-session" TORON_BIN="$TMP/bin/cargo" \
    bash "$ROOT/scripts/e2e-live-five.sh" --selftest 2>&1)"; then
    kill "$own_pid" 2>/dev/null || true
    wait "$own_pid" 2>/dev/null || true
    fail "a survivor under the run's own root must fail the selftest: $out"
fi
case "$out" in
    *"survivors after teardown"*) ;;
    *) kill "$own_pid" 2>/dev/null || true; wait "$own_pid" 2>/dev/null || true; fail "the own-root survivor must be listed: $out" ;;
esac
kill "$own_pid" 2>/dev/null || true
wait "$own_pid" 2>/dev/null || true
pass "a survivor under the run's own root fails the run"

echo "ok"
