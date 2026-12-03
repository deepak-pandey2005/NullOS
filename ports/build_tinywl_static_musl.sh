#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SYSROOT="${ROOT_DIR}/ports/sysroot-musl"
TINYWL_SRC="${ROOT_DIR}/ports/wlroots/tinywl/tinywl.c"
OUT_BIN="${ROOT_DIR}/ports/bin/tinywl.elf"

echo "==> Building static musl tinywl.elf..."
mkdir -p "${ROOT_DIR}/ports/bin"

musl-gcc -static -O2 -no-pie -DWLR_USE_UNSTABLE \
    -I"${SYSROOT}/include" \
    -I"${SYSROOT}/include/wlroots-0.21" \
    -I"${SYSROOT}/include/pixman-1" \
    -I"${SYSROOT}/include/libdrm" \
    -I"${ROOT_DIR}/ports/build-musl/wlroots/protocol" \
    -idirafter "${SYSROOT}/include" \
    "${TINYWL_SRC}" \
    "${SYSROOT}/lib/libwlroots-0.21.a" \
    "${SYSROOT}/lib/libwayland-server.a" \
    "${SYSROOT}/lib/libwayland-client.a" \
    "${SYSROOT}/lib/libxkbcommon.a" \
    "${SYSROOT}/lib/libpixman-1.a" \
    "${SYSROOT}/lib/libdrm.a" \
    "${SYSROOT}/lib/libffi.a" \
    -lm -lrt -lpthread \
    -Wl,-Ttext-segment=0x400000 \
    -o "${OUT_BIN}"

strip "${OUT_BIN}"
echo "[OK] Built ${OUT_BIN} ($(stat -c%s "${OUT_BIN}") bytes)"
file "${OUT_BIN}"
readelf -l "${OUT_BIN}" | grep -E "LOAD|INTERP" || true
