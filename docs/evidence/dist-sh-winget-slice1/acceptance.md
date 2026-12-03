# DIST-SH-WINGET slice 1 — linux gnu channel + curl installer

Todo line 30 ①② (③④⑤⑥ are later slices; nothing here touches a
version-tag release — the rolling nightly is the only delivery face).

## CI (.github/workflows/dist.yml)

- linux-gnu job on ubuntu-latest: i18n gate → build (fleetd + tray,
  native gnu, pyo3/python3.14 same recipe as the windows job) → real
  test gate → package `fleetd-linux-gnu.tar.gz` + `SHA256SUMS-linux.txt`.
- The nightly (rolling tag `nightly`, owned by windows.yml's 21:07 UTC
  slot) gains the linux assets in this workflow's 21:37 UTC slot by
  upload --clobber ONLY — never delete/recreate, so a red linux run
  cannot take the windows artifacts down, and no version tag is ever
  created here (release red line respected).
- Smoke run (workflow_dispatch, allowed face) 47194808057: green in
  4m28s; nightly assets after the run: fleetd.exe, tray.exe,
  fleetd-linux-gnu.tar.gz, SHA256SUMS-linux.txt.

## install.sh (scripts/install.sh, curl|sh face)

arch gate (x86_64 only; aarch64 + darwin honest refusals with the
reserved-name/brew notes), glibc 2.31+ gate, nightly download, sha256
verify against the published manifest, install to ~/.local/bin (fleetd
+ fleetd-tray), best-effort `fleetd serve install` (no sudo; without a
user systemd session it prints honestly and succeeds), FLEETD_INSTALL_BASE /
FLEETD_INSTALL_BIN overrides for rigs.

## Legs

- rig (file:// base): install green (`fleetd 0.1.0+gef02b56` + tray),
  service step honest-refused via a poisoned XDG_RUNTIME_DIR, the real
  flagship systemd unit mtime untouched (1795916479 → 1795916479);
- tamper: one flipped byte in the tarball → "sha256 mismatch — refusing
  to install", rc 1, nothing installed;
- REAL channel: default base downloaded the live GitHub nightly, sha
  verified, `fleetd 0.1.0+g6a47a53` + fleetd-tray installed (the exact
  commit that shipped this workflow);
- clean-VM face (⑥ linux half) approximated by scratch HOME + no fleetd
  checkout in the rig — the binary runs standalone with --version.
