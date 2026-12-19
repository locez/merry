#!/usr/bin/env bash
set -euo pipefail

# Builds MerryFFI.xcframework for Apple platforms using the `release-ffi` Cargo profile.
#
# Presets (`--preset <name>` or `MERRY_XCFRAMEWORK_PRESET`):
#   - default    General Apple SDK build: Tier 2 slices (`ios,ios-sim,macos`), iOS 17.0+,
#                macOS 14.0+, universal iOS Simulator. Works with stable Rust and Xcode 16+.
#   - rootshell  RootShell distribution build: 5 Apple app slices
#                (`ios,ios-sim,maccatalyst,visionos,visionos-sim`), arm64 iOS Simulator,
#                iOS 18.0+, Mac Catalyst 18.0+ universal, visionOS 26.0+ device & simulator,
#                Rust nightly + `rust-src` (`-Z build-std`), strict `minos` & link audit.
#
# Supported slices (`MERRY_XCFRAMEWORK_SLICES`):
#   - ios          (aarch64-apple-ios)
#   - ios-sim      (aarch64-apple-ios-sim [+ x86_64-apple-ios when MERRY_IOS_SIM_UNIVERSAL=1])
#   - maccatalyst  (aarch64-apple-ios-macabi + x86_64-apple-ios-macabi; Tier 3)
#   - visionos     (aarch64-apple-visionos; Tier 3)
#   - visionos-sim (aarch64-apple-visionos-sim; Tier 3)
#   - macos        (aarch64-apple-darwin + x86_64-apple-darwin)
#
# Environment overrides (take precedence over preset defaults):
#   MERRY_XCFRAMEWORK_PRESET       Preset name: "default" (default) or "rootshell"
#   MERRY_UNIFFI_FEATURES          Cargo features for `merry-uniffi` (default: "tui,syntax-highlight,bash-ast")
#   MERRY_UNIFFI_PROFILE           Cargo profile (default: "release-ffi")
#   MERRY_XCFRAMEWORK_OUT          Output directory (default: "sdks/swift/build")
#   MERRY_XCFRAMEWORK_SLICES       Comma-separated subset of supported slices
#   MERRY_IOS_SIM_UNIVERSAL        "1" for arm64+x86_64 iOS Simulator, "0" for arm64-only
#   MERRY_RUST_TOOLCHAIN           Rustup toolchain name (e.g. "nightly" or "nightly-2026-02-12")
#   MERRY_USE_BUILD_STD            "auto", "1", or "0"
#   MERRY_UPDATE_BINDINGS          Set to "1" to overwrite checked-in Swift/C binding files (default: "0")
#   MERRY_SKIP_AUDIT               Set to "1" to skip post-build `audit-xcframework.sh` (default: "0")
#   IPHONEOS_DEPLOYMENT_TARGET     Minimum iOS version (default: "17.0", rootshell: "18.0")
#   MACCATALYST_DEPLOYMENT_TARGET  Minimum Mac Catalyst version (default: IPHONEOS_DEPLOYMENT_TARGET)
#   XROS_DEPLOYMENT_TARGET         Minimum visionOS version (default: "1.0", rootshell: "26.0")
#   MACOSX_DEPLOYMENT_TARGET       Minimum macOS version (default: "14.0")

die() {
  echo "error: $*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Usage: build-xcframework.sh [--preset default|rootshell] [--build-only | --package-only]

Presets:
  default    Tier 2 slices (ios,ios-sim,macos), iOS 17.0+, macOS 14.0+, universal iOS Simulator.
  rootshell  5 slices (ios,ios-sim,maccatalyst,visionos,visionos-sim), arm64 iOS Simulator,
             iOS 18.0+, Mac Catalyst 18.0+ universal, visionOS 26.0+ device & simulator
             (uses Rust nightly + rust-src + -Z build-std).

Modes:
  --build-only    Compile and stage selected slices into <out>/slices/ without packaging.
  --package-only  Package, audit, and zip prebuilt slices from <out>/slices/ without compiling.
EOF
}

