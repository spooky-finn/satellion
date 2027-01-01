//! Only the protected service may release a password. The old service is
//! queried for cleanup only. Never copy an old password into the new service.

use super::BiometricError;
use crate::persistence::WalletRepository;
use core_foundation::{
    base::TCFType, boolean::CFBoolean, dictionary::CFDictionary, string::CFString,
};
use core_foundation_sys::base::{CFRelease, CFTypeRef};
use security_framework::{
    access_control::{ProtectionMode, SecAccessControl},
    passwords::{
        PasswordOptions, delete_generic_password_options, generic_password,
        set_generic_password_options,
    },
};
use security_framework_sys::{
    access_control::kSecAccessControlUserPresence, base::errSecItemNotFound,
    item::kSecReturnAttributes, keychain_item::SecItemCopyMatching,
};

#[cfg(debug_assertions)]
const LEGACY: &str = "com.satelliondao.satellion.wallet-passphrase.debug";
#[cfg(debug_assertions)]
const PROTECTED: &str = "com.satelliondao.satellion.wallet-passphrase.v2.debug";
#[cfg(not(debug_assertions))]
const LEGACY: &str = "com.satelliondao.satellion.wallet-passphrase";
#[cfg(not(debug_assertions))]
const PROTECTED: &str = "com.satelliondao.satellion.wallet-passphrase.v2";

fn protected(wallet: &str) -> PasswordOptions {
    let canonical = WalletRepository::sanitize_filename(wallet);
    let mut opts =
        PasswordOptions::new_generic_password(PROTECTED, &format!("satellion_{canonical}"));
    opts.use_protected_keychain();
    opts.set_access_synchronized(Some(false));
    opts
}

fn legacy(name: &str) -> PasswordOptions {
    PasswordOptions::new_generic_password(LEGACY, &format!("satellion_{name}"))
}

pub fn store(wallet: &str, password: &[u8]) -> Result<(), BiometricError> {
    let acl = SecAccessControl::create_with_protection(
        Some(ProtectionMode::AccessibleWhenUnlockedThisDeviceOnly),
        kSecAccessControlUserPresence,
    )
    .map_err(|e| BiometricError::Backend(format!("Cannot require Keychain authentication: {e}")))?;
    let mut opts = protected(wallet);
    opts.set_access_control(acl);
    opts.set_label(&format!("Satellion wallet: {wallet}"));
    delete(wallet)?;
    set_generic_password_options(password, opts)
        .map_err(|e| BiometricError::Backend(format!("Cannot store protected credential: {e}")))
}

pub fn read(wallet: &str) -> Result<Vec<u8>, BiometricError> {
    generic_password(protected(wallet)).map_err(|e| match e.code() {
        c if c == errSecItemNotFound => BiometricError::NotConfigured,
        -128 => BiometricError::UserCancelled,
        _ => BiometricError::Backend(format!("Could not authenticate with Keychain: {e}")),
    })
}

pub fn delete(wallet: &str) -> Result<(), BiometricError> {
    remove(|| legacy(wallet))?;
    let canonical = WalletRepository::sanitize_filename(wallet);
    if canonical != wallet {
        remove(|| legacy(&canonical))?;
    }
    remove(|| protected(wallet))
}

fn remove(options: impl Fn() -> PasswordOptions) -> Result<(), BiometricError> {
    match delete_generic_password_options(options()) {
        Ok(()) => (),
        Err(e) if e.code() == errSecItemNotFound => (),
        Err(e) => {
            return Err(BiometricError::Backend(format!(
                "Could not remove Keychain credential: {e}"
            )));
        }
    }
    require_absent(contains(options())?)
}

fn require_absent(present: bool) -> Result<(), BiometricError> {
    if present {
        return Err(BiometricError::Backend(
            "A Keychain credential is still present. Check Keychain Access.".into(),
        ));
    }
    Ok(())
}

pub fn has(wallet: &str) -> Result<bool, BiometricError> {
    let canonical = WalletRepository::sanitize_filename(wallet);
    if contains(legacy(wallet))? || (wallet != canonical && contains(legacy(&canonical))?) {
        return Err(BiometricError::Backend("An old Keychain password needs removal. Unlock manually and enable Touch ID again, or remove the old entry in Keychain Access.".into()));
    }
    contains(protected(wallet))
}

// The crate does not expose an attributes-only query builder. Use its exact
// service, account and keychain selectors, requesting no secret data.
#[allow(deprecated)]
fn contains(mut opts: PasswordOptions) -> Result<bool, BiometricError> {
    opts.query.push((
        unsafe { CFString::wrap_under_get_rule(kSecReturnAttributes) },
        CFBoolean::from(true).as_CFType(),
    ));
    let params = CFDictionary::from_CFType_pairs(&opts.query);
    let mut ret: CFTypeRef = std::ptr::null();
    let status = unsafe { SecItemCopyMatching(params.as_concrete_TypeRef(), &mut ret) };
    if !ret.is_null() {
        unsafe { CFRelease(ret) };
    }
    match status {
        0 => Ok(true),
        s if s == errSecItemNotFound => Ok(false),
        -34018 => Err(BiometricError::Backend("This app build lacks access to the protected Keychain. Use a provisioned build for Touch ID.".into())),
        other => Err(BiometricError::Backend(format!(
            "Keychain status unavailable ({other})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletion_requires_confirmed_absence() {
        require_absent(false).unwrap();
        assert!(require_absent(true).is_err());
    }

    #[test]
    #[allow(deprecated)]
    fn protected_queries_use_local_data_protection_and_canonical_names() {
        use security_framework_sys::item::{kSecAttrSynchronizable, kSecUseDataProtectionKeychain};
        let query = protected("Wallet 1").query;
        assert!(query == protected("Wallet_1").query);
        assert!(query != legacy("Wallet_1").query);
        for (key, expected) in [
            (unsafe { kSecUseDataProtectionKeychain }, true),
            (unsafe { kSecAttrSynchronizable }, false),
        ] {
            assert!(query.contains(&(
                unsafe { CFString::wrap_under_get_rule(key) },
                CFBoolean::from(expected).as_CFType()
            )));
        }
    }
}
