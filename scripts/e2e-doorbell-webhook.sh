#!/usr/bin/env bash
# e2e-doorbell-webhook.sh — bd-jxjbr acceptance gate. Fail-closed.
#
# Proves the whole chain live, with no swarm and no panes:
#   subscription row (identity x scope x sink x endpoint)
#     -> the flywheel-hosted __doorbell registers the row's endpoint
#       -> watch-line wakes for a PANE-LESS subscribed pin (digest-bound,
#          bd-bk9t) route to that adapter
#         -> the operator's endpoint receives the POST on the URL's own
#            port and path.
#
# The standalone `doorbell` daemon binary retired with ADR-0020; this drives
# the current host (`flywheel __doorbell`, embedded doorbell-rt Brain +
# SinkManager) in a sandbox: temp HOME + XDG state, a stub toron on PATH, a
# stub wake.sock server replaying watch lines, spare ports — never :18080,
# never the live store, never another pane.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FW="${FW:-$ROOT/target/debug/flywheel}"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/doorbell-webhook.XXXXXX")"
HOOK_PORT="${DOORBELL_HOOK_TEST_PORT:-18995}"
FAIL=0

pass() { echo "PASS: $1"; }
fail() {
  echo "FAIL: $1"
  FAIL=1
}

cleanup() {
  [ -n "${HOST_PID:-}" ] && kill "$HOST_PID" >/dev/null 2>&1
  [ -n "${HOOK_PID:-}" ] && kill "$HOOK_PID" >/dev/null 2>&1
  [ -n "${SOCK_PID:-}" ] && kill "$SOCK_PID" >/dev/null 2>&1
  sleep 0.3
  if [ "$FAIL" -eq 0 ]; then rm -rf "$TMP"; else echo "-- artifacts kept: $TMP"; fi
}
trap cleanup EXIT

echo "== bd-jxjbr webhook sink: subscription -> route -> HTTP POST =="
[ -x "$FW" ] || {
  fail "flywheel binary missing ($FW)"
  echo "RESULT: FAIL"
  exit 1
}

export HOME="$TMP/home"
export XDG_STATE_HOME="$TMP/state"
export XDG_DATA_HOME="$TMP/data"
export TORON_DATA_DIR="$TMP/toron"
unset TORON_MCP_URL
mkdir -p "$HOME" "$XDG_STATE_HOME" "$XDG_DATA_HOME" "$TORON_DATA_DIR"
STATE="$XDG_STATE_HOME/flywheel"
SOCK="$TMP/wake.sock"

# 1. A subscription row: one pin, webhook sink, its OWN endpoint.
#    Per-subscription routing is the point — the endpoint is the row's, not
#    a daemon-wide setting.
mkdir -p "$STATE/doorbell"
cat >"$STATE/doorbell/subscriptions.json" <<JSON
{
  "cli-probe-WakeProbe": {
    "id": "cli-probe-WakeProbe",
    "identity": { "Pin": "WakeProbe" },
    "scope": { "One": "w1" },
    "filter": { "classes": [], "kinds": [] },
    "sink": "Webhook",
    "budget": { "window_minutes": 30, "max_prompts": 3 },
    "project": "e2e-webhook",
    "endpoint": "http://127.0.0.1:$HOOK_PORT/wake"
  }
}
JSON

# 2. The operator's endpoint. Records what actually arrived.
cat >"$TMP/hook.py" <<'PY'
import http.server, sys

LOG = sys.argv[1]
PORT = int(sys.argv[2])


class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n).decode("utf-8", "replace")
        with open(LOG, "a") as f:
            f.write("PATH %s\nHOST %s\n%s\n" % (self.path, self.headers.get("Host"), body))
        self.send_response(200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, *a):
        pass


http.server.HTTPServer(("127.0.0.1", PORT), H).serve_forever()
PY
python3 "$TMP/hook.py" "$TMP/hook.log" "$HOOK_PORT" &
HOOK_PID=$!
sleep 0.5
kill -0 "$HOOK_PID" 2>/dev/null || {
  fail "hook receiver did not start on $HOOK_PORT"
  echo "RESULT: FAIL"
  exit 1
}

# 3. A wake.sock stand-in: the subscribe handshake, then 12 watch lines for
#    the subscribed pin (digest trips at 10, so no 300s wait), then quiet.
#    Frame shape mirrors doorbell-rt wake_sock SockEvent under {"event": }.
cat >"$TMP/wakesock.py" <<'PY'
import json, socket, sys, time

PATH = sys.argv[1]
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(PATH)
srv.listen(8)
# Each connection: read the subscribe handshake, deliver one digest-quantum
# (12 watch lines trips the 10-line threshold, so no 300s wait), then close
# so the consumer resyncs. Reconnects get a fresh quantum; the POST
# assertions are existence checks, so repeat deliveries are harmless.
n = 0
while True:
    conn, _ = srv.accept()
    f = conn.makefile("r")
    f.readline()  # subscribe handshake
    now = int(time.time())
    for i in range(1, 13):
        n += 1
        frame = {"event": {
            "kind": 9, "id": "ab%d" % n, "pubkey": "00" * 32,
            "content": "@WakeProbe hold expired",
            "tags": [["p", "WakeProbe"], ["h", "ch-1"]],
            "created_at": now,
        }}
        conn.sendall((json.dumps(frame) + "\n").encode())
    try:
        conn.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass
    conn.close()
