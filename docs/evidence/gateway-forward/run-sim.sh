#!/usr/bin/env bash
# Loopback acceptance for GATEWAY-FORWARD-001 (acceptance.md next to this
# file). The two ends of the mesh hop run as separate processes
# (crates/scheduler/examples/gateway_sim.rs): the flagship accept face with
# its HTTP discovery document, the ship face listening on 127.0.0.1:18081.
# "Killing the flagship" is a real process kill — no CONNECTION_CLOSE, the
# ship sees silence — and its restart binds a new UDP port under the same id,
# exactly what a `systemctl restart fleetd` does to the real flagship.
#
#   ./run-sim.sh models    1  non-streaming: /v1/models via the ship == direct (needs BF_VK)
#   ./run-sim.sh stream    2  streaming: SSE chunks reach the ship one by one (needs BF_VK)
#   ./run-sim.sh gate      3  concurrency gate: 17 connections, the 17th refused at once
#   ./run-sim.sh degrade   4  degrade: flagship killed -> refused <= 30 s; restarted -> listener back
#   ./run-sim.sh all
#
# BF_VK is the Bifrost virtual key (header x-bf-vk). The script never
# prints it. Scenarios 3 and 4 use gateway_sim fake-upstream (deterministic
# timing) instead of Bifrost; the forward face does not know the difference.
set -uo pipefail

SIM=${SIM:-target/debug/examples/gateway_sim}
WORK=${WORK:-$(mktemp -d /tmp/gw-sim.XXXXXX)}
SHIP_LISTEN=127.0.0.1:18081
HTTP_PORT=${HTTP_PORT:-18555}
BF=${BF:-127.0.0.1:8081}
PIDS=()
FLAGSHIP_PID=""

ts() { date +%s.%N; }
dt() { python3 -c 'import sys; print(f"{float(sys.argv[1])-float(sys.argv[2]):.2f}s")' "$1" "$2"; }
since() { dt "$(ts)" "$1"; }
say() { printf '\n== %s\n' "$*"; }
curl_word() { # exit code -> what the client saw
  case "$1" in 0) echo answered;; 7) echo 'connection refused';; 52) echo 'empty reply';; 56) echo 'reset by peer';; 28) echo 'timeout (hung!)';; *) echo "other ($1)";; esac
}
# The sim logs bare lines; stamp them so the two ends can be read on one clock.
stamp() { awk '{ "date +%s.%N" | getline t; close("date +%s.%N"); printf "%.3f %s\n", t, $0; fflush() }'; }

cleanup() {
  for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done
  wait 2>/dev/null
  PIDS=() FLAGSHIP_PID=""
}
trap cleanup EXIT

start_flagship() { # upstream max
  "$SIM" flagship --key "$WORK/flagship.key" --ledger "$WORK/ledger.db" --http-port "$HTTP_PORT" \
      --trust "$SHIP_ID" --upstream "$1" --max "$2" > >(stamp >> "$WORK/flagship.log") 2>&1 &
  FLAGSHIP_PID=$!
  PIDS+=("$FLAGSHIP_PID")
  for _ in $(seq 1 100); do grep -q "flagship http" "$WORK/flagship.log" 2>/dev/null && break; sleep 0.1; done
  grep -E "flagship (id|iroh bound|upstream)" "$WORK/flagship.log" | tail -3
  echo "flagship pid $FLAGSHIP_PID"
}

start_ship() {
  : > "$WORK/ship.log"
  "$SIM" ship --key "$WORK/ship.key" --ledger "$WORK/ledger.db" --flagship "http://127.0.0.1:$HTTP_PORT" \
      --listen "$SHIP_LISTEN" --trust "$FLAGSHIP_ID" > >(stamp >> "$WORK/ship.log") 2>&1 &
  PIDS+=($!)
  for _ in $(seq 1 150); do grep -q "listening on $SHIP_LISTEN" "$WORK/ship.log" 2>/dev/null && break; sleep 0.1; done
  grep -E "ship (id|listen)" "$WORK/ship.log"
}

