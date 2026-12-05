# BOARD-R5 evidence — panel seat status split into gate / state / current_task

Taskbook source: todo.md line 16 (merged from the original BOARD-001).
Field problem: the summary's `seats[].status` is ONE seats-table column
carrying BOTH facts — `set_gate` writes `disabled` (the gate) or `idle`
(run state) into the same word, and nothing in production ever wrote a
`running` value at all (grep: the only writers are `set_gate` and the
bootstrap `idle`). So a gated seat mid-turn was unrepresentable, and a
panel "idle" said nothing about whether a turn was live.

## What was built

- **SeatRow trio** (`report::summary`): `gate` (`open`/`disabled`, read
  from the same column `is_disabled` trusts), `state` (`running`/`idle`,
  from the seat's open dispatches row — `finished_at IS NULL`, the
  stop-hook ingest's truth), `current_task` (that row's tag, None when
  idle). The legacy `status` stays on the wire (additive contract) so a
  pre-R5 reader degrades to what it always showed.
- **Merge overlay** (`scheduler::events::merge_summary_contract`): the
  three fields ride the same overlay that adds the legacy columns to the
  tray board contract. `state` merges the TWO run signals the taskbook
  names: the open dispatches row OR the presence face's `busy` word
  already on the row — either source reads `running` in the summary face.
- **`fleetd fleet overview` rendering** (`report::fleet_view`): the
  marker now decides from (gate, state) — `⊘` for a disabled gate,
  `●` for running — and the TASK column prefers `current_task` over the
  legacy tag. A payload without the new fields falls back to the legacy
  `status` word (old flagships render unchanged).

## Deliberate scope decisions

- **The remote-log probe is NOT in this face.** `/v1/fleet/summary`
  answers per GET for every seat; a hostexec round per row would cost a
  fleet sweep per panel refresh. The remote-log liveness stays where R1
  put it (`fleetd job status <id>`, per demand). The open-dispatches
  signal is the stop-hook truth and covers the acceptance arc; presence
  `busy` covers turns that never had a dispatch row (user-typed turns).
- **Summary seats = presence-visible seats** (the board contract's rule,
  SEAT-HOST-SPLIT-001 keeps legacy-only rows out). A seat with a live
  turn always has presence, so real running seats flow through; raw
  `seats`-table rows without presence don't (unchanged behavior).
- **The tray is untouched**: it renders the RAW board doc
  (`board_json`), which never goes through the merge — its `busy` word
  and its tests are exactly as before.

## Tests

- `report` (9 passed): `gate_state_and_current_task_are_three_
  independent_facts` — a disabled gate WITH a running turn shows both;
  `finishing_the_turn_flips_state_to_idle_and_clears_the_task` —
  running → finished_at → idle + task cleared, and `set_gate` changes
  the gate word only.
- `fleet_view` (new test): an R5 payload renders `⊘` + running +
  current_task in the TASK column; legacy tag dropped when a task exists.
- `scheduler` merge/composition (TRAY-COUNT-001 contract updated): the
  full-composition test now pins `state=running`, `gate=open`,
  `current_task=TRAY-COUNT-b` (newest open row) alongside the legacy
  columns.
- Workspace: scheduler 245/0, report 9/0, remaining suites 623/0 —
  **868 passed, 0 failed** total. One scheduler rerun was needed after
  the contract-test update (the failure WAS the R5 change flipping the
  expected word, caught by the suite as designed — not the R3 TMPDIR
  race, which did NOT recur under a private TMPDIR).

## Live fire (rig: scratch HOME + scratch FLEETD_DB + serve --http :3901)

Seeded: seats row `gated-runner` (status=disabled), `plain-idle` (idle);
presence rows for visibility; one open dispatch `B5-TASK` for
gated-runner. Freshly built debug binary served the face.

1. Mid-turn: `GET /v1/fleet/summary` →
   `gated-runner {gate: "disabled", state: "running", current_task:
   "B5-TASK", status: "disabled"}` — gate and run state shown
   simultaneously, the pair the old single column could not express.
   `plain-idle {gate: "open", state: "idle", current_task: null}`.
2. Turn finished (`finished_at` stamped): same seat over the same face →
   `{gate: "disabled", state: "idle", current_task: null}` — state
   flipped, gate INDEPENDENT, task cleared.
3. `fleetd fleet overview http://127.0.0.1:3901` renders the trio:
   `⊘ gated-runner  -   idle` (gate marker + state column) and the
   dispatch history row `gated-runner B5-TASK ✓ done`.

Rig torn down (serve killed by exact pid; dirs removed).
