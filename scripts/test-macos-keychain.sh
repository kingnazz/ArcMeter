#!/usr/bin/env bash
# Exercises ArcMeter's keychain code across restarts, token rotations and updates.
#
#   scripts/test-macos-keychain.sh                 ad-hoc builds (CI)
#   scripts/test-macos-keychain.sh developer-id    Developer ID builds; needs APPLE_CERTIFICATE,
#                                                  APPLE_CERTIFICATE_PASSWORD, APPLE_SIGNING_IDENTITY

set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib-macos-keychain-test.sh
source scripts/lib-macos-keychain-test.sh
mode="${1:-adhoc}"
trap restore_keychains EXIT

build() { # directory, marker
  ARCMETER_ACCEPTANCE_BUILD="$2" cargo build --quiet --example keychain_acceptance \
    --manifest-path apps/desktop/src-tauri/Cargo.toml
  mkdir -p "$work/$1"
  cp apps/desktop/src-tauri/target/debug/examples/keychain_acceptance "$work/$1/"
}
sign() { # directory, identity
  codesign --force --sign "$2" --timestamp=none --options runtime \
    --identifier com.arctechone.arcmeter "$work/$1/keychain_acceptance" 2>/dev/null
}
run() { "$work/$1/keychain_acceptance" "${@:2}"; }

build v1 one
build v2 two
mkdir "$work/adhoc" && cp "$work/v1/keychain_acceptance" "$work/adhoc/"
create_test_keychain

identity=-
if [[ "$mode" == developer-id ]]; then
  identity="$APPLE_SIGNING_IDENTITY"
  printf '%s' "$APPLE_CERTIFICATE" | base64 --decode >"$work/certificate.p12"
  security import "$work/certificate.p12" -k "$test_keychain" -P "$APPLE_CERTIFICATE_PASSWORD" \
    -T /usr/bin/codesign >/dev/null
  rm "$work/certificate.p12"
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$test_password" \
    "$test_keychain" >/dev/null
fi
sign v1 "$identity"; sign v2 "$identity"; sign adhoc -
expect "the two builds differ" "one two" "$(run v1 build) $(run v2 build)"

claude="ArcMeter Test Claude-credentials"
own="com.arctechone.arcmeter.test"
user="$(id -un)"
mark_log

echo "--- Claude Code sign-in"
claude_code_writes "$claude" "$user" '{"token":1}'
expect "first read, no approval ever given" 'ok:{"token":1}' "$(run v1 read-shared "$claude" "$user")"
expect "after a restart" 'ok:{"token":1}' "$(run v1 read-shared "$claude" "$user")"
expect "after an update" 'ok:{"token":1}' "$(run v2 read-shared "$claude" "$user")"
for rotation in 2 3; do
  claude_code_writes "$claude" "$user" "{\"token\":$rotation}"
  expect "after token rotation $rotation" "ok:{\"token\":$rotation}" "$(run v1 read-shared "$claude" "$user")"
  expect "after rotation $rotation and an update" "ok:{\"token\":$rotation}" "$(run v2 read-shared "$claude" "$user")"
done
expect "missing item" "not-found" "$(run v1 read-shared "$claude-missing" "$user")"

echo "--- Root cause: 'Always Allow' does not survive a rotation"
partition="cdhash:$(codesign -dvvv "$work/v1/keychain_acceptance" 2>&1 | sed -n 's/^CDHash=//p')"
if [[ "$mode" == developer-id ]]; then
  partition="teamid:$(codesign -dvvv "$work/v1/keychain_acceptance" 2>&1 | sed -n 's/^TeamIdentifier=//p')"
fi
security delete-generic-password -a "$user" -s "$claude" >/dev/null
security add-generic-password -a "$user" -s "$claude" -w '{"token":4}' \
  -T /usr/bin/security -T "$work/v1/keychain_acceptance"
security set-generic-password-partition-list -a "$user" -s "$claude" -S "apple-tool:,$partition" \
  -k "$test_password" "$test_keychain" >/dev/null
expect "direct read with the grant" 'ok:{"token":4}' "$(run v1 read "$claude" "$user")"
claude_code_writes "$claude" "$user" '{"token":5}'
expect "direct read after a rotation" "approval-required" "$(run v1 read "$claude" "$user")"
expect "ArcMeter's read after a rotation" 'ok:{"token":5}' "$(run v1 read-shared "$claude" "$user")"

echo "--- Item that would make /usr/bin/security prompt"
security set-generic-password-partition-list -a "$user" -s "$claude" -S "teamid:Q6L2SF6YDW" \
  -k "$test_password" "$test_keychain" >/dev/null
expect "refused without a dialog" "approval-required" "$(run v1 read-shared "$claude" "$user")"

echo "--- ArcMeter's own sign-in"
expect "store" "ok:" "$(run v1 store "$own" session one)"
expect "after a restart" "ok:one" "$(run v1 read "$own" session)"
expect "token refresh" "ok:" "$(run v1 store "$own" session two)"
expect "after refresh and restart" "ok:two" "$(run v1 read "$own" session)"
if [[ "$mode" == developer-id ]]; then
  expect "after an update" "ok:two" "$(run v2 read "$own" session)"
  expect "token refresh by the update" "ok:" "$(run v2 store "$own" session three)"
  expect "after refresh, restart" "ok:three" "$(run v2 read "$own" session)"
else
  expect "an ad-hoc update must ask" "approval-required" "$(run v2 read "$own" session)"
fi
run v1 delete "$own" session >/dev/null
expect "saved by an ad-hoc build" "ok:" "$(run adhoc store "$own" session old)"
expect "the replacement build must ask once" "approval-required" "$(run v2 read "$own" session)"
expect "signing in again replaces the item" "ok:" "$(run v2 store "$own" session new)"
expect "and it stays readable" "ok:new" "$(run v2 read "$own" session)"
expect "sign out" "ok:" "$(run v2 delete "$own" session)"

echo "--- Locked keychain"
security lock-keychain "$test_keychain"
expect "Claude Code sign-in" "approval-required" "$(run v1 read-shared "$claude" "$user")"
expect "own sign-in" "approval-required" "$(run v1 store "$own" session locked)"
security unlock-keychain -p "$test_password" "$test_keychain"

expect "no macOS dialog was requested by any step above" "" "$(dialogs)"

echo "--- Control: the dialog detector works"
mark_log
perl -e 'alarm 3; exec @ARGV' security find-generic-password -a "$user" -s "$claude" -w >/dev/null 2>&1 || true
expect "a real prompt is detected" "yes" "$([[ -n "$(dialogs)" ]] && echo yes || echo no)"
finish
