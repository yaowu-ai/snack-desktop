#!/usr/bin/env bash

set -euo pipefail

: "${ARM64_APP_PATH:?ARM64_APP_PATH is required}"
: "${X64_APP_PATH:?X64_APP_PATH is required}"
: "${APP_VERSION:?APP_VERSION is required}"
: "${APPLE_SIGNING_IDENTITY:?APPLE_SIGNING_IDENTITY is required}"
: "${APPLE_ID:?APPLE_ID is required}"
: "${APPLE_PASSWORD:?APPLE_PASSWORD is required}"
: "${APPLE_TEAM_ID:?APPLE_TEAM_ID is required}"
: "${TAURI_SIGNING_PRIVATE_KEY:?TAURI_SIGNING_PRIVATE_KEY is required}"

APP_NAME="Snack"
RELEASE_ARCH_SUFFIX="universal"
BUNDLE_ROOT="${BUNDLE_ROOT:-src-tauri/target/universal-apple-darwin/release/bundle}"
APP_PATH="${BUNDLE_ROOT}/macos/${APP_NAME}.app"
APP_ZIP_PATH="${BUNDLE_ROOT}/macos/${APP_NAME}.zip"
DMG_DIR="${BUNDLE_ROOT}/dmg"
DMG_PATH="${DMG_DIR}/${APP_NAME}_${APP_VERSION}_macos_${RELEASE_ARCH_SUFFIX}.dmg"
UPDATER_ARCHIVE_PATH="${BUNDLE_ROOT}/macos/${APP_NAME}_${APP_VERSION}_macos_${RELEASE_ARCH_SUFFIX}.app.tar.gz"
UPDATER_SIGNATURE_PATH="${UPDATER_ARCHIVE_PATH}.sig"
PYTHON_RUNTIME_ROOT="${APP_PATH}/Contents/Resources/python-runtime"
PYTHON_RUNTIME_ENTITLEMENTS="src-tauri/PythonRuntimeEntitlements.plist"
CHAT_VIDEO_RUNTIME_ROOT="${APP_PATH}/Contents/Resources/chat-video"

codesign_with_retry() {
  local attempt
  local max_attempts=3

  for ((attempt = 1; attempt <= max_attempts; attempt++)); do
    if codesign "$@"; then
      return 0
    fi

    if [[ "${attempt}" -lt "${max_attempts}" ]]; then
      echo "codesign failed, retrying (${attempt}/${max_attempts})." >&2
      sleep "$((attempt * 15))"
    fi
  done

  echo "codesign failed after ${max_attempts} attempts." >&2
  return 1
}

assert_universal_macho() {
  local binary_path="$1"
  local archs

  if [[ ! -f "${binary_path}" ]]; then
    echo "Expected Mach-O binary not found: ${binary_path}" >&2
    return 1
  fi

  archs="$(lipo -archs "${binary_path}" 2>/dev/null || true)"
  if [[ "${archs}" != *arm64* || "${archs}" != *x86_64* ]]; then
    echo "Expected universal Mach-O (arm64 + x86_64), got '${archs}' for: ${binary_path}" >&2
    return 1
  fi
}

lipo_merge_relative() {
  local rel_path="$1"
  local arm64_bin="${ARM64_APP_PATH}/${rel_path}"
  local x64_bin="${X64_APP_PATH}/${rel_path}"
  local out_bin="${APP_PATH}/${rel_path}"
  local mode

  if [[ ! -f "${arm64_bin}" ]]; then
    echo "Missing arm64 binary for universal merge: ${arm64_bin}" >&2
    return 1
  fi
  if [[ ! -f "${x64_bin}" ]]; then
    echo "Missing x86_64 binary for universal merge: ${x64_bin}" >&2
    return 1
  fi

  mode="$(stat -f '%OLp' "${arm64_bin}")"
  lipo -create "${arm64_bin}" "${x64_bin}" -output "${out_bin}.universal"
  mv "${out_bin}.universal" "${out_bin}"
  chmod "${mode}" "${out_bin}"
  assert_universal_macho "${out_bin}"
}

