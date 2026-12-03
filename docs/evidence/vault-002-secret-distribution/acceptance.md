# VAULT-002 acceptance evidence

Date: 2026-12-04
Task (todo line 67): vault distribution (docs/vault-design.md layer 2) —
flagship pulls persona → public-key seal → relay F2 delivery → ship lands
`~/.fleetd/secrets/<identity>/<item>/<field>` 0600 (the `file` backend's
fill path). Default off; only an explicit `fleetd tools config sync
--scope <ship>` triggers it. Acceptance: two-machine live, zero plaintext
on the relay/public capture, flagship never holds plaintext.
Verdict: PASS on all three acceptance terms plus default-off, refusal,
TOFU registration and re-sync legs.

## Rig

- Flagship: scratch face on this box (`HOME=/tmp/vault-home`,
  `FLEETD_DB=/tmp/vault-home/.fleetd/ledger.db`, `serve --http --public
  --port 3798`, `FLEETD_NO_AGENT=1`); the production flagship untouched.
- Persona: a fake Connect API on a scratch unix socket
  (`/tmp/vault-persona/connect.sock`, token `pconn-probe`) serving one
  item `probe-svc` with a SYNTHETIC value — the real persona vault (24
  api_keys, auto-lock policy) is never touched, per the VAULT-001 ruling.
- Wire capture: a byte-logging TCP proxy (:3797 → :3798); the ship dials
  the proxy, so every byte of every beat + handout + answer is on disk.
- Ship: work-runner (10.147.19.166), scratch HOME `/tmp/fleetd-vault`,
  new binary + libpython .so deployed over ssh (bootstrap only); agent
  dials the proxy and beats every 30s.

## Live round trip (legs 1–2, `live/leg1-*`, `live/leg2-*`)

1. Ship beats → its X25519 public half (`agent.key`, 0600, generated on
   first use) registers TOFU in `agent_keys` — only the public half ever
   crosses; the private half never leaves the ship.
2. `fleetd tools config sync --scope work-runner --ref
   probe-svc/probe-svc/api_key` → flagship resolves through the persona
   Connect API (two calls, bearer token), seals the value to the ship's
   registered half (libsodium sealed box, ephemeral key per seal), queues
   `secret-…` (kind=secret, payload = sealed batch), audit event
   `vault.sync.queued` carries refs only.
3. Ship's next beat takes the handout (`PullDispatch.secret`), opens the
   sealed items under its own key, lands
   `.fleetd/secrets/probe-svc/probe-svc/api_key` mode 0600 (dirs 0700),
   logs "1 item(s) (never logged: values)" → "applied=1 errors=0".
4. Next beat answers `secret_results` → flagship settles the row `done`
   + `vault.sync.applied`.
5. The fill path feeds its consumer: `FLEETD_CRED_BACKEND=file fleetd
   cred check` on the ship reads the landed file through VAULT-001's
   file backend (ok, len=23, sha256=f6026eeff275).

## Zero-plaintext terms (`live/leg3-wire-capture.txt`)

- Wire transcript: 6144 bytes captured (heartbeats + both secret
  handouts + answers). The dispatch is visible as
  `"sealed":"gVSpbECy8…"`. Plaintext value occurrences: **0**.
- Flagship tree including ledger db: plaintext occurrences: **0**.
- The flagship holds plaintext only in memory (the `Secret` type, zeroed
  on drop) between persona fetch and seal; the ledger stores ciphertext
  only.

## Default-off and negative terms (`live/leg4-negative.txt`)

- No `--scope` / no `--ref` → usage error, rc=1. Nothing moves without
  the explicit command naming both.
- Sync to a ship with no registered key → explicit error naming the
  cause ("registers on its first heartbeat; run the ship's agent first").
- Wrong persona token → `credential refused: persona connect token
  rejected (HTTP 401)` — the persona seam is live in the sync face.
- Re-sync: fresh ephemeral key per seal (two deliveries, ciphertexts
  differ), ship re-applies in place (overwrite), both rows `done`.

## Design notes / deviations

- The persona side runs against a fake Connect server (scratch socket).
  The sync face exercises the real `persona` backend code path (same two
  calls, bearer-token auth, typed errors); the refusal leg proves the
  auth seam live. Delivering REAL persona keys to a ship's disk is a
  user-owned operation (数据外发默认关) — not an acceptance move.
- `tools config sync` requires explicit `--ref`s rather than an --all
  mode: the persona API exposes no identity dimension, and inventing one
  at sync time would guess the ship-side file layout. Explicit refs map
  1:1 to `SecretRef` (IDENTITY/ITEM/FIELD) and to the file backend path.
- Secret delivery rides the same single-dispatch-per-beat pull queue as
  agent tasks and exec requests: a pending agent task is handed out
  first, a queued secret waits behind it (drains within beats).
- crypto_box 0.9: `PublicKey::seal` + `SecretKey::unseal` are the full
  libsodium sealed-box pair (the first integration attempt hand-assembled
  the open side against the wrong public key and failed closed — the
  tests caught it before anything shipped).
