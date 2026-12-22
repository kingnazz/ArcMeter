#!/usr/bin/env bash
# Launches the real ArcMeter app against a disposable keychain and confirms that it reads
# Claude Code's sign-in across restarts, token rotations and an update without macOS
# showing a Keychain dialog.
#
#   scripts/test-macos-app-keychain.sh <ArcMeter.app or executable> [older ArcMeter.app]
#
# With an older app, first shows that it does prompt, then updates to the new one in place.

set -euo pipefail
candidate="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
older="${2:-}"
cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib-macos-keychain-test.sh
source scripts/lib-macos-keychain-test.sh

data="$HOME/Library/Application Support/com.arctechone.arcmeter"
database="$data/arcmeter.db"
if [[ -e "$data" ]]; then
  echo "ArcMeter data already exists on this machine: $data" >&2
  exit 64
fi
app_pid=""
quit_app() {
  if [[ -n "$app_pid" ]]; then
    kill "$app_pid" 2>/dev/null || true
    wait "$app_pid" 2>/dev/null || true
    app_pid=""
  fi
}
cleanup() { quit_app; rm -rf "$data"; restore_keychains; }
trap cleanup EXIT
create_test_keychain

launch() {
  local executable="$1"
  if [[ -d "$executable" ]]; then executable="$executable/Contents/MacOS/arcmeter"; fi
  # The dead proxy keeps the synthetic token on this machine; the placeholder account
  # settings make the app look for its saved cloud sign-in.
  HTTPS_PROXY=http://127.0.0.1:9 ARCMETER_SUPABASE_URL=https://arcmeter.invalid \
    ARCMETER_SUPABASE_ANON_KEY=test "$executable" >"$work/app.log" 2>&1 &
  app_pid=$!
}
query() { sqlite3 -cmd '.timeout 3000' "$database" "$1" 2>/dev/null || true; }
await() { # query, seconds; prints the first non-empty answer
  local answer=""
  for ((attempt = 0; attempt < $2 * 4; attempt++)); do
    answer="$(query "$1")"
    [[ -n "$answer" ]] && break
    sleep 0.25
  done
  printf '%s' "$answer"
}
# Any outcome past the credential read proves that the read worked; the network is blocked.
quota_outcome() {
  local status
  status="$(await "SELECT status FROM provider_quota_refresh_state WHERE provider = 'claude'" 20)"
  case "$status" in
    offline | expired_login) echo "credential read" ;;
    *) echo "${status:-no refresh recorded}" ;;
  esac
}
fresh_start() { # app; restarts it with no recorded refresh
  quit_app
  query "DELETE FROM provider_quota_refresh_state"
  launch "$1"
}

user="$(id -un)"
claude_code_writes "Claude Code-credentials" "$user" '{"claudeAiOauth":{"accessToken":"synthetic-1"}}'
# A cloud sign-in saved by some other build of ArcMeter.
security add-generic-password -a supabase-session -s com.arctechone.arcmeter -T "" \
  -w '{"access_token":"a","refresh_token":"r","expires_at":"2099-01-01T00:00:00Z","user_id":"u","email":"test@example.com"}'

first="${older:-$candidate}"
launch "$first"
expect "first launch creates the ledger" "ready" "$(await "SELECT 'ready' FROM app_settings LIMIT 1" 20)"
quit_app
query "INSERT INTO app_settings(key, value, updated_at) VALUES('claude_live_quota_enabled', 'true', '2026-01-01T00:00:00Z')
       ON CONFLICT(key) DO UPDATE SET value = 'true'"

if [[ -n "$older" ]]; then
  mark_log
  launch "$older"
  sleep 8
  shown="$(dialogs)"
  expect "the older app raises a Keychain dialog" "yes" "$([[ -n "$shown" ]] && echo yes || echo no)"
  quit_app
  # Close the abandoned dialog before measuring the new app.
  killall SecurityAgent 2>/dev/null || true
fi

mark_log
fresh_start "$candidate"
expect "${older:+after updating, }launch reads the Claude Code sign-in" "credential read" "$(quota_outcome)"
fresh_start "$candidate"
expect "after a restart" "credential read" "$(quota_outcome)"
claude_code_writes "Claude Code-credentials" "$user" '{"claudeAiOauth":{"accessToken":"synthetic-2"}}'
fresh_start "$candidate"
expect "after Claude Code rotated its token" "credential read" "$(quota_outcome)"
# The dashboard also checks the saved cloud sign-in on load, which this build may not read.
sleep 3
expect "the app is still running" "yes" "$(kill -0 "$app_pid" 2>/dev/null && echo yes || echo no)"
expect "no macOS dialog was requested" "" "$(dialogs)"
expect "the saved cloud sign-in was left alone" "present" \
  "$(security find-generic-password -s com.arctechone.arcmeter -a supabase-session >/dev/null 2>&1 && echo present)"
if ((failures > 0)); then tail -20 "$work/app.log" >&2; fi
finish