PRESET="${MERRY_XCFRAMEWORK_PRESET:-default}"
BUILD_ONLY=0
PACKAGE_ONLY=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --preset)
      [[ $# -ge 2 ]] || die "--preset requires an argument (default or rootshell)"
      PRESET="$2"
      shift 2
      ;;
    --preset=*)
      PRESET="${1#--preset=}"
      shift
      ;;
    --build-only)
      BUILD_ONLY=1
      shift
      ;;
    --package-only)
      PACKAGE_ONLY=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument: $1 (try --help)"
      ;;
  esac
done

if [[ "${BUILD_ONLY}" == "1" && "${PACKAGE_ONLY}" == "1" ]]; then
  die "--build-only and --package-only cannot be used together"
fi

case "${PRESET}" in
  default)
    DEFAULT_SLICES="ios,ios-sim,macos"
    DEFAULT_IOS_SIM_UNIVERSAL="1"
    DEFAULT_MIN_IOS_VERSION="17.0"
    DEFAULT_MIN_XROS_VERSION="1.0"
    DEFAULT_MIN_MACOS_VERSION="14.0"
    DEFAULT_USE_BUILD_STD="auto"
    ;;
  rootshell)
    DEFAULT_SLICES="ios,ios-sim,maccatalyst,visionos,visionos-sim"
    DEFAULT_IOS_SIM_UNIVERSAL="0"
    DEFAULT_MIN_IOS_VERSION="18.0"
    DEFAULT_MIN_XROS_VERSION="26.0"
    DEFAULT_MIN_MACOS_VERSION="14.0"
    DEFAULT_USE_BUILD_STD="1"
    ;;
  *)
    die "unknown preset '${PRESET}' (expected 'default' or 'rootshell')"
    ;;
esac

if [[ "$(uname -s)" != "Darwin" ]]; then
  die "build-xcframework.sh must be run on macOS with full Xcode installed."
fi

for cmd in cargo xcrun xcodebuild lipo ditto otool swift; do
  command -v "${cmd}" >/dev/null 2>&1 || die "${cmd} not found in PATH"
done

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
SLICES="${MERRY_XCFRAMEWORK_SLICES:-${DEFAULT_SLICES}}"
IOS_SIM_UNIVERSAL="${MERRY_IOS_SIM_UNIVERSAL:-${DEFAULT_IOS_SIM_UNIVERSAL}}"
RUST_TOOLCHAIN="${MERRY_RUST_TOOLCHAIN:-}"
USE_BUILD_STD_MODE="${MERRY_USE_BUILD_STD:-${DEFAULT_USE_BUILD_STD}}"
UPDATE_BINDINGS="${MERRY_UPDATE_BINDINGS:-0}"
SKIP_AUDIT="${MERRY_SKIP_AUDIT:-0}"

# Align Rust and C build-script deployment targets with the selected preset so
# Clang-built C crates (aws-lc-sys, onig_sys, tree-sitter) and Rust objects
# agree on SDK symbol availability and Mach-O `minos` load commands.
MIN_IOS_VERSION="${IPHONEOS_DEPLOYMENT_TARGET:-${DEFAULT_MIN_IOS_VERSION}}"
MIN_CATALYST_VERSION="${MACCATALYST_DEPLOYMENT_TARGET:-${MIN_IOS_VERSION}}"
MIN_XROS_VERSION="${XROS_DEPLOYMENT_TARGET:-${DEFAULT_MIN_XROS_VERSION}}"
MIN_MACOS_VERSION="${MACOSX_DEPLOYMENT_TARGET:-${DEFAULT_MIN_MACOS_VERSION}}"

echo "==> Preset: ${PRESET} (slices=${SLICES}, ios=${MIN_IOS_VERSION}, catalyst=${MIN_CATALYST_VERSION}, xros=${MIN_XROS_VERSION}, macos=${MIN_MACOS_VERSION})"

if [[ "${PROFILE}" == "debug" ]]; then
  CARGO_PROFILE_ARGS=()
  TARGET_SUBDIR="debug"
else
  CARGO_PROFILE_ARGS=(--profile "${PROFILE}")
  TARGET_SUBDIR="${PROFILE}"
fi

case "${IOS_SIM_UNIVERSAL}" in
  0|1) ;;
  *) die "invalid MERRY_IOS_SIM_UNIVERSAL='${IOS_SIM_UNIVERSAL}' (expected 0 or 1)" ;;
esac

