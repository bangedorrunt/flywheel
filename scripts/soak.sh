#!/usr/bin/env bash
# Nightly wake soak (bd-wake-soak-a1st0). The captain runs the real soak;
# crews run --dry-run and the report test only.
#
#   scripts/soak.sh --dry-run          print the plan; create nothing
#   scripts/soak.sh --report <dir>     analyze a recorded run (test entry)
#   scripts/soak.sh --install-cron     copy the nightly entry (paused)
#   scripts/soak.sh                    run the soak (needs FLYWHEEL_LIVE_E2E=1)
#
# A run takes a private rex server and a sandbox toron daemon on spare ports,
# temp HOME/XDG/TORON_DATA_DIR, deny shims first on PATH, and five pi/opencode
# seats at harness-default. A driver sends mail, board posts and crew-done
# replies with known ids, restarting toron, the doorbell owner and rex in turn.
# The report joins the schedule with each seat journal and one end-of-run pane
# capture: lost, doubled, later than 60 s, and typed into a non-empty prompt.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=run-guard-lib.sh
. "$ROOT/scripts/run-guard-lib.sh"

MODE=run
REPORT_DIR=""
DRY=0
INSTALL=0
DURATION="${SOAK_DURATION_SECS:-3600}"
INTERVAL="${SOAK_INTERVAL_SECS:-120}"
RESTART_EVERY="${SOAK_RESTART_SECS:-300}"
CRON_SRC="$ROOT/scripts/wake-soak.cron.yaml"
CRON_DST="$ROOT/.flywheel/crons/wake-soak.yaml"

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) DRY=1 ;;
        --report) MODE=report; [ $# -ge 2 ] || { echo "soak: --report needs a dir" >&2; exit 2; }; REPORT_DIR="$2"; shift ;;
        --install-cron) INSTALL=1 ;;
        -h | --help) sed -n '2,17p' "$0"; exit 0 ;;
        *) echo "soak: unknown arg: $1" >&2; exit 2 ;;
    esac
    shift
done

die() { printf 'soak: %s\n' "$*" >&2; exit 2; }

report() { # dir -> JSON + one summary line
    python3 - "$1" <<'PY'
import json, os, re, sys
from datetime import datetime, timezone

root = sys.argv[1]
ID = re.compile(r"wake-[0-9]+")

def epoch(ts):
    try:
        return datetime.strptime(ts, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc).timestamp()
    except (TypeError, ValueError):
        return None

schedule = []
with open(os.path.join(root, "schedule.jsonl"), encoding="utf-8") as f:
    for raw in f:
        raw = raw.strip()
        if raw:
            row = json.loads(raw)
            schedule.append((row["id"], float(row["due_us"]) / 1e6))

wakes = {}
jdir = os.path.join(root, "journals")
for name in sorted(os.listdir(jdir)) if os.path.isdir(jdir) else []:
    if not name.endswith(".jsonl"):
        continue
    with open(os.path.join(jdir, name), encoding="utf-8", errors="replace") as f:
        for raw in f:
            try:
                row = json.loads(raw)
            except ValueError:
                continue
            ts = epoch(row.get("ts"))
            if ts is None:
                continue
            for action in row.get("actions") or []:
                prompt = action.get("Prompt") if isinstance(action, dict) else None
                if not isinstance(prompt, dict):
                    continue
                for wake in ID.findall(prompt.get("line") or ""):
                    wakes.setdefault(wake, []).append(ts)

lost, doubled, late = [], [], []
for wake, due in schedule:
    seen = wakes.get(wake, [])
    if not seen:
        lost.append(wake)
        continue
    if len(seen) > 1:
        doubled.append(wake)
    if max(seen) - due > 60:
        late.append(wake)

mistyped = []
panes = os.path.join(root, "panes.json")
if os.path.exists(panes):
    doc = json.load(open(panes, encoding="utf-8"))
    entries = doc.get("pins") if isinstance(doc, dict) and "pins" in doc else [doc]
    for entry in entries:
        for line in (entry.get("lines") or []) if isinstance(entry, dict) else []:
            for wake in ID.findall(line):
                if not line.strip().startswith("[wake]"):
                    mistyped.append(wake)

dues = [due for _, due in schedule]
span = (max(dues) - min(dues)) if len(dues) > 1 else 0
hours = max(1.0, span / 3600.0)
counts = {
    "expected": len(schedule),
    "lost": lost,
    "doubled": doubled,
    "late": late,
    "mistyped": mistyped,
}
counts["per_hour"] = {
    key: round(len(counts[key]) / hours, 2)
    for key in ("lost", "doubled", "late", "mistyped")
}
counts["hours"] = round(hours, 2)
print(json.dumps(counts, indent=2))
print(
    "soak: expected {expected}, lost {l}, doubled {d}, late {t}, mistyped {m}; "
    "per hour lost {pl}, doubled {pd}, late {pt}, mistyped {pm}".format(
        expected=len(schedule),
        l=len(lost),
        d=len(doubled),
        t=len(late),
        m=len(mistyped),
        pl=counts["per_hour"]["lost"],
        pd=counts["per_hour"]["doubled"],
        pt=counts["per_hour"]["late"],
        pm=counts["per_hour"]["mistyped"],
    )
)
PY
}

