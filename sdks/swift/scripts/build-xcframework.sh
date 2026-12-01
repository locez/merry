#!/usr/bin/env bash
set -euo pipefail

# Builds MerryFFI.xcframework for Apple platforms (iOS device, universal iOS
# Simulator, and universal macOS) using the `release-ffi` Cargo profile.
#
# Environment overrides:
#   MERRY_UNIFFI_FEATURES    Cargo features for `merry-uniffi` (default: "tui,syntax-highlight,bash-ast")
#   MERRY_UNIFFI_PROFILE     Cargo profile (default: "release-ffi")
#   MERRY_XCFRAMEWORK_OUT    Output directory (default: "sdks/swift/build")
#   MERRY_XCFRAMEWORK_SLICES Comma-separated subset of "ios,ios-sim,macos" (default: "ios,ios-sim,macos")
#   MERRY_UPDATE_BINDINGS    Set to "1" to also overwrite checked-in Swift/C binding files (default: "0")

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "error: build-xcframework.sh must be run on macOS with full Xcode installed." >&2
  exit 1
fi

if ! xcodebuild -version >/dev/null 2>&1; then
  echo "error: xcodebuild requires a full Xcode installation (CommandLineTools alone is insufficient)." >&2
  echo "hint: install Xcode and run 'sudo xcode-select -s /Applications/Xcode.app/Contents/Developer'." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SWIFT_SDK_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${SWIFT_SDK_DIR}/../.." && pwd)"

PROFILE="${MERRY_UNIFFI_PROFILE:-release-ffi}"
FEATURES="${MERRY_UNIFFI_FEATURES:-tui,syntax-highlight,bash-ast}"
OUT_DIR="${MERRY_XCFRAMEWORK_OUT:-${SWIFT_SDK_DIR}/build}"
SLICES="${MERRY_XCFRAMEWORK_SLICES:-ios,ios-sim,macos}"
UPDATE_BINDINGS="${MERRY_UPDATE_BINDINGS:-0}"

# Align Rust and C build-script deployment targets with sdks/swift/Package.swift
# (.iOS(.v17), .macOS(.v14)) so Clang-built C crates (aws-lc-sys, onig_sys,
# tree-sitter) and Rust objects agree on SDK symbol availability (e.g. ___chkstk_darwin).
export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-17.0}"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.0}"

if [[ "${PROFILE}" == "debug" ]]; then
  CARGO_PROFILE_ARGS=()
  TARGET_SUBDIR="debug"
else
  CARGO_PROFILE_ARGS=(--profile "${PROFILE}")
  TARGET_SUBDIR="${PROFILE}"
fi

has_slice() {
  [[ ",${SLICES}," == *",$1,"* ]]
}

build_target() {
  local target="$1"
  echo "==> Building merry-uniffi staticlib for ${target} (profile=${PROFILE}, features=${FEATURES})..."
  cargo rustc \
    --manifest-path "${REPO_ROOT}/Cargo.toml" \
    -p merry-uniffi \
    --lib \
    --no-default-features \
    --features "${FEATURES}" \
    --target "${target}" \
    ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} \
    -- --crate-type staticlib
}

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "${WORK_DIR}"' EXIT

BINDGEN_SOURCE=""
XCFW_ARGS=()

if has_slice "ios"; then
  build_target "aarch64-apple-ios"
  IOS_LIB="${REPO_ROOT}/target/aarch64-apple-ios/${TARGET_SUBDIR}/libmerry_uniffi.a"
  BINDGEN_SOURCE="${BINDGEN_SOURCE:-${IOS_LIB}}"
fi

if has_slice "ios-sim"; then
  build_target "aarch64-apple-ios-sim"
  build_target "x86_64-apple-ios"
  mkdir -p "${WORK_DIR}/ios-sim"
  lipo -create \
    "${REPO_ROOT}/target/aarch64-apple-ios-sim/${TARGET_SUBDIR}/libmerry_uniffi.a" \
    "${REPO_ROOT}/target/x86_64-apple-ios/${TARGET_SUBDIR}/libmerry_uniffi.a" \
    -output "${WORK_DIR}/ios-sim/libmerry_uniffi.a"
  BINDGEN_SOURCE="${BINDGEN_SOURCE:-${REPO_ROOT}/target/aarch64-apple-ios-sim/${TARGET_SUBDIR}/libmerry_uniffi.a}"
fi