# Validate requested slices up front (reject unknown, empty, or duplicate entries).
IFS=',' read -r -a REQUESTED_SLICES <<< "${SLICES}"
[[ "${#REQUESTED_SLICES[@]}" -gt 0 ]] || die "MERRY_XCFRAMEWORK_SLICES is empty"
SEEN_SLICES=","
for slice in "${REQUESTED_SLICES[@]}"; do
  case "${slice}" in
    ios|ios-sim|maccatalyst|visionos|visionos-sim|macos) ;;
    *) die "unknown slice '${slice}' in MERRY_XCFRAMEWORK_SLICES (supported: ios,ios-sim,maccatalyst,visionos,visionos-sim,macos)" ;;
  esac
  if [[ "${SEEN_SLICES}" == *",${slice},"* ]]; then
    die "duplicate slice '${slice}' in MERRY_XCFRAMEWORK_SLICES"
  fi
  SEEN_SLICES="${SEEN_SLICES}${slice},"
done

has_slice() {
  [[ ",${SLICES}," == *",$1,"* ]]
}

NEEDS_TIER3=0
if has_slice "maccatalyst" || has_slice "visionos" || has_slice "visionos-sim"; then
  NEEDS_TIER3=1
fi

case "${USE_BUILD_STD_MODE}" in
  auto)
    USE_BUILD_STD="${NEEDS_TIER3}"
    ;;
  1|true)
    USE_BUILD_STD=1
    ;;
  0|false)
    if [[ "${NEEDS_TIER3}" == "1" ]]; then
      die "MERRY_USE_BUILD_STD=0 cannot be used with Tier 3 Apple slices (maccatalyst, visionos, visionos-sim)."
    fi
    USE_BUILD_STD=0
    ;;
  *)
    die "invalid MERRY_USE_BUILD_STD='${USE_BUILD_STD_MODE}' (expected auto, 1, or 0)"
    ;;
esac

CARGO_TOOLCHAIN_ARGS=()
BUILD_STD_ARGS=()
if [[ "${PACKAGE_ONLY}" == "1" ]]; then
  if [[ -n "${RUST_TOOLCHAIN}" ]]; then
    command -v rustup >/dev/null 2>&1 || die "rustup is required when MERRY_RUST_TOOLCHAIN='${RUST_TOOLCHAIN}' is set"
    CARGO_TOOLCHAIN_ARGS=("+${RUST_TOOLCHAIN}")
  fi
elif [[ "${USE_BUILD_STD}" == "1" ]]; then
  if [[ -n "${RUST_TOOLCHAIN}" ]]; then
    CARGO_TOOLCHAIN_ARGS=("+${RUST_TOOLCHAIN}")
  elif ! rustc --version | grep -q "nightly"; then
    RUST_TOOLCHAIN="nightly"
    CARGO_TOOLCHAIN_ARGS=("+${RUST_TOOLCHAIN}")
  fi

  if [[ "${#CARGO_TOOLCHAIN_ARGS[@]}" -gt 0 ]]; then
    command -v rustup >/dev/null 2>&1 || die "rustup is required when selecting Rust toolchain '${RUST_TOOLCHAIN}'"
    RUSTC_VERSION="$(rustup run "${RUST_TOOLCHAIN}" rustc --version 2>/dev/null || true)"
    [[ -n "${RUSTC_VERSION}" ]] || die "Rust toolchain '${RUST_TOOLCHAIN}' is not installed. Run: rustup toolchain install ${RUST_TOOLCHAIN} --component rust-src"
    RUSTC_SYSROOT="$(rustup run "${RUST_TOOLCHAIN}" rustc --print sysroot)"
  else
    RUSTC_VERSION="$(rustc --version)"
    RUSTC_SYSROOT="$(rustc --print sysroot)"
  fi

  if [[ "${RUSTC_VERSION}" != *nightly* ]]; then
    die "-Z build-std requires a Rust nightly toolchain, found: ${RUSTC_VERSION}"
  fi
  if [[ ! -d "${RUSTC_SYSROOT}/lib/rustlib/src/rust/library" ]]; then
    die "rust-src component is missing for '${RUSTC_VERSION}'. Run: rustup component add rust-src${RUST_TOOLCHAIN:+ --toolchain ${RUST_TOOLCHAIN}}"
  fi

  BUILD_STD_ARGS=(-Z build-std)
  echo "==> Using ${RUSTC_VERSION} with -Z build-std"
