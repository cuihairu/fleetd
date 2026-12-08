# CI failure ticket j1796460622fleetd — dist job linux-gnu

Ticket: "CI failed on fleetd@a5f93160693d (branch main, run 47499431524 `dist`):
head failing job: linux-gnu. Check the run, fix, push."

## Verdict: stale, already fixed — nothing to change

Both reds reported across the two runs are already fixed on `origin/main`.
No code change was required; the correct action was verification, not re-fix.

## Findings

- Reported run `47499431524` (event=push, 2026-12-05T08:30:17Z, head `a5f9316`)
  failed at the **Build fleetd + tray** step: `Package dbus-1 was not found in
  the pkg-config search path` → `libdbus-sys-0.2.7/build.rs:25:9: explicit panic`
  (`dbus-1.pc` missing for the ksni→zbus→libdbus-sys chain on the linux runner).
  Fixed by `00b4e3e` "fix: dist workflow installs dbus dev deps for tray"
  (installs `libdbus-1-dev pkg-config`).
- `git merge-base --is-ancestor a5f93160693d origin/main` → YES. `a5f9316` is a
  stale ancestor; both fix commits landed strictly after it.
- A second same-day red, run `47528680480` (head `0ca272786`, 2026-12-05T14:06),
  died at the **first clean-env gate** even though `clean-env probe` printed a
  valid `fleetd 0.1.0+g0ca2727`: the `case` pattern was pinned to the literal
  `0.1.0+g*)`, so the `*)` arm fired. Fixed by `56e3666` "fix: dist clean-env
  gate strips argv0 prefix" — now strips the argv0 prefix (`V=${V##* }`) and
  shape-matches `[0-9]*.[0-9]*.[0-9]*+g[0-9a-f]*`.
- Current head `f065ef8` has a fully green dist run `47761191423`
  (2026-12-07T06:06:21Z, push). Every step success:
  - Install tray build deps (dbus dev headers) ✓
  - Build fleetd + tray ✓
  - Test ✓ (21 passed)
  - **Package** ✓ — both gates actually executed and passed:
    - Gate 1: `clean-env probe: fleetd 0.1.0+gf065ef8`
    - Gate 2: `serve-boot gate: bound 3791 with the bundled runtime`
- `gh run list --branch=main` across all workflows, last 20 runs: **zero
  failures**. Nothing red anywhere on main.

## Actions taken

- None to the code/workflow — verified `a5f9316` is an ancestor of `origin/main`
  and that the current head's dist run is green with both clean-env gates
  exercised for the first time (the KB "后位门连爆" warning did not materialize).
- No push (no-op push would be dishonest).

## Evidence

- Green run URL: https://github.com/cuihairu/fleetd/actions/runs/47761191423
- Failing run (stale, dbus): https://github.com/cuihairu/fleetd/actions/runs/47499431524
- Failing run (stale, gate pattern): https://github.com/cuihairu/fleetd/actions/runs/47528680480
- Commits: `00b4e3e`, `56e3666`

## Post-verification run

The evidence doc itself pushed as `653eb32` "docs: record stale dist ci-fail
ticket verdict". That push triggered a fresh dist run which is also green —
**run 47762963439**, head `653eb320a`, all steps success:
https://github.com/cuihairu/fleetd/actions/runs/47762963439

So the fleet-wide state is: no red anywhere on main, and the head's own
workflow run passes end to end including both clean-env gates.

## Attempt-2 re-verification (2026-12-08, after REVIEW_STALE reclaim)

The row sat in `status='review'` for >24h with no human adjudication, so the
24h REVIEW_STALE horizon reclaimed it and re-dispatched the identical brief
at `attempt=1`. Nothing in the brief changed; the verdict is re-verified against
fresh machine facts rather than re-derived from the earlier writeup.

Re-verified this round, all from the live repo/remote:

- `git merge-base --is-ancestor a5f93160693d origin/main` → **YES**, still a
  stale ancestor. `a5f9316` is 27 commits behind `origin/main`.
- Both fix commits are present on the branch:
  `00b4e3e` (2026-12-05, "fix: dist workflow installs dbus dev deps for tray"),
  `56e3666` (2026-12-05, "fix: dist clean-env gate strips argv0 prefix").
- Only dist-relevant path that moved since the failing head is
  `.github/workflows/dist.yml` (+20/-1), which is exactly the gate fix above;
  `Cargo.lock` and `crates/tray/Cargo.toml` also moved with the dbus dep.
- Current head `9ec8b96` (= `origin/main`) has both legs green, run created
  2026-12-07T06:50:23Z with zero queue wait:
  - `dist` → **47766969406** `completed/success`
  - `windows` → **47766969463** `completed/success`

Verdict unchanged: no code or workflow change is required and there is nothing
to push. Re-fixing would mean rewriting an already-correct commit, and a
no-op push would be dishonest work.