fake_upstream() { # port hold_secs
  "$SIM" fake-upstream --port "$1" --hold-secs "$2" > >(stamp >> "$WORK/upstream-$1.log") 2>&1 &
  PIDS+=($!)
  sleep 0.3
  head -1 "$WORK/upstream-$1.log"
}

boot() {
  [ -x "$SIM" ] || { echo "build first: cargo build -p scheduler --example gateway_sim ($SIM missing)"; exit 2; }
  mkdir -p "$WORK"
  [ -f "$WORK/ship.key" ] || "$SIM" id --key "$WORK/ship.key" > "$WORK/ship.id"
  [ -f "$WORK/flagship.key" ] || "$SIM" id --key "$WORK/flagship.key" > "$WORK/flagship.id"
  SHIP_ID=$(cat "$WORK/ship.id")
  FLAGSHIP_ID=$(cat "$WORK/flagship.id")
  : > "$WORK/flagship.log"
  say "work dir $WORK"; echo "ship id      $SHIP_ID"; echo "flagship id  $FLAGSHIP_ID"
}

# ---------------------------------------------------------------- 1 models
scenario_models() {
  say "1 non-streaming: GET /v1/models through the ship ($SHIP_LISTEN) vs direct ($BF)"
  start_flagship "$BF" 16
  start_ship
  echo "-- without the key:"
  curl -s -o "$WORK/direct-noauth.json" -w 'direct  http=%{http_code} time=%{time_total}s\n' "http://$BF/v1/models"
  curl -s -o "$WORK/via-noauth.json" -w 'via ship http=%{http_code} time=%{time_total}s\n' "http://$SHIP_LISTEN/v1/models"
  echo "-- with x-bf-vk:"
  curl -s -o "$WORK/direct.json" -w 'direct  http=%{http_code} time=%{time_total}s bytes=%{size_download}\n' -H "x-bf-vk: $BF_VK" "http://$BF/v1/models"
  curl -s -o "$WORK/via.json" -w 'via ship http=%{http_code} time=%{time_total}s bytes=%{size_download}\n' -H "x-bf-vk: $BF_VK" "http://$SHIP_LISTEN/v1/models"
  # Bifrost stamps each entry with the current second, so "identical" means
  # everything but that field.
  python3 - "$WORK/direct.json" "$WORK/via.json" <<'EOF'
import json, sys
a, b = (json.load(open(p)) for p in sys.argv[1:3])
strip = lambda d: [{k: v for k, v in m.items() if k != "created"} for m in d["data"]]
same = strip(a) == strip(b)
print(f"body: {'identical' if same else 'DIFFERENT'} apart from Bifrost's per-entry created second ({len(b['data'])} models, {len(open(sys.argv[2]).read())} bytes via ship)")
EOF
  echo "-- models via ship: $(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(len(d["data"]), "models:", ", ".join(m["id"] for m in d["data"][:8]), "...")' "$WORK/via.json")"
  echo "-- ship log:"; grep "gateway" "$WORK/ship.log" | tail -3
  echo "-- flagship log:"; grep "gateway" "$WORK/flagship.log" | tail -3
  cleanup
}