elif [[ -n "${RUST_TOOLCHAIN}" ]]; then
  command -v rustup >/dev/null 2>&1 || die "rustup is required when MERRY_RUST_TOOLCHAIN='${RUST_TOOLCHAIN}' is set"
  CARGO_TOOLCHAIN_ARGS=("+${RUST_TOOLCHAIN}")
fi

# Resolve only the Apple SDKs required by the selected slices (compilation only;
# audit-xcframework.sh resolves SDKs independently during packaging/audit).
SDKROOT_IOS=""
SDKROOT_IOS_SIM=""
SDKROOT_MACOS=""
SDKROOT_XROS=""
SDKROOT_XROS_SIM=""

resolve_sdk() {
  local sdk_name="$1"
  local path
  path="$(xcrun --sdk "${sdk_name}" --show-sdk-path 2>/dev/null || true)"
  [[ -n "${path}" && -d "${path}" ]] || die "Apple SDK '${sdk_name}' is not installed in the active Xcode ($(xcodebuild -version | tr '\n' ' '))"
  printf '%s\n' "${path}"
}

if [[ "${PACKAGE_ONLY}" != "1" ]]; then
  if has_slice "ios"; then
    SDKROOT_IOS="$(resolve_sdk iphoneos)"
  fi
  if has_slice "ios-sim"; then
    SDKROOT_IOS_SIM="$(resolve_sdk iphonesimulator)"
  fi
  if has_slice "maccatalyst" || has_slice "macos"; then
    SDKROOT_MACOS="$(resolve_sdk macosx)"
  fi
  if has_slice "visionos"; then
    SDKROOT_XROS="$(resolve_sdk xros)"
  fi
  if has_slice "visionos-sim"; then
    SDKROOT_XROS_SIM="$(resolve_sdk xrsimulator)"
  fi
fi

version_gt() {
  awk -v a="$1" -v b="$2" '
    BEGIN {
      na = split(a, av, ".")
      nb = split(b, bv, ".")
      n = (na > nb ? na : nb)
      for (i = 1; i <= n; i++) {
        va = (i <= na ? av[i] + 0 : 0)
        vb = (i <= nb ? bv[i] + 0 : 0)
        if (va > vb) exit 0
        if (va < vb) exit 1
      }
      exit 1
    }
  '
}

CARGO_HOME_DIR="${CARGO_HOME:-${HOME}/.cargo}"
REMAP_RUSTFLAGS=""
REMAP_CFLAGS=""
append_prefix_map() {
  local src="$1"
  local dst="$2"
  if [[ "${src}" =~ [[:space:]] ]]; then
    echo "warning: skipping path remapping for whitespace-containing path '${src}'" >&2
    return 0
  fi
  REMAP_RUSTFLAGS="${REMAP_RUSTFLAGS:+${REMAP_RUSTFLAGS} }--remap-path-prefix=${src}=${dst}"
  REMAP_CFLAGS="${REMAP_CFLAGS:+${REMAP_CFLAGS} }-ffile-prefix-map=${src}=${dst}"
}
append_prefix_map "${REPO_ROOT}" "/merry"
append_prefix_map "${CARGO_HOME_DIR}" "/cargo"
append_prefix_map "${HOME}" "/build-home"
if [[ -n "${RUSTFLAGS:-}" && -n "${REMAP_RUSTFLAGS}" ]]; then
  COMBINED_RUSTFLAGS="${RUSTFLAGS} ${REMAP_RUSTFLAGS}"
elif [[ -n "${RUSTFLAGS:-}" ]]; then
  COMBINED_RUSTFLAGS="${RUSTFLAGS}"
else
  COMBINED_RUSTFLAGS="${REMAP_RUSTFLAGS}"
fi