if has_slice "macos"; then
  build_target "aarch64-apple-darwin"
  build_target "x86_64-apple-darwin"
  mkdir -p "${WORK_DIR}/macos"
  lipo -create \
    "${REPO_ROOT}/target/aarch64-apple-darwin/${TARGET_SUBDIR}/libmerry_uniffi.a" \
    "${REPO_ROOT}/target/x86_64-apple-darwin/${TARGET_SUBDIR}/libmerry_uniffi.a" \
    -output "${WORK_DIR}/macos/libmerry_uniffi.a"
  BINDGEN_SOURCE="${BINDGEN_SOURCE:-${REPO_ROOT}/target/aarch64-apple-darwin/${TARGET_SUBDIR}/libmerry_uniffi.a}"
fi

if [[ -z "${BINDGEN_SOURCE}" ]]; then
  echo "error: MERRY_XCFRAMEWORK_SLICES selected no slices (${SLICES})" >&2
  exit 1
fi

echo "==> Generating Swift UniFFI headers from ${BINDGEN_SOURCE}..."
BINDGEN_OUT="${WORK_DIR}/bindgen"
mkdir -p "${BINDGEN_OUT}"
cargo run \
  --manifest-path "${REPO_ROOT}/Cargo.toml" \
  -p merry-uniffi \
  --no-default-features \
  --features bindgen-cli \
  --bin uniffi-bindgen -- \
  generate \
  --no-format \
  --language swift \
  --out-dir "${BINDGEN_OUT}" \
  "${BINDGEN_SOURCE}"

HEADERS_DIR="${WORK_DIR}/headers"
mkdir -p "${HEADERS_DIR}"
cp "${BINDGEN_OUT}/CMerryFFI.h" "${HEADERS_DIR}/CMerryFFI.h"
cp "${BINDGEN_OUT}/CMerryFFI.modulemap" "${HEADERS_DIR}/module.modulemap"

if [[ "${UPDATE_BINDINGS}" == "1" ]]; then
  cp "${BINDGEN_OUT}/MerryFFI.swift" "${SWIFT_SDK_DIR}/Sources/MerryFFI/MerryFFI.swift"
  cp "${BINDGEN_OUT}/CMerryFFI.h" "${SWIFT_SDK_DIR}/Sources/CMerryFFI/include/CMerryFFI.h"
  cp "${BINDGEN_OUT}/CMerryFFI.modulemap" "${SWIFT_SDK_DIR}/Sources/CMerryFFI/include/module.modulemap"
elif ! cmp -s "${BINDGEN_OUT}/MerryFFI.swift" "${SWIFT_SDK_DIR}/Sources/MerryFFI/MerryFFI.swift"; then
  echo "error: generated MerryFFI.swift differs from checked-in Sources/MerryFFI/MerryFFI.swift." >&2
  echo "hint: run 'bash sdks/swift/scripts/generate-bindings.sh' or re-run with MERRY_UPDATE_BINDINGS=1." >&2
  exit 1
fi

if has_slice "ios"; then
  XCFW_ARGS+=(-library "${IOS_LIB}" -headers "${HEADERS_DIR}")
fi
if has_slice "ios-sim"; then
  XCFW_ARGS+=(-library "${WORK_DIR}/ios-sim/libmerry_uniffi.a" -headers "${HEADERS_DIR}")
fi
if has_slice "macos"; then
  XCFW_ARGS+=(-library "${WORK_DIR}/macos/libmerry_uniffi.a" -headers "${HEADERS_DIR}")
fi

mkdir -p "${OUT_DIR}"
XCFW_PATH="${OUT_DIR}/MerryFFI.xcframework"
ZIP_PATH="${OUT_DIR}/MerryFFI.xcframework.zip"
rm -rf "${XCFW_PATH}" "${ZIP_PATH}"

echo "==> Packaging ${XCFW_PATH}..."
xcodebuild -create-xcframework "${XCFW_ARGS[@]}" -output "${XCFW_PATH}"

echo "==> Creating archive ${ZIP_PATH}..."
(cd "${OUT_DIR}" && ditto -c -k --sequesterRsrc --keepParent "MerryFFI.xcframework" "MerryFFI.xcframework.zip")

CHECKSUM="$(swift package compute-checksum "${ZIP_PATH}")"
echo "==> Done:"
echo "    XCFramework: ${XCFW_PATH}"
echo "    Archive:     ${ZIP_PATH}"
echo "    Checksum:    ${CHECKSUM}"