# ---------------------------------------------------------------- 2 stream
scenario_stream() {
  say "2 streaming: POST /v1/chat/completions stream:true, one timestamp per SSE line"
  start_flagship "$BF" 16
  start_ship
  local model; model=$(curl -s -H "x-bf-vk: $BF_VK" "http://$SHIP_LISTEN/v1/models" | python3 -c 'import json,sys; ids=[m["id"] for m in json.load(sys.stdin)["data"]]; print("glm-5.3-flash" if "glm-5.3-flash" in ids else ids[0])')
  echo "model: $model"
  local body; body=$(printf '{"model":"%s","stream":true,"messages":[{"role":"user","content":"Count from 1 to 30, one number per line, no other text."}]}' "$model")
  local t0; t0=$(ts)
  curl -sN -H 'content-type: application/json' -H "x-bf-vk: $BF_VK" -d "$body" "http://$SHIP_LISTEN/v1/chat/completions" \
    | while IFS= read -r line; do [ -n "$line" ] && printf '%s %s\n' "$(ts)" "$line"; done > "$WORK/stream.log"
  local t1; t1=$(ts)
  python3 - "$WORK/stream.log" "$t0" "$t1" <<'EOF'
import sys
lines = [l.split(" ", 1) for l in open(sys.argv[1]).read().splitlines() if l.strip()]
t0, t1 = float(sys.argv[2]), float(sys.argv[3])
chunks = [(float(ts), body) for ts, body in lines if body.startswith("data:")]
print(f"first chunk at +{chunks[0][0]-t0:.2f}s, last at +{chunks[-1][0]-t0:.2f}s, {len(chunks)} data lines, curl total {t1-t0:.2f}s")
gaps = [b[0]-a[0] for a, b in zip(chunks, chunks[1:])]
if gaps: print(f"inter-chunk gap: min {min(gaps)*1000:.0f} ms, median {sorted(gaps)[len(gaps)//2]*1000:.0f} ms, max {max(gaps)*1000:.0f} ms")
print("first 3 lines:")
for ts, body in chunks[:3]: print(f"  +{ts-t0:.2f}s {body[:110]}")
print("last line:"); print(f"  +{chunks[-1][0]-t0:.2f}s {chunks[-1][1][:110]}")
EOF
  echo "-- ship log:"; grep "gateway" "$WORK/ship.log" | tail -2
  cleanup
}

# ---------------------------------------------------------------- 3 gate
scenario_gate() {
  say "3 concurrency gate: cap 16, upstream holds every request 12 s, 17 connections"
  fake_upstream 19081 12
  start_flagship 127.0.0.1:19081 16
  start_ship
  local i pids=()
  for i in $(seq 1 16); do
    curl -s -o "$WORK/gate-$i.json" -m 30 -w '%{http_code}\n' "http://$SHIP_LISTEN/v1/models" > "$WORK/gate-$i.code" 2>/dev/null &
    pids+=($!)
  done
  sleep 2
  echo "-- 16 requests in flight (held by the upstream); the 17th now:"
  local t17; t17=$(ts)
  curl -s -o /dev/null -m 30 -w '%{http_code}' "http://$SHIP_LISTEN/v1/models" > "$WORK/gate-17.out" 2>/dev/null; local rc=$?
  echo "17th: curl exit $rc ($(curl_word "$rc")) after $(since "$t17"), http $(cat "$WORK/gate-17.out")"
  wait "${pids[@]}"
  echo "-- the 16 held requests, after the upstream let go (http codes):"
  for i in $(seq 1 16); do printf '%s ' "$(cat "$WORK/gate-$i.code")"; done; echo
  local good=0
  for i in $(seq 1 16); do { [ "$(cat "$WORK/gate-$i.code")" = 200 ] && grep -q sim-model "$WORK/gate-$i.json"; } && good=$((good+1)); done
  echo "of the 16: $good answered 200 with the models body, took $(since "$t17") from the 17th attempt (the upstream holds 12 s)"
  echo "-- flagship log: $(grep -c 'refused stream' "$WORK/flagship.log") refused, $(grep -c 'forwarded up=' "$WORK/flagship.log") forwarded"
  grep -E "refused stream" "$WORK/flagship.log" | head -1
  echo "-- ship log for the 17th:"; grep "cut" "$WORK/ship.log" | head -1
  cleanup
}

# ---------------------------------------------------------------- 4 degrade
# A request that must stay in flight until the ship cuts it: records the
# curl exit code and the moment the client saw its end. Sets INFLIGHT_PID.
inflight() { # n
  ( curl -s -o /dev/null -m 120 -w '%{http_code}' "http://$SHIP_LISTEN/v1/models" > "$WORK/inflight-$1.code" 2>/dev/null
    echo "$? $(ts)" > "$WORK/inflight-$1.end" ) &
  INFLIGHT_PID=$!
}

# Print a stamped log relative to a reference instant (seconds).
rel() { # ref file
  awk -v t0="$1" '{ printf "   %+.2fs  %s\n", $1 - t0, substr($0, index($0, " ") + 1) }' "$2"
}