build_target() {
  local target="$1"
  local sdk_path=""
  local deploy_key=""
  local deploy_value=""
  local target_env_suffix="${target//-/_}"
  local cflags_key="CFLAGS_${target_env_suffix}"
  local cxxflags_key="CXXFLAGS_${target_env_suffix}"
  local existing_cflags="${!cflags_key:-}"
  local existing_cxxflags="${!cxxflags_key:-}"
  local cflags_val=""
  local cxxflags_val=""

  case "${target}" in
    aarch64-apple-ios)
      sdk_path="${SDKROOT_IOS}"
      deploy_key="IPHONEOS_DEPLOYMENT_TARGET"
      deploy_value="${MIN_IOS_VERSION}"
      ;;
    aarch64-apple-ios-sim|x86_64-apple-ios)
      sdk_path="${SDKROOT_IOS_SIM}"
      deploy_key="IPHONEOS_DEPLOYMENT_TARGET"
      deploy_value="${MIN_IOS_VERSION}"
      ;;
    aarch64-apple-ios-macabi|x86_64-apple-ios-macabi)
      sdk_path="${SDKROOT_MACOS}"
      deploy_key="IPHONEOS_DEPLOYMENT_TARGET"
      deploy_value="${MIN_CATALYST_VERSION}"
      ;;
    aarch64-apple-visionos)
      sdk_path="${SDKROOT_XROS}"
      deploy_key="XROS_DEPLOYMENT_TARGET"
      deploy_value="${MIN_XROS_VERSION}"
      ;;
    aarch64-apple-visionos-sim)
      sdk_path="${SDKROOT_XROS_SIM}"
      deploy_key="XROS_DEPLOYMENT_TARGET"
      deploy_value="${MIN_XROS_VERSION}"
      ;;
    aarch64-apple-darwin|x86_64-apple-darwin)
      sdk_path="${SDKROOT_MACOS}"
      deploy_key="MACOSX_DEPLOYMENT_TARGET"
      deploy_value="${MIN_MACOS_VERSION}"
      ;;
    *)
      die "unsupported target: ${target}"
      ;;
  esac

  cflags_val="-isysroot ${sdk_path}${REMAP_CFLAGS:+ ${REMAP_CFLAGS}}${existing_cflags:+ ${existing_cflags}}"
  cxxflags_val="-isysroot ${sdk_path}${REMAP_CFLAGS:+ ${REMAP_CFLAGS}}${existing_cxxflags:+ ${existing_cxxflags}}"

  # Invalidate cached artifacts for this target if their Mach-O minos conflicts
  # with the requested deployment target (e.g. switching iOS 17 -> iOS 18).
  local existing_lib="${REPO_ROOT}/target/${target}/${TARGET_SUBDIR}/libmerry_uniffi.a"
  if [[ -f "${existing_lib}" ]]; then
    local cached_minos=""
    cached_minos="$(otool -l "${existing_lib}" 2>/dev/null | awk '$1 == "minos" { print $2 }' | sort -u || true)"
    local needs_clean=0
    if [[ "${USE_BUILD_STD}" == "1" && "${cached_minos}" != "${deploy_value}" ]]; then
      needs_clean=1
    else
      local v
      for v in ${cached_minos}; do
        if version_gt "${v}" "${deploy_value}"; then
          needs_clean=1
          break
        fi
      done
    fi
    if [[ "${needs_clean}" == "1" ]]; then
      local cached_minos_display="none"
      if [[ -n "${cached_minos}" ]]; then
        cached_minos_display="$(echo "${cached_minos}" | tr '\n' ' ' | sed 's/[[:space:]]*$//')"
      fi
      echo "==> Invalidating stale ${target} target cache (cached minos: ${cached_minos_display}, expected: ${deploy_value})..."
      rm -rf "${REPO_ROOT}/target/${target}"
    fi
  fi

  echo "==> Building merry-uniffi staticlib for ${target} (profile=${PROFILE}, features=${FEATURES}, ${deploy_key}=${deploy_value})..."
  env \
    -u IPHONEOS_DEPLOYMENT_TARGET \
    -u MACOSX_DEPLOYMENT_TARGET \
    -u XROS_DEPLOYMENT_TARGET \
    "SDKROOT=${sdk_path}" \
    "${deploy_key}=${deploy_value}" \
    "${cflags_key}=${cflags_val}" \
    "${cxxflags_key}=${cxxflags_val}" \
    "RUSTFLAGS=${COMBINED_RUSTFLAGS}" \
    cargo \
      ${CARGO_TOOLCHAIN_ARGS[@]+"${CARGO_TOOLCHAIN_ARGS[@]}"} \
      rustc \
      --manifest-path "${REPO_ROOT}/Cargo.toml" \
      -p merry-uniffi \
      --lib \
      --no-default-features \
      --features "${FEATURES}" \
      --target "${target}" \
      ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"} \
      ${BUILD_STD_ARGS[@]+"${BUILD_STD_ARGS[@]}"} \
      -- --crate-type staticlib
}

