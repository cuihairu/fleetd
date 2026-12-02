# P3-BATCH-A re-verification — re-dispatch j1796078367, 2026-12-03

The dispatch was a re-send of already-landed work (seat KB:
`duplicate-dispatch-already-landed`). Verified instead of redone.

Landed (all on origin/main): `1ce523f` (B: queue snapshot test owns its
write counter), `bb41d79` (A: update reports the versions read off the
target), `a7ace00` (bak probe env assignment before `timeout`).
Original evidence: `../acceptance.md` (A live on work-runner, B 20x store
runs, workspace suite 451 passed).

## Fresh machine evidence (this re-verification)

### A · live local update, three-segment output

Pre-state (06:47): unit active, MainPID 2192432, served exe
`/home/cui/workspaces/fleetd/target/release/fleetd` at `0.1.0+geea662d`,
no `.bak` on disk (tree had been rebuilt without an update), CLI in tree
identical. work-runner was unreachable over ssh (connect timeout, likely
CI load — KB `work-runner-ci-load-stalls-admin-channel`), so the live run
took the task book's `--host local` path with `--restart`.

```
$ ./target/release/fleetd update --host local --restart
update on local: pushed b1ccf8d, remote eea662d -> 2517562 (restarted)
rc=0
```

Post-state, read off the machine (update-local.log, verify-local.log):

| fact | value | matches |
|------|-------|---------|
| `.bak --version` (target/release/fleetd.bak), read 06:52 | `0.1.0+geea662d` | `remote_before` ✓ |
| `/proc/<MainPID>/exe --version` (2437090) | `0.1.0+g2517562` | `remote_after` ✓ |
| unit | active, NRestarts=0 | ✓ |
| ledger events 2058 | `local pushed b1ccf8d, remote eea662d -> 2517562 restart=true` | same format ✓ |

Shared-checkout churn around the proof (verify-local.log): three minutes
after the readback, `target/release/fleetd.bak` rotated to `2517562`
(06:54) with no second local `update_applied` row, and the on-disk
`target/release/fleetd` was rebuilt by a sibling at 06:56 while the serve
still runs this update's image (2437090, `/proc/<pid>/exe` probe holds
`2517562`). Most likely shape: a sibling seat's local update whose build
failed under the concurrent cargo load (load ~29, three other rustc runs)
— `backup_active` runs before the note is written, so a failed update
silently rotates `.bak`. Follow-up material for the update face; the
proof above was captured before the churn.

Concurrent-checkout skew, recorded honestly: `pushed` (`rev-parse HEAD`
after the pull) says `b1ccf8d` while the built binary stamps `2517562` —
sibling seats committed `49ae01a`+`b1ccf8d` (docs only, 06:50) in this
shared checkout between the build step and the rev-parse step of the same
update. The stamp was correct for the tree rustc actually compiled; no
code changed hands. Not a readback defect (both remote segments are exact
against the files), but `pushed` on a shared checkout can skew from the
stamp by in-flight docs commits — a known cost of the shared-workspace
layout, follow-up material for the update face, out of scope here.

### B · store suite 20 consecutive runs

`cargo test -p store --lib` ×20, fresh run at head 41d81e2-era tree
(store-20x.log): 20 × `test result: ok. 117 passed; 0 failed` (grew from
the original 103 — sibling seats added store tests), 20 × `rc=0`, zero
`FAILED` lines. First attempt's log was discarded: the earlier background
loop overlapped the rewrite (two writers, one file) — rerun clean with no
concurrent writer.

### A · selfupdate unit tests

`cargo test -p scheduler --lib selfupdate`: `20 passed; 0 failed`,
`rc=0` (tests.log; grew from the original 11 with the rest of the fleet's
selfupdate additions).

## Verdict

Both tickets remain green at head on fresh evidence: the three-segment
update output matches the target's `.bak` and served exe exactly, and the
snapshot gate test holds its own counter through 20 parallel-suite runs.