PY
python3 "$TMP/wakesock.py" "$SOCK" &
SOCK_PID=$!
sleep 0.5
kill -0 "$SOCK_PID" 2>/dev/null || {
  fail "wake.sock stand-in did not start"
  echo "RESULT: FAIL"
  exit 1
}

# 4. A toron stand-in: every inbox/cursor read fails open (the host rings
#    anyway and audits the miss), so the digest proof needs no live daemon.
#    Bare-name `toron` must still resolve inside the sandbox, so the stub
#    goes first on PATH.
mkdir -p "$TMP/bin"
cat >"$TMP/bin/toron" <<'EOF'
#!/usr/bin/env bash
echo '[]'
exit 1
EOF
chmod +x "$TMP/bin/toron"
export PATH="$TMP/bin:$PATH"

# 5. Host the workspace. No panes exist for WakeProbe, so its wakes are
#    digest-bound (bd-bk9t) — precisely the no-swarm human case.
#    Run a COPY of the binary: the live tree relinks target/debug/flywheel
#    whenever any lane builds, and the host retires when its own binary
#    changes (supervised-restart rule). The copy keeps a stable identity.
HOSTBIN="$TMP/bin/flywheel"
cp "$FW" "$HOSTBIN"
export TORON_WAKE_SOCK="$SOCK"
export DOORBELL_WEBHOOK_ALLOWLIST="127.0.0.1"
"$HOSTBIN" __doorbell --project e2e-webhook --workspace w1 >"$TMP/host.log" 2>&1 &
HOST_PID=$!

for _ in $(seq 1 40); do
  grep -q "registered webhook:http://127.0.0.1:$HOOK_PORT/wake" "$TMP/host.log" && break
  sleep 0.5
done
if grep -q "registered webhook:http://127.0.0.1:$HOOK_PORT/wake" "$TMP/host.log"; then
  pass "host registered the row's endpoint (per-subscription route)"
else
  fail "endpoint adapter never registered; host.log:"
  tail -20 "$TMP/host.log"
fi

# 6. Wait for the digest route to ship the pane-less pin's wake.
for _ in $(seq 1 120); do
  [ -s "$TMP/hook.log" ] && break
  sleep 0.5
done

if [ -s "$TMP/hook.log" ]; then
  pass "endpoint received a POST"
else
  fail "no POST reached the endpoint (wake routed nowhere)"
  echo "--- host.log ---"
  tail -30 "$TMP/host.log"
fi

if grep -q "^PATH /wake$" "$TMP/hook.log" 2>/dev/null; then
  pass "the URL's PATH was honoured"
else
  fail "POST path was not /wake:"
  head -3 "$TMP/hook.log" 2>/dev/null
fi

if grep -q "^HOST 127.0.0.1:$HOOK_PORT$" "$TMP/hook.log" 2>/dev/null; then
  pass "the URL's PORT was honoured (regression: send hardcoded :80)"
else
  fail "POST went to the wrong port:"
  head -3 "$TMP/hook.log" 2>/dev/null
fi

if grep -q "WakeProbe" "$TMP/hook.log" 2>/dev/null; then
  pass "the wake's pin is named in the delivered payload"
else
  fail "payload does not name the pin:"
  head -5 "$TMP/hook.log" 2>/dev/null
fi

# 7. Fail-closed: an off-allowlist endpoint must register NOTHING.
cat >"$STATE/doorbell/subscriptions.json" <<JSON
{
  "cli-probe-WakeProbe": {
    "id": "cli-probe-WakeProbe",
    "identity": { "Pin": "WakeProbe" },
    "scope": { "One": "w1" },
    "filter": { "classes": [], "kinds": [] },
    "sink": "Webhook",
    "budget": { "window_minutes": 30, "max_prompts": 3 },
    "project": "e2e-webhook",
    "endpoint": "http://evil.example/wake"
  }
}
JSON

kill "$HOST_PID" >/dev/null 2>&1
wait "$HOST_PID" 2>/dev/null
rm -f "$TMP/hook.log"
: >"$TMP/host2.log"
"$HOSTBIN" __doorbell --project e2e-webhook --workspace w1 >"$TMP/host2.log" 2>&1 &
HOST_PID=$!
for _ in $(seq 1 40); do
  grep -q "refused (D6 egress)" "$TMP/host2.log" && break
  sleep 0.5
done
if grep -q "refused (D6 egress)" "$TMP/host2.log"; then
  pass "off-allowlist endpoint refused loudly (fail-closed)"
else
  fail "off-allowlist endpoint was not refused; host2.log:"
  tail -20 "$TMP/host2.log"
fi
sleep 3
if [ ! -s "$TMP/hook.log" ]; then
  pass "nothing was sent to the refused endpoint"
else
  fail "a refused endpoint still received traffic:"
  cat "$TMP/hook.log"
fi

echo
if [ "$FAIL" -eq 0 ]; then
  echo "RESULT: PASS"
else
  echo "RESULT: FAIL"
fi
exit "$FAIL"