if [ "$MODE" = report ]; then
    [ -d "$REPORT_DIR" ] || die "report dir missing: $REPORT_DIR"
    report "$REPORT_DIR"
    exit 0
fi

run_guard_id || die "cannot mint a run id"

if [ "$INSTALL" = 1 ]; then
    [ -f "$CRON_SRC" ] || die "missing $CRON_SRC"
    mkdir -p "$(dirname "$CRON_DST")"
    cp "$CRON_SRC" "$CRON_DST"
    echo "soak: installed paused cron $CRON_DST (enable with: flywheel cron resume wake-soak)"
    exit 0
fi

REX_BIN="${REX_BIN:-$(command -v rex || true)}"
TORON_BIN="${TORON_BIN:-$(command -v toron || true)}"
FLYWHEEL_BIN="${FLYWHEEL_BIN:-$(command -v flywheel || true)}"
PORTS="$(python3 - <<'PY'
import socket
for _ in range(2):
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    print(s.getsockname()[1])
    s.close()
PY
)"
TORON_PORT="$(printf '%s\n' "$PORTS" | sed -n '1p')"
REX_PORT="$(printf '%s\n' "$PORTS" | sed -n '2p')"
SEATS=(SoakPi1 SoakPi2 SoakPi3 SoakOc1 SoakOc2)
PROJECT=soak
DRIVER=SoakDriver

if [ "$DRY" = 1 ]; then
    cat <<EOF
