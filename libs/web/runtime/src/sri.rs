//! W3C Subresource Integrity and CSP hash sources, using the Web Crypto digest implementations.
use makepad_base64::{base64_encode, BASE64_STANDARD};
use makepad_web_crypto::{digest, HashAlg};
use makepad_web_net::RequestMode;

pub(crate) const ALGORITHMS: [(&str, HashAlg); 3] = [
    ("sha256", HashAlg::Sha256),
    ("sha384", HashAlg::Sha384),
    ("sha512", HashAlg::Sha512),
];

/// One hash source or item of integrity metadata. CSP and SRI have different
/// rules for parsing them, but compare the same digest bytes.
pub(crate) struct Hash<'a> {
    pub algorithm: HashAlg,
    pub digest: &'a str,
}

impl Hash<'_> {
    /// Compare base64 and base64url without allocating a normalized string.
    fn plain(&self) -> impl Iterator<Item = u8> + '_ {
        self.digest.trim_end_matches('=').bytes().map(|b| match b {
            b'-' => b'+',
            b'_' => b'/',
            _ => b,
        })
    }

    pub(crate) fn is_of(&self, bytes: &[u8]) -> bool {
        self.plain().eq(encoded_digest(self.algorithm, bytes))
    }
}

impl PartialEq for Hash<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.algorithm == other.algorithm && self.plain().eq(other.plain())
    }
}

fn encoded_digest(algorithm: HashAlg, bytes: &[u8]) -> Vec<u8> {
    let mut encoded = base64_encode(&digest(algorithm, bytes), &BASE64_STANDARD);
    while encoded.last() == Some(&b'=') { encoded.pop(); }
    encoded
}

/// W3C SRI §3.3.5 on a response's bytes before decoding. With no supported
/// hash even an opaque response needs no check. Otherwise only the strongest
/// algorithm participates, and any one of its listed digests may match.
pub(crate) fn check_integrity(integrity: &str, mode: RequestMode, same_origin_chain: bool, bytes: &[u8]) -> Result<(), String> {
    let hashes = integrity.split_ascii_whitespace().filter_map(|token| {
        let (name, digest) = token.split('?').next()?.split_once('-')?;
        let (_, algorithm) = ALGORITHMS.into_iter().find(|&(key, _)| key == name)?;
        (!digest.is_empty()).then_some(Hash { algorithm, digest })
    });
    let Some(strongest) = hashes.clone().map(|hash| hash.algorithm).max_by_key(|alg| alg.bytes()) else { return Ok(()) };
    if !same_origin_chain && mode == RequestMode::NoCors {
        return Err("SRI requires CORS-eligible response".into());
    }
    let actual = encoded_digest(strongest, bytes);
    if !hashes.filter(|hash| hash.algorithm == strongest).any(|hash| hash.plain().eq(actual.iter().copied())) {
        return Err("Subresource Integrity check failed".into());
    }
    Ok(())
}
