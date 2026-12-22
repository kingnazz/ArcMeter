#!/usr/bin/env bash

set -euo pipefail

if [[ $# -lt 2 || $# -gt 4 ]]; then
  echo "usage: $0 <dmg-path> <arm64|x86_64> [adhoc|developer-id] [team-id]" >&2
  exit 64
fi

dmg_path="$1"
expected_arch="$2"
signing_mode="${3:-adhoc}"
expected_team="${4:-}"

case "$signing_mode" in
  adhoc) ;;
  developer-id)
    if [[ ! "$expected_team" =~ ^[A-Z0-9]{10}$ ]]; then
      echo "developer-id verification needs the 10-character Apple team ID" >&2
      exit 64
    fi
    ;;
  *)
    echo "unsupported signing mode: $signing_mode" >&2
    exit 64
    ;;
esac

case "$expected_arch" in
  arm64 | x86_64) ;;
  *)
    echo "unsupported expected architecture: $expected_arch" >&2
    exit 64
    ;;
esac

if [[ ! -f "$dmg_path" ]]; then
  echo "DMG does not exist: $dmg_path" >&2
  exit 66
fi

mount_dir="$(mktemp -d "${TMPDIR:-/tmp}/arcmeter-dmg.XXXXXX")"
mounted=false

cleanup() {
  if [[ "$mounted" == true ]]; then
    hdiutil detach "$mount_dir" >/dev/null
  fi
  rmdir "$mount_dir"
}
trap cleanup EXIT

hdiutil verify "$dmg_path"
hdiutil attach -readonly -nobrowse -mountpoint "$mount_dir" "$dmg_path" >/dev/null
mounted=true

app_path="$mount_dir/ArcMeter.app"
executable_path="$app_path/Contents/MacOS/arcmeter"

if [[ ! -d "$app_path" || ! -f "$executable_path" ]]; then
  echo "ArcMeter.app is incomplete inside the final DMG" >&2
  exit 65
fi

codesign --verify --deep --strict --verbose=4 "$app_path"
signature="$(codesign -dvvv "$app_path" 2>&1)"
echo "$signature"
file "$executable_path"

if [[ "$signing_mode" == "adhoc" ]]; then
  if ! grep -q '^Signature=adhoc$' <<<"$signature"; then
    echo "expected an ad-hoc signature" >&2
    exit 65
  fi
else
  # A stable Developer ID identity keeps the code requirement (and Keychain "Always Allow") valid across updates.
  if ! grep -q '^Authority=Developer ID Application: ' <<<"$signature"; then
    echo "expected a Developer ID Application signature" >&2
    exit 65
  fi
  if ! grep -qx "TeamIdentifier=$expected_team" <<<"$signature"; then
    echo "team identifier mismatch: expected $expected_team" >&2
    exit 65
  fi
  if ! grep -qE '^CodeDirectory .*flags=0x[0-9a-f]*\(.*runtime.*\)' <<<"$signature"; then
    echo "expected the hardened runtime (required for notarization)" >&2
    exit 65
  fi
  requirement="$(codesign -d -r- "$app_path" 2>&1)"
  echo "$requirement"
  if grep -q 'cdhash' <<<"$requirement"; then
    echo "designated requirement is pinned to a cdhash; it would change with every build" >&2
    exit 65
  fi
  # ArcMeter needs none; an unexpected entitlement (such as get-task-allow) weakens the hardened runtime.
  entitlements="$(codesign -d --entitlements - --xml "$app_path" 2>/dev/null)"
  if grep -q '<key>' <<<"$entitlements"; then
    echo "unexpected entitlements: $entitlements" >&2
    exit 65
  fi
  xcrun stapler validate "$app_path"
  assessment="$(spctl --assess --type execute --verbose=4 "$app_path" 2>&1)"
  echo "$assessment"
  if ! grep -q 'source=Notarized Developer ID' <<<"$assessment"; then
    echo "Gatekeeper does not accept the app as notarized Developer ID software" >&2
    exit 65
  fi
fi

actual_archs="$(lipo -archs "$executable_path")"
if [[ "$actual_archs" != "$expected_arch" ]]; then
  echo "architecture mismatch: expected $expected_arch, found $actual_archs" >&2
  exit 65
fi

shasum -a 256 "$dmg_path"
echo "Verified final DMG app: strict $signing_mode signature and $expected_arch architecture"
