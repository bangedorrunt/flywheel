#!/usr/bin/env bash
# bd-wake-soak-a1st0: the soak report must count one lost, one doubled and one
# late wake from toron serve's wake log, and one note typed into a non-empty
# prompt from the end-of-run pane capture.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/soak-report-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

# fixture <dir> <schedule-json> <wake-lines-json> [panes-json]: times in seconds
# after a fixed base; wake lines are [t, path, seat, corr].
fixture() {
    mkdir -p "$1/wake"
    python3 - "$@" <<'PY'
import json, os, sys
root, schedule, lines = sys.argv[1], json.loads(sys.argv[2]), json.loads(sys.argv[3])
base = 1_765_411_200  # 2025-12-11T00:00:00Z
with open(os.path.join(root, "schedule.jsonl"), "w", encoding="utf-8") as f:
    for wake, at, seat in schedule:
        f.write(json.dumps({"id": wake, "due_us": (base + at) * 1_000_000, "seat": seat}) + "\n")
with open(os.path.join(root, "wake", "2025-12-11.jsonl"), "w", encoding="utf-8") as f:
    for at, path, seat, corr in lines:
        row = {"t": (base + at) * 1000, "path": path, "seat": seat}
        if corr:
            row["corr"] = corr
        f.write(json.dumps(row) + "\n")
if len(sys.argv) > 4:
    open(os.path.join(root, "panes.json"), "w").write(sys.argv[4])
PY
}

REPORT="$TMP/report"
fixture "$REPORT" \
    '[["wake-0001",0,"SoakPi1"],["wake-0002",0,"SoakPi2"],["wake-0003",0,"SoakOc1"],["wake-0004",0,"SoakOc2"]]' \
    '[[5,"fallback","SoakPi1",null],[2,"events-stream","SoakOc1","m3"],[4,"events-stream","SoakOc1","m3"],[125,"events-stream","SoakOc2","m4"]]' \
    '{"pins":[{"pin":"SoakPi1","lines":["soak> typed [wake from toron] when you are free"]}]}'

out="$(bash "$ROOT/scripts/soak.sh" --report "$REPORT")" || fail "the report exited nonzero: $out"
json_out="$(printf '%s\n' "$out" | sed '$d')"
python3 - "$json_out" <<'PY' || fail "the report counts are wrong"
import json, sys
doc = json.loads(sys.argv[1])
want = {
    "expected": 4,
    "lost": ["wake-0002"],
    "doubled": ["SoakOc1 m3"],
    "late": ["wake-0004"],
    "mistyped": ["SoakPi1"],
}
for key, value in want.items():
    if doc[key] != value:
        raise SystemExit(f"{key}: want {value}, got {doc[key]}")
if doc["per_hour"]["lost"] != 1.0:
    raise SystemExit(f"per_hour.lost: {doc['per_hour']}")
PY
pass "one lost, one doubled, one late and one mistyped wake are counted"

case "$out" in
    *"soak: expected 4, lost 1, doubled 1, late 1, mistyped 1;"*) ;;
    *) fail "summary line missing: $out" ;;
esac
pass "the one-line summary names every count"

CLEAN="$TMP/clean"
fixture "$CLEAN" \
    '[["wake-0001",0,"SoakPi1"],["wake-0002",10,"SoakPi1"]]' \
    '[[300,"fallback","SoakPi1",null]]' \
    '{"pins":[{"pin":"SoakPi1","lines":["> [wake from toron] when you are free, call the toron next tool (2 new)"]}]}'
out="$(bash "$ROOT/scripts/soak.sh" --report "$CLEAN")" || fail "the clean report exited nonzero: $out"
case "$out" in
    *"soak: expected 2, lost 0, doubled 0, late 0, mistyped 0;"*) ;;
    *) fail "a clean run was reported dirty: $out" ;;
esac
pass "one held typed note covering two mails is a clean run"