scenario_degrade() {
  say "4 degrade: flagship killed (requests in flight held by the upstream), restarted with a new UDP port"
  fake_upstream 19081 60
  start_flagship 127.0.0.1:19081 16
  start_ship
  local t; t=$(ts)
  curl -s -o /dev/null -m 2 "http://$SHIP_LISTEN/v1/models" 2>/dev/null; echo "-- up: a request is held by the upstream (curl exit $? = timeout after 2 s, so it went through)"
  local in1 in2; inflight 1; in1=$INFLIGHT_PID; inflight 2; in2=$INFLIGHT_PID
  sleep 1
  echo "-- 3 requests in flight (held 60 s by the upstream); killing the flagship serve now (SIGTERM, pid $FLAGSHIP_PID)"
  local tk; tk=$(ts); kill "$FLAGSHIP_PID"; wait "$FLAGSHIP_PID" 2>/dev/null
  echo "   flagship gone at t=$tk (the log stamps below are on this clock)"
  echo "-- new connections, one per second (curl -m 2; exit 7 = refused, 56 = reset, 28 = hung):"
  local refused_at=""
  for i in $(seq 1 40); do
    local out rc; out=$(curl -s -o /dev/null -m 2 -w '%{http_code}' "http://$SHIP_LISTEN/v1/models" 2>/dev/null); rc=$?
    echo "   +$(since "$tk")  exit $rc http $out"
    [ "$rc" = 7 ] && { refused_at=$(ts); break; }
    sleep 1
  done
  [ -n "$refused_at" ] && echo "   refused after $(dt "$refused_at" "$tk") (bound: 30 s)"
  wait "$in1" 2>/dev/null; wait "$in2" 2>/dev/null
  local n rc ended
  for n in 1 2; do
    if [ -f "$WORK/inflight-$n.end" ]; then
      read -r rc ended < "$WORK/inflight-$n.end"
      echo "   in-flight request $n: curl exit $rc ($(curl_word "$rc")) at +$(dt "$ended" "$tk") after the kill"
    else
      echo "   in-flight request $n: still open (no end recorded)"
    fi
  done
  echo "-- ship log, relative to the kill:"
  rel "$tk" "$WORK/ship.log"
  echo "-- upstream log (when the held answers were written):"
  rel "$tk" "$WORK/upstream-19081.log"
  echo "-- restarting the flagship serve: same key (same id), new UDP port, a fresh upstream"
  fake_upstream 19082 0
  : > "$WORK/flagship.log"
  start_flagship 127.0.0.1:19082 16
  local tr; tr=$(ts)
  echo "-- new connections, one per second until the listener is back:"
  local back_at=""
  for i in $(seq 1 40); do
    local out rc; out=$(curl -s -o "$WORK/after.json" -m 2 -w '%{http_code}' "http://$SHIP_LISTEN/v1/models" 2>/dev/null); rc=$?
    echo "   +$(since "$tr")  exit $rc http $out"
    [ "$out" = 200 ] && { back_at=$(ts); break; }
    sleep 1
  done
  if [ -n "$back_at" ]; then
    echo "   listener back after $(dt "$back_at" "$tr"); body: $(head -c 80 "$WORK/after.json")"
    [ -n "$refused_at" ] && echo "   kill -> refused $(dt "$refused_at" "$tk"), refused -> back $(dt "$back_at" "$refused_at"), kill -> back $(dt "$back_at" "$tk")"
  fi
  echo "-- ship log, the way back (relative to the kill):"
  rel "$tk" "$WORK/ship.log" | tail -4
  echo "-- flagship log:"; grep "gateway" "$WORK/flagship.log" | tail -2
  cleanup
}

case "${1:-all}" in
  models)  [ -n "${BF_VK:-}" ] || { echo "BF_VK not set (Bifrost virtual key)"; exit 2; }; boot; scenario_models ;;
  stream)  [ -n "${BF_VK:-}" ] || { echo "BF_VK not set (Bifrost virtual key)"; exit 2; }; boot; scenario_stream ;;
  gate)    boot; scenario_gate ;;
  degrade) boot; scenario_degrade ;;
  all)     [ -n "${BF_VK:-}" ] || { echo "BF_VK not set (Bifrost virtual key)"; exit 2; }
           boot; scenario_models; scenario_stream; scenario_gate; scenario_degrade ;;
  *) echo "usage: $0 models|stream|gate|degrade|all"; exit 2 ;;
esac
