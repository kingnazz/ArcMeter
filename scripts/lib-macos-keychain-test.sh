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

# The log's clock can differ from `date` by a fraction of a second, which once hid a dialog
# raised right after this call. The pause and the margin tolerate two seconds either way.
mark_log() { sleep 4; log_start="$(date -v-2S '+%Y-%m-%d %H:%M:%S')"; }

# Dialogs macOS showed since mark_log, as recorded by securityd. Each line names the program
# that caused the dialog and its process ID.
dialogs() {
  log show --start "$log_start" --style compact --predicate \
    'process == "securityd" AND eventMessage CONTAINS "displaying keychain prompt"' \
    2>/dev/null | grep -F 'displaying keychain prompt' || true
}

# Reads an item that not even /usr/bin/security may use, then abandons the dialog.
raise_dialog() {
  local item="ArcMeter Test Control"
  if ! security find-generic-password -a control -s "$item" >/dev/null 2>&1; then
    security add-generic-password -a control -s "$item" -w control -T /usr/bin/security
    security set-generic-password-partition-list -a control -s "$item" -S "teamid:Q6L2SF6YDW" \
      -k "$test_password" "$test_keychain" >/dev/null
  fi
  perl -e 'alarm 3; exec @ARGV' security find-generic-password -a control -s "$item" -w \
    >/dev/null 2>&1 &
  control_pid=$!
  wait "$control_pid" 2>/dev/null || true
}

# Checks that nothing since mark_log raised a dialog. To prove that the log would show one,
# raises a dialog on purpose, waits for that very one, and accepts no other.
expect_no_dialogs() { # description
  local control shown=""
  raise_dialog
  control="/usr/bin/security($control_pid)"
  for ((attempt = 0; attempt < 10; attempt++)); do
    shown="$(dialogs)"
    [[ "$shown" == *"$control"* ]] && break
    sleep 1
  done
  expect "control: a deliberate dialog is detected" "yes" \
    "$([[ "$shown" == *"$control"* ]] && echo yes || echo no)"
  expect "$1" "" "$(grep -vF "$control" <<<"$shown" || true)"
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
