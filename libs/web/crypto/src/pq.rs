//! The post-quantum algorithms by name: ML-KEM, ML-DSA and the hybrid KEMs that pair
//! ML-KEM with an elliptic curve (draft-irtf-cfrg-concrete-hybrid-kems).

use crate::keccak::{sha3, shake};
use crate::mldsa::{self, MLDSA44, MLDSA65, MLDSA87};
use crate::mlkem::{self, MLKEM1024, MLKEM512, MLKEM768};
use crate::{ec, okp, random, NamedCurve, OkpCurve, Result, RngFn, SecretBytes, DATA, OP};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PqKind {
    MlKem512,
    MlKem768,
    MlKem1024,
    MlKem768P256,
    MlKem768X25519,
    MlKem1024P384,
    MlDsa44,
    MlDsa65,
    MlDsa87,
}

/// The classical half of a hybrid KEM.
#[derive(Clone, Copy)]
enum Group {
    Nist(NamedCurve),
    X25519,
}
enum Scheme {
    Kem(mlkem::Params),
    Hybrid(mlkem::Params, Group),
    Dsa(mldsa::Params),
}

impl PqKind {
    pub const ALL: [PqKind; 9] = [
        Self::MlKem512,
        Self::MlKem768,
        Self::MlKem1024,
        Self::MlKem768P256,
        Self::MlKem768X25519,
        Self::MlKem1024P384,
        Self::MlDsa44,
        Self::MlDsa65,
        Self::MlDsa87,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::MlKem512 => "ML-KEM-512",
            Self::MlKem768 => "ML-KEM-768",
            Self::MlKem1024 => "ML-KEM-1024",
            Self::MlKem768P256 => "MLKEM768-P256",
            Self::MlKem768X25519 => "MLKEM768-X25519",
            Self::MlKem1024P384 => "MLKEM1024-P384",
            Self::MlDsa44 => "ML-DSA-44",
            Self::MlDsa65 => "ML-DSA-65",
            Self::MlDsa87 => "ML-DSA-87",
        }
    }
    fn scheme(self) -> Scheme {
        match self {
            Self::MlKem512 => Scheme::Kem(MLKEM512),
            Self::MlKem768 => Scheme::Kem(MLKEM768),
            Self::MlKem1024 => Scheme::Kem(MLKEM1024),
            Self::MlKem768P256 => Scheme::Hybrid(MLKEM768, Group::Nist(NamedCurve::P256)),
            Self::MlKem768X25519 => Scheme::Hybrid(MLKEM768, Group::X25519),
            Self::MlKem1024P384 => Scheme::Hybrid(MLKEM1024, Group::Nist(NamedCurve::P384)),
            Self::MlDsa44 => Scheme::Dsa(MLDSA44),
            Self::MlDsa65 => Scheme::Dsa(MLDSA65),
            Self::MlDsa87 => Scheme::Dsa(MLDSA87),
        }
    }
    pub fn is_kem(self) -> bool {
        !matches!(self.scheme(), Scheme::Dsa(_))
    }
    pub fn is_hybrid(self) -> bool {
        matches!(self.scheme(), Scheme::Hybrid(..))
    }
    pub fn seed_len(self) -> usize {
        match self.scheme() {
            Scheme::Kem(_) => 64,
            Scheme::Hybrid(..) | Scheme::Dsa(_) => 32,
        }
    }
    /// The DER object identifier under `2.16.840.1.101.3.4`; hybrids have none.
    pub(crate) fn oid(self) -> Option<[u8; 9]> {
        let (arc, number) = match self {
            Self::MlDsa44 => (3, 17),
            Self::MlDsa65 => (3, 18),
            Self::MlDsa87 => (3, 19),
            Self::MlKem512 => (4, 1),
            Self::MlKem768 => (4, 2),
            Self::MlKem1024 => (4, 3),
            _ => return None,
        };
        Some([0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, arc, number])
    }
    pub(crate) fn expanded_len(self) -> Option<usize> {
        match self.scheme() {
            Scheme::Kem(p) => Some(p.expanded_len()),
            Scheme::Dsa(p) => Some(p.expanded_len()),
            Scheme::Hybrid(..) => None,
        }
    }
    /// The expanded private key that a seed stands for.
    pub(crate) fn expanded(self, seed: &[u8]) -> Option<Vec<u8>> {
        match self.scheme() {
            Scheme::Kem(p) => Some(mlkem::expanded(p, seed)),
            Scheme::Dsa(p) => mldsa::expanded(p, seed),
            Scheme::Hybrid(..) => None,
        }
    }
    pub(crate) fn check_public(self, public: &[u8]) -> Result<()> {
        let ok = match self.scheme() {
            Scheme::Kem(p) => mlkem::check_public(p, public),
            Scheme::Dsa(p) => public.len() == p.public_len(),
            Scheme::Hybrid(p, group) => {
                public.split_at_checked(p.public_len()).is_some_and(|(pq, t)| {
                    mlkem::check_public(p, pq)
                        && match group {
                            Group::Nist(curve) => {
                                t.first() == Some(&4) && ec::uncompressed(curve, t).is_ok()
                            }
                            Group::X25519 => t.len() == 32,
                        }
                })
            }
        };
        ok.then_some(()).ok_or(DATA)
    }
}

