#!/bin/sh
# fleetd linux installer (DIST-SH-WINGET ②, 2026-12-04): the curl|bash face.
#
#   curl -fsSL https://raw.githubusercontent.com/cuihairu/fleetd/main/scripts/install.sh | sh
#
# Downloads the rolling nightly tar.gz (the delivery channel — version
# releases are the user's call and are never fetched here), verifies it
# against the published SHA256SUMS-linux.txt, installs fleetd + tray into
# ~/.local/bin, and best-effort installs the service (`fleetd serve
# install`, platform-detected systemd user unit on linux).
#
# Overrides for rigs and mirrors:
#   FLEETD_INSTALL_BASE   dir-like URL the two files are fetched from
#                         (default: the nightly release download path;
#                         file:// works for offline rigs)
#   FLEETD_INSTALL_BIN    target file for the fleetd binary
#                         (default: $HOME/.local/bin/fleetd)
#
# macOS is intentionally not delivered (no mac machines, 2026-12-03
# ruling): the brew channel is announced as not open, and we exit.

set -eu

BASE="${FLEETD_INSTALL_BASE:-https://github.com/cuihairu/fleetd/releases/download/nightly}"
BIN="${FLEETD_INSTALL_BIN:-$HOME/.local/bin/fleetd}"

say() { printf '%s\n' "$*"; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

# --- platform / arch gates -------------------------------------------------
uname_s=$(uname -s)
uname_m=$(uname -m)

case "$uname_s" in
  Linux) ;;
  Darwin) die "macOS channel not open yet (fleetd ships brew later); linux only today" ;;
  *) die "unsupported platform '$uname_s' (fleetd installs via winget on windows)" ;;
esac

case "$uname_m" in
  x86_64) ASSET="fleetd-linux-gnu.tar.gz" ;;
  aarch64|arm64) die "no linux-arm artifact yet (x86_64 gnu only); the aarch64 name is reserved in the release" ;;
  *) die "unsupported arch '$uname_m'" ;;
esac

# glibc floor: the gnu build carries libpython3.14 (bundled since the
# self-contained face, DIST-SH-WINGET), whose symbols need glibc 2.38+.
if command -v ldd >/dev/null 2>&1; then
  GLIBC=$(ldd --version 2>/dev/null | sed -n '1s/.* \([0-9][0-9]*\.[0-9][0-9]*\)$/\1/p')
  case "${GLIBC:-0}" in
    0) say "warn: could not read glibc version; continuing" ;;
    2.[0-2]*|2.3[0-7]) die "glibc $GLIBC too old for the gnu build (need 2.38+)" ;;
    *) ;;
  esac
fi

command -v curl >/dev/null 2>&1 || die "curl not found (the installer is curl-based)"
command -v sha256sum >/dev/null 2>&1 || die "sha256sum not found"

# --- download + verify ------------------------------------------------------
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
say "downloading $BASE/$ASSET"
curl -fsSL "$BASE/$ASSET" -o "$TMP/$ASSET" || die "download failed from $BASE/$ASSET"
curl -fsSL "$BASE/SHA256SUMS-linux.txt" -o "$TMP/SHA256SUMS-linux.txt" || die "checksum manifest download failed"
(
  cd "$TMP"
  grep " $ASSET\$" SHA256SUMS-linux.txt | sha256sum -c - >/dev/null \
    || die "sha256 mismatch for $ASSET — refusing to install"
)
say "sha256 verified"

# --- install ----------------------------------------------------------------
tar -xzf "$TMP/$ASSET" -C "$TMP"
mkdir -p "$(dirname "$BIN")"
mv "$TMP/fleetd" "$BIN"
chmod +x "$BIN"
# the bundled runtime lands beside the binary (DT_RPATH $ORIGIN resolves
# the .so there; runtime/lib carries the stdlib the embedded interpreter
# needs on ships without the system python package)
if [ -f "$TMP/libpython3.14.so.1.0" ]; then
  mv "$TMP/libpython3.14.so.1.0" "$(dirname "$BIN")/libpython3.14.so.1.0"
fi
if [ -d "$TMP/runtime" ]; then
  rm -rf "$(dirname "$BIN")/runtime"
  cp -r "$TMP/runtime" "$(dirname "$BIN")/runtime"
fi
if [ -x "$TMP/tray" ]; then
  mv "$TMP/tray" "$(dirname "$BIN")/fleetd-tray"
  chmod +x "$(dirname "$BIN")/fleetd-tray"
fi
say "installed: $BIN ($("$BIN" --version 2>/dev/null || echo 'version probe failed'))"

# --- service (best effort) --------------------------------------------------
# No sudo anywhere: the service face is a systemd *user* unit. On boxes
# without a user systemd session this prints honestly and exits 0 — the
# binary is in place either way.
if "$BIN" serve install >/dev/null 2>&1; then
  say "service: installed (fleetd serve install)"
else
  say "service: not installed (no user systemd session?) — run '$BIN' serve install manually"
fi

cat <<'EOF'

next steps:
  - point the node at the flagship:  export FLEETD_FLAGSHIP_URL=<flagship http face>
  - trust the fleet key if issued:   fleetd iroh trust (see fleetd iroh status)
  - claude agent on this node:       install claude CLI and set ANTHROPIC_BASE_URL
                                     to the bifrost gateway to join the fleet
EOF