# Note: do NOT run `xcrun strip -S` on the static libraries here.
# `[profile.release-ffi]` already configures `strip = "debuginfo"`, and Apple's
# `strip -S` corrupts `aws-lc-sys` s2n-bignum ARM64 assembly objects inside `.a`
# archives (`ld: address=... not in any section`).
stage_thin_lib() {
  local src="$1"
  local slice_dir="$2"
  local dest="${SLICE_STAGE_ROOT}/${slice_dir}/libmerry_uniffi.a"
  mkdir -p "$(dirname "${dest}")"
  cp "${src}" "${dest}"
  printf '%s\n' "${dest}"
}

stage_universal_lib() {
  local src_a="$1"
  local src_b="$2"
  local slice_dir="$3"
  local dir="${SLICE_STAGE_ROOT}/${slice_dir}"
  local dest="${dir}/libmerry_uniffi.a"
  mkdir -p "${dir}"
  lipo -create "${src_a}" "${src_b}" -output "${dest}"
  printf '%s\n' "${dest}"
}

require_prebuilt_slice() {
  local slice_dir="$1"
  local dest="${SLICE_STAGE_ROOT}/${slice_dir}/libmerry_uniffi.a"
  [[ -f "${dest}" ]] || die "missing prebuilt slice library for --package-only: ${dest}"
  printf '%s\n' "${dest}"
}

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "${WORK_DIR}"' EXIT

if [[ "${BUILD_ONLY}" == "1" || "${PACKAGE_ONLY}" == "1" ]]; then
  SLICE_STAGE_ROOT="${OUT_DIR}/slices"
else
  SLICE_STAGE_ROOT="${WORK_DIR}/slices"
fi

BINDGEN_SOURCE=""
STAGED_LIBS=()

if has_slice "ios"; then
  if [[ "${PACKAGE_ONLY}" == "1" ]]; then
    IOS_STAGED="$(require_prebuilt_slice "ios-arm64")"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${IOS_STAGED}}"
  else
    build_target "aarch64-apple-ios"
    IOS_RAW="${REPO_ROOT}/target/aarch64-apple-ios/${TARGET_SUBDIR}/libmerry_uniffi.a"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${IOS_RAW}}"
    IOS_STAGED="$(stage_thin_lib "${IOS_RAW}" "ios-arm64")"
  fi
  STAGED_LIBS+=("${IOS_STAGED}")
fi

if has_slice "ios-sim"; then
  if [[ "${IOS_SIM_UNIVERSAL}" == "1" ]]; then
    IOS_SIM_SLICE_DIR="ios-arm64_x86_64-simulator"
  else
    IOS_SIM_SLICE_DIR="ios-arm64-simulator"
  fi
  if [[ "${PACKAGE_ONLY}" == "1" ]]; then
    IOS_SIM_STAGED="$(require_prebuilt_slice "${IOS_SIM_SLICE_DIR}")"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${IOS_SIM_STAGED}}"
  else
    build_target "aarch64-apple-ios-sim"
    IOS_SIM_ARM64="${REPO_ROOT}/target/aarch64-apple-ios-sim/${TARGET_SUBDIR}/libmerry_uniffi.a"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${IOS_SIM_ARM64}}"
    if [[ "${IOS_SIM_UNIVERSAL}" == "1" ]]; then
      build_target "x86_64-apple-ios"
      IOS_SIM_X64="${REPO_ROOT}/target/x86_64-apple-ios/${TARGET_SUBDIR}/libmerry_uniffi.a"
      IOS_SIM_STAGED="$(stage_universal_lib "${IOS_SIM_ARM64}" "${IOS_SIM_X64}" "${IOS_SIM_SLICE_DIR}")"
    else
      IOS_SIM_STAGED="$(stage_thin_lib "${IOS_SIM_ARM64}" "${IOS_SIM_SLICE_DIR}")"
    fi
  fi
  STAGED_LIBS+=("${IOS_SIM_STAGED}")
