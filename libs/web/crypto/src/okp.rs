//! Octet key pairs (RFC 8037, RFC 8410): X25519, X448, Ed25519 and Ed448.
use crate::curve448::{ed448_public, ed448_sign, ed448_verify, x448, x448_public};
use crate::{random, KeyMaterial, Result, RngFn, SecretBytes, DATA, OP};
use makepad_os_core::ed25519;
use makepad_os_net::crypto::{x25519, x25519_public};

/// Octet key pair curves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OkpCurve {
    Ed25519,
    Ed448,
    X25519,
    X448,
}
impl OkpCurve {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ed25519 => "Ed25519",
            Self::Ed448 => "Ed448",
            Self::X25519 => "X25519",
            Self::X448 => "X448",
        }
    }
    /// The length of a public key, and of a private key.
    pub fn key_len(self) -> usize {
        match self {
            Self::Ed25519 | Self::X25519 => 32,
            Self::X448 => 56,
            Self::Ed448 => 57,
        }
    }
    pub fn signs(self) -> bool {
        matches!(self, Self::Ed25519 | Self::Ed448)
    }
    /// The last arc of the object identifier under `1.3.101`.
    pub(crate) fn arc(self) -> u8 {
        match self {
            Self::X25519 => 110,
            Self::X448 => 111,
            Self::Ed25519 => 112,
            Self::Ed448 => 113,
        }
    }
}

fn octets<const N: usize>(b: &[u8]) -> Result<[u8; N]> {
    b.try_into().map_err(|_| DATA)
}
pub(crate) fn public(curve: OkpCurve, x: &[u8]) -> Result<KeyMaterial> {
    if x.len() != curve.key_len() {
        return Err(DATA);
    }
    Ok(KeyMaterial::OkpPublic { curve, x: x.to_vec() })
}
pub(crate) fn public_of(curve: OkpCurve, d: &[u8]) -> Result<Vec<u8>> {
    Ok(match curve {
        OkpCurve::Ed25519 => ed25519::SigningKey::from_seed(&octets(d)?).public_key().to_vec(),
        OkpCurve::Ed448 => ed448_public(&octets(d)?).to_vec(),
        OkpCurve::X25519 => x25519_public(&octets(d)?).to_vec(),
        OkpCurve::X448 => x448_public(&octets(d)?).to_vec(),
    })
}
/// A private key; a public key given with it must be the one `d` derives.
pub(crate) fn private(curve: OkpCurve, d: &[u8], x: Option<&[u8]>) -> Result<KeyMaterial> {
    let computed = public_of(curve, d)?;
    if x.is_some_and(|x| x != computed) {
        return Err(DATA);
    }
    Ok(KeyMaterial::OkpPrivate { curve, d: SecretBytes(d.to_vec()), x: computed })
}
pub(crate) fn generate(curve: OkpCurve, rng: RngFn) -> Result<(KeyMaterial, KeyMaterial)> {
    let mut d = SecretBytes(vec![0; curve.key_len()]);
    random(rng, &mut d.0)?;
    let private = private(curve, &d.0, None)?;
    let KeyMaterial::OkpPrivate { x, .. } = &private else { return Err(OP) };
    Ok((KeyMaterial::OkpPublic { curve, x: x.clone() }, private))
}
/// The X25519 or X448 shared secret; a small-order public key (all zeros) is refused.
pub(crate) fn shared(curve: OkpCurve, d: &[u8], x: &[u8]) -> Result<Vec<u8>> {
    let shared = match curve {
        OkpCurve::X25519 => x25519(&octets(d)?, &octets(x)?).to_vec(),
        OkpCurve::X448 => x448(&octets(d)?, &octets(x)?).to_vec(),
        OkpCurve::Ed25519 | OkpCurve::Ed448 => return Err(OP),
    };
    if shared.iter().fold(0, |acc, b| acc | b) == 0 {
        return Err(OP);
    }
    Ok(shared)
}
pub(crate) fn sign(curve: OkpCurve, d: &[u8], message: &[u8]) -> Result<Vec<u8>> {
    Ok(match curve {
        OkpCurve::Ed25519 => ed25519::SigningKey::from_seed(&octets(d)?).sign(message).to_vec(),
        OkpCurve::Ed448 => ed448_sign(&octets(d)?, message).to_vec(),
        OkpCurve::X25519 | OkpCurve::X448 => return Err(OP),
    })
}
pub(crate) fn verify(curve: OkpCurve, x: &[u8], message: &[u8], signature: &[u8]) -> Result<bool> {
    Ok(match curve {
        OkpCurve::Ed25519 => <&[u8; 64]>::try_from(signature)
            .is_ok_and(|signature| ed25519::verify(&octets(x).unwrap_or([0; 32]), message, signature).is_ok()),
        OkpCurve::Ed448 => ed448_verify(&octets(x)?, message, signature),
        OkpCurve::X25519 | OkpCurve::X448 => return Err(OP),
    })
}
