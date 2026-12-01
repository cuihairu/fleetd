#!/usr/bin/env bash
# Restore the flagship serve after the production ledger moved to schema v14
# (TOOLENV-001 working-tree migration, 2026-12-01 21:24:16) while every binary
# on the production path still spoke v13. Installs a v14-capable build
# (1f2318a + the v14 migration) as the active binary AND as the rollback
# target: the serve's 6-hourly self-update tick fails at its origin check and
# then copies fleetd.bak over the active binary, so a v13 .bak would bring the
# outage back at the next tick (2026-12-02 04:49).
set -euo pipefail
NEW=/home/cui/.cache/fleetd-v14-target/release/fleetd
D=/home/cui/workspaces/fleetd/target/release
INC=/home/cui/.cache/fleetd-incident-20261202

echo "== $(date +%FT%T%z) restore start"
echo "-- before:"
for f in "$D/fleetd" "$D/fleetd.bak"; do
  printf '%s  %s  %s\n' "$(sha256sum "$f" | cut -c1-12)" "$("$f" --version)" "$(schema=$("$f" schema); echo "$schema")"
done
echo "running image: $(/tmp/running-fleetd-image --version) schema=$(/tmp/running-fleetd-image schema)"

echo "-- keep every old binary under $INC (nothing is deleted):"
cp -p "$D/fleetd"     "$INC/fleetd.ondisk-v13-g8a48f9d-20261201T2249"
cp -p "$D/fleetd.bak" "$INC/fleetd.bak-v13-g8a48f9d-20261201T0744"
cp -p /tmp/running-fleetd-image "$INC/fleetd.running-v13-gc27a052-20261201T1649"
ls -la --time-style=full-iso "$INC" | grep fleetd

echo "-- new binary: $("$NEW" --version) schema=$("$NEW" schema)"
test "$("$NEW" schema)" = "14"

echo "-- install (copy to a staged name, rename over: a busy executable cannot be written in place):"
cp "$NEW" "$D/fleetd.v14.new"     && mv -f "$D/fleetd.v14.new" "$D/fleetd"
cp "$NEW" "$D/fleetd.bak.v14.new" && mv -f "$D/fleetd.bak.v14.new" "$D/fleetd.bak"

echo "-- after:"
for f in "$D/fleetd" "$D/fleetd.bak"; do
  printf '%s  %s  %s\n' "$(sha256sum "$f" | cut -c1-12)" "$("$f" --version)" "$(schema=$("$f" schema); echo "$schema")"
done

echo "-- systemctl --user restart fleetd"
systemctl --user restart fleetd
sleep 3
echo "unit: $(systemctl --user is-active fleetd)  $(systemctl --user show fleetd -p MainPID --value)"
echo "== $(date +%FT%T%z) restore done"
