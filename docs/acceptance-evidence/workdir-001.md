# FLEETD-WORKDIR-001 acceptance evidence

Date: 2026-11-29
Heads at evidence: feature `c5099ac`, fixes `5b4dbef`
(binary `fleetd 0.2.0+g5b4dbef`, built AFTER commit, deployed via
`systemctl --user restart fleetd.service`)
Task: one seat per directory — `<home>/workspaces/<seat>` on every
machine; dispatch launches there; a non-workspaces host workdir refuses
with a hint; existing violations remediated; workspaces roots cleaned;
remote machines under the same norm.

## Root cause found (worse than "old sessions")

- `dispatch_legacy` and `HeadlessExecutor::deliver_blocking` both launched
  with `cd '<host workdir>'` — the workspaces ROOT, so every dispatched
  headless seat shared one cwd. That is how six seats ended up on the root.
- `FleetConfig::pick` iterated ALL hosts and treated a host missing from
  the candidate list as load 0. The dispatch gate (falcon incident)
  withholds gated hosts from the candidate list — so gating a host made
  pick treat it as a FREE machine. Live acceptance hit exactly this:
  with imac+dev gated, legacy picked gated imac and ssh-launched there.
  Fixed in `5b4dbef`: only listed candidates are eligible (regression test
  `absent_host_is_ineligible_not_zero_load`).
- The local launch branch had an unbalanced quote
  (`> '<scratch>/fleetd-<repo>.log 2>&1` — missing closing `'`), so LOCAL
  headless dispatch always died with `unexpected EOF` and fell through to
  remote hosts. Pre-existing bug found by the first live probe; fixed in
  `5b4dbef` (both branches).

## Deliverables

- `crates/core/src/workdir.rs` — `seat_dir(workdir, seat)` composes
  `<workdir>/<seat>` (separator follows the root's style, trailing slash
  tolerated) and REFUSES: non-workspaces roots (hint names
  `[[hosts]].workdir` in fleet.toml), seat names with separators / `..` /
  empty. 4 unit tests.
- `crates/core/src/machine.rs` — HeadlessExecutor composes the seat dir
  first, before any mkdir or spawn; refusal test
  `headless_deliver_refuses_non_workspaces_workdir` proves no dir is
  created and no process starts.
- `src/main.rs` — dispatch_legacy same composition (before mkdir/launch);
  both DISPATCH report lines print the seat dir actually cd'd into.
- `mk_seat.sh` (hermes side, outside this repo) audited: already compliant
  (`tmux new-session -c /home/cui/workspaces/<repo>`, refuses MISSING_DIR).

## Acceptance results (live, 2026-11-29)

| # | check | result |
|---|-------|--------|
| 1 | `dispatch-file ... workdir-probe` (imac+dev gated) | launched on local; `claude` pid 3925807 `cwd=/home/cui/workspaces/workdir-probe`; task replied `ok`; DISPATCH line prints `workdir=/home/cui/workspaces/workdir-probe` |
| 2 | refusal face | temp config with `workdir = "/home/cui"`: machine route refused — `workdir check: host workdir '/home/cui' is not a workspaces root — ... fix [[hosts]].workdir in fleet.toml`; zero dirs created, zero processes, nothing on dev |
| 3 | gate hole (regression) | pre-fix run leaked to gated imac (recorded honestly above); post-fix probe went only to the ungated host |
| 4 | tests | workspace 25 binaries ok; core 117 (+6 new) |
| 5 | root junk (local) | 27 stale files + 2 empty weird dirs (`\tmp`, `\tmp\bw00025`, chmod u+rwx applied) archived to `~/workspaces/.archive/2026-11-29/` with MANIFEST.md (deputy-decided: archive, never delete); root files left: only `i18n-progress.md` (modified today, seat active) |
| 6 | root junk (imac) | 3 files (`custos-tray_new.exe`, `custos_new.exe`, `replay-marker.txt`) moved to `C:\Users\cui\workspaces\.archive\`; root file count now 0 |
| 7 | dev | `/root/workspaces` empty and compliant; probe artifacts cleaned |
| 8 | work-runner | `~/workspaces` holds seat dirs only, no loose files (`_cmake_shims`, `kode-batch-a`, `rillane` look like active work dirs — not touched, listed as observations) |
| 9 | openclaw | **unreachable: no route to host** (10.147.19.49) — audit + remediation blocked on the machine being up |
| 10 | hermes-guard (idle) | pane respawned (was `sleep infinity` at ~), now `cwd=/home/cui/workspaces/hermes-guard` |
| 11 | seat dirs ensured | `i18n-worker/`, `hello-lua/`, `hermes-guard/` created; cage/cockpit/cultivation/syncbond/fleetd dirs already existed |

## Pending remediation (spec-sanctioned: don't interrupt running tasks)

7 violating seats have LIVE claude processes in the pane — per the task
spec they are remediated at their session closeout, not interrupted:
`cage`, `cockpit`, `cultivation`, `fleetd` (this seat), `i18n-worker`,
`syncbond` (all at the workspaces root), `hello-lua` (at ~).
Correction for each: when the seat's claude is idle, `tmux send-keys -t
<seat> 'cd /home/cui/workspaces/<seat>' Enter` (typing into a live
composer is not acceptable). Next fires of these seats already land
compliantly (dispatch face fixed; mk_seat.sh compliant).

## Known limitations (honest deviations)

- `fleetd --config` is position-sensitive: it must be the LAST argument of
  `dispatch-file` (`fleetd dispatch-file <task> <repo> --config X`);
  anywhere else it either steals the subcommand slot or a positional.
  Pre-existing arg parsing, not changed in this task.
- `count_claude(local)` fails inside this agent's sandboxed shell, so
  legacy-path capacity display for local reads 0 in sandboxed test runs;
  the serve loop runs unsandboxed and is unaffected.
- openclaw audit pending on reachability.
