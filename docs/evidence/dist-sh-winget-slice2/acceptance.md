# DIST-SH-WINGET slice 2 — selfupdate rides the release channel (④)

## Faces

- `SHA256SUMS-windows.txt` joins the nightly (windows.yml small edit:
  sums computed next to the exes, uploaded in the same `gh release
  create` — the release face itself untouched, so the existing daily
  channel cannot regress).
- `fleetd selfupdate channel [--check] [--base <url>]` — the
  installed-node updater: download the channel asset (linux tar.gz /
  windows exe), verify sha256 against the published manifest (refusing
  when the manifest carries no line for the asset), swap in place with
  exactly one `.bak`, rollback if the new binary cannot say `--version`.
  No checkout, no cargo — the build-based `update` stays the flagship
  face. `fleetd selfupdate status` unchanged.

## Legs (rig + real)

- check: `channel file://… offers d4bcec1 (this binary: d4bcec1)`;
- swap: `.bak` created, both binaries probe clean, honest restart hint;
- tamper: one flipped byte → `sha256 mismatch … manifest <h>, downloaded
  <h>`, rc 1, installed binary intact;
- real channel check: `offers 6a47a53 (this binary: d4bcec1)` — the
  rolling nightly lags main, and the check face displays the true delta;
  no swap was performed (a swap would downgrade, and channel swaps to an
  older build are refused nowhere yet — noted as a known edge: the
  updater trusts the channel's ordering).
- Version-delta swap display pends the next nightly cycle: the only
  older binary available (6a47a53) predates the face, so it cannot act
  as the updater; a node installed from tonight's nightly performs the
  first real-delta selfupdate tomorrow.

## Unit tests

`sums_find` picks the asset line, rejects junk and wrong-length hashes.
Suite 780 green.
