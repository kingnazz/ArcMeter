# Installing ArcMeter on a Mac after Windows V1 review

ArcMeter uses the same source tree and Supabase project on both platforms. There is no Mac fork.

## Prerequisites

Install Xcode Command Line Tools, Node.js 22 or newer, pnpm 11, and Rust stable. Confirm the active shell is using the expected toolchain before installing dependencies:

```sh
node --version
pnpm --version
rustc --version
```

If more than one Node installation is present, put the Node 22 `bin` directory first on `PATH` for every install, check, development, and build command. Do not replace unrelated system symlinks merely to build ArcMeter.

## Configure the client-safe Supabase values

Use the same Supabase project URL and active `sb_publishable_...` key used for the reviewed Windows build. Never use a service-role or secret key. Keep both native and renderer names aligned in the same shell:

```sh
export ARCMETER_SUPABASE_URL="https://your-project.supabase.co"
export ARCMETER_SUPABASE_ANON_KEY="<active-client-safe-publishable-key>"
export VITE_SUPABASE_URL="$ARCMETER_SUPABASE_URL"
export VITE_SUPABASE_ANON_KEY="$ARCMETER_SUPABASE_ANON_KEY"
```

These values are compiled into an installed build, so export them before both `tauri dev` and `tauri build`. Do not commit `.env`, `.env.local`, credentials, or build logs containing credentials.

## Install and validate

Check out the reviewed ArcMeter branch/commit, then run:

```sh
pnpm install --frozen-lockfile
pnpm check
cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml
pnpm tauri dev
```

In **Settings → AI sources**, run **Scan now** and inspect every collector. The standard macOS roots are:

- Codex: `~/.codex/sessions` and `~/.codex/archived_sessions`
- Claude Code CLI: `~/.claude/projects` (does not include Claude Desktop)
- Grok Build: `~/.grok/sessions/*/*/updates.jsonl` (or `$GROK_HOME/sessions/*/*/updates.jsonl`)
- Gemini CLI: `~/.gemini`

`Not detected` means the standard root or supported JSON/JSONL telemetry is absent. A warning means a source exists but at least one record did not match the V1 parser. A permission error is distinct and should name the affected collector without exposing a full source path. ArcMeter only needs read access to these local telemetry directories; do not grant broader macOS permissions unless the collector reports an actual denial.

## Validate optional activity tracking

Claude Desktop and the consumer Grok web app do not expose authoritative local token counts. ArcMeter records their opt-in activity separately and never adds it to measured-token or API-equivalent-value totals.

1. In **Settings → Activity tracking**, enable **Claude Desktop active minutes**.
2. Bring Claude Desktop to the foreground for at least one minute, return to ArcMeter, and confirm an `activity only` row appears with `1 min` and zero tokens. ArcMeter reads the frontmost app bundle identifier, not window titles or conversation content.
3. To track grok.com, enable **Grok web active minutes** and load `extensions/arcmeter-browser-activity` as an unpacked extension in a Chrome-compatible browser.
4. Paste ArcMeter's pairing token into the extension Options page and choose **Save and test**.
5. Keep a grok.com tab focused for a minute, then confirm a `Grok web` activity-only row appears. The extension checks the domain locally and does not send the URL, title, prompt, response, or token count.

## Build and verify local artifacts

Create a local test build with:

```sh
pnpm tauri build --target aarch64-apple-darwin --bundles dmg
pnpm tauri build --target x86_64-apple-darwin --bundles dmg
```

The default outputs are:

- `apps/desktop/src-tauri/target/<target>/release/bundle/macos/ArcMeter.app`
- `apps/desktop/src-tauri/target/<target>/release/bundle/dmg/ArcMeter_<version>_<arch>.dmg`

A local build uses the complete ad-hoc signature from `tauri.conf.json` (`signingIdentity: "-"`). Ad-hoc signing seals the app resources but does not establish a trusted publisher identity, so a normally configured Mac requires Gatekeeper approval on first launch. Its designated requirement is the build's own code hash, so every rebuild is a different app to the Keychain and needs approval again before it can read a cloud sign-in saved by an earlier build.

