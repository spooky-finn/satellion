//! Only the protected service may release a password. The old service is
//! queried for cleanup only. Never copy an old password into the new service.

use super::BiometricError;
use crate::persistence::WalletRepository;
use core_foundation::{
    base::{CFType, TCFType},
    boolean::CFBoolean,
    dictionary::CFDictionary,
    string::CFString,
};
use core_foundation_sys::{
    base::{CFAllocatorRef, CFRelease, CFTypeRef},
    error::CFErrorRef,
    string::CFStringRef,
};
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

const UNAVAILABLE: &str = "Touch ID is unavailable in this build. Use your vault password. Keep any existing Keychain entry.";

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecTaskCreateFromSelf(allocator: CFAllocatorRef) -> CFTypeRef;
    fn SecTaskCopyValueForEntitlement(
        task: CFTypeRef,
        name: CFStringRef,
        error: *mut CFErrorRef,
    ) -> CFTypeRef;
}

// An ad hoc build can get errSecItemNotFound for metadata queries even when
// it cannot add items. Check the actual app identity before offering enrollment.
// The Keychain still enforces access groups and user presence on each operation.
pub(super) fn require_access() -> Result<(), BiometricError> {
    let unavailable = || BiometricError::Backend(UNAVAILABLE.into());
    let name = CFString::new("com.apple.application-identifier");
    // SAFETY: both Create/Copy results are owned Core Foundation references.
    // Wrap each non-null result exactly once and keep the task and key alive.
    let value = unsafe {
        let task = SecTaskCreateFromSelf(std::ptr::null());
        if task.is_null() {
            return Err(unavailable());
        }
        let task = CFType::wrap_under_create_rule(task);
        let value = SecTaskCopyValueForEntitlement(
            task.as_CFTypeRef(),
            name.as_concrete_TypeRef(),
            std::ptr::null_mut(),
        );
        if value.is_null() {
            return Err(unavailable());
        }
        CFType::wrap_under_create_rule(value)
    };
    let identifier = value.downcast_into::<CFString>().ok_or_else(unavailable)?;
    if !identifier
        .to_string()
        .ends_with(".com.satelliondao.satellion")
    {
        return Err(unavailable());
    }
    Ok(())
}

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
    enroll(
        || {
            set_generic_password_options(password, opts).map_err(|e| {
                BiometricError::Backend(format!("Cannot store protected credential: {e}"))
            })
        },
        || contains(protected(wallet)),
        || remove_legacy(wallet),
    )
}

fn enroll(
    store: impl FnOnce() -> Result<(), BiometricError>,
    verify: impl FnOnce() -> Result<bool, BiometricError>,
    cleanup: impl FnOnce() -> Result<(), BiometricError>,
) -> Result<(), BiometricError> {
    store()?;
    if !verify()? {
        return Err(BiometricError::Backend(
            "Protected credential could not be confirmed. The old Keychain entry was kept.".into(),
        ));
    }
    cleanup()
}

pub fn read(wallet: &str) -> Result<Vec<u8>, BiometricError> {
    generic_password(protected(wallet)).map_err(|e| match e.code() {
        c if c == errSecItemNotFound => BiometricError::NotConfigured,
        -128 => BiometricError::UserCancelled,
        _ => BiometricError::Backend(format!("Could not authenticate with Keychain: {e}")),
    })
}

pub fn delete(wallet: &str) -> Result<(), BiometricError> {
    require_access()?;
    remove(|| protected(wallet))?;
    remove_legacy(wallet)
}

fn remove_legacy(wallet: &str) -> Result<(), BiometricError> {
    remove(|| legacy(wallet))?;
    let canonical = WalletRepository::sanitize_filename(wallet);
    if canonical != wallet {
        remove(|| legacy(&canonical))?;
    }
    Ok(())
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
        return Err(BiometricError::Backend("This wallet has an older Touch ID setup. Use your vault password, then set up Touch ID in Settings.".into()));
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
        -34018 => Err(BiometricError::Backend(UNAVAILABLE.into())),
        other => Err(BiometricError::Backend(format!(
            "Keychain status unavailable ({other})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_enrollment_preserves_legacy_credentials() {
        use std::cell::Cell;
        let removed = Cell::new(false);
        for failure in 0..3 {
            let result = enroll(
                || {
                    if failure == 0 {
                        Err(BiometricError::NotSupported)
                    } else {
                        Ok(())
                    }
                },
                || {
                    if failure == 1 {
                        Err(BiometricError::NotSupported)
                    } else {
                        Ok(false)
                    }
                },
                || {
                    removed.set(true);
                    Ok(())
                },
            );
            assert!(
                !removed.get(),
                "removed a credential before its replacement was confirmed"
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn successful_enrollment_checks_the_protected_item_before_cleanup() {
        use std::cell::Cell;
        let step = Cell::new(0);
        enroll(
            || {
                assert_eq!(step.replace(1), 0);
                Ok(())
            },
            || {
                assert_eq!(step.replace(2), 1);
                Ok(true)
            },
            || {
                assert_eq!(step.replace(3), 2);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(step.get(), 3);
    }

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