assemble_universal_app() {
  if [[ ! -d "${ARM64_APP_PATH}" ]]; then
    echo "Expected arm64 app bundle not found: ${ARM64_APP_PATH}" >&2
    return 1
  fi
  if [[ ! -d "${X64_APP_PATH}" ]]; then
    echo "Expected x86_64 app bundle not found: ${X64_APP_PATH}" >&2
    return 1
  fi

  rm -rf "${APP_PATH}"
  mkdir -p "${BUNDLE_ROOT}/macos"
  ditto "${ARM64_APP_PATH}" "${APP_PATH}"

  lipo_merge_relative "Contents/MacOS/${APP_NAME}"
  lipo_merge_relative "Contents/Resources/chat-video/ffmpeg"
  lipo_merge_relative "Contents/Resources/chat-video/ffprobe"

  rm -rf "${PYTHON_RUNTIME_ROOT}"
  mkdir -p \
    "${PYTHON_RUNTIME_ROOT}/aarch64-apple-darwin" \
    "${PYTHON_RUNTIME_ROOT}/x86_64-apple-darwin"
  ditto "${ARM64_APP_PATH}/Contents/Resources/python-runtime" "${PYTHON_RUNTIME_ROOT}/aarch64-apple-darwin"
  ditto "${X64_APP_PATH}/Contents/Resources/python-runtime" "${PYTHON_RUNTIME_ROOT}/x86_64-apple-darwin"
  rm -f \
    "${PYTHON_RUNTIME_ROOT}/aarch64-apple-darwin/.gitkeep" \
    "${PYTHON_RUNTIME_ROOT}/x86_64-apple-darwin/.gitkeep"

  for target_triple in aarch64-apple-darwin x86_64-apple-darwin; do
    if [[ ! -f "${PYTHON_RUNTIME_ROOT}/${target_triple}/runtime-manifest.json" ]] || \
       [[ ! -e "${PYTHON_RUNTIME_ROOT}/${target_triple}/python/bin/python3" ]]; then
      echo "Managed Python runtime incomplete for ${target_triple} in ${PYTHON_RUNTIME_ROOT}" >&2
      return 1
    fi
  done

  while IFS= read -r -d '' candidate; do
    local rel_path="${candidate#"${APP_PATH}/"}"
    case "${rel_path}" in
      "Contents/MacOS/${APP_NAME}" | \
      "Contents/Resources/chat-video/ffmpeg" | \
      "Contents/Resources/chat-video/ffprobe" | \
      Contents/Resources/python-runtime/*)
        continue
        ;;
    esac
    if ! file -b "${candidate}" | grep -q '^Mach-O'; then
      continue
    fi
    local archs
    archs="$(lipo -archs "${candidate}" 2>/dev/null || true)"
    if [[ "${archs}" == *arm64* && "${archs}" == *x86_64* ]]; then
      continue
    fi
    lipo_merge_relative "${rel_path}"
  done < <(find "${APP_PATH}" -type f -print0)
}

sign_python_runtime() {
  if [[ ! -d "${PYTHON_RUNTIME_ROOT}" ]]; then
    echo "Managed Python runtime not found: ${PYTHON_RUNTIME_ROOT}" >&2
    return 1
  fi

  while IFS= read -r -d '' candidate; do
    if ! file -b "${candidate}" | grep -q '^Mach-O'; then
      continue
    fi
    local -a arguments=(--force --timestamp --options runtime --sign "${APPLE_SIGNING_IDENTITY}")
    case "${candidate}" in
      */bin/python | */bin/python3 | */bin/python3.12)
        arguments+=(--entitlements "${PYTHON_RUNTIME_ENTITLEMENTS}")
        ;;
    esac
    codesign_with_retry "${arguments[@]}" "${candidate}"
  done < <(find "${PYTHON_RUNTIME_ROOT}" -type f -print0)
}

sign_chat_video_runtime() {
  if [[ ! -d "${CHAT_VIDEO_RUNTIME_ROOT}" ]]; then
    echo "Chat video runtime not found: ${CHAT_VIDEO_RUNTIME_ROOT}" >&2
    return 1
  fi

  while IFS= read -r -d '' candidate; do
    if ! file -b "${candidate}" | grep -q '^Mach-O'; then
      continue
    fi
    codesign_with_retry \
      --force \
      --timestamp \
      --options runtime \
      --sign "${APPLE_SIGNING_IDENTITY}" \
      "${candidate}"
  done < <(find "${CHAT_VIDEO_RUNTIME_ROOT}" -type f -print0)
}

submit_for_notarization() {
  local artifact_path="$1"
  local artifact_label="$2"
  local output_file
  local submission_id
  local status

  output_file="$(mktemp)"

  xcrun notarytool submit "${artifact_path}" \
    --apple-id "${APPLE_ID}" \
    --password "${APPLE_PASSWORD}" \
    --team-id "${APPLE_TEAM_ID}" \
    --wait \
    --output-format json | tee "${output_file}"

  submission_id="$(python3 - <<'PY' "${output_file}"
import json, sys
with open(sys.argv[1], 'r', encoding='utf-8') as f:
    data = json.load(f)
print(data.get('id', ''))
PY
)"

  status="$(python3 - <<'PY' "${output_file}"