fi

if has_slice "maccatalyst"; then
  if [[ "${PACKAGE_ONLY}" == "1" ]]; then
    CATALYST_STAGED="$(require_prebuilt_slice "ios-arm64_x86_64-maccatalyst")"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${CATALYST_STAGED}}"
  else
    build_target "aarch64-apple-ios-macabi"
    build_target "x86_64-apple-ios-macabi"
    CATALYST_ARM64="${REPO_ROOT}/target/aarch64-apple-ios-macabi/${TARGET_SUBDIR}/libmerry_uniffi.a"
    CATALYST_X64="${REPO_ROOT}/target/x86_64-apple-ios-macabi/${TARGET_SUBDIR}/libmerry_uniffi.a"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${CATALYST_ARM64}}"
    CATALYST_STAGED="$(stage_universal_lib "${CATALYST_ARM64}" "${CATALYST_X64}" "ios-arm64_x86_64-maccatalyst")"
  fi
  STAGED_LIBS+=("${CATALYST_STAGED}")
fi

if has_slice "visionos"; then
  if [[ "${PACKAGE_ONLY}" == "1" ]]; then
    XROS_STAGED="$(require_prebuilt_slice "xros-arm64")"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${XROS_STAGED}}"
  else
    build_target "aarch64-apple-visionos"
    XROS_RAW="${REPO_ROOT}/target/aarch64-apple-visionos/${TARGET_SUBDIR}/libmerry_uniffi.a"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${XROS_RAW}}"
    XROS_STAGED="$(stage_thin_lib "${XROS_RAW}" "xros-arm64")"
  fi
  STAGED_LIBS+=("${XROS_STAGED}")
fi

if has_slice "visionos-sim"; then
  if [[ "${PACKAGE_ONLY}" == "1" ]]; then
    XROS_SIM_STAGED="$(require_prebuilt_slice "xros-arm64-simulator")"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${XROS_SIM_STAGED}}"
  else
    build_target "aarch64-apple-visionos-sim"
    XROS_SIM_RAW="${REPO_ROOT}/target/aarch64-apple-visionos-sim/${TARGET_SUBDIR}/libmerry_uniffi.a"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${XROS_SIM_RAW}}"
    XROS_SIM_STAGED="$(stage_thin_lib "${XROS_SIM_RAW}" "xros-arm64-simulator")"
  fi
  STAGED_LIBS+=("${XROS_SIM_STAGED}")
fi

if has_slice "macos"; then
  if [[ "${PACKAGE_ONLY}" == "1" ]]; then
    MACOS_STAGED="$(require_prebuilt_slice "macos-arm64_x86_64")"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${MACOS_STAGED}}"
  else
    build_target "aarch64-apple-darwin"
    build_target "x86_64-apple-darwin"
    MACOS_ARM64="${REPO_ROOT}/target/aarch64-apple-darwin/${TARGET_SUBDIR}/libmerry_uniffi.a"
    MACOS_X64="${REPO_ROOT}/target/x86_64-apple-darwin/${TARGET_SUBDIR}/libmerry_uniffi.a"
    BINDGEN_SOURCE="${BINDGEN_SOURCE:-${MACOS_ARM64}}"
    MACOS_STAGED="$(stage_universal_lib "${MACOS_ARM64}" "${MACOS_X64}" "macos-arm64_x86_64")"
  fi
  STAGED_LIBS+=("${MACOS_STAGED}")
fi

if [[ -z "${BINDGEN_SOURCE}" || "${#STAGED_LIBS[@]}" -eq 0 ]]; then
  die "MERRY_XCFRAMEWORK_SLICES selected no slices (${SLICES})"
fi

if [[ "${BUILD_ONLY}" == "1" ]]; then
  echo "==> Staged slices (${SLICES}) under ${SLICE_STAGE_ROOT}"
  exit 0
fi

echo "==> Generating Swift UniFFI headers from ${BINDGEN_SOURCE}..."
BINDGEN_OUT="${WORK_DIR}/bindgen"
mkdir -p "${BINDGEN_OUT}"
cargo \
  ${CARGO_TOOLCHAIN_ARGS[@]+"${CARGO_TOOLCHAIN_ARGS[@]}"} \
  run \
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

