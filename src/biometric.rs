//! "Passkey" unlock: the device's own fingerprint or face check.
//!
//! * macOS: Touch ID / Face ID through LocalAuthentication; the unlock key sits in the Keychain.
//! * Windows: Windows Hello (fingerprint, face or PIN as the device offers); key in Credential Manager.
//! * Anything else: not available, and the option is not shown.
//!
//! The check is a gate in front of a random device key held by the operating system's own secure
//! store. Without the key, the passphrase still opens everything.

#[cfg(target_os = "macos")]
mod imp {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_local_authentication::{LABiometryType, LAContext, LAPolicy};
    use std::sync::mpsc;
    use std::time::Duration;

    const SERVICE: &str = "streamd";
    const ACCOUNT: &str = "vault-device-key";

    fn can(ctx: &LAContext) -> bool {
        unsafe { ctx.canEvaluatePolicy_error(LAPolicy::DeviceOwnerAuthenticationWithBiometrics).is_ok() }
    }

    pub fn available() -> bool {
        let ctx = unsafe { LAContext::new() };
        can(&ctx)
    }

    pub fn label() -> &'static str {
        let ctx = unsafe { LAContext::new() };
        if !can(&ctx) {
            return "Passkey";
        }
        match unsafe { ctx.biometryType() } {
            LABiometryType::FaceID => "Face ID",
            LABiometryType::TouchID => "Touch ID",
            _ => "Passkey",
        }
    }

    /// Blocks until the person answers. Call from a worker thread, never the UI thread.
    pub fn authenticate(reason: &str) -> bool {
        let ctx = unsafe { LAContext::new() };
        if !can(&ctx) {
            return false;
        }
        let (tx, rx) = mpsc::channel::<bool>();
        let block = RcBlock::new(move |ok: Bool, _err: *mut NSError| {
            let _ = tx.send(ok.as_bool());
        });
        unsafe {
            ctx.evaluatePolicy_localizedReason_reply(LAPolicy::DeviceOwnerAuthenticationWithBiometrics, &NSString::from_str(reason), &block);
        }
        rx.recv_timeout(Duration::from_secs(120)).unwrap_or(false)
    }

    pub fn store_secret(secret: &[u8]) -> bool {
        security_framework::passwords::set_generic_password(SERVICE, ACCOUNT, secret).is_ok()
    }

    pub fn load_secret() -> Option<Vec<u8>> {
        security_framework::passwords::get_generic_password(SERVICE, ACCOUNT).ok()
    }

    pub fn delete_secret() {
        let _ = security_framework::passwords::delete_generic_password(SERVICE, ACCOUNT);
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use windows::core::HSTRING;
    use windows::Security::Credentials::UI::{UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability};

    const SERVICE: &str = "streamd";
    const ACCOUNT: &str = "vault-device-key";

    pub fn available() -> bool {
        UserConsentVerifier::CheckAvailabilityAsync().and_then(|op| op.get()).is_ok_and(|a| a == UserConsentVerifierAvailability::Available)
    }

    pub fn label() -> &'static str {
        "Windows Hello"
    }

    pub fn authenticate(reason: &str) -> bool {
        UserConsentVerifier::RequestVerificationAsync(&HSTRING::from(reason))
            .and_then(|op| op.get())
            .is_ok_and(|r| r == UserConsentVerificationResult::Verified)
    }

    pub fn store_secret(secret: &[u8]) -> bool {
        keyring::Entry::new(SERVICE, ACCOUNT).and_then(|e| e.set_secret(secret)).is_ok()
    }

    pub fn load_secret() -> Option<Vec<u8>> {
        keyring::Entry::new(SERVICE, ACCOUNT).ok()?.get_secret().ok()
    }

    pub fn delete_secret() {
        if let Ok(e) = keyring::Entry::new(SERVICE, ACCOUNT) {
            let _ = e.delete_credential();
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    pub fn available() -> bool {
        false
    }
    pub fn label() -> &'static str {
        "Passkey"
    }
    pub fn authenticate(_reason: &str) -> bool {
        false
    }
    pub fn store_secret(_secret: &[u8]) -> bool {
        false
    }
    pub fn load_secret() -> Option<Vec<u8>> {
        None
    }
    pub fn delete_secret() {}
}

pub use imp::{authenticate, available, delete_secret, label, load_secret, store_secret};

#[cfg(test)]
mod tests {
    #[test]
    fn device_key_storage_round_trips() {
        if !cfg!(any(target_os = "macos", target_os = "windows")) {
            return;
        }
        // The fingerprint prompt itself needs a person; the key store doesn't.
        eprintln!("biometrics available: {} ({})", super::available(), super::label());
        let secret = [7u8; 32];
        if super::store_secret(&secret) {
            assert_eq!(super::load_secret().unwrap(), secret);
            super::delete_secret();
            assert!(super::load_secret().is_none());
        } else {
            eprintln!("keychain refused the write in this environment");
        }
    }
}