soak --dry-run: nothing is created, nothing runs.
run id:    $FLYWHEEL_RUN_ID
run root:  $FLYWHEEL_RUN_ROOT  (created on a real run; TMPDIR points here)
sandbox:   HOME/XDG/TORON_DATA_DIR under the run root; launchctl/systemctl deny-shims first on PATH
toron:     $TORON_BIN serve --mcp-http 127.0.0.1:$TORON_PORT --no-color
rex:       $REX_BIN server run --listen $FLYWHEEL_RUN_ROOT/rex.sock (REX_SERVER for clients)
seats:     ${SEATS[*]} (${#SEATS[@]} seats; pi: SoakPi1-3, opencode: SoakOc1-2; model harness-default)
driver:    every ${INTERVAL}s for ${DURATION}s: mail, board post, crew prompt + crew done; ids wake-0001...
restarts:  every ${RESTART_EVERY}s in turn: sandbox toron daemon, doorbell owner, private rex server
report:    $FLYWHEEL_RUN_ROOT/report/{schedule.jsonl,journals/,panes.json} -> JSON + one summary line
teardown:  seats retired, daemon and rex stopped, run root removed, run-guard survivor check
cron:      $CRON_SRC -> $CRON_DST (enabled: false; install with --install-cron)
EOF
    exit 0
fi

[ "${FLYWHEEL_LIVE_E2E:-}" = 1 ] || die "set FLYWHEEL_LIVE_E2E=1 to run the soak deliberately"
[ -n "$REX_BIN" ] || die "rex not found"
[ -n "$TORON_BIN" ] || die "toron not found"
[ -n "$FLYWHEEL_BIN" ] || die "flywheel not found"

run_guard_init || die "cannot create the run root"
export HOME="$FLYWHEEL_RUN_ROOT/home"
export XDG_CONFIG_HOME="$FLYWHEEL_RUN_ROOT/config"
export XDG_STATE_HOME="$FLYWHEEL_RUN_ROOT/state"
export XDG_DATA_HOME="$FLYWHEEL_RUN_ROOT/data"
export XDG_RUNTIME_DIR="$FLYWHEEL_RUN_ROOT/runtime"
export TORON_DATA_DIR="$FLYWHEEL_RUN_ROOT/toron"
export TORON_MCP_DATA_DIR="$FLYWHEEL_RUN_ROOT/toron"
export FLYWHEEL_ROOT="$FLYWHEEL_RUN_ROOT/workspace"
export FLYWHEEL_LIVE_STATE_DIR="$XDG_STATE_HOME/flywheel"
export FLYWHEEL_LIVE_E2E=1
export FLYWHEEL_LIVE_MODEL="${FLYWHEEL_LIVE_MODEL:-harness-default}"
export REX_SERVER="$FLYWHEEL_RUN_ROOT/rex.sock"
REPORT_DIR="$FLYWHEEL_RUN_ROOT/report"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_DATA_HOME" \
    "$XDG_RUNTIME_DIR" "$TORON_DATA_DIR" "$FLYWHEEL_ROOT/$PROJECT" "$REPORT_DIR/journals" \
    "$FLYWHEEL_RUN_ROOT/bin"
for tool in launchctl systemctl; do
    printf '#!/usr/bin/env bash\necho "denied: %s $*" >>"%s/denied.log"\nexit 1\n' \
        "$tool" "$FLYWHEEL_RUN_ROOT" >"$FLYWHEEL_RUN_ROOT/bin/$tool"
    chmod +x "$FLYWHEEL_RUN_ROOT/bin/$tool"
done
export PATH="$FLYWHEEL_RUN_ROOT/bin:$(dirname "$REX_BIN"):$(dirname "$TORON_BIN"):$(dirname "$FLYWHEEL_BIN"):$PATH:/usr/bin:/bin:/usr/sbin:/sbin"

TORON_PID=""
REX_PID=""
SPAWNED=0
stop_servers() {
    [ -z "$REX_PID" ] || kill "$REX_PID" 2>/dev/null || true
    [ -z "$TORON_PID" ] || kill "$TORON_PID" 2>/dev/null || true
    REX_PID=""
    TORON_PID=""
}
cleanup() {
    local rc=$?
    set +e
    stop_servers
    if [ "$SPAWNED" = 1 ]; then
        "$FLYWHEEL_BIN" retire "${SEATS[@]}" --project "$PROJECT" --force-working >/dev/null 2>&1
        "$FLYWHEEL_BIN" doorbell stop "$PROJECT" >/dev/null 2>&1
    fi
    if [ -d "$REPORT_DIR" ]; then
        mkdir -p "$ROOT/.flywheel/reports/wake-soak/$FLYWHEEL_RUN_ID"
        cp -R "$REPORT_DIR"/. "$ROOT/.flywheel/reports/wake-soak/$FLYWHEEL_RUN_ID"/ 2>/dev/null
    fi
    if [ -d "$FLYWHEEL_RUN_ROOT" ]; then
        chmod -R u+w "$FLYWHEEL_RUN_ROOT" 2>/dev/null
        rm -rf "$FLYWHEEL_RUN_ROOT"
    fi
    local survivors=""
    if [ -n "$FLYWHEEL_RUN_ID" ] && ! survivors="$(run_guard_check)"; then
        printf 'soak: survivors after teardown (%s):\n%s\n' "$FLYWHEEL_RUN_ID" "$survivors" >&2
        [ "$rc" -ne 0 ] || rc=1
    fi
    exit "$rc"
}
trap cleanup EXIT INT TERM HUP

wait_port() { # host port tries
    python3 - "$1" "$2" "$3" <<'PY'
import socket, sys, time
host, port, tries = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
for _ in range(tries):
    try:
        socket.create_connection((host, port), timeout=0.2).close()
        sys.exit(0)
    except OSError:
        time.sleep(0.2)
sys.exit(1)
PY
}

start_toron() {
    "$TORON_BIN" serve --mcp-http "127.0.0.1:$TORON_PORT" --no-color \
        >>"$FLYWHEEL_RUN_ROOT/toron.log" 2>&1 &
    TORON_PID=$!
    wait_port 127.0.0.1 "$TORON_PORT" 50 || die "toron did not listen on $TORON_PORT"
}
start_rex() {
    "$REX_BIN" server run --listen "$FLYWHEEL_RUN_ROOT/rex.sock" \
        >>"$FLYWHEEL_RUN_ROOT/rex.log" 2>&1 &
    REX_PID=$!
    local i=0
    while [ ! -S "$FLYWHEEL_RUN_ROOT/rex.sock" ] && [ "$i" -lt 50 ]; do
        sleep 0.2
        i=$((i + 1))
    done
    [ -S "$FLYWHEEL_RUN_ROOT/rex.sock" ] || die "rex did not listen on the private socket"
}
restart_toron() {
    stop_servers
    start_toron
}
restart_rex() {
    [ -z "$REX_PID" ] || kill "$REX_PID" 2>/dev/null || true
    REX_PID=""
    start_rex
}
restart_doorbell() {
    "$FLYWHEEL_BIN" doorbell stop "$PROJECT" >/dev/null 2>&1 || true
    "$FLYWHEEL_BIN" doorbell start "$PROJECT" >/dev/null 2>&1 || true
}

start_toron
start_rex
"$TORON_BIN" contact captain --project "$PROJECT" --pin "$DRIVER" >/dev/null 2>&1 || true

SPAWNED=1
"$FLYWHEEL_BIN" spawn "$PROJECT" \
    --pi SoakPi1 --pi SoakPi2 --pi SoakPi3 --oc SoakOc1 --oc SoakOc2 \
    >>"$FLYWHEEL_RUN_ROOT/spawn.log" 2>&1 || die "spawn failed; see $FLYWHEEL_RUN_ROOT/spawn.log"

driver_once() { # seq
    local seq="$1" id due seat brief kind
    id="$(printf 'wake-%04d' "$seq")"
    due="$(python3 -c 'import time; print(int(time.time()*1e6))')"
    printf '{"id":"%s","due_us":%s}\n' "$id" "$due" >>"$REPORT_DIR/schedule.jsonl"
    seat="${SEATS[$((seq % ${#SEATS[@]}))]}"
    kind=$((seq % 3))
    case "$kind" in
        0)
            "$TORON_BIN" mail send --project "$PROJECT" --as "$DRIVER" --to "$seat" \
                --subject "soak $id" --body "soak $id addressed mail" >/dev/null 2>&1 || true
            ;;
        1)
            "$TORON_BIN" board post --project "$PROJECT" --as "$DRIVER" \
                "soak $id board post" >/dev/null 2>&1 || true
            ;;
        2)
            brief="$("$FLYWHEEL_BIN" crew prompt "$seat" "soak $id crew prompt" \
                --project "$PROJECT" --as "$DRIVER" 2>/dev/null | sed -n 's/.*Brief id: //p')"
            if [ -n "$brief" ]; then
                "$FLYWHEEL_BIN" crew done "$brief" --project "$PROJECT" --as "$seat" \
                    --receipt "soak $id crew done" >/dev/null 2>&1 || true
            fi
            ;;
    esac
}

