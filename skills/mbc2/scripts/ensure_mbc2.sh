#!/usr/bin/env bash
# Locate mbc2-cli on PATH or download the latest official release binary.
# Prints the resolved path to mbc2-cli on stdout; status logs go to stderr.
set -euo pipefail

FORCE=0
if [ "${1:-}" = "--force" ]; then
  FORCE=1
fi

log() {
  printf '[mbc2] %s\n' "$*" >&2
}

if [ "$FORCE" -eq 0 ] && command -v mbc2-cli >/dev/null 2>&1; then
  command -v mbc2-cli
  exit 0
fi

INSTALL_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
BIN_PATH="$INSTALL_DIR/mbc2-cli"

if [ "$FORCE" -eq 0 ] && [ -x "$BIN_PATH" ]; then
  printf '%s\n' "$BIN_PATH"
  exit 0
fi

OS="$(uname -s)"
ARCH="$(uname -m)"
ASSET=""

case "$OS:$ARCH" in
  Linux:x86_64|Linux:amd64)
    ASSET="mbc2-linux-x86_64.tar.gz"
    ;;
  Darwin:arm64|Darwin:aarch64)
    ASSET="mbc2-macos-aarch64.tar.gz"
    ;;
  *)
    log "No prebuilt binary for $OS/$ARCH."
    log "Build from source: cargo install --git https://github.com/Khalil-Alturk/mbc2 --bin mbc2-cli"
    exit 1
    ;;
esac

BASE_URL="https://github.com/Khalil-Alturk/mbc2/releases/latest/download"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

log "Downloading $ASSET from latest release..."
curl -fsSL "$BASE_URL/$ASSET" -o "$TMP_DIR/$ASSET"
curl -fsSL "$BASE_URL/SHA256SUMS.txt" -o "$TMP_DIR/SHA256SUMS.txt"

EXPECTED="$(awk -v f="$ASSET" '{gsub(/^\*/, "", $2); if ($2 == f) print tolower($1)}' "$TMP_DIR/SHA256SUMS.txt")"
if [ -z "$EXPECTED" ]; then
  log "Could not find $ASSET in SHA256SUMS.txt"
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "$TMP_DIR/$ASSET" | awk '{print tolower($1)}')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "$TMP_DIR/$ASSET" | awk '{print tolower($1)}')"
else
  log "Neither sha256sum nor shasum found to verify download."
  exit 1
fi

if [ "$ACTUAL" != "$EXPECTED" ]; then
  log "SHA-256 mismatch for $ASSET (expected $EXPECTED, got $ACTUAL)"
  exit 1
fi
log "SHA-256 verified."

mkdir -p "$TMP_DIR/extract" "$INSTALL_DIR"
tar -xzf "$TMP_DIR/$ASSET" -C "$TMP_DIR/extract"

FOUND_CLI="$(find "$TMP_DIR/extract" -type f -name 'mbc2-cli' | head -n 1)"
if [ -z "$FOUND_CLI" ]; then
  log "mbc2-cli not found inside $ASSET"
  exit 1
fi

cp "$FOUND_CLI" "$BIN_PATH"
chmod +x "$BIN_PATH"

FOUND_GUI="$(find "$TMP_DIR/extract" -type f -name 'mbc2' | head -n 1 || true)"
if [ -n "$FOUND_GUI" ]; then
  cp "$FOUND_GUI" "$INSTALL_DIR/mbc2"
  chmod +x "$INSTALL_DIR/mbc2"
fi

log "Installed to $INSTALL_DIR"
printf '%s\n' "$BIN_PATH"
