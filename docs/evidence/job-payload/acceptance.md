# FLEETD-JOB-PAYLOAD-IMPL acceptance evidence

Date: 2026-11-30. Live run on this seat; isolated env (/tmp/payload-live,
own ledger migrated v1→v9, fleet.toml with one dummy host so a passing
dispatch fails later at routing — proving the gate passed without touching
any real seat). Production ledger deliberately NOT opened by this binary:
the running serve is still the v8 build and an old binary refuses a newer
db; v9 lands there at the next selfupdate that ships this head.

## Trio schema unit tests (core/job.rs)

16 tests: full declaration parse / no-declaration legacy defaults (repo
guessed from hint, acceptance still parsed) / multi data-input across
lines / missing-repo refusal names the gap / container+outputs-no-volume
refusal (and volume declared clears it) / vm same gate, tmux exempt /
full-width colon + list markers / illegal repo shape refused / cred value
shapes refused, key shapes pass / container tools need version pins, tmux
doesn't / unknown runtime word is an error not a downgrade / acceptance
grammar reused from GATE-001 (no reimplementation) / baseline lands in
TaskPayload / spec_json round-trips / declared_keys listing.

Store: payload columns test (declared book → env_spec/data_spec JSON;
legacy book → NULLs; broken trio → `invalid: …` refusal kept in the
ledger) + migration v9 column test. Workspace total: 313 passed, 0 failed.

## Missing-item refusal messages, live

1. declared tools, no env-repo, empty repo hint →
   `Error: dispatch refused (job payload invalid): no env-repo declared
   and no repo guessable` — no DISPATCH line, no seat contacted.
2. `env-runtime: docker{image=rust:1.83}` + `data-output:` and no
   `data-volume:` →
   `Error: dispatch refused (job payload invalid): container task declares
   1 output(s) but no data-volume (products would be lost with the
   container)` — the outputs × runtime pre-gate.

## Legacy compatibility regression, live

3. task book with zero trio declarations (`acceptance: self-check` only)
   → no refusal; flows straight to `DISPATCH repo=meshlet ->
   machine=dummy` (fails later only on the dummy host's workdir config —
   the point is the payload gate passed it).
4. fully declared valid book (tmux runtime + repo + tools + outputs +
   adversarial) → same: past the gate into routing.

## Where the gates sit

- `dispatch()` in the binary refuses BEFORE gate/host/machine work —
  every path (queue tick, dispatch-file) flows through it.
- `record_dispatch` stores env_spec/data_spec JSON for declared books
  (NULL for legacy, refusal text for broken ones) — migration v9,
  presence-guarded ALTERs per the DBMETA rule.
