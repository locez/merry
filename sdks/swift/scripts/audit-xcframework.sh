#!/usr/bin/env bash
set -euo pipefail

# Audits a packaged MerryFFI.xcframework for slice completeness, architectures,
# Mach-O minimum OS versions (`minos`), exported UniFFI C symbols, sqlite3
# symbol hygiene, build-machine path leakage, and C/Swift Clang module imports.
#
# Usage:
#   bash sdks/swift/scripts/audit-xcframework.sh /path/to/MerryFFI.xcframework
#
# Optional environment variables:
#   MERRY_XCFRAMEWORK_SLICES       Expected comma-separated slices (if unset, audits all slices in Info.plist)
#   MERRY_IOS_SIM_UNIVERSAL        "1" (default) expects arm64+x86_64 for ios-sim; "0" expects arm64-only
#   IPHONEOS_DEPLOYMENT_TARGET     Expected iOS minos (default: "17.0")
#   MACCATALYST_DEPLOYMENT_TARGET  Expected Mac Catalyst minos (default: IPHONEOS_DEPLOYMENT_TARGET)
#   XROS_DEPLOYMENT_TARGET         Expected visionOS minos (default: "1.0")
#   MACOSX_DEPLOYMENT_TARGET       Expected macOS minos (default: "14.0")
#   MERRY_STRICT_MINOS             "1" requires every object minos to equal expected;
#                                  "0" (default) requires max(minos) <= expected
#   MERRY_AUDIT_PATHS              "1" (default) rejects leaked /Users/ or /home/<user>/ paths

die() {
  echo "error: $*" >&2
  exit 1
}

FRAMEWORK_PATH="${1:-}"
[[ -n "${FRAMEWORK_PATH}" ]] || { echo "usage: $0 /path/to/MerryFFI.xcframework" >&2; exit 2; }
[[ -f "${FRAMEWORK_PATH}/Info.plist" ]] || die "invalid XCFramework: missing Info.plist at ${FRAMEWORK_PATH}"

if [[ "$(uname -s)" != "Darwin" ]]; then
  die "audit-xcframework.sh must be run on macOS with Xcode tools installed."
fi

for cmd in plutil lipo otool nm strings xcrun; do
  command -v "${cmd}" >/dev/null 2>&1 || die "${cmd} not found in PATH"
done

MIN_IOS_VERSION="${IPHONEOS_DEPLOYMENT_TARGET:-17.0}"
MIN_CATALYST_VERSION="${MACCATALYST_DEPLOYMENT_TARGET:-${MIN_IOS_VERSION}}"
MIN_XROS_VERSION="${XROS_DEPLOYMENT_TARGET:-1.0}"
MIN_MACOS_VERSION="${MACOSX_DEPLOYMENT_TARGET:-14.0}"
IOS_SIM_UNIVERSAL="${MERRY_IOS_SIM_UNIVERSAL:-1}"
case "${IOS_SIM_UNIVERSAL}" in
  0|1) ;;
  *) die "invalid MERRY_IOS_SIM_UNIVERSAL='${IOS_SIM_UNIVERSAL}' (expected 0 or 1)" ;;
esac
STRICT_MINOS="${MERRY_STRICT_MINOS:-0}"
AUDIT_PATHS="${MERRY_AUDIT_PATHS:-1}"

EXPECTED_SYMBOLS=(
  "ffi_merry_uniffi_uniffi_contract_version"
  "uniffi_merry_uniffi_fn_func_version"
)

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

library_count="$(plutil -extract AvailableLibraries raw -o - "${FRAMEWORK_PATH}/Info.plist")"
[[ "${library_count}" -gt 0 ]] || die "XCFramework contains no AvailableLibraries records"

