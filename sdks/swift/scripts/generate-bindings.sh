#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SWIFT_SDK_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${SWIFT_SDK_DIR}/../.." && pwd)"

PROFILE="${MERRY_UNIFFI_PROFILE:-debug}"
if [[ "${PROFILE}" == "debug" ]]; then
  CARGO_PROFILE_ARGS=()
  TARGET_SUBDIR="debug"
else
  CARGO_PROFILE_ARGS=(--profile "${PROFILE}")
  TARGET_SUBDIR="${PROFILE}"
fi

echo "==> Building merry-uniffi (${PROFILE})..."
cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" -p merry-uniffi --lib ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"}

LIB_EXT="so"
if [[ "$(uname -s)" == "Darwin" ]]; then
  LIB_EXT="dylib"
fi
TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
LIB_PATH="${TARGET_DIR}/${TARGET_SUBDIR}/libmerry_uniffi.${LIB_EXT}"
if [[ ! -f "${LIB_PATH}" ]]; then
  echo "error: expected built library at ${LIB_PATH}" >&2
  exit 1
fi

TMP_OUT="$(mktemp -d)"
trap 'rm -rf "${TMP_OUT}"' EXIT

echo "==> Generating Swift UniFFI bindings from ${LIB_PATH}..."
cargo run --manifest-path "${REPO_ROOT}/Cargo.toml" \
  -p merry-uniffi \
  --no-default-features \
  --features bindgen-cli \
  --bin uniffi-bindgen -- \
  generate \
  --no-format \
  --language swift \
  --out-dir "${TMP_OUT}" \
  "${LIB_PATH}"

SWIFT_OUT="${SWIFT_SDK_DIR}/Sources/MerryFFI"
C_INCLUDE_OUT="${SWIFT_SDK_DIR}/Sources/CMerryFFI/include"
mkdir -p "${SWIFT_OUT}" "${C_INCLUDE_OUT}"

cp "${TMP_OUT}/MerryFFI.swift" "${SWIFT_OUT}/MerryFFI.swift"
cp "${TMP_OUT}/CMerryFFI.h" "${C_INCLUDE_OUT}/CMerryFFI.h"
cp "${TMP_OUT}/CMerryFFI.modulemap" "${C_INCLUDE_OUT}/module.modulemap"

echo "==> Updated:"
echo "    ${SWIFT_OUT}/MerryFFI.swift"
echo "    ${C_INCLUDE_OUT}/CMerryFFI.h"
echo "    ${C_INCLUDE_OUT}/module.modulemap"
