# BOARD-R2 acceptance (/v1/machines running never falls)

Date: 2026-12-05 · Seat: fleetd

## The bug, live on production (pre-state)

The production flagship card read `imac running=4` while the ground truth
said nothing was running — every imac seat log was at least 6126 s (1.7 h)
stale (`fleetd-kode.log` freshest at 6126 s, everything else 27000 s+):

```
$ curl -s http://127.0.0.1:3790/v1/machines   # production, old binary
imac running=4 queued=0 slots=40 keys=[... "procs" ...]

$ ssh imac "powershell ... fleetd-*.log ages"  # ground truth
6126 fleetd-kode.log          <- freshest; nothing else under 27000s
```

Four adopted rows stuck: headless `claude -p` turns post no Stop hook, so
`drain_adopt_releases_from_ledger` never releases them and only the 24 h
TTL would.

## What was built

1. **Reaper on the reconcile tick (fix option 1, the smaller change)** —
   `fleetd_core::adopt::reap_quiet(&hosts, now, idle)`: one probe round per
   adopted job over the host channel; the shared
   `fleetd_core::jobstatus::log_is_quiet` rule (same 180 s idle constant as
   the R1 verdict — one threshold, two consumers, no re-derivation) releases
   rows whose seat log went quiet. A probe with **no signal never reaps**
   (host unreachable, log missing, mtime unreadable) — a missing log must
   not read as a finished job. Wired into serve's 30 s reconcile closure
   right after the ledger drain, before `merge_into`.
2. **Shared probe face** — `jobstatus::probe_log(host, repo)` extracted so
   the R1 CLI face and the R2 tick reaper speak the same probe+parse path.
3. **One truth for counts (taskbook item 3)** — `MachineStat.procs` is
   gone (struct, pool `stats()`, the `fleetd machines` table, the
   `/v1/host/<name>` health line). The process-count probe measured a
   different unit than `running` and the two never agreed (the 9 -> 9
   double sample with procs=0 is exactly that disagreement); output is
   running(truth) + slots + queued.

## Tests

```
cargo test -p fleetd-core --lib   -> 299 passed (+6: log_is_quiet arms,
                                     probe_log local end-to-end + missing,
                                     reap quiet/warm/ghost, reap never on
                                     missing log)
cargo test --workspace            -> 30 suites ok
scripts/ci/check_no_cjk_comments.py -> OK
```

## Live rig (scratch HOME + scratch FLEETD_DB, production untouched)

Scratch serve from an isolated build (`--target-dir /tmp/b2rig-release`),
`HOME=/tmp/b2rig/home FLEETD_DB=/tmp/b2rig/ledger.db serve --http --port
3899 --no-iroh --no-tmux-hooks --no-agent`, fleet.toml naming one `local`
host with `scratch = /tmp/b2rig/scratch`:

```
$ POST /v1/machines/adopt {j-rig-stale, local, reapstale}   -> running 1
$ POST /v1/machines/adopt {j-rig-warm,  local, reapwarm}    -> running 2
$ echo ... > fleetd-reapstale.log; touch -d @1796430000     # ~53 min old
$ echo ... > fleetd-reapwarm.log                            # fresh
$ GET /v1/machines                                          -> running 2
   (one tick with a wrongly-future mtime: NOT reaped — the clamp read it
   fresh, which is the safe reading; fixed to an explicit past epoch)
$ sleep 35                                                  # 30s tick + slack
$ GET /v1/machines                                          -> running 1
serve.log: machines: running released, seat log quiet: j-rig-stale

$ POST /v1/machines/adopt {j-rig-nolog, local, nolg}        -> running 2
$ sleep 35                                                  # no log file
$ GET /v1/machines                                          -> running 2 (kept)
```

JSON on the wire carries no `procs` key. Rig serve killed by
`/proc/<pid>/exe` prefix match (no pkill).

## Go-live note (honest)

The production flagship serve still runs the old binary; its `running`
falls via Stop-hook releases / 24 h TTL until the flagship updates. The
reaper goes live with the next flagship update window (user-sanctioned
restart; a serve restart mid-turn swallows the seat stop-hook POST — kode
is mid-turn now). Same go-live pattern as VAULT-004 / AUTO-DISPATCH-001.
