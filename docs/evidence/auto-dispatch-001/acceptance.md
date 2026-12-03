# AUTO-DISPATCH-001 slice: pointed feed + seat_feed ledger + shell watcher retirement (2026-12-04)

Ticket todo.md line 31. Faces ① trigger / ③ ignition / ④ throttle / ⑤ noauto
were already structural from SEAT-CHANNEL-STREAM slice 2 (stop-event feed,
one-feed-per-completed-turn, noauto_flag_set honoured from both flag dirs).
This slice delivers ② ⑥ ⑦.

## ② pointed discovery
- `fleetd-core::presence::next_task_at` — the seat's first unchecked,
  unblocked `[P0]`/`[P1]` todo line, returned as a short head
  (`"TARGET [P1]"`, 64-char cap) so a multi-thousand-char ticket line is
  never echoed into a prompt. No candidate → `None` → the generic
  continuation order alone.
- `feed_in_at` appends `(自动指派)下一单: <head>` to the fed prompt (inbox
  and fresh-turn branches alike); `feed_in` resolves the conventional
  `~/workspaces/<seat>` workdir, tests inject a scratch one.

## ⑥ seat_feed ledger + `fleetd seat-feed list`
- Every feed writes one `events` row `kind='seat_feed'`,
  `note = "{inbox|turn} {head|(none)}"` — same chain the stop hooks write.
  The retired shell watcher kept no trail.
- `fleetd seat-feed list [--limit N]` (default 20, newest first, local
  time) reads them back; empty face prints nothing, rc=0.
- Rig: scratch FLEETD_DB + staged exe — empty face + two seeded rows
  render correctly (live/seat-feed-rig.txt). Writer face is unit-proven
  (`feed_points_at_the_first_open_p0p1_and_leaves_the_seat_feed_row`,
  `feed_without_a_p0p1_candidate_keeps_the_generic_order`); the in-serve
  feed starts writing rows at the flagship's next restart (deliberately
  not restarted mid-turn — see Go-live below).

## ⑦ fleet-idle-watch 下线
- `fleetd job remove fleet-idle-watch` (fleetd-managed job — the allowed
  retirement face; crontab untouched). Row gone from `job list`; last
  pane-keyword tick 04:40, no stray process. live/job-retire.txt.
- Its misjudge duty (12-03 `esc to interrupt` false-busy) dies with it;
  feed decisions are now single-source: the stop event + presence state.

## Go-live note (honest)
The flagship serve process (systemd user unit, ExecStart from
target/release) still runs the pre-pointer binary: kode was mid-turn at
closeout and a serve restart could swallow its next stop-hook POST. The
CLI faces are live now; the in-serve pointer + seat_feed rows activate at
the next serve restart — natural moment: the SEAT-CHANNEL-STREAM kode
production migration (user-gated), one restart carrying both.

## Gates
- cargo test --workspace: 784 passed / 0 failed (4 new).
- i18n gate OK (CJK only in string literals, gate-clean).
- Commits: 4420dcb feat: pointed auto-feed and seat-feed ledger face;
  6d9a50a fix: seat-feed list local time. Pushed to main.
