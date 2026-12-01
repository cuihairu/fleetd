#!/bin/bash
# DISPATCH-SPAWN-002 live matrix for `fleetd dispatch-file --headless`.
# Every cell runs in a scratch HOME with its own ledger; the production
# ledger is never opened. Usage: matrix.sh <cell> (00|A|B|C).
set -u
R=/tmp/dsp002
FIXED=/home/cui/workspaces/fleetd-gw/target/release/fleetd
PROD=/home/cui/workspaces/fleetd/target/release/fleetd
cell="${1:?cell}"

run_fixed() {
  # $1 = extra env assignments (already quoted for env), rest = args
  env -i HOME="$R/home" PATH=/usr/bin:/bin \
    FLEETD_DB="$R/home/.fleetd/ledger.db" FLEETD_OPLOG_DIR="$R/oplog" "$@" \
    timeout 120 "$FIXED" dispatch-file "$R/task.md" probe --headless --config "$R/fleet.toml"
}

show() {
  echo "rc=$1"
  echo "--- stdout"; cat "$R/$2.out"
  echo "--- stderr"; cat "$R/$2.err"
  echo "--- scratch ledger dispatches (seat|tag|state)"
  timeout 5 sqlite3 -readonly "$R/home/.fleetd/ledger.db" \
    "select seat||' | '||tag||' | '||state from dispatches;" 2>&1
  echo "--- legacy db $R/home/.fleetd/fleetd.db"
  ls -l "$R/home/.fleetd/fleetd.db" 2>&1 | awk '{print $5, $9}'
  echo "--- run dirs under /tmp/fleetd-runs"
  found=0
  for d in /tmp/fleetd-runs/*-task; do
    [ -d "$d" ] || continue
    found=1
    echo "$d"
    ls -la "$d" | tail -n +4 | awk '{print "  " $5, $9}'
    [ -s "$d/session-id" ] && echo "  session-id: $(cat "$d/session-id")"
    [ -s "$d/stderr.log" ] && echo "  stderr.log: $(head -c 300 "$d/stderr.log")"
    [ -s "$d/argv.txt" ] && echo "  argv.txt: $(cat "$d/argv.txt" | tr '\n' ' ')"
  done
  [ "$found" = 1 ] || echo "(no run dirs)"
}

reset_home() {
  rm -rf "$R/home" "$R/oplog" /tmp/fleetd-runs/*-task
  mkdir -p "$R/home/.local/bin"
}

case "$cell" in
00)
  echo "# 00 before: production binary $PROD ($($PROD --version)), PATH without claude, no ~/.local/bin/claude"
  reset_home
  env -i HOME="$R/home" PATH=/usr/bin:/bin \
    FLEETD_DB="$R/home/.fleetd/ledger.db" FLEETD_OPLOG_DIR="$R/oplog" \
    timeout 120 "$PROD" dispatch-file "$R/task.md" probe --headless --config "$R/fleet.toml" \
    > "$R/00.out" 2> "$R/00.err"
  show $? 00
  ;;
A)
  echo "# A fixed: PATH without claude, no ~/.local/bin/claude -> error, no row, no run dir"
  reset_home
  run_fixed > "$R/A.out" 2> "$R/A.err"
  show $? A
  ;;
B)
  echo "# B fixed: ~/.local/bin/claude -> real 2.1.282, fresh CLAUDE_CONFIG_DIR -> --bg disclaimer refusal inside the grace window"
  reset_home
  ln -s /home/cui/.local/bin/claude "$R/home/.local/bin/claude"
  mkdir -p "$R/cfg"
  run_fixed CLAUDE_CONFIG_DIR="$R/cfg" \
    ANTHROPIC_BASE_URL="${ANTHROPIC_BASE_URL:-}" ANTHROPIC_AUTH_TOKEN="${ANTHROPIC_AUTH_TOKEN:-}" \
    ANTHROPIC_MODEL="${ANTHROPIC_MODEL:-}" ANTHROPIC_SMALL_FAST_MODEL="${ANTHROPIC_SMALL_FAST_MODEL:-}" \
    > "$R/B.out" 2> "$R/B.err"
  show $? B
  ;;
C)
  echo "# C fixed: ~/.local/bin/claude -> fake agent that writes a session id, logs argv, idles"
  reset_home
  cat > "$R/home/.local/bin/claude" <<'EOF'
#!/bin/sh
printf 'session-fake-%s\n' "$$" > session-id
{ echo "argc=$#"; for a in "$@"; do echo "arg=$a"; done; } > argv.txt
echo "noise on stderr" >&2
echo $$ > agent.pid
sleep 300
EOF
  chmod +x "$R/home/.local/bin/claude"
  run_fixed > "$R/C.out" 2> "$R/C.err"
  show $? C
  for d in /tmp/fleetd-runs/*-task; do
    [ -s "$d/agent.pid" ] || continue
    pid=$(cat "$d/agent.pid")
    echo "--- fake agent pid=$pid pgid=$(ps -o pgid= -p "$pid" | tr -d ' ') ppid=$(ps -o ppid= -p "$pid" | tr -d ' ')"
    kill -TERM -- -"$pid" 2>/dev/null && echo "killed process group -$pid"
  done
  sleep 1
  pgrep -af "^/bin/sh /tmp/dsp002/home/.local/bin/claude" || echo "no fake agent left"
  rm -rf /tmp/fleetd-runs/*-task
  ;;
D)
  echo "# D fixed: --agent codex with a fake ~/.local/bin/codex that emits the thread.started marker, then idles"
  reset_home
  cat > "$R/home/.local/bin/codex" <<'EOF2'
#!/bin/sh
echo '{"type":"thread.started"}' > stream.jsonl
{ echo "argc=$#"; for a in "$@"; do echo "arg=$a"; done; } > argv.txt
echo $$ > agent.pid
sleep 300
EOF2
  chmod +x "$R/home/.local/bin/codex"
  env -i HOME="$R/home" PATH=/usr/bin:/bin \
    FLEETD_DB="$R/home/.fleetd/ledger.db" FLEETD_OPLOG_DIR="$R/oplog" \
    timeout 120 "$FIXED" dispatch-file "$R/task.md" probe --headless --agent codex --config "$R/fleet.toml" \
    > "$R/D.out" 2> "$R/D.err"
  show $? D
  for d in /tmp/fleetd-runs/*-task; do
    [ -s "$d/agent.pid" ] || continue
    pid=$(cat "$d/agent.pid")
    echo "--- fake agent pid=$pid pgid=$(ps -o pgid= -p "$pid" | tr -d ' ')"
    kill -TERM -- -"$pid" 2>/dev/null && echo "killed process group -$pid"
  done
  sleep 1
  pgrep -af "dsp002/home/.local/bin/codex" | grep -v pgrep || echo "no fake agent left"
  rm -rf /tmp/fleetd-runs/*-task
  ;;
*)
  echo "unknown cell $cell" >&2; exit 2
  ;;
esac