/// A hybrid seed expands to the ML-KEM seed and the group's private key.
fn hybrid_keys(group: Group, seed: &[u8]) -> Result<(SecretBytes, SecretBytes, Vec<u8>)> {
    let group_bytes = match group {
        Group::Nist(NamedCurve::P256) => 128,
        Group::Nist(curve) => curve.bytes(),
        Group::X25519 => 32,
    };
    let full = SecretBytes(shake(256, &[seed], 64 + group_bytes));
    let (pq, rest) = full.0.split_at(64);
    let (private, public) = match group {
        Group::Nist(curve) => scalar_from(curve, rest)?,
        Group::X25519 => (rest.to_vec(), okp::public_of(OkpCurve::X25519, rest)?),
    };
    Ok((SecretBytes(pq.to_vec()), SecretBytes(private), public))
}
/// The first window of `seed` that is a valid scalar, with its public point.
fn scalar_from(curve: NamedCurve, seed: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    seed.chunks_exact(curve.bytes())
        .find_map(|d| ec::public(curve, d).ok().map(|q| (d.to_vec(), q)))
        .ok_or(OP)
}

pub(crate) fn public(kind: PqKind, seed: &[u8]) -> Result<Vec<u8>> {
    if seed.len() != kind.seed_len() {
        return Err(DATA);
    }
    Ok(match kind.scheme() {
        Scheme::Kem(p) => mlkem::public(p, seed),
        Scheme::Dsa(p) => mldsa::public(p, seed).ok_or(OP)?,
        Scheme::Hybrid(p, group) => {
            let (pq, _, mut t) = hybrid_keys(group, seed)?;
            let mut out = mlkem::public(p, &pq.0);
            out.append(&mut t);
            out
        }
    })
}
pub(crate) fn generate(kind: PqKind, rng: RngFn) -> Result<(SecretBytes, Vec<u8>)> {
    let mut seed = SecretBytes(vec![0; kind.seed_len()]);
    random(rng, &mut seed.0)?;
    let public = public(kind, &seed.0)?;
    Ok((seed, public))
}

fn combine(group: Group, pq: &[u8], t: &[u8], ct_t: &[u8], ek_t: &[u8]) -> Vec<u8> {
    let label: &[u8] = match group {
        Group::Nist(NamedCurve::P256) => b"MLKEM768-P256",
        Group::Nist(_) => b"MLKEM1024-P384",
        Group::X25519 => b"\\.//^\\",
    };
    sha3::<32>(&[pq, t, ct_t, ek_t, label]).to_vec()
}

/// The shared secret and the ciphertext for a public key.
pub(crate) fn encapsulate(kind: PqKind, public: &[u8], rng: RngFn) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut m = [0; 32];
    random(rng, &mut m)?;
    match kind.scheme() {
        Scheme::Kem(p) => Ok(mlkem::encapsulate(p, public, &m)),
        Scheme::Hybrid(p, group) => {
            let (pq_key, t_key) = public.split_at_checked(p.public_len()).ok_or(OP)?;
            let (pq_secret, mut ciphertext) = mlkem::encapsulate(p, pq_key, &m);
            let (mut ct_t, t_secret) = match group {
                Group::Nist(curve) => {
                    let mut entropy = SecretBytes(vec![0; curve.bytes() * 4]);
                    random(rng, &mut entropy.0)?;
                    let (d, q) = scalar_from(curve, &entropy.0)?;
                    let d = SecretBytes(d);
                    (q, ec::agree(curve, &d.0, t_key)?)
                }
                Group::X25519 => {
                    let mut d = SecretBytes(vec![0; 32]);
                    random(rng, &mut d.0)?;
                    (okp::public_of(OkpCurve::X25519, &d.0)?, okp::shared(OkpCurve::X25519, &d.0, t_key)?)
                }
            };
            let secret = combine(group, &pq_secret, &t_secret, &ct_t, t_key);
            ciphertext.append(&mut ct_t);
            Ok((secret, ciphertext))
        }
        Scheme::Dsa(_) => Err(OP),
    }
}
pub(crate) fn decapsulate(kind: PqKind, seed: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>> {
    match kind.scheme() {
        Scheme::Kem(p) => mlkem::decapsulate(p, seed, ciphertext).ok_or(OP),
        Scheme::Hybrid(p, group) => {
            let (pq_ct, ct_t) = ciphertext.split_at_checked(p.ciphertext_len()).ok_or(OP)?;
            let (pq, d, ek_t) = hybrid_keys(group, seed)?;
            let pq_secret = mlkem::decapsulate(p, &pq.0, pq_ct).ok_or(OP)?;
            let t_secret = match group {
                Group::Nist(curve) => ec::agree(curve, &d.0, ct_t).map_err(|_| OP)?,
                Group::X25519 => okp::shared(OkpCurve::X25519, &d.0, ct_t)?,
            };
            Ok(combine(group, &pq_secret, &t_secret, ct_t, &ek_t))
        }
        Scheme::Dsa(_) => Err(OP),
    }
}
pub(crate) fn sign(kind: PqKind, seed: &[u8], message: &[u8], context: &[u8], rng: RngFn) -> Result<Vec<u8>> {
    let Scheme::Dsa(p) = kind.scheme() else { return Err(OP) };
    if context.len() > 255 {
        return Err(OP);
    }
    let mut hedge = [0; 32];
    random(rng, &mut hedge)?;
    mldsa::sign(p, seed, message, context, &hedge).ok_or(OP)
}
pub(crate) fn verify(kind: PqKind, public: &[u8], message: &[u8], context: &[u8], signature: &[u8]) -> Result<bool> {
    let Scheme::Dsa(p) = kind.scheme() else { return Err(OP) };
    if context.len() > 255 {
        return Err(OP);
    }
    Ok(mldsa::verify(p, public, message, context, signature))
}