started="$(date +%s)"
next_restart=$((started + RESTART_EVERY))
seq=0
while [ $(( $(date +%s) - started )) -lt "$DURATION" ]; do
    seq=$((seq + 1))
    driver_once "$seq"
    if [ "$(date +%s)" -ge "$next_restart" ]; then
        case $((seq % 3)) in
            0) restart_toron ;;
            1) restart_doorbell ;;
            2) restart_rex ;;
        esac
        next_restart=$(( $(date +%s) + RESTART_EVERY ))
    fi
    sleep "$INTERVAL"
done

for seat in "${SEATS[@]}"; do
    "$REX_BIN" capture "$seat" >>"$REPORT_DIR/pane-$seat.txt" 2>/dev/null || true
done
python3 - "$REPORT_DIR" <<'PY'
import json, os, sys
root = sys.argv[1]
pins = []
for name in sorted(os.listdir(root)):
    if name.startswith("pane-") and name.endswith(".txt"):
        with open(os.path.join(root, name), encoding="utf-8", errors="replace") as f:
            pins.append({"pin": name[5:-4], "lines": f.read().splitlines()})
json.dump({"pins": pins}, open(os.path.join(root, "panes.json"), "w"), indent=2)
PY
cp "$FLYWHEEL_LIVE_STATE_DIR"/journals/*.jsonl "$REPORT_DIR/journals"/ 2>/dev/null || true

report "$REPORT_DIR"
