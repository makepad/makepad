//! W3C `RTCCertificate`: the identity a connection shows its peer in DTLS.

use crate::{stats::wall_ms, RtcError};
use makepad_webrtc::dtls12::{format_sdp_fingerprint, ServerIdentity};
use std::sync::Arc;

const DAY_MS: f64 = 86_400_000.0;

/// An ECDSA P-256 key and its certificate. Connections may share one.
#[derive(Clone)]
pub struct RtcCertificate {
    identity: Arc<ServerIdentity>,
    expires: f64,
}

impl RtcCertificate {
    /// W3C `RTCPeerConnection.generateCertificate`, for ECDSA P-256. Without `expires_in` (in ms) it
    /// lasts 30 days, and never more than a year.
    pub fn generate(expires_in: Option<u64>) -> Result<Self, RtcError> {
        let identity = ServerIdentity::generate().map_err(|e| RtcError::OperationError(format!("DTLS identity gen failed: {e}")))?;
        let life = expires_in.map_or(30.0 * DAY_MS, |ms| (ms as f64).min(365.0 * DAY_MS));
        Ok(Self { identity: Arc::new(identity), expires: wall_ms().floor() + life })
    }

    /// Milliseconds since the Unix epoch.
    pub fn expires(&self) -> f64 { self.expires }

    /// W3C `getFingerprints()`: the hash function and the value, as `a=fingerprint` has them but in
    /// lower case.
    pub fn fingerprints(&self) -> Vec<(&'static str, String)> {
        vec![("sha-256", format_sdp_fingerprint(&self.fingerprint()).to_lowercase())]
    }

    pub(crate) fn has_expired(&self) -> bool { self.expires <= wall_ms() }
    pub(crate) fn fingerprint(&self) -> [u8; 32] { self.identity.fingerprint() }
    pub(crate) fn der(&self) -> &[u8] { &self.identity.cert_der }
    pub(crate) fn identity(&self) -> Arc<ServerIdentity> { Arc::clone(&self.identity) }
}

impl PartialEq for RtcCertificate {
    fn eq(&self, other: &Self) -> bool { self.identity.cert_der == other.identity.cert_der }
}

impl std::fmt::Debug for RtcCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("RtcCertificate").finish_non_exhaustive() }
}
