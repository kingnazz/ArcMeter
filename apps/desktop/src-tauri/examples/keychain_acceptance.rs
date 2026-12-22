//! Drives ArcMeter's own keychain code from `scripts/test-macos-keychain.sh`, which signs
//! two builds of this program to stand in for an app update. Not part of the app.

#[cfg(target_os = "macos")]
#[allow(dead_code, unused_imports)]
#[path = "../src/keychain.rs"]
mod keychain;

#[cfg(target_os = "macos")]
fn main() {
    use keychain::{Interaction, KeychainError};

    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let arguments = arguments.iter().map(String::as_str).collect::<Vec<_>>();
    let result = match arguments.as_slice() {
        // The build marker also gives each build its own code hash.
        ["build"] => {
            println!(
                "{}",
                option_env!("ARCMETER_ACCEPTANCE_BUILD").unwrap_or("dev")
            );
            return;
        }
        ["read", service, account] => keychain::read(service, account, Interaction::Never),
        ["read-shared", service, account] => {
            keychain::read_shared(service, account, Interaction::Never)
        }
        ["store", service, account, value] => {
            keychain::store(service, account, value.as_bytes()).map(|()| Vec::new().into())
        }
        ["delete", service, account] => {
            keychain::delete(service, account).map(|()| Vec::new().into())
        }
        _ => {
            eprintln!("usage: read|read-shared|store|delete <service> <account> [value]");
            std::process::exit(64);
        }
    };
    match result {
        Ok(secret) => println!("ok:{}", String::from_utf8_lossy(&secret)),
        Err(KeychainError::NotFound) => println!("not-found"),
        Err(KeychainError::ApprovalRequired) => println!("approval-required"),
        Err(error) => println!("{error}"),
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The keychain acceptance driver only runs on macOS.");
}
