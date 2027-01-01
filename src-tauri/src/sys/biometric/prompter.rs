//! Capability check only. The protected Keychain item enforces authentication.
use objc2_local_authentication::{LAContext, LAPolicy};

pub fn is_supported() -> bool {
    unsafe {
        let ctx = LAContext::new();
        ctx.canEvaluatePolicy_error(LAPolicy::DeviceOwnerAuthenticationWithBiometrics)
            .is_ok()
    }
}