# Build the list of expected XCFramework slice identifiers to audit.
SLICE_IDS=()
if [[ -n "${MERRY_XCFRAMEWORK_SLICES:-}" ]]; then
  IFS=',' read -r -a REQUESTED_SLICES <<< "${MERRY_XCFRAMEWORK_SLICES}"
  SEEN_SLICES=","
  for slice in "${REQUESTED_SLICES[@]}"; do
    if [[ "${SEEN_SLICES}" == *",${slice},"* ]]; then
      die "duplicate slice '${slice}' in MERRY_XCFRAMEWORK_SLICES"
    fi
    SEEN_SLICES="${SEEN_SLICES}${slice},"
    case "${slice}" in
      ios)
        SLICE_IDS+=("ios-arm64")
        ;;
      ios-sim)
        if [[ "${IOS_SIM_UNIVERSAL}" == "1" ]]; then
          SLICE_IDS+=("ios-arm64_x86_64-simulator")
        else
          SLICE_IDS+=("ios-arm64-simulator")
        fi
        ;;
      maccatalyst)
        SLICE_IDS+=("ios-arm64_x86_64-maccatalyst")
        ;;
      visionos)
        SLICE_IDS+=("xros-arm64")
        ;;
      visionos-sim)
        SLICE_IDS+=("xros-arm64-simulator")
        ;;
      macos)
        SLICE_IDS+=("macos-arm64_x86_64")
        ;;
      *)
        die "unknown slice '${slice}' in MERRY_XCFRAMEWORK_SLICES"
        ;;
    esac
  done
  if [[ "${library_count}" != "${#SLICE_IDS[@]}" ]]; then
    die "expected ${#SLICE_IDS[@]} library records (${MERRY_XCFRAMEWORK_SLICES}), found ${library_count}"
  fi
else
  for ((index = 0; index < library_count; index++)); do
    SLICE_IDS+=("$(plutil -extract "AvailableLibraries.${index}.LibraryIdentifier" raw -o - "${FRAMEWORK_PATH}/Info.plist")")
  done
fi

echo "==> Auditing ${FRAMEWORK_PATH} (${#SLICE_IDS[@]} slices)..."

SMOKE_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/merryffi-module-audit.XXXXXX")"
trap 'rm -rf "${SMOKE_ROOT}"' EXIT
printf '%s\n' '#include "CMerryFFI/CMerryFFI.h"' 'int main(void) { return (int)ffi_merry_uniffi_uniffi_contract_version(); }' > "${SMOKE_ROOT}/module-smoke.c"
printf '%s\n' 'import CMerryFFI' 'let _ = ffi_merry_uniffi_uniffi_contract_version()' > "${SMOKE_ROOT}/importer-smoke.swift"

smoke_test_slice() {
  local slice_id="$1"
  local library="$2"
  local headers_dir="$3"
  local sdk_name="$4"
  local expected_archs="$5"
  local target_suffix="$6"
  local extra_link_flags="$7"
  local sdk_path=""

  sdk_path="$(xcrun --sdk "${sdk_name}" --show-sdk-path 2>/dev/null || true)"
  if [[ -z "${sdk_path}" ]]; then
    echo "    note: skipping module/link smoke test for ${slice_id} (SDK '${sdk_name}' unavailable)"
    return 0
  fi

  local cache_dir="${SMOKE_ROOT}/cache-${slice_id}"
  mkdir -p "${cache_dir}/clang" "${cache_dir}/swift"

  local primary_arch="${expected_archs%% *}"
  local primary_triple="${primary_arch}-${target_suffix}"

  xcrun --sdk "${sdk_name}" clang \
    -target "${primary_triple}" \
    -fmodules \
    -fmodules-cache-path="${cache_dir}/clang" \
    -I "${headers_dir}" \
    -fsyntax-only "${SMOKE_ROOT}/module-smoke.c"

  xcrun --sdk "${sdk_name}" swiftc \
    -target "${primary_triple}" \
    -module-cache-path "${cache_dir}/swift" \
    -I "${headers_dir}" \
    -typecheck "${SMOKE_ROOT}/importer-smoke.swift"

  # Perform a real staticlib link for every architecture in the slice so broken
  # object files or missing Apple system libraries fail immediately at audit time.
  local arch
  for arch in ${expected_archs}; do
    local link_triple="${arch}-${target_suffix}"
    local link_out="${SMOKE_ROOT}/link-${slice_id}-${arch}"
    # shellcheck disable=SC2086
    xcrun --sdk "${sdk_name}" clang \
      -target "${link_triple}" \
      -I "${headers_dir}" \
      "${SMOKE_ROOT}/module-smoke.c" \
      "${library}" \
      -lsqlite3 \
      -framework Security \
      -framework SystemConfiguration \
      -framework CoreFoundation \
      ${extra_link_flags} \
      -o "${link_out}"
  done
}

