//! Optional biometric unlock for wallets.
//!
//! The OS must enforce user presence when releasing a credential.
//! No generic credential fallback is allowed.
//!
//! Passphrases never cross the module boundary as a plain `String` — they
//! travel as [`Passphrase`] (a `SecretBox<String>` from `shush-rs`) so the
//! existing zeroize discipline is preserved.

mod error;
pub use error::BiometricError;

#[cfg(target_os = "macos")]
mod keychain;
#[cfg(target_os = "macos")]
mod prompter;
#[cfg(not(target_os = "macos"))]
mod unsupported;

#[cfg(target_os = "macos")]
use keychain as storage;
#[cfg(target_os = "macos")]
use prompter as auth;
use shush_rs::{ExposeSecret, SecretBox};
#[cfg(not(target_os = "macos"))]
use unsupported as auth;
#[cfg(not(target_os = "macos"))]
use unsupported as storage;

/// Wallet passphrase as held by callers of this module.
pub type Passphrase = SecretBox<String>;

/// Distinguish absent hardware from a build that cannot use the protected store.
pub fn is_supported() -> Result<bool, BiometricError> {
    if !auth::is_supported() {
        return Ok(false);
    }
    #[cfg(target_os = "macos")]
    storage::require_access()?;
    Ok(true)
}

/// True when the user has enrolled `wallet_name` for biometric unlock.
pub fn is_enabled(wallet_name: &str) -> Result<bool, BiometricError> {
    // Enrollment can survive removal of biometric hardware.
    storage::has(wallet_name)
}

/// Persist `passphrase` so future calls to [`prompt_unlock`] can recover it
/// after biometric authentication. Overwrites any prior entry.
pub fn enable(wallet_name: &str, passphrase: &Passphrase) -> Result<(), BiometricError> {
    if !is_supported()? {
        return Err(BiometricError::NotSupported);
    }
    storage::store(wallet_name, passphrase.expose_secret().as_bytes())
}

/// Remove the stored passphrase for `wallet_name`. No-op if it doesn't exist.
pub fn disable(wallet_name: &str) -> Result<(), BiometricError> {
    storage::delete(wallet_name)
}

/// The Keychain read itself must perform authentication.
pub async fn prompt_unlock(wallet_name: &str) -> Result<Passphrase, BiometricError> {
    if !is_supported()? {
        return Err(BiometricError::NotSupported);
    }
    let wallet = wallet_name.to_string();
    tokio::task::spawn_blocking(move || -> Result<Passphrase, BiometricError> {
        let bytes = storage::read(&wallet)?;
        String::from_utf8(bytes)
            .map(|s| SecretBox::new(Box::new(s)))
            .map_err(|e| {
                zeroize::Zeroize::zeroize(&mut e.into_bytes());
                BiometricError::CorruptedSecret
            })
    })
    .await
    .map_err(|e| BiometricError::Backend(e.to_string()))?
}
