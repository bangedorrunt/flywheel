#!/usr/bin/env bash
# Sandbox test for scripts/stack.sh show_owner_status. Never touches live
# launchd: launchctl is a stub and the state dir is a temp XDG_STATE_HOME.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/stack-owner-status.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$TMP/bin" "$TMP/home" "$TMP/state/flywheel/doorbell"
export PATH="$TMP/bin:$PATH"
export HOME="$TMP/home"
export XDG_STATE_HOME="$TMP/state"
unset FLYWHEEL_DOORBELL_OWNER

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

cat >"$TMP/bin/launchctl" <<'SH'
#!/usr/bin/env bash
printf '123\t0\tdev.flywheel.doorbell-owner\n'
SH
chmod +x "$TMP/bin/launchctl"

# shellcheck disable=SC1091
. "$ROOT/scripts/stack.sh"

lease="$XDG_STATE_HOME/flywheel/doorbell/owner-__owner__.json"
status() { bad=0; show_owner_status 2>&1; echo "bad=$bad"; }

out="$(status)"
grep -qF 'no lease' <<<"$out" && grep -qxF 'bad=1' <<<"$out" || fail "missing lease must fail: $out"
pass "a missing lease is reported and fails the check"

printf '{"heartbeat_unix": %s}\n' "$(date +%s)" >"$lease"
out="$(status)"
grep -qF 'unit loaded=yes, lease live' <<<"$out" && grep -qxF 'bad=0' <<<"$out" || fail "fresh lease: $out"
pass "a fresh lease reads live"

printf '{"heartbeat_unix": %s}\n' "$(( $(date +%s) - 300 ))" >"$lease"
out="$(status)"
grep -qF 'lease STALE' <<<"$out" && grep -qxF 'bad=1' <<<"$out" || fail "old lease: $out"
pass "an old lease reads stale"

out="$(FLYWHEEL_DOORBELL_OWNER=0 status)"
grep -qF 'switched off' <<<"$out" && grep -qxF 'bad=0' <<<"$out" || fail "rollback flag: $out"
pass "the rollback flag reports the owner switched off"

# Never installed (unit absent from launchd, no lease file ever): nothing to
# manage, so a fresh machine is not red. Installed-but-broken above stays red.
cat >"$TMP/bin/launchctl" <<'SH'
#!/usr/bin/env bash
printf ''
SH
rm -f "$lease"
out="$(status)"
grep -qF 'owner not installed' <<<"$out" && grep -qxF 'bad=0' <<<"$out" \
  || fail "never-installed owner must pass: $out"
pass "a never-installed owner is vacuous, not red"
echo ok