for slice_id in "${SLICE_IDS[@]}"; do
  expected_archs=""
  expected_minos=""
  smoke_sdk=""
  smoke_target_suffix=""
  smoke_extra_link_flags=""

  case "${slice_id}" in
    ios-arm64)
      expected_archs="arm64"
      expected_minos="${MIN_IOS_VERSION}"
      smoke_sdk="iphoneos"
      smoke_target_suffix="apple-ios${MIN_IOS_VERSION}"
      ;;
    ios-arm64-simulator)
      expected_archs="arm64"
      expected_minos="${MIN_IOS_VERSION}"
      smoke_sdk="iphonesimulator"
      smoke_target_suffix="apple-ios${MIN_IOS_VERSION}-simulator"
      ;;
    ios-arm64_x86_64-simulator)
      expected_archs="arm64 x86_64"
      expected_minos="${MIN_IOS_VERSION}"
      smoke_sdk="iphonesimulator"
      smoke_target_suffix="apple-ios${MIN_IOS_VERSION}-simulator"
      ;;
    ios-arm64_x86_64-maccatalyst)
      expected_archs="arm64 x86_64"
      expected_minos="${MIN_CATALYST_VERSION}"
      smoke_sdk="macosx"
      smoke_target_suffix="apple-ios${MIN_CATALYST_VERSION}-macabi"
      ;;
    xros-arm64)
      expected_archs="arm64"
      expected_minos="${MIN_XROS_VERSION}"
      smoke_sdk="xros"
      smoke_target_suffix="apple-xros${MIN_XROS_VERSION}"
      ;;
    xros-arm64-simulator)
      expected_archs="arm64"
      expected_minos="${MIN_XROS_VERSION}"
      smoke_sdk="xrsimulator"
      smoke_target_suffix="apple-xros${MIN_XROS_VERSION}-simulator"
      ;;
    macos-arm64_x86_64)
      expected_archs="arm64 x86_64"
      expected_minos="${MIN_MACOS_VERSION}"
      smoke_sdk="macosx"
      smoke_target_suffix="apple-macos${MIN_MACOS_VERSION}"
      smoke_extra_link_flags="-framework AppKit -framework CoreGraphics"
      ;;
    *)
      die "unrecognized XCFramework slice identifier: ${slice_id}"
      ;;
  esac

  slice_path="${FRAMEWORK_PATH}/${slice_id}"
  library="${slice_path}/libmerry_uniffi.a"
  headers_dir="${slice_path}/Headers"
  module_headers_dir="${headers_dir}/CMerryFFI"

  [[ -d "${slice_path}" ]] || die "missing slice directory ${slice_id}"
  [[ -f "${library}" ]] || die "missing static library ${library}"
  [[ -f "${module_headers_dir}/CMerryFFI.h" ]] || die "missing CMerryFFI/CMerryFFI.h in ${slice_id}"
  [[ -f "${module_headers_dir}/module.modulemap" ]] || die "missing CMerryFFI/module.modulemap in ${slice_id}"
  [[ ! -e "${headers_dir}/CMerryFFI.h" ]] || die "top-level Headers/CMerryFFI.h must live under Headers/CMerryFFI/ in ${slice_id}"
  [[ ! -e "${headers_dir}/module.modulemap" ]] || die "top-level Headers/module.modulemap collides with sibling static XCFrameworks in ${slice_id}; must live under Headers/CMerryFFI/"
  [[ ! -d "${slice_path}/MerryFFI.framework" ]] || die "static library must not be wrapped in a .framework in ${slice_id}"

  record_index=""
  for ((index = 0; index < library_count; index++)); do
    identifier="$(plutil -extract "AvailableLibraries.${index}.LibraryIdentifier" raw -o - "${FRAMEWORK_PATH}/Info.plist")"
    if [[ "${identifier}" == "${slice_id}" ]]; then
      record_index="${index}"
      break
    fi
  done
  [[ -n "${record_index}" ]] || die "no Info.plist record for ${slice_id}"

  library_path="$(plutil -extract "AvailableLibraries.${record_index}.LibraryPath" raw -o - "${FRAMEWORK_PATH}/Info.plist")"
  headers_path="$(plutil -extract "AvailableLibraries.${record_index}.HeadersPath" raw -o - "${FRAMEWORK_PATH}/Info.plist")"
  [[ "${library_path}" == "libmerry_uniffi.a" ]] || die "${slice_id} LibraryPath is '${library_path}', expected 'libmerry_uniffi.a'"
  [[ "${headers_path}" == "Headers" ]] || die "${slice_id} HeadersPath is '${headers_path}', expected 'Headers'"

  actual_archs="$(lipo -archs "${library}")"
  for arch in ${expected_archs}; do
    [[ " ${actual_archs} " == *" ${arch} "* ]] || die "${slice_id} missing expected architecture '${arch}' (actual: ${actual_archs})"
  done
  for arch in ${actual_archs}; do
    [[ " ${expected_archs} " == *" ${arch} "* ]] || die "${slice_id} contains unexpected architecture '${arch}' (expected: ${expected_archs})"
  done

  for arch in ${expected_archs}; do
    minos_values="$(otool -arch "${arch}" -l "${library}" 2>/dev/null | awk '$1 == "minos" { print $2 }' | sort -u || true)"
    [[ -n "${minos_values}" ]] || die "${slice_id} (${arch}) has no Mach-O minos load commands"
    for v in ${minos_values}; do
      if version_gt "${v}" "${expected_minos}"; then
        die "${slice_id} (${arch}) contains object with minos ${v} > expected ${expected_minos} (all minos: ${minos_values})"
      fi
    done
    if [[ "${STRICT_MINOS}" == "1" && "${minos_values}" != "${expected_minos}" ]]; then
      die "${slice_id} (${arch}) minos values are '$(echo "${minos_values}" | tr '\n' ' ')', expected exact '${expected_minos}'"
    fi

    defined_syms="$(nm -arch "${arch}" -gU "${library}" 2>/dev/null || true)"
    for sym in "${EXPECTED_SYMBOLS[@]}"; do
      sym_count="$(grep -c " _${sym}$" <<< "${defined_syms}" || true)"
      [[ "${sym_count}" == "1" ]] || die "${slice_id} (${arch}) exports ${sym_count} copies of ${sym} (expected 1)"
    done

    undef_syms="$(nm -arch "${arch}" -u "${library}" 2>/dev/null || true)"
    if grep -q "sqlite3_set_clientdata" <<< "${undef_syms}"; then
      die "${slice_id} (${arch}) references unavailable Apple libsqlite3 symbol sqlite3_set_clientdata"
    fi
  done

  if [[ "${AUDIT_PATHS}" == "1" ]]; then
    leaked_paths="$(strings "${library}" | grep -Eo -m 5 '(/Users/[A-Za-z0-9._-]+/|/home/[A-Za-z0-9._-]+/)' || true)"
    if [[ -n "${leaked_paths}" ]]; then
      echo "error: build-machine path leaked into ${slice_id} (${library}):" >&2
      printf '%s\n' "${leaked_paths}" >&2
      exit 1
    fi
  fi

  smoke_test_slice "${slice_id}" "${library}" "${headers_dir}" "${smoke_sdk}" "${expected_archs}" "${smoke_target_suffix}" "${smoke_extra_link_flags}"
  if [[ "${STRICT_MINOS}" == "1" ]]; then
    minos_op="=="
  else
    minos_op="<="
  fi
  echo "    ok: ${slice_id} (archs: ${actual_archs}, minos ${minos_op} ${expected_minos}, linked)"
done

echo "==> MerryFFI.xcframework audit passed"
