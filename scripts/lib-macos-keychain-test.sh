# Shared by the macOS keychain tests. Uses synthetic secrets in a disposable keychain.
# shellcheck shell=bash

if [[ "$(uname)" != Darwin ]]; then echo "macOS only" >&2; exit 64; fi
if [[ "${CI:-}" != true ]]; then
  echo "This test replaces the default keychain while it runs. Use a disposable machine and set CI=true." >&2
  exit 64
fi

test_password=arcmeter-test
# Partition lists are enforced only for keychains stored in this directory.
test_keychain="$HOME/Library/Keychains/arcmeter-test-$$.keychain-db"
original_default="$(security default-keychain -d user | sed -E 's/^ *"(.*)"$/\1/')"
work="$(mktemp -d "${TMPDIR:-/tmp}/arcmeter-keychain.XXXXXX")"
failures=0

restore_keychains() {
  security default-keychain -d user -s "$original_default" || true
  security list-keychains -d user -s "$original_default" || true
  security delete-keychain "$test_keychain" 2>/dev/null || true
  rm -rf "$work"
}

create_test_keychain() {
  security create-keychain -p "$test_password" "$test_keychain"
  security set-keychain-settings "$test_keychain"
  security unlock-keychain -p "$test_password" "$test_keychain"
  security list-keychains -d user -s "$test_keychain" "$original_default"
  security default-keychain -d user -s "$test_keychain"
}

# Exactly how Claude Code saves its sign-in, on first login and on every token rotation.
claude_code_writes() { # service, account, secret
  printf 'add-generic-password -U -a "%s" -s "%s" -X "%s"\n' "$2" "$1" \
    "$(printf '%s' "$3" | xxd -p | tr -d '\n')" | security -i
}

mark_log() { sleep 1; log_start="$(date '+%Y-%m-%d %H:%M:%S')"; }

# Dialogs macOS decided to show since mark_log, as recorded by securityd itself.
dialogs() {
  sleep 1
  log show --start "$log_start" --style compact --predicate \
    'process == "securityd" AND (eventMessage CONTAINS "asking user" OR eventMessage CONTAINS "displaying keychain prompt")' \
    2>/dev/null | grep -E 'asking user|displaying keychain prompt' || true
}

expect() { # description, expected, actual
  if [[ "$3" == "$2" ]]; then
    echo "ok   $1"
  else
    echo "FAIL $1: expected '$2', got '$3'"
    failures=$((failures + 1))
  fi
}

finish() {
  if ((failures > 0)); then echo "$failures check(s) failed" >&2; exit 1; fi
  echo "All keychain checks passed"
}
