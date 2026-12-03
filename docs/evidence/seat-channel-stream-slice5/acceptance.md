# SEAT-CHANNEL-STREAM slice 5 — Windows node end-to-end (imac, zero tmux)

Todo line 28 ⑤/验收 "Windows 节点派一单端到端绿": the stream channel
runs a real claude turn on a Windows ship with no tmux anywhere.

## Live legs (imac, scratch ledger, staged exe, torn down after)

Host: imac (Windows, winget claude 2.1.334 via the glm gateway, scoop
git). The production FleetD service (pid 29140) was never touched; the
rig ran a staged `fleetd.exe` under `C:\Users\cui\fleetd-stream-rig\`
with `FLEETD_DB` pointing at a scratch ledger.

1. `seat bootstrap win-rig --stream` — channel dir
   `C:\Users\cui\.fleetd\seats\win-rig`, agent=claude, seats row
   executor=stream.
2. `seat fire` → detached runner → **real claude stream-json turn**:
   init line with session id + cwd + bypassPermissions on
   `stream.jsonl`; the seat did the task (Read todo → 2× Edit → 2×
   `git commit`, one per item) → `■ result success dur=11537ms`; todo
   fully checked, worktree clean. Transcript digest renders the same ◆/▷/■
   face as on linux.
3. Presence: `win-rig idle exec=stream`.
4. `seat send` → fresh runner **resumed the same session**
   (state `session_id=6b24950d…` unchanged), replied `send-probe-ok`,
   `result success dur=2036ms`.
5. Ledger: every fire recorded its dispatch row (baseline e13e673 →
   4baa4a3); three stop events all `completed`, gate `review_pending`
   ×3; open 2→0 → no feed → natural runner exit.

## Two live-caused fixes (both in `crates/core/src/launch.rs`)

- **`.exe` suffix lookup**: `locate` scanned bare names only — the
  runner died at once with "claude not found on PATH" while `where
  claude` found `claude.exe` (WinGet Links). Now the `.exe` candidate
  rides beside the bare name in PATH and the home fallback, and `HOME`-less
  environments fall back to the platform home dir (Windows ssh sessions
  carry USERPROFILE, not HOME). Unit test: `the_exe_suffix_is_a_lookup_candidate`.
- **Detachment that survives the spawner**: two kill paths proven live.
  First fire: the runner (console-attached child) died when the fire
  ssh session's console closed — state frozen `running`, dead pid, claude
  killed mid-request. Second try (DETACHED_PROCESS only): died the same
  way — an sshd session job (kill-on-close) claims every child, console
  detach notwithstanding. Fix: `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
  | CREATE_BREAKAWAY_FROM_JOB`, with a graceful retry without breakaway
  for jobs that refuse it. After the fix the runner survived the spawner's
  session end and completed turns launched from an ssh face.

## Honest anomalies (recorded, not hidden)

- **Cross-attribution**: dispatch 2 (the console-kill era fire whose
  claude died mid-turn) was closed `completed` by a later stop event
  riding turn 3's commits (head had moved by someone else's work). This
  is precisely the "Stop 挑该席最新在飞行" seat-level attribution bug
  that ticket DISPATCH-ATTEMPT-001 (todo line 38) exists to fix — live
  evidence for it, no code change in this slice.
- **Dead-session resumability**: a runner killed mid-turn never writes
  the `session-id` file (written only after a turn returns), so the next
  turn starts fresh rather than resuming the dead session. Turn 3's
  `resume=fresh` after two killed turns is that face working as designed;
  the resume chain (slice 1 leg, linux) is intact once a turn completes.
- The first fire's dispatch row (killed era) stays unclosed `active` —
  an honest orphan of the pre-fix binary; the rig and its scratch ledger
  were deleted after the evidence copy.

Evidence: live/transcript.txt, live/state-final.json (send turn,
resumed session), live/session-id.txt, live/ledger.db (rig books),
live/git-log.txt.
