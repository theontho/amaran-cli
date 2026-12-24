#!/usr/bin/env bash
set -euo pipefail

# Build, Developer-ID codesign, atomically install, and restart the macOS
# Rust `amaran-cli` binary so macOS Bluetooth TCC permission is preserved
# across rebuilds.

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "Error: this script is for macOS only." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

INSTALL_PATH="${AMARAN_INSTALL_PATH:-$HOME/.local/bin/amaran-cli}"
KEYCHAIN="${AMARAN_KEYCHAIN:-$HOME/Library/Keychains/login.keychain-db}"
IDENTITY="${AMARAN_CODESIGN_IDENTITY:-}"
SERVICE_LABEL="${AMARAN_BLE_SERVICE_LABEL:-com.amaran-cli.ble}"
SKIP_BUILD=0
SKIP_RESTART=0
ALLOW_ADHOC=0

usage() {
  cat <<'EOF'
Usage: scripts/install-local-macos.sh [options]

Options:
  --identity <hash-or-name>  Codesign identity (default: first Developer ID Application in login keychain)
  --keychain <path>          Keychain containing the signing identity (default: ~/Library/Keychains/login.keychain-db)
  --dest <path>              Install destination (default: ~/.local/bin/amaran-cli)
  --skip-build               Skip `cargo build --release -p amaran-cli`
  --skip-restart             Do not kickstart the launchd BLE service after install
  --allow-adhoc              Allow installing without Developer ID signing (will break Bluetooth TCC)
  -h, --help                 Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --identity)
      IDENTITY="$2"
      shift 2
      ;;
    --keychain)
      KEYCHAIN="$2"
      shift 2
      ;;
    --dest)
      INSTALL_PATH="$2"
      shift 2
      ;;
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --skip-restart)
      SKIP_RESTART=1
      shift
      ;;
    --allow-adhoc)
      ALLOW_ADHOC=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  echo "Building release binary..."
  cargo build --manifest-path "$REPO_ROOT/rust/Cargo.toml" --release -p amaran-cli
fi

SOURCE_BIN="$REPO_ROOT/rust/target/release/amaran-cli"
if [[ ! -x "$SOURCE_BIN" ]]; then
  echo "Error: release binary not found at $SOURCE_BIN" >&2
  exit 1
fi

if [[ "$ALLOW_ADHOC" -eq 0 ]]; then
  if [[ -z "$IDENTITY" ]]; then
    IDENTITY="$(
      security find-identity -v -p codesigning "$KEYCHAIN" 2>/dev/null \
        | awk '/"Developer ID Application:/ { print $2; exit }'
    )"
  fi
  if [[ -z "$IDENTITY" ]]; then
    echo "Error: no 'Developer ID Application' identity found in $KEYCHAIN." >&2
    echo "Pass --identity <hash-or-name>, set AMARAN_CODESIGN_IDENTITY, or pass --allow-adhoc." >&2
    exit 1
  fi
fi

INSTALL_DIR="$(dirname "$INSTALL_PATH")"
mkdir -p "$INSTALL_DIR"
STAGED_BIN="${INSTALL_PATH}.staged.$$"
cleanup() {
  rm -f "$STAGED_BIN"
}
trap cleanup EXIT

cp "$SOURCE_BIN" "$STAGED_BIN"
chmod 755 "$STAGED_BIN"

if [[ "$ALLOW_ADHOC" -eq 0 ]]; then
  # Unlock the keychain if needed before signing.
  if ! security show-keychain-info "$KEYCHAIN" >/dev/null 2>&1; then
    echo "Unlocking $KEYCHAIN..."
    security unlock-keychain "$KEYCHAIN"
  fi
  echo "Signing with identity $IDENTITY..."
  codesign --force \
    --sign "$IDENTITY" \
    --keychain "$KEYCHAIN" \
    --timestamp \
    "$STAGED_BIN"
  codesign --verify --strict "$STAGED_BIN"
else
  echo "Warning: installing ad-hoc signed binary; macOS may require re-approving Bluetooth permission." >&2
fi

mv -f "$STAGED_BIN" "$INSTALL_PATH"
trap - EXIT

echo "Installed: $INSTALL_PATH"
codesign -dv "$INSTALL_PATH" 2>&1 | grep -E '^(Identifier|TeamIdentifier|Authority|Timestamp|Signature)=' || true

if [[ "$SKIP_RESTART" -eq 0 ]]; then
  SERVICE_TARGET="gui/$(id -u)/$SERVICE_LABEL"
  if launchctl print "$SERVICE_TARGET" >/dev/null 2>&1; then
    echo "Restarting $SERVICE_TARGET..."
    launchctl kickstart -k "$SERVICE_TARGET"
  else
    echo "Note: launchd service $SERVICE_TARGET is not loaded; skipped restart."
  fi
fi