# Namespace headers and module.modulemap under `Headers/CMerryFFI/` so Xcode's
# ProcessXCFramework step does not collide on a top-level `include/module.modulemap`
# when an app links multiple static-library XCFrameworks.
HEADERS_DIR="${WORK_DIR}/headers"
MODULE_HEADERS_DIR="${HEADERS_DIR}/CMerryFFI"
mkdir -p "${MODULE_HEADERS_DIR}"
cp "${BINDGEN_OUT}/CMerryFFI.h" "${MODULE_HEADERS_DIR}/CMerryFFI.h"
cp "${BINDGEN_OUT}/CMerryFFI.modulemap" "${MODULE_HEADERS_DIR}/module.modulemap"

if [[ "${UPDATE_BINDINGS}" == "1" ]]; then
  cp "${BINDGEN_OUT}/MerryFFI.swift" "${SWIFT_SDK_DIR}/Sources/MerryFFI/MerryFFI.swift"
  cp "${BINDGEN_OUT}/CMerryFFI.h" "${SWIFT_SDK_DIR}/Sources/CMerryFFI/include/CMerryFFI.h"
  cp "${BINDGEN_OUT}/CMerryFFI.modulemap" "${SWIFT_SDK_DIR}/Sources/CMerryFFI/include/module.modulemap"
elif ! cmp -s "${BINDGEN_OUT}/MerryFFI.swift" "${SWIFT_SDK_DIR}/Sources/MerryFFI/MerryFFI.swift"; then
  echo "error: generated MerryFFI.swift differs from checked-in Sources/MerryFFI/MerryFFI.swift." >&2
  echo "hint: run 'bash sdks/swift/scripts/generate-bindings.sh' or re-run with MERRY_UPDATE_BINDINGS=1." >&2
  exit 1
fi

XCFW_ARGS=()
for staged_lib in "${STAGED_LIBS[@]}"; do
  XCFW_ARGS+=(-library "${staged_lib}" -headers "${HEADERS_DIR}")
done

mkdir -p "${OUT_DIR}"
XCFW_PATH="${OUT_DIR}/MerryFFI.xcframework"
ZIP_PATH="${OUT_DIR}/MerryFFI.xcframework.zip"
rm -rf "${XCFW_PATH}" "${ZIP_PATH}"

echo "==> Packaging ${XCFW_PATH}..."
xcodebuild -create-xcframework "${XCFW_ARGS[@]}" -output "${XCFW_PATH}"

if [[ "${SKIP_AUDIT}" != "1" ]]; then
  AUDIT_PATHS=1
  if [[ "${PROFILE}" == "debug" ]]; then
    AUDIT_PATHS=0
  fi
  env \
    "MERRY_XCFRAMEWORK_SLICES=${SLICES}" \
    "MERRY_IOS_SIM_UNIVERSAL=${IOS_SIM_UNIVERSAL}" \
    "IPHONEOS_DEPLOYMENT_TARGET=${MIN_IOS_VERSION}" \
    "MACCATALYST_DEPLOYMENT_TARGET=${MIN_CATALYST_VERSION}" \
    "XROS_DEPLOYMENT_TARGET=${MIN_XROS_VERSION}" \
    "MACOSX_DEPLOYMENT_TARGET=${MIN_MACOS_VERSION}" \
    "MERRY_STRICT_MINOS=${USE_BUILD_STD}" \
    "MERRY_AUDIT_PATHS=${AUDIT_PATHS}" \
    bash "${SCRIPT_DIR}/audit-xcframework.sh" "${XCFW_PATH}"
fi

echo "==> Creating archive ${ZIP_PATH}..."
(cd "${OUT_DIR}" && ditto -c -k --sequesterRsrc --keepParent "MerryFFI.xcframework" "MerryFFI.xcframework.zip")

CHECKSUM="$(swift package compute-checksum "${ZIP_PATH}")"
echo "==> Done:"
echo "    Slices:      ${SLICES}"
echo "    XCFramework: ${XCFW_PATH}"
echo "    Archive:     ${ZIP_PATH}"
echo "    Checksum:    ${CHECKSUM}"
