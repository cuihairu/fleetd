# SELFUPDATE-TICK-ROLLBACK · the serve's 6-hourly self-update tick — acceptance

Follow-up of the 2026-12-01/02 flagship outage (`docs/evidence/incident-20261202-ledger-v14/`).
Code: `crates/scheduler/src/selfupdate.rs` (`repo_of` / `local_repo` / `git_in`,
`auto_tick` → `tick_plan` → `update_local_guarded` → `guarded_rollback`,
`update_local` split into `backup_active` + `update_local_backed_up`),
`src/main.rs` (`update --auto`, the serve loop comment).

All runs on 2026-12-02 on the flagship machine, from the worktree build
`target/debug/fleetd` (`fleetd 0.1.0+gd3f010c` + the change), every fleetd binary run with
`FLEETD_DB=/tmp/…` (the production ledger is at schema v14 and this tree is v13: a run
without it would fail or worse). Nothing below touched `target/release/fleetd` or the unit.

## What was wrong

`fleetd.service` has no `WorkingDirectory`, so the serve's cwd is `$HOME`. Every git call
of the update face ran in the cwd:

| tick (journal)                                   | what happened                                                     |
|--------------------------------------------------|-------------------------------------------------------------------|
| 11-30 04:13, 11-30 23:14                         | `check failed` → `rollback("local")` → no `.bak` → "update failed AND rollback failed" |
| 12-01 16:49:05, 22:49:05                          | same `check failed` → a `.bak` existed → renamed over the on-disk binary; 22:49 put the 07:44 v13 `.bak` over a v14 build |

The tick never once reached `ls-remote` successfully, so it never updated anything, and
every tick ran the rollback arm meant for "the update broke after the swap".

## The change

1. **Checkout from the binary, not the cwd.** `repo_of(binary, fallback)`: cargo puts the
   binary at `<repo>/target/<profile>/fleetd`, so three levels up is the checkout when it has
   a `Cargo.toml`; anything else (`/usr/bin`, a scratch copy) falls back to the flagship
   checkout. `local_repo()` feeds `check()`, `behind_by`, `update_local_backed_up` and the
   new dirty-tree probe; all git calls go through `git -C <repo>`.
2. **Rollback only after the swap started.** `auto_tick` returns `check failed, binary
   untouched: …` on a failed check. `update_local_guarded` runs backup → update → (only on
   an update failure) rollback, as `guarded_rollback(backup, update, rollback)` — a pure
   three-step rule with a unit test. A failed backup removes its partial `.bak` and reports
   "before the backup, binary untouched". The `.bak` a rollback installs is therefore always
   the one this tick just wrote from the active file — never the leftover of an older update.
3. **Defer instead of guessing.** `tick_plan(up_to_date, live_load, dirty)`: live work →
   `deferred (running, queued)`; dirty checkout (someone is working there, or git failed)
   → `deferred`; otherwise update. `update_applied` is recorded before the restart (the
   restart ends the serve process that runs the tick).
4. **`fleetd update --auto`**: one tick by hand, same plan, one line.

## Acceptance

Criterion (todo.md): unit tests with a temp git repo where the cwd is not the repo and
`check` still answers; a serve tick logs `up to date` / `updated`;
`target/release/fleetd` is no longer overwritten by `.bak`.

### Unit tests — `cargo test -p scheduler --lib selfupdate` (`unit-tests.txt`)

```
test selfupdate::tests::guarded_rollback_only_rolls_back_after_the_backup ... ok
test selfupdate::tests::repo_of_reads_the_cargo_layout_three_levels_up ... ok
test selfupdate::tests::tick_plan_reports_defers_or_updates ... ok
test selfupdate::tests::tree_dirty_in_reads_a_checkout_and_calls_unknown_dirty ... ok
test selfupdate::tests::origin_head_runs_git_in_the_checkout_not_in_the_cwd ... ok
test result: ok. 20 passed; 0 failed; 0 ignored; 0 measured; 117 filtered out
```

Five new (the rest were already there). `origin_head_in` is pointed at a temp clone whose
`main` was pushed to a temp bare origin; the test process's cwd is this crate's dir inside
the real fleetd checkout, whose origin also has a `main` — the answer equals the temp
repo's sha and differs from what the cwd-relative call returns. The `/nonexistent` path
yields the named `cannot reach origin:` failure.

### Live — the same binary from directories that are not a repo (`live-check.txt`)

```
## cwd=$HOME (the serve unit's cwd: no WorkingDirectory)
build d3f010c | origin/main d3f010c | up to date
## update --auto from $HOME
up to date (d3f010c)
## the old call shape for the record: git ls-remote in $HOME without -C
fatal: 'origin' does not appear to be a git repository
```

`$HOME` is exactly the serve's cwd; the old call fails with the journal's own line, the new
one answers. `update --auto` on a clean, up-to-date tree touches nothing (no `.bak` created).

### Serve journal — pending deployment

Not yet observable: the flagship runs the v14 restore build (1f2318a + the sibling's
uncommitted TOOLENV-001) and a binary from main cannot open the v14 ledger (SCHEMA-V14-TOOLENV,
todo.md). Next tick of the running serve: 2026-12-02 07:17:38 — old code, but its rollback
is now a no-op: `fleetd.bak` was installed as the same v14 binary during the restore. After
TOOLENV-001 lands and the flagship takes a regular `update`, the first tick must log
`fleetd selfupdate: up to date (<hash>)` (or `updated …`), and `target/release/fleetd` must
keep the sha it had before the tick.

## Not in this change

- `update --rollback` by hand still installs whatever `.bak` is on disk — that is its job;
  the rule here is about the tick's automatic rollback.
- A pull that moves `HEAD` but a build that fails leaves the checkout ahead of the binary;
  the next `--check` says so (`behind N commits`) and the next tick retries.
