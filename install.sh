#!/bin/sh
set -eu

REPOSITORY="0xsyncroot/open-sniper"
DEFAULT_INSTALL_DIR="/usr/local/bin"
INSTALL_DIR="${OPEN_SNIPER_INSTALL_DIR:-$DEFAULT_INSTALL_DIR}"
REQUESTED_VERSION=""
ACTION="install"

usage() {
  echo "Usage: install.sh [--upgrade] [--uninstall] [--install-dir DIR] [--version VERSION]"
}

fail() {
  echo "ERROR: $*" >&2
  exit 1
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --upgrade)
      ACTION="upgrade"
      shift
      ;;
    --uninstall)
      ACTION="uninstall"
      shift
      ;;
    --install-dir)
      [ "$#" -ge 2 ] || fail "--install-dir requires a value"
      INSTALL_DIR="$2"
      shift 2
      ;;
    --version)
      [ "$#" -ge 2 ] || fail "--version requires a value"
      REQUESTED_VERSION="$2"
      shift 2
      ;;
    --help|-h)
      usage
      exit 0
      ;;
    *)
      fail "unknown argument: $1"
      ;;
  esac
done

TARGET="$INSTALL_DIR/open-sniper"
if [ "$ACTION" = "uninstall" ]; then
  if [ ! -e "$TARGET" ]; then
    echo "NOT INSTALLED: $TARGET"
    exit 0
  fi
  rm -f -- "$TARGET" || fail "cannot remove $TARGET; rerun with sudo"
  echo "UNINSTALLED: $TARGET"
  echo "Configuration, secrets and telemetry were preserved."
  exit 0
fi

command -v curl >/dev/null 2>&1 || fail "curl is required by the installer"
OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS/$ARCH" in
  Linux/x86_64|Linux/amd64)
    ASSET="open-sniper-x86_64-unknown-linux-musl"
    ;;
  Linux/aarch64|Linux/arm64)
    ASSET="open-sniper-aarch64-unknown-linux-musl"
    ;;
  Darwin/x86_64)
    ASSET="open-sniper-x86_64-apple-darwin"
    ;;
  Darwin/arm64|Darwin/aarch64)
    ASSET="open-sniper-aarch64-apple-darwin"
    ;;
  *)
    fail "unsupported platform: $OS/$ARCH"
    ;;
esac

if [ -n "$REQUESTED_VERSION" ]; then
  VERSION="${REQUESTED_VERSION#v}"
  RELEASE_BASE="https://github.com/$REPOSITORY/releases/download/v$VERSION"
else
  RELEASE_BASE="https://github.com/$REPOSITORY/releases/latest/download"
  VERSION="$(curl -fsSL --retry 3 "$RELEASE_BASE/open-sniper-version.txt")"
  VERSION="${VERSION#v}"
fi
case "$VERSION" in
  ""|*[!0-9A-Za-z.+-]*)
    fail "invalid release version: $VERSION"
    ;;
esac
printf '%s\n' "$VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.-]+)?$' ||
  fail "release version is not semantic versioning: $VERSION"

TMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf -- "$TMP_DIR"
}
trap cleanup EXIT HUP INT TERM

echo "Downloading Open Sniper v$VERSION for $OS/$ARCH..."
curl -fL --retry 3 -o "$TMP_DIR/$ASSET" "$RELEASE_BASE/$ASSET"
curl -fsSL --retry 3 -o "$TMP_DIR/$ASSET.sha256" "$RELEASE_BASE/$ASSET.sha256"

EXPECTED="$(awk 'NR == 1 { print $1 }' "$TMP_DIR/$ASSET.sha256")"
CHECKSUM_ASSET="$(awk 'NR == 1 { print $2 }' "$TMP_DIR/$ASSET.sha256")"
CHECKSUM_ASSET="${CHECKSUM_ASSET#\*}"
[ "$(wc -l < "$TMP_DIR/$ASSET.sha256" | tr -d ' ')" -eq 1 ] ||
  fail "checksum file must contain exactly one record"
if [ ${#EXPECTED} -ne 64 ] || [ "$CHECKSUM_ASSET" != "$ASSET" ]; then
  fail "checksum file does not describe $ASSET"
fi
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "$TMP_DIR/$ASSET" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "$TMP_DIR/$ASSET" | awk '{print $1}')"
else
  fail "sha256sum or shasum is required by the installer"
fi
[ "$EXPECTED" = "$ACTUAL" ] || fail "SHA-256 checksum mismatch"
echo "$ASSET: OK"

chmod 0755 "$TMP_DIR/$ASSET"
"$TMP_DIR/$ASSET" --version | grep -F " $VERSION" >/dev/null ||
  fail "downloaded binary version does not match v$VERSION"

mkdir -p "$INSTALL_DIR" 2>/dev/null ||
  fail "cannot create $INSTALL_DIR; rerun with sudo or use --install-dir"
NEW_TARGET="$TARGET.new.$$"
install -m 0755 "$TMP_DIR/$ASSET" "$NEW_TARGET" 2>/dev/null ||
  fail "cannot write $INSTALL_DIR; rerun with sudo or use --install-dir"
mv -f -- "$NEW_TARGET" "$TARGET"

if [ "$ACTION" = "upgrade" ]; then
  echo "UPGRADED: $TARGET"
else
  echo "INSTALLED: $TARGET"
fi
"$TARGET" --version
echo "Configuration, secrets and telemetry were not modified."
