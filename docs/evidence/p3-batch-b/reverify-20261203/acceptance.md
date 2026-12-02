# P3-BATCH-B re-verification — stale redispatch of the 2026-12-01 batch

Date: 2026-12-03 · Seat: fleetd · Job: j1796080234fleetd (stale re-dispatch of the
P3-BATCH-B book; the code itself landed and was accepted 2026-12-01, commits
`dcc5e1a` + `c1ea8ac`, pushed). This session produced **fresh machine evidence at
the current head** instead of new code — the redispatch pattern in the seat KB
(re-dispatch after review-stale reclaim re-sends the original book; check existence
first: the work is already on `origin/main`).

Commits on main (2026-12-01, pushed):

| hash | what |
|------|------|
| dcc5e1a | fix: profile face keeps the cache when the script does not answer (A. PROFILE-TIMEOUT-NOSTORE) |
| c1ea8ac | feat: update section in fleet.toml and update --all (B. SELFUPDATE-001b) |

## A. PROFILE-TIMEOUT-NOSTORE — fresh live evidence (01/02/04-*.txt)

Steps run with `./target/release/fleetd resources profile local` against the real
ledger (~/.fleetd/ledger.db), at head 12e7d64:

| # | step | result |
|---|------|--------|
| 1 | `resources profile local --fresh` | rc=0, real profile stored: `=== local capability profile [fresh] ===`, i9-10880H / 48 GB / Ubuntu 26.04.1 LTS. Cache row (kind=tool, host=local, name=profile-cache) **length 5568, sha256 cd934a65a37bccbc501f2a1f5f0df7ced31f9976920844ea6f3a9d49c8ea670e** (recorded after this run). |
| 2 | `FLEETD_PROBE_SCRIPT_TIMEOUT_SECS=1 resources profile local --fresh` | **rc=1**, stderr two lines: `fleetd probe: local: bash /tmp/fleetd-discover-local-0.sh timed out after 1s, killed` then `Error: profile on local: the discover script did not answer (unreachable, failed or timed out); cache left untouched` — exactly the error text the book demands. |
| 3 | cache row re-hash after the timeout run | **length 5568, sha256 cd934a65… — byte-identical** to step 1. |
| 4 | `resources profile local` (default cap, no `--fresh`) | rc=0, `=== local capability profile [cached] ===` — cache hit. |

(2026-12-01's run, profile-cache.log, measured length=6337 sha — same behavior,
different profile content.)

## B. SELFUPDATE-001b — fresh live evidence (10/11/12/13-*.txt + run 4 above)

Unit tests at 12e7d64:

| suite | result |
|-------|--------|
| `cargo test -p scheduler --lib selfupdate` (21-unit log 21) | 20 passed: `update_hosts_cover_the_fleet` (default three), `update_hosts_prefer_the_config_and_fall_back_to_the_builtin_list` (`[update] hosts=["local","dev"]` override; empty list falls back), `shape_for("local")=Local` (config and None), `shape_for("dev", os=windows)=Windows`, `shape_for("imac", None)=Windows` (legacy name), linux default |
| `cargo test -p fleetd-core --lib config::` (22-unit log 22) | 27 passed: `update_section_overrides_the_ship_list_or_keeps_the_default`, `update_token_ref_is_optional_and_a_plain_string` |
| `cargo test -p probe --lib discover::` (20-unit log) | 14 passed, incl. `collector_stubs_shell_and_gateway` (Some→Some) and `collector_separates_no_answer_from_an_empty_host` (None vs Some(bare host)) |

Live (the 06:48 single-host run, `10-`/`11-*.txt`, plus run 4 in update-all.log):

| # | item | result |
|---|------|--------|
| 1 | plain `fleetd update --host work-runner` | rc=1 guard bail: `Error: serve has live work (running=21 queued=0); pass --restart to bounce anyway` — the live-work guard reads the fleet pool (coding seat 21 running); the book-sanctioned answer is `--restart`, which bounces only that ship's unit |
| 2 | `fleetd update --host work-runner --restart` | rc=0: `update on work-runner: pushed 2517562, remote 03d10f7 -> eea662d (restarted)` — one line, P3-BATCH-A format. Read-back: `.bak --version` = g03d10f7 (= remote_before ✓), `/proc/<MainPID>/exe --version` = geea662d (= remote_after ✓), user unit active, 1 process. `pushed` printed 2517562 while the ship got eea662d: a sibling seat rebuilt the shared-checkout binary between the scp and the final `version_of()` read — remote_before/after are read off the ship and stayed truthful (see lessons). |
| 3 | `fleetd update --all --restart` (run 4, 13-*.txt) | rc=0, all three ships: local `a495dbd -> 12e7d64`, work-runner `a495dbd -> 12e7d64`, imac `f2d8922 -> eea662d` (CI artifact; imac was reachable, so the walk succeeded on it instead of failing as the book predicted). Full read-backs in update-all.log run 4: local MainPID exe=12e7d64=remote_after, .bak=a495dbd=remote_before, unit active; work-runner MainPID exe=12e7d64, .bak=a495dbd, 1 process; imac service Running, exe written 07:07:12 (24191488 B = the artifact), `.bak --version`=gf2d8922=remote_before. Three `update_applied` ledger notes. |

## Environment incidents recorded, not code bugs

- attempt 1 of `--all` died at the local build: the shared flagship checkout carried
  a sibling seat's half-landed pkgmgr WIP (`M Cargo.toml` + untracked `crates/pkgmgr/`)
  and the build raced it → `E0433: cannot find module pkgmgr` → "release build failed;
  old binary still in place" (correctly non-destructive). After the tree settled
  (origin/main == HEAD, `cargo check --release` green) attempt 2 passed.
- the harness's tmpfs quota (EDQUOT) ate attempt 1's output; run logs were moved to
  the repo's evidence dir afterwards.
- the fleet has no production fleet.toml; the `[update]` override path is exercised by
  unit tests only, as the book says.

## Files

- `01-fresh-profile.txt`, `02-timeout-1s-rc1.txt`, `04-cached-hit.txt` — A steps 1/2/4
  (step 3 = hashes above, identical before/after)
- `10-single-host-guard-bail.txt`, `11-single-host-work-runner.txt` — B single-host runs
- `12-all-attempt1-local-build-race.txt` — the poisoned attempt 1 (record kept)
- `13-all-run4-three-ships-rc0.txt` — attempt 2 output (also appended as run 4 to
  `../update-all.log`)
- `20-unit-probe-discover.log`, `21-unit-scheduler-selfupdate.log`, `22-unit-core-config.log` — unit-test logs