import json, sys
with open(sys.argv[1], 'r', encoding='utf-8') as f:
    data = json.load(f)
print(data.get('status', ''))
PY
)"

  if [[ -n "${submission_id}" ]]; then
    echo "===== Notary log for ${artifact_label} (${submission_id}) ====="
    xcrun notarytool log "${submission_id}" \
      --apple-id "${APPLE_ID}" \
      --password "${APPLE_PASSWORD}" \
      --team-id "${APPLE_TEAM_ID}" || true
    echo
  fi

  rm -f "${output_file}"

  if [[ "${status}" != "Accepted" ]]; then
    echo "Notarization failed for ${artifact_label} with status: ${status}" >&2
    exit 1
  fi
}

create_dmg() {
  local attempt

  for attempt in 1 2 3; do
    rm -f "${DMG_PATH}"
    if hdiutil create \
      -volname "${APP_NAME}" \
      -srcfolder "${STAGING_DIR}" \
      -ov \
      -format UDZO \
      "${DMG_PATH}"; then
      return 0
    fi

    echo "hdiutil create failed, retrying (${attempt}/3)." >&2
    hdiutil info | awk '/\/Volumes\/'"${APP_NAME}"'/{print $1}' | while read -r device; do
      hdiutil detach "${device}" -force || true
    done
    sleep "$((attempt * 5))"
  done

  echo "Failed to create DMG after retries: ${DMG_PATH}" >&2
  return 1
}

rm -f "${APP_ZIP_PATH}" "${DMG_PATH}" "${UPDATER_ARCHIVE_PATH}" "${UPDATER_SIGNATURE_PATH}"

echo "===== Package environment ====="
uname -a || true
sw_vers || true
xcodebuild -version || true
node --version || true
npm --version || true
echo "ARM64_APP_PATH=${ARM64_APP_PATH}"
echo "X64_APP_PATH=${X64_APP_PATH}"
echo "APP_VERSION=${APP_VERSION}"
echo

assemble_universal_app

xattr -crs "${APP_PATH}"

sign_python_runtime
sign_chat_video_runtime

codesign_with_retry \
  --force \
  --timestamp \
  --options runtime \
  --sign "${APPLE_SIGNING_IDENTITY}" \
  --entitlements src-tauri/Entitlements.plist \
  "${APP_PATH}"

codesign --verify --deep --strict --verbose=2 "${APP_PATH}"

ditto -c -k --keepParent --sequesterRsrc "${APP_PATH}" "${APP_ZIP_PATH}"
submit_for_notarization "${APP_ZIP_PATH}" "${APP_NAME}.zip"
xcrun stapler staple "${APP_PATH}"

COPYFILE_DISABLE=1 tar -czf "${UPDATER_ARCHIVE_PATH}" -C "${BUNDLE_ROOT}/macos" "${APP_NAME}.app"
SIGN_OUTPUT="$(npx tauri signer sign \
  -k "${TAURI_SIGNING_PRIVATE_KEY}" \
  ${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:+-p "${TAURI_SIGNING_PRIVATE_KEY_PASSWORD}"} \
  "${UPDATER_ARCHIVE_PATH}")"
if [[ ! -s "${UPDATER_SIGNATURE_PATH}" ]]; then
  printf '%s\n' "${SIGN_OUTPUT}" | awk '/^Public signature:/{getline; print; exit}' > "${UPDATER_SIGNATURE_PATH}"
  if [[ ! -s "${UPDATER_SIGNATURE_PATH}" ]]; then
    echo "Failed to extract updater signature." >&2
    printf '%s\n' "${SIGN_OUTPUT}" >&2
    exit 1
  fi
fi

mkdir -p "${DMG_DIR}"
STAGING_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "${STAGING_DIR}"
}
trap cleanup EXIT

ditto "${APP_PATH}" "${STAGING_DIR}/${APP_NAME}.app"
ln -s /Applications "${STAGING_DIR}/Applications"

create_dmg

codesign_with_retry \
  --force \
  --timestamp \
  --sign "${APPLE_SIGNING_IDENTITY}" \
  "${DMG_PATH}"

submit_for_notarization "${DMG_PATH}" "$(basename "${DMG_PATH}")"
xcrun stapler staple "${DMG_PATH}"
