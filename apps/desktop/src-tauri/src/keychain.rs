//! Prompt-safe access to the macOS login keychain.
//!
//! A keychain item is guarded by two lists that must both admit the caller: the visible
//! "Always allow" application list and a hidden partition list. macOS derives an app's
//! partition from its code signature (`teamid:<team>` for Developer ID, `cdhash:<build>`
//! for ad-hoc or self-signed code) and resets the partition list to the *writer's*
//! partition whenever an item's data is rewritten. Two consequences shape this module:
//!
//! - Claude Code rewrites its item through `/usr/bin/security` on every token rotation, so
//!   any "Always Allow" given to ArcMeter disappears within hours, however ArcMeter is
//!   signed. ArcMeter therefore reads that item through the same Apple tool, which the item
//!   already trusts, and only after confirming from its access lists that no dialog follows.
//! - ArcMeter's own item stays readable across updates only with a stable Team ID.
//!
//! Background work must pass [`Interaction::Never`]; macOS then returns an error where it
//! would otherwise show a dialog.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

#[cfg(target_os = "macos")]
pub use macos::{delete, read, read_shared, store, unlock};

/// Whether a keychain call may show a macOS dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interaction {
    /// Background work: fail instead of prompting.
    Never,
    /// A direct response to something the user just clicked.
    Allowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainError {
    NotFound,
    /// macOS needs the user's approval (or the keychain unlocked), or the user declined.
    ApprovalRequired,
    Other(i32),
}

impl std::fmt::Display for KeychainError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(formatter, "keychain item not found"),
            Self::ApprovalRequired => write!(formatter, "keychain access needs approval"),
            Self::Other(code) => write!(formatter, "keychain error {code}"),
        }
    }
}

const SECURITY_TOOL: &str = "/usr/bin/security";
/// The partition securityd assigns to `/usr/bin/security`.
const SECURITY_TOOL_PARTITION: &str = "apple-tool:";

/// One entry of a keychain item's access list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AclEntry {
    authorizations: Vec<String>,
    /// `None` means any application.
    trusted_apps: Option<Vec<String>>,
    /// For the partition entry, a hex-encoded property list; otherwise a label.
    description: String,
    requires_passphrase: bool,
}

/// Whether `/usr/bin/security` can read an item without a dialog. Anything unrecognized
/// answers `false`, so an unexpected format can never cause a prompt.
fn admits_security_tool(entries: &[AclEntry]) -> bool {
    let grants =
        |entry: &AclEntry, name: &str| entry.authorizations.iter().any(|item| item == name);
    let trusted = entries.iter().any(|entry| {
        grants(entry, "ACLAuthorizationDecrypt")
            && !entry.requires_passphrase
            && entry
                .trusted_apps
                .as_ref()
                .is_none_or(|apps| apps.iter().any(|app| app == SECURITY_TOOL))
    });
    let partition_admits = entries
        .iter()
        .filter(|entry| grants(entry, "ACLAuthorizationPartitionID"))
        .all(|entry| {
            hex::decode(entry.description.trim())
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .is_some_and(|plist| {
                    plist.contains(&format!("<string>{SECURITY_TOOL_PARTITION}</string>"))
                })
        });
    trusted && partition_admits
}

/// `security -w` prints a printable secret as text plus a newline, and any other as hex.
fn decode_tool_output(mut output: Vec<u8>) -> Vec<u8> {
    if output.last() == Some(&b'\n') {
        output.pop();
    }
    if !output.is_empty()
        && let Ok(decoded) = hex::decode(&output)
    {
        zeroize::Zeroize::zeroize(&mut output);
        return decoded;
    }
    output
}

