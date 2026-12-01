# CI-WIN-TEST-GATE · windows.yml test step is a real gate — acceptance

Todo item: `cargo test -p fleetd -p tray` in `.github/workflows/windows.yml` carried
`continue-on-error: true`, so a red test never failed the run (the tray
`socket_path_follows_the_userprofile_rule` test was red from TRAY-002 until c98bb82 and nobody
saw it). Acceptance: a failing test step makes the run visibly red, or at least the job summary
lists the failed test names.

Code: `.github/workflows/windows.yml` (785e2d7).

## Change

- The test step runs under `shell: bash` and pipes through `tee target/test.log`. GitHub's
  bash shell is `bash --noprofile --norc -eo pipefail`, so the step keeps cargo's exit code;
  `continue-on-error` is gone. A failure fails the run, and the two steps after it (artifact
  upload, nightly publish) are skipped — no binary whose tests failed reaches the artifact the
  update face pulls, nor the nightly.
- New step `Failed tests (annotations + job summary)`, `if: failure() && steps.test.outcome ==
  'failure'`: the `test … FAILED` / `test result: FAILED` lines go to `$GITHUB_STEP_SUMMARY`,
  and one `::error title=windows test failed::` annotation is raised per failed test.

Decided while building (trade-off, 已代决): earlier the artifact was uploaded even on red tests
("artifact first"). Now it is not. A flaky test therefore blocks the artifact for that push and
the update face keeps the previous artifact (`artifact_head_sha` picks the newest unexpired one);
a rerun is the answer to a flake, and the last 7 runs (c0716f1 … 5d80b56) were green on this step,
the pyhost timing flakes the old comment mentions did not show up again.

## Acceptance

| check                                                                   | result |
|-------------------------------------------------------------------------|--------|
| `actionlint .github/workflows/windows.yml`                              | clean  |
| summary script on a simulated failing `target/test.log` (bash, `-eo pipefail` as on the runner) | summary lists `test … FAILED` + `test result: FAILED`, one `::error` line, rc=0 — `simulate.txt` |
| exit code through `tee` (`sh -c 'exit 101' \| tee log` under `-eo pipefail`) | rc=101, both streams in the log — `simulate.txt` |
| windows run on 785e2d7: https://github.com/cuihairu/fleetd/actions/runs/46707426715 | success; `Test` success, `Failed tests` skipped, `Upload flagship exes` success, `Publish nightly` skipped (push run) — `run-46707426715.txt` |

The red path itself was not exercised on the runner (that would need a failing commit on main);
the summary step is plain bash over the log the test step wrote, and is covered by the local
simulation above.
