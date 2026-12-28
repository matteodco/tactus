#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Cross-compile the native touchscreen UI (crates/tactus-display) for a Debian SBC.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

ZIGBUILD_TARGET="aarch64-unknown-linux-gnu.2.36"
SUITE="trixie"
SYSROOT=""
REFRESH=0

usage() {
  cat <<'EOF'
Usage: build-display.sh [OPTIONS]

Cross-compile tactus-display with cargo-zigbuild. The first run downloads the
board libraries it links against (libinput, xkbcommon, fontconfig, libudev)
from Debian into target/display-sysroot/ (see display-sysroot.py); no board
is needed. Prints the path of the built binary on the last line.

Options:
  --target TRIPLE   cargo zigbuild target (default: aarch64-unknown-linux-gnu.2.36;
                    also arm-unknown-linux-gnueabihf.2.36, x86_64-unknown-linux-gnu.2.36)
  --suite NAME      Debian suite for the link libraries (default: trixie)
  --sysroot DIR     Use/create this sysroot (default: target/display-sysroot/<arch>-<suite>)
  --refresh         Re-download the sysroot even if it exists
  -h, --help        Show this help message
EOF
}

log() {
  printf '[tactus-display-build] %s\n' "$*" >&2
}

die() {
  printf '[tactus-display-build] ERROR: %s\n' "$*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --target)
      ZIGBUILD_TARGET="${2:?--target requires a target triple}"
      shift 2
      ;;
    --suite)
      SUITE="${2:?--suite requires a name}"
      shift 2
      ;;
    --sysroot)
      SYSROOT="${2:?--sysroot requires a directory}"
      shift 2
      ;;
    --refresh)
      REFRESH=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option: $1 (run build-display.sh --help)"
      ;;
  esac
done

BASE_TRIPLE="${ZIGBUILD_TARGET%%.[0-9]*}"
case "$BASE_TRIPLE" in
  aarch64-unknown-linux-gnu) ARCH=arm64 ;;
  arm-unknown-linux-gnueabihf|armv7-unknown-linux-gnueabihf) ARCH=armhf ;;
  x86_64-unknown-linux-gnu) ARCH=amd64 ;;
  *) die "unsupported target '${ZIGBUILD_TARGET}'" ;;
esac

command -v python3 >/dev/null 2>&1 || die "'python3' not found on PATH"
command -v cargo >/dev/null 2>&1 || die "'cargo' not found on PATH"
cargo zigbuild --help >/dev/null 2>&1 || die "'cargo-zigbuild' not found (install with: cargo install cargo-zigbuild)"
if command -v rustup >/dev/null 2>&1 && ! grep -Fxq "$BASE_TRIPLE" <<<"$(rustup target list --installed)"; then
  die "Rust target '${BASE_TRIPLE}' is not installed (run: rustup target add ${BASE_TRIPLE})"
fi

[[ -n "$SYSROOT" ]] || SYSROOT="${REPO_ROOT}/target/display-sysroot/${ARCH}-${SUITE}"
if [[ "$REFRESH" -eq 1 || ! -f "${SYSROOT}/SUITE" ]]; then
  log "Downloading ${ARCH} link libraries from Debian ${SUITE} into ${SYSROOT}..."
  rm -rf "$SYSROOT"
  python3 "${SCRIPT_DIR}/display-sysroot.py" --arch "$ARCH" --suite "$SUITE" --out "$SYSROOT" >&2
fi

TARGET_DIR="${REPO_ROOT}/target/display"
ENV_TRIPLE="$(printf '%s' "$BASE_TRIPLE" | tr '[:lower:]-' '[:upper:]_')"
log "Cross-compiling tactus-display (${ZIGBUILD_TARGET})..."
(
  cd "${REPO_ROOT}/crates/tactus-display"
  export PKG_CONFIG_ALLOW_CROSS=1
  export PKG_CONFIG_PATH="${SYSROOT}/pc"
  export PKG_CONFIG_LIBDIR="${SYSROOT}/pc"
  export "CARGO_TARGET_${ENV_TRIPLE}_RUSTFLAGS=-L native=${SYSROOT}/lib -C link-arg=-Wl,--allow-shlib-undefined"
  export CARGO_TARGET_DIR="$TARGET_DIR"
  cargo zigbuild --release --target "$ZIGBUILD_TARGET" >&2
)

BIN="${TARGET_DIR}/${BASE_TRIPLE}/release/tactus-display"
[[ -f "$BIN" ]] || die "build finished but ${BIN} is missing"
log "Built ${BIN}"
printf '%s\n' "$BIN"
