# BOARD-R1 acceptance (ADOPTED receipt has no picture — the job status face)

Date: 2026-12-05 · Seat: fleetd

## What was built

1. **ADOPTED carries the log path** — the machine route's
   `ADOPTED machine=... reply=...` line now ends with `log=<path>`, and the
   legacy route's `LEDGER id=...` line gained the same `log=<path>` field
   (2026-12-04/05 live traffic showed most imac dispatches land via the
   legacy fallback after the dev machine's first-pick launch fails, so the
   hint has to ride both routes or it would almost never be seen). Path is
   `<scratch>/fleetd-<seat>.log` per the HeadlessExecutor convention,
   resolved from the host's `scratch_dir()`.
2. **`fleetd job status <dispatch-id>`** — reads the `tasks` row the
   dispatch printed as `LEDGER id=...` (`store::ledger::task_row`), then
   probes the seat log on the host run face twice, 3 s apart, and prints
   JOB / LOG / SAMPLE1 / SAMPLE2 / TAIL / VERDICT. The verdict comes from
   the pure `fleetd_core::jobstatus::verdict`:
   - ledger-terminal row (state done/failed/... or finished_at set) → done;
   - log grew between the samples → running (beats mtime freshness);
   - no growth + last write < 180 s → running (the taskbook's mtime rule);
   - no growth + last write >= 180 s → done;
   - log missing / mtime unreadable / host unreachable → unknown, never a
     guess (an unreachable host prints VERDICT unknown and exits 0).
3. **Pure core + ledger mock** — `crates/core/src/jobstatus.rs`
   (remote_log_path / probe_command / parse_probe / verdict, 13 tests);
   `store::ledger::task_row` with an in-memory-ledger test.

## Tests

```
cargo test -p fleetd-core --lib          -> 294 passed (13 new jobstatus)
cargo test -p scheduler  --lib           -> 161 passed
cargo test -p store      --lib           -> 245 passed (task_row new)
cargo check --bin fleetd                 -> ok (3 pre-existing warnings)
scripts/ci/check_no_cjk_comments.py      -> OK
```

## Live fire (real imac, isolated build)

Build: `cargo build --release --target-dir /tmp/board-r1-release` (the
main checkout's deployed binary was not touched).

**done leg on an earlier row** (dispatched ~17 min before, log quiet):

```
$ fleetd job status 1796425360-kode
JOB id=1796425360-kode host=imac repo=kode state=dispatched dispatched=1278s ago
LOG path=C:\Users\cui\fleetd\fleetd-kode.log
SAMPLE1 size=2226 age=1042s
SAMPLE2 size=2226 age=1046s
TAIL | (3 lines of the finished turn's output)
VERDICT done — the log went quiet past the idle threshold, or the ledger row is terminal
```

**running → done arc on a fresh probe** (`dispatch-file /tmp/board-r1-kode.md kode`,
row `1796426742-kode`, first pick `dev` failed launch → legacy fallback → imac,
the exact 12-04/05 shape):

```
$ fleetd job status 1796426742-kode        # ~1 min after dispatch
JOB id=1796426742-kode host=imac repo=kode state=dispatched dispatched=58s ago
LOG path=C:\Users\cui\fleetd\fleetd-kode.log
SAMPLE1 size=880 age=47s
SAMPLE2 size=880 age=50s
TAIL | (the probe turn's live output: kode git heads + working tree state)
VERDICT running — the seat log is being written

$ fleetd job status 1796426742-kode        # ~5 min after dispatch
SAMPLE1 size=880 age=303s
SAMPLE2 size=880 age=307s
VERDICT done — the log went quiet past the idle threshold, or the ledger row is terminal
```

**error paths**:

```
$ fleetd job status no-such-id
Error: no dispatch row 'no-such-id' — use the id dispatch printed as LEDGER id=...
$ fleetd job status                        # missing id
Error: usage: fleetd job status <dispatch-id>
```

## Known blind spots (accepted, printed in the verdict's shadow)

- A run silent for >= 180 s mid-flight misreads as done — the tail lines
  above the verdict are there to catch it by eye.
- The first dispatch attempt picked `dev` and failed (`claude` not on
  dev's PATH) before the legacy fallback reached imac: machine-route
  first-pick failures burn an attempt. That is BOARD-R2/R3 territory, not
  this order.
