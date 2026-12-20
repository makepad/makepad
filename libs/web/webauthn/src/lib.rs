//! WebAuthn protocol and platform integration.
mod protocol;
pub use protocol::*;
#[cfg(target_os = "linux")]
mod hid;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "macos")]
mod macos;

use makepad_web_runtime::{attach_webauthn, ProfileId, WebAuthnRegistration};
use std::sync::Arc;

/// Bind the native authenticator to a browser profile. A missing native
/// provider never falls back to virtual credentials.
pub fn attach_platform(profile: &Arc<ProfileId>) -> WebAuthnRegistration {
    #[cfg(windows)]
    return attach_webauthn(profile, Arc::new(windows::Hello));
    #[cfg(target_os = "macos")]
    return attach_webauthn(profile, Arc::new(macos::Passkeys));
    #[cfg(not(any(windows, target_os = "macos")))]
    attach_webauthn(profile, Arc::new(Client(Platform)))
}

#[cfg(not(any(windows, target_os = "macos")))]
struct Platform;

#[cfg(not(any(windows, target_os = "macos")))]
impl AuthenticatorBackend for Platform {
    fn requires_activation(&self) -> bool { cfg!(target_os = "linux") }

    fn transact(&self, command: &[u8]) -> Result<Vec<u8>> {
        #[cfg(target_os = "linux")]
        return hid::transact(command);
        #[cfg(not(target_os = "linux"))]
        { let _ = command; Err(Error::NotSupported) }
    }
}

#[cfg(test)]
mod tests;
