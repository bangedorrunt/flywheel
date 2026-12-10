#!/usr/bin/env bash
# bd-wake-soak-a1st0: the soak report must count one lost, one doubled and one
# late wake from recorded journal lines, and one wake typed into a non-empty
# prompt from the end-of-run pane capture.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/soak-report-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

REPORT="$TMP/report"
mkdir -p "$REPORT/journals"
python3 - "$REPORT" <<'PY'
import json, os, sys
from datetime import datetime, timedelta, timezone

root = sys.argv[1]
base = datetime(2026, 12, 11, tzinfo=timezone.utc)
due = int(base.timestamp() * 1e6)
with open(os.path.join(root, "schedule.jsonl"), "w", encoding="utf-8") as f:
    for wake in ("wake-0001", "wake-0002", "wake-0003", "wake-0004"):
        f.write(json.dumps({"id": wake, "due_us": due}) + "\n")

def row(seconds, wake):
    ts = (base + timedelta(seconds=seconds)).strftime("%Y-%m-%dT%H:%M:%SZ")
    return {"ts": ts, "actions": [{"Prompt": {"pin": "SoakPi1", "line": "[wake] soak " + wake}}]}

rows = [
    row(5, "wake-0001"),
    row(2, "wake-0003"),
    row(4, "wake-0003"),
    row(125, "wake-0004"),
]
with open(os.path.join(root, "journals", "doorbell-journal-soak.jsonl"), "w", encoding="utf-8") as f:
    for item in rows:
        f.write(json.dumps(item) + "\n")
json.dump({"pins": [{"pin": "SoakPi1", "lines": ["soak> typed soak wake-0001"]}]},
          open(os.path.join(root, "panes.json"), "w"), indent=2)
PY

out="$(bash "$ROOT/scripts/soak.sh" --report "$REPORT")" || fail "the report exited nonzero: $out"
json_out="$(printf '%s\n' "$out" | sed '$d')"
python3 - "$json_out" <<'PY' || fail "the report counts are wrong"
import json, sys
doc = json.loads(sys.argv[1])
want = {
    "expected": 4,
    "lost": ["wake-0002"],
    "doubled": ["wake-0003"],
    "late": ["wake-0004"],
    "mistyped": ["wake-0001"],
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
mkdir -p "$CLEAN/journals"
python3 - "$CLEAN" <<'PY'
import json, os, sys
from datetime import datetime, timezone
root = sys.argv[1]
base = datetime(2026, 12, 11, tzinfo=timezone.utc)
due = int(base.timestamp() * 1e6)
with open(os.path.join(root, "schedule.jsonl"), "w", encoding="utf-8") as f:
    f.write(json.dumps({"id": "wake-0001", "due_us": due}) + "\n")
row = {"ts": base.strftime("%Y-%m-%dT%H:%M:%SZ"),
       "actions": [{"Prompt": {"pin": "SoakPi1", "line": "[wake] soak wake-0001"}}]}
with open(os.path.join(root, "journals", "j.jsonl"), "w", encoding="utf-8") as f:
    f.write(json.dumps(row) + "\n")
PY
out="$(bash "$ROOT/scripts/soak.sh" --report "$CLEAN")" || fail "the clean report exited nonzero: $out"
case "$out" in
    *"soak: expected 1, lost 0, doubled 0, late 0, mistyped 0;"*) ;;
    *) fail "a clean run was reported dirty: $out" ;;
esac
pass "a clean run reports zero anomalies"
