#!/usr/bin/env bash
# Re-verification of GATEWAY-FORWARD-001 acceptance items 1 (non-streaming)
# and 2 (streaming SSE) at HEAD, without a Bifrost virtual key: the mesh hop
# is the thing under test, so the upstream is gateway_sim fake-upstream
# (deterministic). The 2026-12-02 acceptance ran the same hop against the
# live Bifrost; the forward face does not know the difference (raw bytes
# both ways). Two phases: a plain upstream for GET /v1/models, an SSE
# upstream for the stream:true POST.
set -uo pipefail
SIM=${SIM:?set SIM to the gateway_sim binary}
WORK=${WORK:?set WORK to a writable scratch dir}
SHIP_LISTEN=127.0.0.1:18081
HTTP_PORT=${HTTP_PORT:-18555}
PIDS=()
FLAGSHIP_PID=""

ts() { date +%s.%N; }
say() { printf '\n== %s\n' "$*"; }
stamp() { awk '{ "date +%s.%N" | getline t; close("date +%s.%N"); printf "%.3f %s\n", t, $0; fflush() }'; }
cleanup() { for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done; wait 2>/dev/null; }
trap cleanup EXIT

start_flagship() { # upstream
  "$SIM" flagship --key "$WORK/flagship.key" --ledger "$WORK/ledger.db" --http-port "$HTTP_PORT" \
      --trust "$SHIP_ID" --upstream "$1" --max 16 > >(stamp >> "$WORK/flagship.log") 2>&1 &
  FLAGSHIP_PID=$!
  PIDS+=("$FLAGSHIP_PID")
  for _ in $(seq 1 100); do grep -q "flagship http" "$WORK/flagship.log" 2>/dev/null && break; sleep 0.1; done
  grep -E "flagship (id|iroh bound|upstream)" "$WORK/flagship.log" | tail -3
}

start_ship() {
  : > "$WORK/ship.log"
  "$SIM" ship --key "$WORK/ship.key" --ledger "$WORK/ledger.db" --flagship "http://127.0.0.1:$HTTP_PORT" \
      --listen "$SHIP_LISTEN" --trust "$FLAGSHIP_ID" > >(stamp >> "$WORK/ship.log") 2>&1 &
  PIDS+=($!)
  for _ in $(seq 1 150); do grep -q "listening on $SHIP_LISTEN" "$WORK/ship.log" 2>/dev/null && break; sleep 0.1; done
  grep -E "ship (id|listen)" "$WORK/ship.log"
}

kill_sims() { for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done; wait 2>/dev/null; PIDS=(); FLAGSHIP_PID=""; }

mkdir -p "$WORK"
[ -f "$WORK/ship.key" ] || "$SIM" id --key "$WORK/ship.key" > "$WORK/ship.id"
[ -f "$WORK/flagship.key" ] || "$SIM" id --key "$WORK/flagship.key" > "$WORK/flagship.id"
SHIP_ID=$(cat "$WORK/ship.id"); FLAGSHIP_ID=$(cat "$WORK/flagship.id")
echo "ship id      $SHIP_ID"
echo "flagship id  $FLAGSHIP_ID"

# ---- phase 1: non-streaming, plain upstream (JSON body)
say "phase 1 non-streaming: fake upstream plain JSON, GET /v1/models through the ship"
: > "$WORK/flagship.log"
"$SIM" fake-upstream --port 19083 --hold-secs 0 --sse-chunks 0 > >(stamp >> "$WORK/upstream-19083.log") 2>&1 &
PIDS+=($!)
sleep 0.3
start_flagship 127.0.0.1:19083
start_ship
curl -s -o "$WORK/models-via.json" -w 'via ship http=%{http_code} time=%{time_total}s bytes=%{size_download}\n' "http://$SHIP_LISTEN/v1/models"
echo "body: $(cat "$WORK/models-via.json")"
echo "-- ship log:"; grep "gateway" "$WORK/ship.log" | tail -2
echo "-- flagship log:"; grep "gateway" "$WORK/flagship.log" | tail -2
kill_sims
sleep 0.5

# ---- phase 2: streaming, SSE upstream
say "phase 2 streaming: 8 SSE chunks every 300 ms, POST stream:true through the ship"
: > "$WORK/flagship.log"
"$SIM" fake-upstream --port 19084 --hold-secs 0 --sse-chunks 8 --sse-every-ms 300 > >(stamp >> "$WORK/upstream-19084.log") 2>&1 &
PIDS+=($!)
sleep 0.3
start_flagship 127.0.0.1:19084
start_ship
body='{"model":"sim-model","stream":true,"messages":[{"role":"user","content":"hi"}]}'
t0=$(ts)
curl -sN -H 'content-type: application/json' -d "$body" "http://$SHIP_LISTEN/v1/chat/completions" \
  | while IFS= read -r line; do [ -n "$line" ] && printf '%s %s\n' "$(ts)" "$line"; done > "$WORK/stream.log"
t1=$(ts)
python3 - "$WORK/stream.log" "$t0" "$t1" <<'EOF'
import sys
lines = [l.split(" ", 1) for l in open(sys.argv[1]).read().splitlines() if l.strip()]
t0, t1 = float(sys.argv[2]), float(sys.argv[3])
chunks = [(float(ts), body) for ts, body in lines if body.startswith("data:")]
print(f"first chunk at +{chunks[0][0]-t0:.2f}s, last at +{chunks[-1][0]-t0:.2f}s, {len(chunks)} data lines, curl total {t1-t0:.2f}s")
gaps = [b[0]-a[0] for a, b in zip(chunks, chunks[1:])]
if gaps: print(f"inter-chunk gap: min {min(gaps)*1000:.0f} ms, median {sorted(gaps)[len(gaps)//2]*1000:.0f} ms, max {max(gaps)*1000:.0f} ms")
print("all lines:")
for ts, body in chunks: print(f"  +{ts-t0:.2f}s {body[:100]}")
EOF
echo "-- ship log:"; grep "gateway" "$WORK/ship.log" | tail -2
echo "-- flagship log:"; grep "gateway" "$WORK/flagship.log" | tail -2
cleanup
