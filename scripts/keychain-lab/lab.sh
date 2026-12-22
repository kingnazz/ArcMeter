#!/bin/bash
# Investigation: what revokes an "Always Allow" grant? Synthetic values only.
set -u
cd "$(dirname "$0")"
W="$(mktemp -d)"; KC="$HOME/Library/Keychains/arclab.keychain-db"; PW=lab
CLAUDE="Lab Claude-credentials"; OWN="lab.arcmeter"; U="$USER"
h() { printf '\n===== %s\n' "$*"; }
t() { perl -e 'alarm shift; exec @ARGV' "$@"; }
sw_vers
security create-keychain -p $PW "$KC"; security set-keychain-settings "$KC"; security unlock-keychain -p $PW "$KC"
security list-keychains -d user -s "$KC" "$HOME/Library/Keychains/login.keychain-db"; security default-keychain -d user -s "$KC"
for b in A B; do
  mkdir -p "$W/$b"; clang -DBUILD_ID="\"$b\"" -framework Security -framework CoreFoundation -o "$W/$b/arcprobe" probe.c
  codesign -f -s - -o runtime -i com.arctechone.arcmeter.lab "$W/$b/arcprobe"
  codesign -d -r- "$W/$b/arcprobe" 2>&1 | grep designated
done
A="$W/A/arcprobe"; B="$W/B/arcprobe"
cdh() { codesign -dvvv "$1" 2>&1 | sed -n 's/^CDHash=//p'; }
claude_write() { printf 'add-generic-password -U -a "%s" -s "%s" -X "%s"\n' "$U" "$CLAUDE" "$(printf '%s' "$1" | xxd -p | tr -d '\n')" | security -i; }

h "1. Claude Code creates its item (security -i add-generic-password -U)"; claude_write '{"t":1}'; "$A" acl "$CLAUDE" "$U"
h "2. ArcMeter-like build A reads without a grant (expect refusal)"; "$A" read "$CLAUDE" "$U"
h "3. /usr/bin/security reads (expect success)"; t 10 security find-generic-password -a "$U" -s "$CLAUDE" -w
h "4. Simulate Always Allow for build A: trusted app + partition"
security delete-generic-password -a "$U" -s "$CLAUDE" >/dev/null
security add-generic-password -a "$U" -s "$CLAUDE" -w '{"t":1}' -T /usr/bin/security -T "$A"
security set-generic-password-partition-list -a "$U" -s "$CLAUDE" -S "apple-tool:,cdhash:$(cdh "$A")" -k $PW "$KC" >/dev/null; echo "partition set rc=$?"
"$A" acl "$CLAUDE" "$U"; "$A" read "$CLAUDE" "$U"; echo "restart:"; "$A" read "$CLAUDE" "$U"
h "5. Upgrade to build B (same identifier, ad-hoc) reads"; "$B" read "$CLAUDE" "$U"
h "6. Claude Code rotates token; build A (still granted app) reads again"; claude_write '{"t":2}'; "$A" acl "$CLAUDE" "$U"; "$A" read "$CLAUDE" "$U"
h "7. /usr/bin/security after rotation"; t 10 security find-generic-password -a "$U" -s "$CLAUDE" -w
h "8. Own item: A adds, restart read, B read/modify/delete/add"
"$A" add "$OWN" session v1; "$A" acl "$OWN" session; "$A" read "$OWN" session; "$A" modify "$OWN" session v2; "$A" read "$OWN" session
"$B" read "$OWN" session; "$B" modify "$OWN" session v3; echo "after B modify:"; "$B" acl "$OWN" session; "$B" read "$OWN" session; "$A" read "$OWN" session; "$B" delete "$OWN" session; "$B" add "$OWN" session v4; "$B" read "$OWN" session; "$B" acl "$OWN" session
h "9. Item without apple-tool: (Claude Desktop style teamid partition)"
security set-generic-password-partition-list -a "$U" -s "$CLAUDE" -S "teamid:Q6L2SF6YDW" -k $PW "$KC" >/dev/null; "$A" acl "$CLAUDE" "$U"
echo "security read with 8s limit:"; t 8 security find-generic-password -a "$U" -s "$CLAUDE" -w & sleep 5; screencapture -x "$W/prompt.png"; wait $!; echo "rc=$?"
cp "$W/prompt.png" "${LAB_OUT:-$W}/" 2>/dev/null
h "10. Self-signed certificate: stable requirement, but what partition?"
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=ArcMeter Lab" -keyout "$W/k.pem" -out "$W/c.pem" -addext "keyUsage=critical,digitalSignature" -addext "extendedKeyUsage=critical,codeSigning" 2>/dev/null
openssl pkcs12 -export -legacy -inkey "$W/k.pem" -in "$W/c.pem" -out "$W/i.p12" -passout pass:x 2>/dev/null || openssl pkcs12 -export -inkey "$W/k.pem" -in "$W/c.pem" -out "$W/i.p12" -passout pass:x
security import "$W/i.p12" -k "$KC" -P x -T /usr/bin/codesign; security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k $PW "$KC" >/dev/null
for b in A B; do t 20 codesign -f -s "ArcMeter Lab" -o runtime -i com.arctechone.arcmeter.lab "$W/$b/arcprobe"; codesign -d -r- "$W/$b/arcprobe" 2>&1 | grep designated; done
"$A" delete "$OWN" session; "$A" add "$OWN" session s1; "$A" acl "$OWN" session; echo "restart:"; "$A" read "$OWN" session; echo "upgrade:"; "$B" read "$OWN" session
h "securityd log"; log show --last 3m --style compact --predicate 'process == "securityd" AND category == "integrity"' 2>/dev/null | tail -40 | cut -c1-400
security default-keychain -d user -s "$HOME/Library/Keychains/login.keychain-db"; security delete-keychain "$KC"