/// Runs a command to completion and returns its standard output, or `None` when it fails or
/// outlives `limit`. The limit closes any dialog that slips through between check and read.
#[cfg(unix)]
fn run_with_deadline(
    command: &mut std::process::Command,
    limit: std::time::Duration,
) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Instant;

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).ok().map(|_| output)
    });
    let deadline = Instant::now() + limit;
    let succeeded = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let output = reader.join().ok().flatten()?;
    if succeeded {
        Some(output)
    } else {
        drop(zeroize::Zeroizing::new(output));
        None
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{
        AclEntry, Interaction, KeychainError, SECURITY_TOOL, admits_security_tool,
        decode_tool_output, run_with_deadline,
    };
    use core_foundation::array::{CFArray, CFArrayRef};
    use core_foundation::base::{CFType, CFTypeRef, TCFType};
    use core_foundation::data::{CFData, CFDataRef};
    use core_foundation::string::{CFString, CFStringRef};
    use security_framework::os::macos::keychain::SecKeychain;
    use security_framework::os::macos::keychain_item::SecKeychainItem;
    use security_framework::os::macos::passwords::find_generic_password;
    use security_framework_sys::base::{SecKeychainItemRef, SecKeychainRef};
    use security_framework_sys::keychain::SecKeychainFindGenericPassword;
    use security_framework_sys::keychain_item::SecKeychainItemDelete;
    use std::process::Command;
    use std::ptr;
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;
    use zeroize::Zeroizing;

    type Result<T> = std::result::Result<T, KeychainError>;

    const TOOL_TIME_LIMIT: Duration = Duration::from_secs(5);
    const UNLOCKED: u32 = 1; // kSecUnlockStateStatus
    const REQUIRE_PASSPHRASE: u16 = 1; // kSecKeychainPromptRequirePassphase

    // Legacy access-list calls without bindings in security-framework-sys. They only read
    // metadata and, with interaction disabled, never prompt.
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainGetStatus(keychain: SecKeychainRef, status: *mut u32) -> i32;
        fn SecKeychainItemCopyAccess(item: SecKeychainItemRef, access: *mut CFTypeRef) -> i32;
        fn SecAccessCopyACLList(access: CFTypeRef, entries: *mut CFArrayRef) -> i32;
        fn SecACLCopyAuthorizations(acl: CFTypeRef) -> CFArrayRef;
        fn SecACLCopyContents(
            acl: CFTypeRef,
            applications: *mut CFArrayRef,
            description: *mut CFStringRef,
            prompt_selector: *mut u16,
        ) -> i32;
        fn SecTrustedApplicationCopyData(application: CFTypeRef, data: *mut CFDataRef) -> i32;
    }

    fn check(status: i32) -> Result<()> {
        match status {
            0 => Ok(()),
            -25300 => Err(KeychainError::NotFound),
            // errSecAuthFailed, errSecInteractionNotAllowed, errSecInteractionRequired and
            // errSecUserCanceled: macOS reports the first where a dialog was suppressed.
            -25293 | -25308 | -25315 | -128 => Err(KeychainError::ApprovalRequired),
            code => Err(KeychainError::Other(code)),
        }
    }

    fn failed(error: security_framework::base::Error) -> KeychainError {
        check(error.code()).err().unwrap_or(KeychainError::Other(0))
    }

    /// Runs keychain calls with dialogs suppressed or permitted. The macOS switch is
    /// process-wide, so every keychain call in ArcMeter goes through this gate.
    fn with_interaction<T>(
        interaction: Interaction,
        action: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        static GATE: Mutex<()> = Mutex::new(());
        let _gate = GATE.lock().unwrap_or_else(PoisonError::into_inner);
        let _quiet = match interaction {
            Interaction::Never => Some(SecKeychain::disable_user_interaction().map_err(failed)?),
            Interaction::Allowed => None,
        };
        action()
    }

    fn is_unlocked() -> bool {
        let mut status = 0;
        // SAFETY: null selects the default keychain; `status` outlives the call.
        unsafe { SecKeychainGetStatus(ptr::null_mut(), &mut status) == 0 && status & UNLOCKED != 0 }
    }

    /// Finds an item without decrypting it, which needs no authorization.
    fn find_item(service: &str, account: &str) -> Result<SecKeychainItem> {
        let mut item = ptr::null_mut();
        // SAFETY: lengths match their buffers, null data pointers request no secret, and a
        // successful call returns one retained item reference.
        unsafe {
            check(SecKeychainFindGenericPassword(
                ptr::null(),
                service.len() as u32,
                service.as_ptr().cast(),
                account.len() as u32,
                account.as_ptr().cast(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut item,
            ))?;
            Ok(SecKeychainItem::wrap_under_create_rule(item))
        }
    }

    fn read_item(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
        find_generic_password(None, service, account)
            .map(|(secret, _)| Zeroizing::new(secret.to_vec()))
            .map_err(failed)
    }

    /// Reads an item as ArcMeter itself.
    pub fn read(
        service: &str,
        account: &str,
        interaction: Interaction,
    ) -> Result<Zeroizing<Vec<u8>>> {
        with_interaction(interaction, || read_item(service, account))
    }

    /// Reads an item that another program maintains through `/usr/bin/security`.
    ///
    /// Tries the paths that cannot prompt first; only then, and only for an explicit user
    /// action, lets macOS ask.
    pub fn read_shared(
        service: &str,
        account: &str,
        interaction: Interaction,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let quiet = with_interaction(Interaction::Never, || {
            let item = find_item(service, account)?;
            if is_unlocked()
                && access_entries(&item).is_ok_and(|entries| admits_security_tool(&entries))
                && let Some(secret) = read_with_security_tool(service, account)
            {
                return Ok(secret);
            }
            read_item(service, account)
        });
        match quiet {
            Err(KeychainError::ApprovalRequired) if interaction == Interaction::Allowed => {
                read(service, account, Interaction::Allowed)
            }
            result => result,
        }
    }

    /// Asks the user to unlock the login keychain if it is locked. User actions only.
    pub fn unlock() -> Result<()> {
        if is_unlocked() {
            return Ok(());
        }
        with_interaction(Interaction::Allowed, || {
            SecKeychain::default()
                .and_then(|mut keychain| keychain.unlock(None))
                .map_err(failed)
        })
    }

    /// Stores a secret that this build of ArcMeter can read back without asking. Never prompts.
    ///
    /// Rewriting an item owned by a differently signed build would leave it readable by
    /// neither, so such an item is replaced and gets fresh access lists.
    pub fn store(service: &str, account: &str, secret: &[u8]) -> Result<()> {
        if !is_unlocked() {
            return Err(KeychainError::ApprovalRequired);
        }
        with_interaction(Interaction::Never, || {
            match find_generic_password(None, service, account).map_err(failed) {
                Ok((_, mut item)) => return item.set_password(secret).map_err(failed),
                Err(KeychainError::NotFound) => {}
                Err(KeychainError::ApprovalRequired) => delete_item(service, account)?,
                Err(error) => return Err(error),
            }
            SecKeychain::default()
                .and_then(|keychain| keychain.add_generic_password(service, account, secret))
                .map_err(failed)
        })
    }

    fn delete_item(service: &str, account: &str) -> Result<()> {
        let item = find_item(service, account)?;
        // SAFETY: `item` is a valid retained reference for the duration of the call.
        check(unsafe { SecKeychainItemDelete(item.as_concrete_TypeRef()) })
    }

    pub fn delete(service: &str, account: &str) -> Result<()> {
        with_interaction(Interaction::Never, || delete_item(service, account))
    }

    fn read_with_security_tool(service: &str, account: &str) -> Option<Zeroizing<Vec<u8>>> {
        run_with_deadline(
            Command::new(SECURITY_TOOL).args([
                "find-generic-password",
                "-a",
                account,
                "-s",
                service,
                "-w",
            ]),
            TOOL_TIME_LIMIT,
        )
        .map(|output| Zeroizing::new(decode_tool_output(output)))
    }

    fn access_entries(item: &SecKeychainItem) -> Result<Vec<AclEntry>> {
        let mut access = ptr::null();
        let mut list = ptr::null();
        // SAFETY: each successful call returns one retained object, released by its wrapper.
        let acls: CFArray<CFType> = unsafe {
            check(SecKeychainItemCopyAccess(
                item.as_concrete_TypeRef(),
                &mut access,
            ))?;
            let access = CFType::wrap_under_create_rule(access);
            check(SecAccessCopyACLList(access.as_CFTypeRef(), &mut list))?;
            CFArray::wrap_under_create_rule(list)
        };
        acls.iter().map(|acl| access_entry(&acl)).collect()
    }

    fn access_entry(acl: &CFType) -> Result<AclEntry> {
        let mut applications = ptr::null();
        let mut description = ptr::null();
        let mut selector = 0;
        // SAFETY: `acl` stays alive throughout; "Copy" results are owned here and null
        // results are never wrapped.
        unsafe {
            check(SecACLCopyContents(
                acl.as_CFTypeRef(),
                &mut applications,
                &mut description,
                &mut selector,
            ))?;
            let applications = (!applications.is_null())
                .then(|| CFArray::<CFType>::wrap_under_create_rule(applications));
            let description = (!description.is_null())
                .then(|| CFString::wrap_under_create_rule(description).to_string());
            let authorizations = SecACLCopyAuthorizations(acl.as_CFTypeRef());
            let authorizations = (!authorizations.is_null())
                .then(|| CFArray::<CFString>::wrap_under_create_rule(authorizations));
            Ok(AclEntry {
                authorizations: authorizations
                    .map(|names| names.iter().map(|name| name.to_string()).collect())
                    .unwrap_or_default(),
                trusted_apps: applications.map(|apps| {
                    apps.iter()
                        .filter_map(|app| application_path(&app))
                        .collect()
                }),
                description: description.unwrap_or_default(),
                requires_passphrase: selector & REQUIRE_PASSPHRASE != 0,
            })
        }
    }

    fn application_path(application: &CFType) -> Option<String> {
        let mut data = ptr::null();
        // SAFETY: a successful call returns one retained data object.
        let data = unsafe {
            check(SecTrustedApplicationCopyData(
                application.as_CFTypeRef(),
                &mut data,
            ))
            .ok()?;
            (!data.is_null()).then(|| CFData::wrap_under_create_rule(data))?
        };
        let path = String::from_utf8(data.bytes().to_vec()).ok()?;
        Some(path.trim_end_matches('\0').to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(authorizations: &[&str], apps: Option<&[&str]>, description: &str) -> AclEntry {
        AclEntry {
            authorizations: authorizations
                .iter()
                .map(|item| (*item).to_owned())
                .collect(),
            trusted_apps: apps.map(|apps| apps.iter().map(|item| (*item).to_owned()).collect()),
            description: description.to_owned(),
            requires_passphrase: false,
        }
    }

    fn partitions(values: &[&str]) -> AclEntry {
        let items = values
            .iter()
            .map(|value| format!("\t\t<string>{value}</string>\n"))
            .collect::<String>();
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\t<key>Partitions</key>\n\t<array>\n{items}\t</array>\n</dict>\n</plist>\n"
        );
        entry(&["ACLAuthorizationPartitionID"], None, &hex::encode(plist))
    }

    const DECRYPT: &[&str] = &["ACLAuthorizationDecrypt", "ACLAuthorizationSign"];

    #[test]
    fn item_written_by_claude_code_is_readable_through_the_security_tool() {
        // Access lists observed on macOS 15.8 and 26.7 after `security add-generic-password -U`.
        assert!(admits_security_tool(&[
            entry(
                &["ACLAuthorizationEncrypt"],
                None,
                "Claude Code-credentials"
            ),
            entry(DECRYPT, Some(&[SECURITY_TOOL]), "Claude Code-credentials"),
            partitions(&["apple-tool:"]),
            entry(
                &["ACLAuthorizationChangeACL"],
                Some(&[]),
                "Claude Code-credentials"
            ),
        ]));
        // Items from before partition lists existed have no partition entry.
        assert!(admits_security_tool(&[entry(DECRYPT, None, "legacy")]));
    }

    #[test]
    fn security_tool_is_not_used_when_macos_would_prompt() {
        let trusted = entry(DECRYPT, Some(&[SECURITY_TOOL]), "item");
        let mut passphrase = trusted.clone();
        passphrase.requires_passphrase = true;
        for entries in [
            vec![],
            vec![trusted.clone(), partitions(&["teamid:Q6L2SF6YDW"])],
            vec![trusted.clone(), partitions(&["cdhash:00", "apple:"])],
            vec![
                entry(DECRYPT, Some(&["/Applications/Other.app"]), "item"),
                partitions(&["apple-tool:"]),
            ],
            vec![
                entry(&["ACLAuthorizationEncrypt"], None, "item"),
                partitions(&["apple-tool:"]),
            ],
            vec![passphrase, partitions(&["apple-tool:"])],
            vec![
                trusted,
                entry(&["ACLAuthorizationPartitionID"], None, "unexpected format"),
            ],
        ] {
            assert!(!admits_security_tool(&entries), "{entries:?}");
        }
    }

    #[test]
    fn tool_output_is_decoded_as_text_or_hex() {
        assert_eq!(decode_tool_output(b"{\"a\":1}\n".to_vec()), b"{\"a\":1}");
        assert_eq!(
            decode_tool_output(b"7b22c3a9227d\n".to_vec()),
            "{\"é\"}".as_bytes()
        );
        assert!(decode_tool_output(b"\n".to_vec()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn tool_reads_are_bounded_and_failures_yield_nothing() {
        use std::process::Command;
        use std::time::{Duration, Instant};
        let run = |script: &str, limit| {
            run_with_deadline(Command::new("/bin/sh").args(["-c", script]), limit)
        };
        let ample = Duration::from_secs(5);
        assert_eq!(
            run("printf secret", ample).as_deref(),
            Some(b"secret".as_slice())
        );
        assert_eq!(run("printf partial; exit 44", ample), None);
        // Larger than a pipe buffer: the child must not block on an unread pipe.
        assert_eq!(
            run("head -c 300000 /dev/zero", ample).map(|output| output.len()),
            Some(300_000)
        );
        let started = Instant::now();
        assert_eq!(run("exec sleep 30", Duration::from_millis(100)), None);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
