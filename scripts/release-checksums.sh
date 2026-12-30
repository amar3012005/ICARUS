#!/bin/sh
# Release checksums for the ICARUS CLI binaries, without GitHub Actions.
#
#   scripts/release-checksums.sh make  <dist-dir> <version>   write <asset>.sha256 and SHA256SUMS
#   scripts/release-checksums.sh check <dist-dir> <version>   recompute and compare; check the signature
#
# The sidecar format is the one release-cli.yml writes and install.sh / install.ps1 read:
# "<64 hex>  <asset name>". SHA256SUMS lists every asset in the same format.
#
# Signing is NOT done here. The signing key is held by the person who signs releases, and this
# script never creates, reads or uses a private key. The signature, when there is one, is
# SHA256SUMS.minisig, made by the key holder with:   minisign -S -m SHA256SUMS
# It is checked against the public key pinned in the repository at release/icarus-release.pub.
# Until that key file is committed, `check` reports the release as unsigned and fails.
set -eu

# Linux and macOS only for 0.4.0. Windows is not built or promised in this release.
ASSETS="icarus-darwin-arm64 icarus-darwin-x64 icarus-linux-x64 icarus-linux-arm64"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PUBKEY="$ROOT/release/icarus-release.pub"

usage() { echo "usage: $0 make|check <dist-dir> <version>" >&2; exit 2; }
[ $# -eq 3 ] || usage
MODE="$1"; DIST="$2"; VERSION="$3"
case "$VERSION" in *[!0-9.]*|"") echo "version must be x.y.z, got '$VERSION'" >&2; exit 2 ;; esac
REPO_VERSION="$(tr -d '[:space:]' < "$ROOT/VERSION")"
[ "$VERSION" = "$REPO_VERSION" ] || { echo "VERSION file says $REPO_VERSION, not $VERSION" >&2; exit 1; }
[ -d "$DIST" ] || { echo "no such folder: $DIST" >&2; exit 2; }
DIST="$(cd "$DIST" && pwd)"

if command -v sha256sum >/dev/null 2>&1; then
  sha() { sha256sum "$1" | awk '{print $1}'; }
else
  sha() { shasum -a 256 "$1" | awk '{print $1}'; }
fi

missing=""
for a in $ASSETS; do [ -f "$DIST/$a" ] || missing="$missing $a"; done
if [ -n "$missing" ]; then
  echo "missing assets:$missing" >&2
  echo "a release needs all four; build the missing ones first (see docs/RELEASE-0.4.0.md)" >&2
  exit 1
fi

cd "$DIST"
case "$MODE" in
  make)
    : > SHA256SUMS
    for a in $ASSETS; do
      printf '%s  %s\n' "$(sha "$a")" "$a" > "$a.sha256"
      cat "$a.sha256" >> SHA256SUMS
    done
    echo "wrote $(wc -l < SHA256SUMS | tr -d ' ') checksums for ICARUS $VERSION in $DIST"
    echo "next: the key holder signs SHA256SUMS (minisign -S -m SHA256SUMS); nothing here signs it"
    ;;
  check)
    fail=0
    for a in $ASSETS; do
      actual="$(sha "$a")"
      side="$(awk '{print $1}' "$a.sha256" 2>/dev/null || true)"
      listed="$(awk -v n="$a" '$2 == n { print $1 }' SHA256SUMS 2>/dev/null || true)"
      if [ "$actual" != "$side" ] || [ "$actual" != "$listed" ]; then
        echo "MISMATCH $a: file $actual, sidecar ${side:-none}, SHA256SUMS ${listed:-none}" >&2
        fail=1
      else
        echo "ok $a $actual"
      fi
    done
    if [ -f SHA256SUMS.minisig ]; then
      if [ ! -f "$PUBKEY" ]; then
        echo "SHA256SUMS.minisig is here but no pinned public key is committed at release/icarus-release.pub: not verified" >&2
        fail=1
      elif ! command -v minisign >/dev/null 2>&1; then
        echo "minisign is not installed: the signature is not verified" >&2
        fail=1
      elif minisign -V -p "$PUBKEY" -m SHA256SUMS >/dev/null 2>&1; then
        echo "signature ok: SHA256SUMS verified against the pinned key"
      else
        echo "SIGNATURE FAILED for SHA256SUMS" >&2
        fail=1
      fi
    else
      echo "unsigned: no SHA256SUMS.minisig. The release is not published until the key holder signs it." >&2
      fail=1
    fi
    [ "$fail" -eq 0 ] || exit 1
    echo "checksums and signature ok for ICARUS $VERSION"
    ;;
  *) usage ;;
esac
