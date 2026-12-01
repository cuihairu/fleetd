# I18N-DRAIN-SEATS acceptance (fleetd seat, job j1796107484fleetd, 2026-12-01)

Scope: user order "主要是改席位" -- drain the remaining Chinese comments in the seat repos (fleetd, kode) plus beacon.
Comments only: strings, identifiers, directives and user-order quotations inside string literals are untouched; every batch
was proven comment-only by masking comments and comparing the code byte streams, then tested before push.

## fleetd (P1) -- done, gate at 0

| item | value |
|---|---|
| commit | `3f8e9ad` i18n: translate remaining comments to english, add cjk comment gate (pushed, ancestor of main `1f2318a`) |
| before | 88 CJK comment occurrences in 24 files (lexer count, `fleetd-01-before.txt`); the brief's plain grep said 94 lines |
| after | `i18n gate: OK (no CJK in comments)` EXIT=0 (`fleetd-02-after.txt`) |
| gate | `scripts/ci/check_no_cjk_comments.py` + `cjk_comment_lexer.py` + `verify_comment_only.py`, wired into `.github/workflows/windows.yml` (the only workflow in the repo) |
| tests | `cargo test` TEST_EXIT=0, tray windows-gnu type check CHECK_EXIT=0 (`fleetd-03-build-test.log`) |
| comment-only | 24 changed source files in index vs HEAD, code+strings identical (reviewer.rs / singleinstance.rs carry a sibling seat's uncommitted rustfmt hunks, not part of this job) |

Residual: 0.

## kode (P1, the bulk) -- 5 batches delivered, remainder carried by todo.md I18N-DRAIN-002

Batch tooling (committed in kode `4353321d8` / batch 1): `scripts/ci/i18n_batch.py plan|apply|status|prune-baseline`, gate
`check_no_cjk_comments.py --ratchet scripts/ci/cjk_comment_baseline.txt` (baseline only shrinks, CI stays green mid-drain),
`verify_comment_only.py`. Selection: fewest occurrences first, 40 files per batch, `src/*,crates/*,scripts/*`; generated files,
tests and the other seat's dirty files excluded.

| batch | commit (kode main) | files | spans | occurrences | baseline files | tests |
|---|---|---|---|---|---|---|
| 1 | `0c29fc923` (+ `417834287` tooling, `0e37f09cd`) | 40 | 82 | 41131 -> 41049 | 1656 -> 1616 | compile + vitest green |
| 2 | `8df3ae0c4` | 40 | 232 | 41049 -> 40817 | 1616 -> 1576 | green |
| 3 | `60d39b776` | 40 | 364 | 40817 -> 40453 | 1576 -> 1536 | green |
| 4 | `127db863c` | 40 | 517 | 40453 -> 39936 | 1536 -> 1496 | cargo check kode-mcp --tests / kode-server + parser --examples, compile, vitest 1037 files 13296 tests, all exit 0 |
| 5 | `e6e431c8b` | 40 | 734 | 39936 -> 39202 | 1496 -> 1456 | cargo check kode-server --tests / kode-server + parser --examples, compile, vitest 1037 files 13296 tests, all exit 0 |

Job total: 41131 -> 39202 occurrences (-1929), 1656 -> 1456 files (-200). Every batch: comment-only check OK, ratchet gate OK,
pushed to `origin/main` fast-forward. Per-batch records: `docs/evidence/i18n-drain-seats-20261201/kode-02-batch01.txt` ...
`kode-06-batch05.txt` (in kode). Ledger: kode `todo.md` line I18N-DRAIN-001 ticked, relay entry I18N-DRAIN-002 written with the
remaining scope (commit `0109ecf1a`).

Residual: 39202 occurrences in 1456 files (lexer count). Not yet reached by the batch order: ADVREV-24's three files
(`src/languageProviders/navigation.ts` 149, `crates/kode-mcp/src/protocol_frame.rs` 58, `src/activate/diagnostics.ts` 261 occurrences);
deliberately excluded pending their own batches: `src/generated/*` header templates, `tests/*`, `crates/*/tests/*`, `src/test/*`.

## beacon (P3) -- done

| item | value |
|---|---|
| commit | `5044721` i18n: translate comments to english in mimo-counter (pushed to beacon main) |
| file | `tools/mimo-counter.py` (lexer count 8 -> 0; the brief's grep said 4 lines) |
| gate | `i18n gate: OK (no new CJK in comments)` run with the kode lexer over the beacon worktree |

Residual: 0.

## Fleet-side incident observed while working (not caused by this job, reported to the user)

Since 2026-12-01 21:24:16 the production ledger `~/.fleetd/ledger.db` carries schema version 14 (migration applied by the
TOOLENV-001 work-in-progress) while `crates/store/src/ledger.rs` on main still declares `SCHEMA_VERSION = 13`; every v13 fleetd
binary refuses the ledger, so serve/dispatch is stalled until the constant is bumped, rebuilt and the flagship restarted via
`systemctl --user restart fleetd`. The dirty files belong to a sibling seat and were not touched. Heartbeats for this job were sent
with the v14 build at `/tmp/i18n/fleetd-14-target/debug/fleetd`.
