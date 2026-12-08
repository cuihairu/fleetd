# CI failure ticket j1796485545fleetd — windows job, head failing job `build`

Ticket: "CI failed on fleetd@0ca272786add (branch main, run 47528680540 `windows`):
head failing job: build."

## Verdict: stale, already fixed — nothing to change

The failure is `error[E0277]: *mut c_void cannot be sent between threads safely`
in `crates/scheduler/src/afunix_win.rs` (line 2134, the event-handling closure
around line 2077 — `CloseHandle`, `ERROR_PIPE_CONNECTED`, the named-pipe handles).
`could not compile scheduler (lib) due to 1 previous error` → exit 1.

Fix already on `origin/main`: **`43e786d` "fix: named pipe handle crosses thread
as isize"** — the raw `*mut c_void` handle is now carried as an `isize`, so the
closure is `Send`.

- `git merge-base --is-ancestor 43e786d 0ca272786add` → **absent** from the failing
  head. The fix landed strictly after it.
- `git merge-base --is-ancestor 0ca272786add origin/main` → YES. Stale ancestor.
- `git merge-base --is-ancestor 43e786d origin/main` → on main.

## Verification (green run, not just ancestry)

The last green `windows` run on main is **run 47735651100**, head `d2a0f8e86`,
job `build` = success:
https://github.com/cuihairu/fleetd/actions/runs/47735651100

That head **contains the fix** (`merge-base --is-ancestor 43e786d d2a0f8e86`
→ YES), so the msvc build compiles cleanly with `43e786d` present.

Current main tip `b8c2e1275` has a windows run queued (run 47764545270,
`status=queued`) — the GitHub runner pool is starved, so it has not started.
It cannot regress the build: the only Rust change since the green head is
`f065ef8` in `src/main.rs` (platform-neutral `stream_park_reason`, QUEUE-PARK-
VIS-001), and **`afunix_win.rs` is byte-identical** between `d2a0f8e86` and
`b8c2e1275` — the exact E0277 site is unchanged.

## Actions taken

None to the code/workflow. Verified the failing head predates the landed fix,
found a green windows build on a head that includes the fix, and confirmed no
drift in the failing file since. No push — a no-op push would be dishonest.

## Evidence

- Failing run (stale, E0277 Send): https://github.com/cuihairu/fleetd/actions/runs/47528680540
- Green run (contains fix): https://github.com/cuihairu/fleetd/actions/runs/47735651100
- Superseded tip run (was pool-starved, now cancelled): https://github.com/cuihairu/fleetd/actions/runs/47764545270
- Fix commit: `43e786d`

## Attempt-2 re-verification (2026-12-08, after REVIEW_STALE reclaim)

The row sat in `status='review'` past the 24h REVIEW_STALE horizon with no human
adjudication, so it was reclaimed and the identical brief re-dispatched at
`attempt=1`. Re-verified against fresh machine facts:

- `git merge-base --is-ancestor 0ca272786add origin/main` → **YES**, still a
  stale ancestor, now **15 commits** behind `origin/main` (was further behind at
  first pass; main has advanced since).
- Fix `43e786d` "fix: named pipe handle crosses thread as isize" is on
  `origin/main`.
- `afunix_win.rs` — the exact E0277 site — is **byte-identical** from the
  failing head to `origin/main` (`git log 0ca272786add..origin/main --
  crates/scheduler/src/afunix_win.rs` is empty, and `git diff 9ec8b96
  origin/main -- crates/scheduler/src/afunix_win.rs` is empty too). Nothing
  can regress it.

- State change since the first pass, worth recording: run **47764545270** was
  cited above as `status=queued` (runner pool starved). It is now
  `completed/cancelled` — superseded by the later pushes, **not** failed. No
  red anywhere.
- Greenest windows build on a head that carries the fix: run **47766969463**,
  head `9ec8b96` (`merge-base --is-ancestor 43e786d 9ec8b96` → YES),
  `build` = **success**, created 2026-12-07T06:50:23Z.
- The only change from `9ec8b96` to the current tip `origin/main` is
  `docs/acceptance-evidence/ci-j1796460622fleetd-dist.md` — a docs-only file,
  no Rust touched. The windows run it triggered is **48003719047** at head
  `015ffb1`, job `build` currently `in_progress`.

Verdict unchanged: no code or workflow change is required and there is nothing
to push. Re-fixing `43e786d` would mean rewriting an already-correct commit,
and a no-op push would be dishonest work.