To sign a local build with your Developer ID instead, install the certificate in your login keychain and export its full name before building:

```sh
export APPLE_SIGNING_IDENTITY="Developer ID Application: Your Name (TEAMID1234)"
pnpm tauri build --target aarch64-apple-darwin --bundles dmg
```

Released installers are always Developer ID signed and notarized; see [Developer ID signing and notarization](#developer-id-signing-and-notarization).

Verify the SHA-256 supplied by the builder before opening a trusted artifact, then verify the app inside the final DMG. Choose the expected architecture for the artifact being checked:

```sh
shasum -a 256 apps/desktop/src-tauri/target/aarch64-apple-darwin/release/bundle/dmg/*.dmg
shasum -a 256 apps/desktop/src-tauri/target/x86_64-apple-darwin/release/bundle/dmg/*.dmg
scripts/verify-macos-dmg.sh path/to/ArcMeter_<version>_aarch64.dmg arm64
scripts/verify-macos-dmg.sh path/to/ArcMeter_<version>_x64.dmg x86_64
```

For a released installer, add the signing mode and the expected Apple team ID:

```sh
scripts/verify-macos-dmg.sh path/to/ArcMeter_<version>_aarch64.dmg arm64 developer-id TEAMID1234
```

The verifier runs `hdiutil verify`, mounts the DMG read-only, requires `codesign --verify --deep --strict --verbose=4` to pass on its `ArcMeter.app`, checks the enclosed executable with `file` and `lipo`, and prints the DMG SHA-256. A linker-generated signature on only the executable is insufficient. In the default `adhoc` mode it requires an ad-hoc signature. In `developer-id` mode it requires a `Developer ID Application` authority with the expected team ID, the hardened runtime, a designated requirement that is not pinned to one build's code hash, no entitlements (ArcMeter needs none), a stapled notarization ticket, and a Gatekeeper assessment of `Notarized Developer ID`.

Tauri updater signing is independent of Apple bundle signing. `TAURI_SIGNING_PRIVATE_KEY` signs updater metadata and must not be presented as an Apple signing identity.

## Developer ID signing and notarization

The **Release ArcMeter** workflow refuses to build macOS installers unless these repository secrets are set in `kingnazz/ArcMeter`:

- `APPLE_CERTIFICATE`: the base64-encoded `.p12` export of a **Developer ID Application** certificate and its private key (`base64 -i DeveloperID.p12 | pbcopy`)
- `APPLE_CERTIFICATE_PASSWORD`: the password chosen when exporting that `.p12`
- `APPLE_SIGNING_IDENTITY`: the certificate's full name, `Developer ID Application: Your Name (TEAMID1234)`
- `APPLE_API_ISSUER`: the App Store Connect API issuer ID
- `APPLE_API_KEY`: the App Store Connect API key ID
- `APPLE_API_PRIVATE_KEY`: the full contents of that key's `AuthKey_<key id>.p8` file

To create them:

1. With an Apple Developer Program membership, open **Certificates, Identifiers & Profiles → Certificates**, add a **Developer ID Application** certificate from a certificate signing request made in Keychain Access, download it, and open it so it lands in your login keychain next to its private key.
2. In Keychain Access, select the certificate together with its private key and export them as a password-protected `.p12`.
3. In **App Store Connect → Users and Access → Integrations → App Store Connect API**, create a team key with the **Developer** role. Note the issuer ID and key ID and download the `.p8`; Apple only offers that download once.
4. Add the six values as repository secrets, then delete the local `.p12` and `.p8` copies or move them into the organization's credential vault.

The workflow writes the `.p8` to the runner's temporary directory for notarization only, and the Tauri bundler imports the certificate into a temporary keychain that is discarded with the runner. Tauri notarizes and staples `ArcMeter.app`, not the DMG around it; Gatekeeper checks the app.

## Keychain access

ArcMeter uses two Keychain items, and macOS protects them differently.

| Item | Written by | How ArcMeter reads it |
| --- | --- | --- |
| `com.arctechone.arcmeter` (cloud sign-in) | ArcMeter | Directly |
| `Claude Code-credentials` (only with Claude live limits on) | Claude Code | Through `/usr/bin/security`, like Claude Code itself |

An item admits a caller only when two lists agree: the visible **Always allow access by these applications** list, and a hidden partition list that Keychain Access does not show. macOS derives an app's partition from its code signature: the team ID for a Developer ID build, or the code hash of that one build for an ad-hoc or self-signed one. Whenever an item's data is rewritten, macOS resets its partition list to the writer's.

- **Claude Code's item.** Claude Code rewrites it through `/usr/bin/security` on every token rotation, so an "Always Allow" given to any other app stops working within hours, even though the app still appears in the visible list. Signing ArcMeter differently does not change that. ArcMeter reads the item through the same Apple tool, which the item always trusts, and checks the access lists first so that the tool itself cannot prompt.
- **ArcMeter's own item.** A Developer ID build keeps access across restarts and updates. An ad-hoc build loses it with every rebuild.

Startup, timed and resume work never shows a Keychain dialog. If macOS will not admit ArcMeter, the app says so and waits for you: **Allow access** or a new sign-in under **Settings → Sync & account** for cloud sync, and **Refresh now** for Claude limits.

### Moving from an ad-hoc build

The first Developer ID signed ArcMeter cannot read a cloud sign-in that an ad-hoc build saved. Cloud sync pauses, and ArcMeter shows a **Cloud sync is paused** notice. Choose **Allow access** and approve the macOS dialog, or sign in again. ArcMeter then saves the sign-in under its own identity, and later Developer ID releases keep reading it. Claude limits need no approval.

### Testing Keychain behaviour

`scripts/test-macos-keychain.sh` and `scripts/test-macos-app-keychain.sh` check these rules on real macOS, including that no dialog was requested. CI runs both with ad-hoc builds. The release workflow repeats them with Developer ID builds and with an update from the published v0.5.1. They replace the default keychain while they run, so they refuse to start outside a disposable machine with `CI=true`.

## First launch of a trusted build

A released, notarized DMG opens normally: drag ArcMeter to **Applications** and launch it. The steps below apply only to ad-hoc local builds.

After comparing the DMG SHA-256 with the value supplied by the builder, drag ArcMeter to **Applications**. Because an ad-hoc build has no Developer ID signature or Apple notarization, open it using one of Apple's per-app approval paths:

1. In Finder, Control-click or right-click **ArcMeter.app**, choose **Open**, then confirm **Open**.
2. If macOS blocks the first attempt, open **System Settings → Privacy & Security**, find the ArcMeter notice, choose **Open Anyway**, and confirm.

Do not disable Gatekeeper system-wide. If both approval paths are unavailable, and only after independently verifying that this exact artifact is trusted, remove quarantine from ArcMeter alone as a fallback:

```sh
xattr -dr com.apple.quarantine /Applications/ArcMeter.app
```

Removing quarantine is only a local launch workaround; it neither repairs nor replaces the build-time resource seal.

## Validate the Windows-to-Mac sync

1. In **Settings → Account**, sign in with the exact ArcMeter Auth account used on Windows.
2. Use **Sync now** once. Confirm Windows and Mac appear as distinct device identities with distinct friendly names.
3. Record the combined usage-event count and measured-token total.
4. Quiesce supported CLI writers before the idempotency pass. The Settings **Sync now** action performs a local scan before cloud sync, so an active CLI can legitimately add events between snapshots. The tray **Sync Now** action invokes cloud sync directly and is preferable when validating a live CLI session.
5. Use **Sync now** a second time. Confirm it uploads and downloads zero usage events, that the row count still equals the distinct event-ID and natural-key counts, and that the combined event count and token total are unchanged.

For activity-only rows, also confirm the active-minute count remains unchanged after the second sync.
