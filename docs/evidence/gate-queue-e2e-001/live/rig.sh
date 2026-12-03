#!/bin/bash
# GATE-QUEUE-E2E-001 rig: queue submit -> dispatch (queue-tagged) -> stream
# turn -> stop -> gate review -> review auto -> green done (queue synced) /
# red bounce / user-verify wait. Scratch HOME + scratch FLEETD_DB; staged
# release binary; fake agent on the scratch PATH. Zero production touch.
set -u
RIG=/tmp/gq-rig
BIN=/home/cui/workspaces/fleetd/target/release/fleetd
export HOME=$RIG/home
export FLEETD_DB=$RIG/ledger.db
export FLEETD_WORKSPACES=$HOME/workspaces
export FLEETD_CHECK_LOG_DIR=$HOME/.fleetd/checks
export FLEETD_CHECK_OFFLINE=1
# locate() checks PATH first — the rig PATH must not carry the real claude
# (live lesson: the real binary answered the first rig run, 3 real turns)
export PATH=$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin

rm -rf $RIG
mkdir -p $HOME/.local/bin $HOME/workspaces $HOME/.fleetd/queue $HOME/.fleetd/checks

# fake agent: mcp subcommands exit 0; a turn commits a marker and streams
# the recorded fixture shape
cat > $HOME/.local/bin/claude <<'FAKE'
#!/bin/sh
case " $* " in *" mcp "*) exit 0 ;; esac
cat >/dev/null
touch rig-ok.txt
echo "turn $(date +%s%N)" >> turns.log
git add -A >/dev/null 2>&1
git commit -m "rig turn" >/dev/null 2>&1
git push -q origin HEAD:main >/dev/null 2>&1
cat <<'EOF'
{"type":"system","subtype":"init","session_id":"sess-gq"}
{"type":"assistant","message":{"content":[{"type":"text","text":"rig turn done"}]}}
{"type":"result","subtype":"success","cost_usd":0.05,"duration_ms":1500,"session_id":"sess-gq"}
EOF
FAKE
chmod +x $HOME/.local/bin/claude

# scratch repo = the seat workspace (fleetd seat=workspace convention)
git init -q $HOME/workspaces/rigseat
cd $HOME/workspaces/rigseat
git config user.email rig@rig
git config user.name rig
git init -q --bare $HOME/remote/rigseat.git
git remote add origin $HOME/remote/rigseat.git
echo base > base.txt && git add -A && git commit -qm base
git branch -M main
git push -q -u origin main

# task_queue table (static DDL from store::queue, snapshot-tick's ensure)
python3 - <<'PY' > $RIG/qddl.sql
import re
src = open('/home/cui/workspaces/fleetd/crates/store/src/queue.rs').read()
m = re.search(r'pub fn ddl\(\) -> &\'static str \{\s*"([^"]*)"', src, re.S)
print(m.group(1).replace('\\n', '\n').replace('\\"', '"'))
PY
sqlite3 $FLEETD_DB < $RIG/qddl.sql 2>&1 | head -2

# the seat: stream channel, no tmux anywhere
$BIN seat bootstrap rigseat $HOME/workspaces --stream || exit 1

# The REAL path, mirrored step for step: task file -> `queue submit`
# (task_brief snapshot written once) -> dispatcher writes header+brief to
# queue/<id>.md (stem == job id, the tag the gate sees) -> mark_delivered
# -> seat fire.
fire_and_wait() { # <id> — fire the dispatched brief, wait for the gate
  local id=$1
  echo "=== fire $id ==="
  $BIN seat fire rigseat $HOME/.fleetd/queue/$id.md || return 1
  for i in $(seq 1 40); do
    st=$(sqlite3 $FLEETD_DB "SELECT state FROM dispatches WHERE tag='$HOME/.fleetd/queue/$id.md'")
    [ -n "$st" ] && [ "$st" != "active" ] && { echo "  gate state: $st"; return 0; }
    sleep 1
  done
  echo "  TIMEOUT waiting for gate"; return 1
}

printf 'task: produce rig-ok.txt\nverify: test -f rig-ok.txt\n' > $HOME/.fleetd/queue/qgreen.md
printf 'task: the marker never lands\nverify: test -f rig-never.txt\n' > $HOME/.fleetd/queue/qred.md
printf 'task: eyes only\nacceptance: user-verify\n' > $HOME/.fleetd/queue/quv.md
for j in qgreen qred quv; do
  out=$($BIN queue submit $HOME/.fleetd/queue/$j.md rigseat --priority 5) || exit 1
  id=$(printf '%s\n' "$out" | sed -n 's/^QUEUED id=\([^ ]*\).*/\1/p')
  [ -n "$id" ] || { echo "no id parsed for $j: $out"; exit 1; }
  body=$(sqlite3 $FLEETD_DB "SELECT task_brief FROM task_queue WHERE id='$id'")
  printf '[fleetd-job] id=%s repo=rigseat\n[fleetd-job] completion: fleetd queue done %s rigseat --evidence <path>\n[fleetd-job] liveness: fleetd queue heartbeat %s rigseat\n\n%s' \
    "$id" "$id" "$id" "$body" > $HOME/.fleetd/queue/$id.md
  # dispatcher's mark_delivered equivalent (row shape the gate sync expects)
  sqlite3 $FLEETD_DB "UPDATE task_queue SET status='delivered', claimed_by='rigseat', claimed_at=1 WHERE id='$id';"
  fire_and_wait "$id" || exit 1
done

echo "=== review auto (the checker tick) ==="
$BIN review auto 2>&1 | grep -v "^$"

echo "=== faces ==="
sqlite3 -header $FLEETD_DB "SELECT id,status,evidence_path,note FROM task_queue;"
sqlite3 -header $FLEETD_DB "SELECT id,tag,state,outcome,reject_count FROM dispatches ORDER BY id;"
echo "RIG DONE"
