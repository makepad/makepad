//! Strict X.509 v3 certificate parser, hostname/IP verifier (RFC 6125 / RFC 9525),
//! and WebPKI chain verification (`#![forbid(unsafe_code)]`, zero external deps).

use crate::crypto::{self, sha256};
use crate::hash_ext::{sha384, sha512};
use crate::ml_dsa::MlDsa;
use crate::p384::{p384_ecdsa_verify_der, p384_validate_public};
use crate::roots::RootStore;
use crate::rsa::{rsa_pkcs1_verify, rsa_pss_verify, validate_rsa_public_key, HashAlg};
use std::net::{Ipv4Addr, Ipv6Addr};

pub const KEY_USAGE_DIGITAL_SIGNATURE: u16 = 1 << 0;
pub const KEY_USAGE_KEY_CERT_SIGN: u16 = 1 << 5;
const MAX_CHAIN_DEPTH: usize = 6;

const OID_RSA_ENCRYPTION: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01];
const OID_RSASSA_PSS: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0A];
const OID_MGF1: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x08];
const OID_SHA256_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B];
const OID_SHA384_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0C];
const OID_SHA512_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0D];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
const OID_SECP384R1: &[u8] = &[0x2B, 0x81, 0x04, 0x00, 0x22];
const OID_ECDSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
const OID_ECDSA_SHA384: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x03];
// RFC 9881: ML-DSA-44, -65 and -87, for keys and signatures alike.
const OID_ML_DSA: [(&[u8], MlDsa); 3] = [
    (&[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x11], MlDsa::Ml44),
    (&[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12], MlDsa::Ml65),
    (&[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x13], MlDsa::Ml87),
];
const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
const OID_SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];
const OID_SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];

const OID_EXT_SKI: &[u8] = &[0x55, 0x1D, 0x0E];
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1D, 0x0F];
const OID_EXT_SAN: &[u8] = &[0x55, 0x1D, 0x11];
const OID_EXT_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x13];
const OID_EXT_NAME_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x1E];
const OID_EXT_CERT_POLICIES: &[u8] = &[0x55, 0x1D, 0x20];
const OID_EXT_AKI: &[u8] = &[0x55, 0x1D, 0x23];
const OID_EXT_EKU: &[u8] = &[0x55, 0x1D, 0x25];
const OID_EKU_SERVER_AUTH: &[u8] = &[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
const OID_EKU_ANY: &[u8] = &[0x55, 0x1D, 0x25, 0x00];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigAlg {
    EcdsaP256Sha256,
    EcdsaP384Sha384,
    RsaPkcs1Sha256,
    RsaPkcs1Sha384,
    RsaPkcs1Sha512,
    RsaPssSha256,
    RsaPssSha384,
    RsaPssSha512,
    MlDsa(MlDsa),
}

#[derive(Clone, Debug)]
pub enum SubjectPublicKey<'a> {
    P256(&'a [u8; 65]),
    P384(&'a [u8; 97]),
    Rsa { n: &'a [u8], e: &'a [u8] },
    MlDsa(MlDsa, &'a [u8]),
}

#[derive(Clone, Debug)]
pub struct ParsedCert<'a> {
    pub raw_der: &'a [u8],
    pub tbs_der: &'a [u8],
    pub sig_alg: SigAlg,
    pub sig_bytes: &'a [u8],
    pub issuer_der: &'a [u8],
    pub subject_der: &'a [u8],
    pub not_before: u64,
    pub not_after: u64,
    pub spki_der: &'a [u8],
    pub pub_key: SubjectPublicKey<'a>,
    pub is_ca: bool,
    pub path_len_constraint: Option<u8>,
    pub key_usage: u16,
    pub has_key_usage: bool,
    pub eku_server_auth: Option<bool>,
    pub san_dns: Vec<&'a str>,
    pub san_ips: Vec<[u8; 4]>,
    pub san_ipv6: Vec<[u8; 16]>,
    pub permitted_dns: Vec<&'a str>,
    pub excluded_dns: Vec<&'a str>,
    /// IP subtrees: an address and a mask, each of 4 or 16 bytes.
    pub permitted_ips: Vec<&'a [u8]>,
    pub excluded_ips: Vec<&'a [u8]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X509Error {
    MalformedDer,
    TrailingBytes,
    UnsupportedVersion,
    AlgMismatch,
    UnsupportedSigAlg,
    UnsupportedKey,
    NotYetValid { not_before: u64, now: u64 },
    Expired { not_after: u64, now: u64 },
    HostnameMismatch,
    NotACa,
    PathLenExceeded,
    MissingKeyUsage,
    MissingServerAuthEku,
    UnrecognizedCriticalExtension,
    NameConstraintViolated,
    ChainTooDeep,
    UnknownIssuer,
    BadSignature,
}

/// Reads one strict DER TLV: `(tag, full_tlv, value_bytes, rest)`.
pub(crate) fn der_read_strict(buf: &[u8]) -> Result<(u8, &[u8], &[u8], &[u8]), X509Error> {
    let (&tag, after_tag) = buf.split_first().ok_or(X509Error::MalformedDer)?;
    let (&first, after_len0) = after_tag.split_first().ok_or(X509Error::MalformedDer)?;
    let (len, val_start) = if first < 0x80 {
        (first as usize, 2usize)
    } else {
        let n = (first & 0x7F) as usize;
        if n == 0 || n > 4 || after_len0.len() < n || after_len0[0] == 0 {
            return Err(X509Error::MalformedDer);
        }
        let len = after_len0[..n].iter().fold(0usize, |acc, &b| (acc << 8) | b as usize);
        if len < 0x80 {
            return Err(X509Error::MalformedDer);
        }
        (len, 2 + n)
    };
    let end = val_start.checked_add(len).ok_or(X509Error::MalformedDer)?;
    if buf.len() < end {
        return Err(X509Error::MalformedDer);
    }
    Ok((tag, &buf[..end], &buf[val_start..end], &buf[end..]))
}

fn der_expect(buf: &[u8], want: u8) -> Result<(&[u8], &[u8], &[u8]), X509Error> {
    let (tag, full, val, rest) = der_read_strict(buf)?;
    if tag != want { return Err(X509Error::MalformedDer); }
    Ok((full, val, rest))
}

fn der_expect_exact(buf: &[u8], want: u8) -> Result<&[u8], X509Error> {
    let (_, val, rest) = der_expect(buf, want)?;
    if !rest.is_empty() { return Err(X509Error::MalformedDer); }
    Ok(val)
}

fn der_bool(val: &[u8]) -> Result<bool, X509Error> {
    match val {
        [0x00] => Ok(false),
        [0xFF] => Ok(true),
        _ => Err(X509Error::MalformedDer),
    }
}

fn der_uint_bytes(content: &[u8]) -> Result<&[u8], X509Error> {
    if content.is_empty() || (content[0] & 0x80) != 0 {
        return Err(X509Error::MalformedDer);
    }
    if content[0] == 0 {
        if content.len() == 1 { return Ok(content); }
        if (content[1] & 0x80) == 0 { return Err(X509Error::MalformedDer); }
        return Ok(&content[1..]);
    }
    Ok(content)
}

fn der_uint_u64(content: &[u8]) -> Result<u64, X509Error> {
    let mag = der_uint_bytes(content)?;
    if mag.len() > 8 { return Err(X509Error::MalformedDer); }
    Ok(mag.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b)))
}

fn der_null_or_empty(rest: &[u8]) -> Result<(), X509Error> {
    if rest.is_empty() { return Ok(()); }
    let val = der_expect_exact(rest, 0x05)?;
    if val.is_empty() { Ok(()) } else { Err(X509Error::MalformedDer) }
}

fn parse_hash_oid_alg(alg_seq: &[u8]) -> Result<HashAlg, X509Error> {
    let (_, oid, rest) = der_expect(alg_seq, 0x06)?;
    der_null_or_empty(rest)?;
    match oid {
        OID_SHA256 => Ok(HashAlg::Sha256),
        OID_SHA384 => Ok(HashAlg::Sha384),
        OID_SHA512 => Ok(HashAlg::Sha512),
        _ => Err(X509Error::UnsupportedSigAlg),
    }
}

fn parse_pss_params(params: &[u8]) -> Result<SigAlg, X509Error> {
    let mut body = der_expect_exact(params, 0x30)?;
    let (mut hash_alg, mut mgf_hash, mut salt_len) = (None, None, None);
    while !body.is_empty() {
        let (tag, _, inner, next) = der_read_strict(body)?;
        body = next;
        match tag {
            0xA0 => hash_alg = Some(parse_hash_oid_alg(der_expect_exact(inner, 0x30)?)?),
            0xA1 => {
                let (_, mgf_oid, mgf_param) = der_expect(der_expect_exact(inner, 0x30)?, 0x06)?;
                if mgf_oid != OID_MGF1 { return Err(X509Error::UnsupportedSigAlg); }
                mgf_hash = Some(parse_hash_oid_alg(der_expect_exact(mgf_param, 0x30)?)?);
            }
            0xA2 => salt_len = Some(der_uint_u64(der_expect_exact(inner, 0x02)?)?),
            0xA3 => if der_uint_u64(der_expect_exact(inner, 0x02)?)? != 1 { return Err(X509Error::UnsupportedSigAlg); },
            _ => return Err(X509Error::MalformedDer),
        }
    }
    let h = hash_alg.ok_or(X509Error::UnsupportedSigAlg)?;
    if mgf_hash != Some(h) || salt_len.unwrap_or(20) != h.digest_len() as u64 {
        return Err(X509Error::UnsupportedSigAlg);
    }
    Ok(match h {
        HashAlg::Sha256 => SigAlg::RsaPssSha256,
        HashAlg::Sha384 => SigAlg::RsaPssSha384,
        HashAlg::Sha512 => SigAlg::RsaPssSha512,
    })
}

fn ml_dsa(oid: &[u8]) -> Option<MlDsa> {
    OID_ML_DSA.iter().find(|(known, _)| *known == oid).map(|(_, set)| *set)
}

fn parse_sig_alg(seq_body: &[u8]) -> Result<SigAlg, X509Error> {
    let (_, oid, rest) = der_expect(seq_body, 0x06)?;
    match oid {
        OID_ECDSA_SHA256 if rest.is_empty() => Ok(SigAlg::EcdsaP256Sha256),
        OID_ECDSA_SHA384 if rest.is_empty() => Ok(SigAlg::EcdsaP384Sha384),
        OID_SHA256_RSA => { der_null_or_empty(rest)?; Ok(SigAlg::RsaPkcs1Sha256) }
        OID_SHA384_RSA => { der_null_or_empty(rest)?; Ok(SigAlg::RsaPkcs1Sha384) }
        OID_SHA512_RSA => { der_null_or_empty(rest)?; Ok(SigAlg::RsaPkcs1Sha512) }
        OID_RSASSA_PSS => parse_pss_params(rest),
        OID_ECDSA_SHA256 | OID_ECDSA_SHA384 => Err(X509Error::MalformedDer),
        _ => match ml_dsa(oid).ok_or(X509Error::UnsupportedSigAlg)? {
            set if rest.is_empty() => Ok(SigAlg::MlDsa(set)),
            _ => Err(X509Error::MalformedDer),
        },
    }
}

/// Parses a DER `SubjectPublicKeyInfo` into `SubjectPublicKey`.
pub fn parse_spki(spki_der: &[u8]) -> Result<SubjectPublicKey<'_>, X509Error> {
    let (_, body, trailing) = der_expect(spki_der, 0x30)?;
    if !trailing.is_empty() { return Err(X509Error::TrailingBytes); }
    let (_, alg_body, after_alg) = der_expect(body, 0x30)?;
    let bits = der_expect_exact(after_alg, 0x03)?;
    if bits.is_empty() || bits[0] != 0 { return Err(X509Error::MalformedDer); }
    let key_bytes = &bits[1..];
    let (_, alg_oid, param_rest) = der_expect(alg_body, 0x06)?;
    match alg_oid {
        OID_RSA_ENCRYPTION => {
            der_null_or_empty(param_rest)?;
            let rsa_body = der_expect_exact(key_bytes, 0x30)?;
            let (_, n_raw, after_n) = der_expect(rsa_body, 0x02)?;
            let e_raw = der_expect_exact(after_n, 0x02)?;
            let (n, e) = (der_uint_bytes(n_raw)?, der_uint_bytes(e_raw)?);
            if !validate_rsa_public_key(n, e) { return Err(X509Error::UnsupportedKey); }
            Ok(SubjectPublicKey::Rsa { n, e })
        }
        OID_EC_PUBLIC_KEY => {
            let curve_oid = der_expect_exact(param_rest, 0x06).map_err(|_| X509Error::UnsupportedKey)?;
            match curve_oid {
                OID_PRIME256V1 => {
                    let pt: &[u8; 65] = key_bytes.try_into().map_err(|_| X509Error::UnsupportedKey)?;
                    if pt[0] != 0x04 { return Err(X509Error::UnsupportedKey); }
                    Ok(SubjectPublicKey::P256(pt))
                }
                OID_SECP384R1 => {
                    let pt: &[u8; 97] = key_bytes.try_into().map_err(|_| X509Error::UnsupportedKey)?;
                    if !p384_validate_public(pt) { return Err(X509Error::UnsupportedKey); }
                    Ok(SubjectPublicKey::P384(pt))
                }
                _ => Err(X509Error::UnsupportedKey),
            }
        }
        _ => match ml_dsa(alg_oid).ok_or(X509Error::UnsupportedKey)? {
            set if param_rest.is_empty() && key_bytes.len() == set.public_len() => Ok(SubjectPublicKey::MlDsa(set, key_bytes)),
            _ => Err(X509Error::UnsupportedKey),
        },
    }
}

fn parse_ascii_2(b: &[u8]) -> Result<u32, X509Error> {
    if !b[0].is_ascii_digit() || !b[1].is_ascii_digit() { return Err(X509Error::MalformedDer); }
    Ok(u32::from(b[0] - b'0') * 10 + u32::from(b[1] - b'0'))
}

fn civil_to_unix_secs(year: i64, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Result<u64, X509Error> {
    if !(1..=12).contains(&month) || hour > 23 || min > 59 || sec > 59 {
        return Err(X509Error::MalformedDer);
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap { 29 } else { 28 },
        _ => return Err(X509Error::MalformedDer),
    };
    if day < 1 || day > max_day { return Err(X509Error::MalformedDer); }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    let secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec);
    Ok(secs.max(0) as u64)
}

fn parse_time(tag: u8, b: &[u8]) -> Result<u64, X509Error> {
    match tag {
        0x17 if b.len() == 13 && b[12] == b'Z' => {
            let yy = parse_ascii_2(&b[0..2])? as i64;
            let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            civil_to_unix_secs(year, parse_ascii_2(&b[2..4])?, parse_ascii_2(&b[4..6])?, parse_ascii_2(&b[6..8])?, parse_ascii_2(&b[8..10])?, parse_ascii_2(&b[10..12])?)
        }
        0x18 if b.len() == 15 && b[14] == b'Z' => {
            let year = (parse_ascii_2(&b[0..2])? * 100 + parse_ascii_2(&b[2..4])?) as i64;
            civil_to_unix_secs(year, parse_ascii_2(&b[4..6])?, parse_ascii_2(&b[6..8])?, parse_ascii_2(&b[8..10])?, parse_ascii_2(&b[10..12])?, parse_ascii_2(&b[12..14])?)
        }
        _ => Err(X509Error::MalformedDer),
    }
}

fn parse_extensions<'a>(ext_seq: &'a [u8], is_anchor: bool, cert: &mut ParsedCert<'a>) -> Result<(), X509Error> {
    let mut list = der_expect_exact(ext_seq, 0x30)?;
    while !list.is_empty() {
        let (_, ext, next) = der_expect(list, 0x30)?;
        list = next;
        let (_, oid, erest) = der_expect(ext, 0x06)?;
        let (t, _, v, after) = der_read_strict(erest)?;
        let (critical, ext_val) = if t == 0x01 {
            (der_bool(v)?, der_expect_exact(after, 0x04)?)
        } else if t == 0x04 && after.is_empty() {
            (false, v)
        } else {
            return Err(X509Error::MalformedDer);
        };
        match oid {
            OID_EXT_BASIC_CONSTRAINTS => {
                let mut bc = der_expect_exact(ext_val, 0x30)?;
                if !bc.is_empty() && bc[0] == 0x01 {
                    let (_, bv, rem) = der_expect(bc, 0x01)?;
                    cert.is_ca = der_bool(bv)?;
                    bc = rem;
                }
                if !bc.is_empty() {
                    let pl = der_uint_u64(der_expect_exact(bc, 0x02)?)?;
                    cert.path_len_constraint = Some(pl.min(u8::MAX as u64) as u8);
                }
            }
            OID_EXT_KEY_USAGE => {
                let bits = der_expect_exact(ext_val, 0x03)?;
                if bits.len() < 2 || bits[0] > 7 { return Err(X509Error::MalformedDer); }
                let mut mask = 0u16;
                for bit_idx in 0..16usize {
                    if let Some(&byte) = bits[1..].get(bit_idx / 8) {
                        if (byte & (0x80 >> (bit_idx % 8))) != 0 { mask |= 1u16 << bit_idx; }
                    }
                }
                cert.has_key_usage = true;
                cert.key_usage = mask;
            }
            OID_EXT_EKU => {
                let mut seq = der_expect_exact(ext_val, 0x30)?;
                let mut ok = false;
                while !seq.is_empty() {
                    let (_, ku_oid, next_ku) = der_expect(seq, 0x06)?;
                    seq = next_ku;
                    if ku_oid == OID_EKU_SERVER_AUTH || ku_oid == OID_EKU_ANY { ok = true; }
                }
                cert.eku_server_auth = Some(ok);
            }
            OID_EXT_SAN => {
                let mut seq = der_expect_exact(ext_val, 0x30)?;
                while !seq.is_empty() {
                    let (gn_tag, _, gn_val, next_gn) = der_read_strict(seq)?;
                    seq = next_gn;
                    match gn_tag {
                        0x82 => if let Ok(s) = core::str::from_utf8(gn_val) {
                            if s.is_ascii() && !s.is_empty() { cert.san_dns.push(s); }
                        },
                        0x87 if gn_val.len() == 4 => cert.san_ips.push(gn_val.try_into().unwrap()),
                        0x87 if gn_val.len() == 16 => cert.san_ipv6.push(gn_val.try_into().unwrap()),
                        _ => {}
                    }
                }
            }
            OID_EXT_NAME_CONSTRAINTS => {
                // An anchor's own constraints are the root store's business.
                parse_name_constraints(ext_val, critical && !is_anchor, cert)?;
            }
            OID_EXT_AKI | OID_EXT_SKI | OID_EXT_CERT_POLICIES => {}
            _ if critical => return Err(X509Error::UnrecognizedCriticalExtension),
            _ => {}
        }
    }
    Ok(())
}

/// Constraints on DNS names and IP addresses are enforced. A `critical` one on any other kind of
/// name must not pass unseen: it refuses the certificate.
fn parse_name_constraints<'a>(ext_val: &'a [u8], critical: bool, cert: &mut ParsedCert<'a>) -> Result<(), X509Error> {
    let mut seq = der_expect_exact(ext_val, 0x30)?;
    while !seq.is_empty() {
        let (sub_tag, _, mut subtrees, next_sub) = der_read_strict(seq)?;
        seq = next_sub;
        let (dns, ips) = match sub_tag {
            0xA0 => (&mut cert.permitted_dns, &mut cert.permitted_ips),
            0xA1 => (&mut cert.excluded_dns, &mut cert.excluded_ips),
            _ => return Err(X509Error::MalformedDer),
        };
        while !subtrees.is_empty() {
            let (_, st, next_st) = der_expect(subtrees, 0x30)?;
            subtrees = next_st;
            let (base_tag, _, base_val, _) = der_read_strict(st)?;
            match base_tag {
                0x82 => {
                    let name = core::str::from_utf8(base_val).ok().filter(|s| s.is_ascii());
                    dns.push(name.ok_or(X509Error::MalformedDer)?);
                }
                0x87 if matches!(base_val.len(), 8 | 32) => ips.push(base_val),
                0x87 => return Err(X509Error::MalformedDer),
                _ if critical => return Err(X509Error::UnrecognizedCriticalExtension),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Parses a DER-encoded X.509 certificate with strict DER and critical-extension checks.
pub fn parse_cert(der: &[u8]) -> Result<ParsedCert<'_>, X509Error> {
    parse_cert_inner(der, false)
}

pub(crate) fn parse_anchor_cert(der: &[u8]) -> Result<ParsedCert<'_>, X509Error> {
    parse_cert_inner(der, true)
}

fn parse_cert_inner(der: &[u8], is_anchor: bool) -> Result<ParsedCert<'_>, X509Error> {
    let (_, cert_body, trailing) = der_expect(der, 0x30)?;
    if !trailing.is_empty() { return Err(X509Error::TrailingBytes); }
    let (tbs_der, mut tbs, after_tbs) = der_expect(cert_body, 0x30)?;
    let (outer_alg_tlv, outer_alg_body, after_alg) = der_expect(after_tbs, 0x30)?;
    let sig_bits = der_expect_exact(after_alg, 0x03)?;
    if sig_bits.is_empty() || sig_bits[0] != 0 { return Err(X509Error::MalformedDer); }
    let sig_bytes = &sig_bits[1..];
    let sig_alg = match parse_sig_alg(outer_alg_body) {
        Ok(a) => a,
        Err(X509Error::UnsupportedSigAlg) if is_anchor => SigAlg::RsaPkcs1Sha256,
        Err(e) => return Err(e),
    };
    let mut version = 0u64;
    if tbs.first() == Some(&0xA0) {
        let (_, ver_inner, rest) = der_expect(tbs, 0xA0)?;
        version = der_uint_u64(der_expect_exact(ver_inner, 0x02)?)?;
        if version > 2 { return Err(X509Error::UnsupportedVersion); }
        tbs = rest;
    }
    let (_, _, tbs) = der_expect(tbs, 0x02)?; // serialNumber
    let (tbs_alg_tlv, _, tbs) = der_expect(tbs, 0x30)?;
    if tbs_alg_tlv != outer_alg_tlv { return Err(X509Error::AlgMismatch); }
    let (issuer_der, _, tbs) = der_expect(tbs, 0x30)?;
    let (_, val_body, tbs) = der_expect(tbs, 0x30)?;
    let (nb_tag, _, nb_bytes, after_nb) = der_read_strict(val_body)?;
    let (na_tag, _, na_bytes, after_na) = der_read_strict(after_nb)?;
    if !after_na.is_empty() { return Err(X509Error::MalformedDer); }
    let (not_before, not_after) = (parse_time(nb_tag, nb_bytes)?, parse_time(na_tag, na_bytes)?);
    let (subject_der, _, tbs) = der_expect(tbs, 0x30)?;
    let (spki_der, _, mut tbs_tail) = der_expect(tbs, 0x30)?;
    let pub_key = parse_spki(spki_der)?;

    let mut cert = ParsedCert {
        raw_der: der, tbs_der, sig_alg, sig_bytes, issuer_der, subject_der,
        not_before, not_after, spki_der, pub_key, is_ca: false,
        path_len_constraint: None, key_usage: 0, has_key_usage: false,
        eku_server_auth: None, san_dns: Vec::new(), san_ips: Vec::new(),
        san_ipv6: Vec::new(), permitted_dns: Vec::new(), excluded_dns: Vec::new(), permitted_ips: Vec::new(), excluded_ips: Vec::new(),
    };
    while !tbs_tail.is_empty() {
        let (tag, _, inner, next) = der_read_strict(tbs_tail)?;
        tbs_tail = next;
        match tag {
            0x81 | 0x82 if version >= 1 => {}
            0xA3 if version == 2 => parse_extensions(inner, is_anchor, &mut cert)?,
            0x81 | 0x82 | 0xA3 => return Err(X509Error::UnsupportedVersion),
            _ => return Err(X509Error::MalformedDer),
        }
    }
    if is_anchor && version == 0 { cert.is_ca = true; }
    Ok(cert)
}

pub fn verify_cert_signature(cert: &ParsedCert<'_>, issuer_key: &SubjectPublicKey<'_>) -> bool {
    match (cert.sig_alg, issuer_key) {
        (SigAlg::EcdsaP256Sha256, SubjectPublicKey::P256(pt)) => {
            crypto::ecdsa_raw_from_der(cert.sig_bytes).is_some_and(|raw| crypto::p256_verify(pt, cert.tbs_der, &raw))
        }
        (SigAlg::EcdsaP384Sha384, SubjectPublicKey::P384(pt)) => {
            p384_ecdsa_verify_der(*pt, &sha384(cert.tbs_der), cert.sig_bytes)
        }
        (SigAlg::RsaPkcs1Sha256, SubjectPublicKey::Rsa { n, e }) => rsa_pkcs1_verify(n, e, HashAlg::Sha256, &sha256(cert.tbs_der), cert.sig_bytes),
        (SigAlg::RsaPkcs1Sha384, SubjectPublicKey::Rsa { n, e }) => rsa_pkcs1_verify(n, e, HashAlg::Sha384, &sha384(cert.tbs_der), cert.sig_bytes),
        (SigAlg::RsaPkcs1Sha512, SubjectPublicKey::Rsa { n, e }) => rsa_pkcs1_verify(n, e, HashAlg::Sha512, &sha512(cert.tbs_der), cert.sig_bytes),
        (SigAlg::RsaPssSha256, SubjectPublicKey::Rsa { n, e }) => rsa_pss_verify(n, e, HashAlg::Sha256, &sha256(cert.tbs_der), cert.sig_bytes),
        (SigAlg::RsaPssSha384, SubjectPublicKey::Rsa { n, e }) => rsa_pss_verify(n, e, HashAlg::Sha384, &sha384(cert.tbs_der), cert.sig_bytes),
        (SigAlg::RsaPssSha512, SubjectPublicKey::Rsa { n, e }) => rsa_pss_verify(n, e, HashAlg::Sha512, &sha512(cert.tbs_der), cert.sig_bytes),
        (SigAlg::MlDsa(set), SubjectPublicKey::MlDsa(key_set, key)) if set == *key_set => set.verify(key, cert.tbs_der, cert.sig_bytes),
        _ => false,
    }
}

fn dns_pattern_matches(pattern: &str, host: &str) -> bool {
    if !pattern.is_ascii() || !host.is_ascii() || pattern.is_empty() || host.is_empty() {
        return false;
    }
    if let Some(rest) = pattern.strip_prefix("*.") {
        if rest.contains('*') || !rest.contains('.') || rest.starts_with('.') || rest.ends_with('.') {
            return false;
        }
        let Some((first_label, host_rest)) = host.split_once('.') else { return false };
        !first_label.is_empty() && host_rest.eq_ignore_ascii_case(rest)
    } else if pattern.contains('*') {
        false
    } else {
        pattern.eq_ignore_ascii_case(host)
    }
}

/// Strict SAN-only hostname / IP literal verification (RFC 6125 / RFC 9525; never CN).
pub fn verify_hostname(cert: &ParsedCert<'_>, server_name: &str) -> Result<(), X509Error> {
    let trimmed = server_name.strip_suffix('.').unwrap_or(server_name);
    if trimmed.is_empty() { return Err(X509Error::HostnameMismatch); }
    let ip_cand = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(trimmed);
    if let Ok(v4) = ip_cand.parse::<Ipv4Addr>() {
        return if cert.san_ips.contains(&v4.octets()) { Ok(()) } else { Err(X509Error::HostnameMismatch) };
    }
    if let Ok(v6) = ip_cand.parse::<Ipv6Addr>() {
        return if cert.san_ipv6.contains(&v6.octets()) { Ok(()) } else { Err(X509Error::HostnameMismatch) };
    }
    for &pat in &cert.san_dns {
        if dns_pattern_matches(pat.strip_suffix('.').unwrap_or(pat), trimmed) {
            return Ok(());
        }
    }
    Err(X509Error::HostnameMismatch)
}

fn dns_subtree_match(name: &str, constraint: &str) -> bool {
    let name_lc = name.strip_prefix("*.").unwrap_or(name).to_ascii_lowercase();
    let c_lc = constraint.to_ascii_lowercase();
    if c_lc.is_empty() { return true; }
    if c_lc.starts_with('.') {
        name_lc.ends_with(&c_lc)
    } else {
        name_lc == c_lc
            || (name_lc.len() > c_lc.len()
                && name_lc.ends_with(&c_lc)
                && name_lc.as_bytes()[name_lc.len() - c_lc.len() - 1] == b'.')
    }
}

fn ip_subtree_match(ip: &[u8], subtree: &[u8]) -> bool {
    let (net, mask) = subtree.split_at(subtree.len() / 2);
    net.len() == ip.len() && ip.iter().zip(net).zip(mask).all(|((ip, net), mask)| (ip ^ net) & mask == 0)
}

fn check_name_constraints(ca: &ParsedCert<'_>, leaf: &ParsedCert<'_>) -> Result<(), X509Error> {
    if !ca.excluded_dns.is_empty()
        && leaf.san_dns.iter().any(|&d| ca.excluded_dns.iter().any(|&ex| dns_subtree_match(d, ex)))
    {
        return Err(X509Error::NameConstraintViolated);
    }
    if !ca.permitted_dns.is_empty()
        && leaf.san_dns.iter().any(|&d| !ca.permitted_dns.iter().any(|&p| dns_subtree_match(d, p)))
    {
        return Err(X509Error::NameConstraintViolated);
    }
    let within = |ip: &[u8], subtrees: &[&[u8]]| subtrees.iter().any(|s| ip_subtree_match(ip, s));
    let ips = || leaf.san_ips.iter().map(|ip| &ip[..]).chain(leaf.san_ipv6.iter().map(|ip| &ip[..]));
    if ips().any(|ip| within(ip, &ca.excluded_ips) || (!ca.permitted_ips.is_empty() && !within(ip, &ca.permitted_ips))) {
        return Err(X509Error::NameConstraintViolated);
    }
    Ok(())
}

fn check_time(not_before: u64, not_after: u64, now: u64) -> Result<(), X509Error> {
    if now < not_before { Err(X509Error::NotYetValid { not_before, now }) }
    else if now > not_after { Err(X509Error::Expired { not_after, now }) }
    else { Ok(()) }
}

/// Verifies an X.509 certificate chain (`chain_der[0]` is leaf) against `roots`, `server_name`,
/// and `now_utc_secs`. Returns the verified `ParsedCert` of the leaf on success.
pub fn verify_chain<'a>(
    chain_der: &[&'a [u8]],
    server_name: &str,
    now_utc_secs: u64,
    roots: &RootStore,
) -> Result<ParsedCert<'a>, X509Error> {
    let leaf_der = *chain_der.first().ok_or(X509Error::MalformedDer)?;
    let leaf = parse_cert(leaf_der)?;
    check_time(leaf.not_before, leaf.not_after, now_utc_secs)?;
    verify_hostname(&leaf, server_name)?;
    if leaf.eku_server_auth == Some(false) { return Err(X509Error::MissingServerAuthEku); }
    if leaf.has_key_usage && (leaf.key_usage & KEY_USAGE_DIGITAL_SIGNATURE) == 0 {
        return Err(X509Error::MissingKeyUsage);
    }
    let intermediates: Vec<ParsedCert<'a>> = chain_der[1..].iter().filter_map(|d| parse_cert(d).ok()).collect();
    let mut used = vec![false; intermediates.len()];
    let mut best_err = X509Error::UnknownIssuer;
    if build_path(&leaf, &leaf, &intermediates, &mut used, 0, now_utc_secs, roots, &mut best_err) {
        Ok(leaf)
    } else {
        Err(best_err)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_path(
    cur: &ParsedCert<'_>,
    leaf: &ParsedCert<'_>,
    intermediates: &[ParsedCert<'_>],
    used: &mut [bool],
    intermediates_below: usize,
    now: u64,
    roots: &RootStore,
    best_err: &mut X509Error,
) -> bool {
    let mut anchors = Vec::new();
    roots.find_by_subject_hash(&sha256(cur.issuer_der), &mut anchors);
    for anchor in anchors {
        if let Err(e) = check_time(anchor.not_before, anchor.not_after, now) { *best_err = e; continue; }
        let Ok(anchor_key) = parse_spki(anchor.spki_der) else { continue };
        if verify_cert_signature(cur, &anchor_key) { return true; }
        *best_err = X509Error::BadSignature;
    }
    if intermediates_below + 1 >= MAX_CHAIN_DEPTH {
        *best_err = X509Error::ChainTooDeep;
        return false;
    }
    for i in 0..intermediates.len() {
        if used[i] || intermediates[i].subject_der != cur.issuer_der { continue; }
        let cand = &intermediates[i];
        if let Err(e) = check_time(cand.not_before, cand.not_after, now) { *best_err = e; continue; }
        if !cand.is_ca { *best_err = X509Error::NotACa; continue; }
        if cand.has_key_usage && (cand.key_usage & KEY_USAGE_KEY_CERT_SIGN) == 0 { *best_err = X509Error::MissingKeyUsage; continue; }
        if cand.eku_server_auth == Some(false) { *best_err = X509Error::MissingServerAuthEku; continue; }
        if cand.path_len_constraint.is_some_and(|m| intermediates_below > m as usize) { *best_err = X509Error::PathLenExceeded; continue; }
        if let Err(e) = check_name_constraints(cand, leaf) { *best_err = e; continue; }
        if !verify_cert_signature(cur, &cand.pub_key) { *best_err = X509Error::BadSignature; continue; }
        used[i] = true;
        if build_path(cand, leaf, intermediates, used, intermediates_below + 1, now, roots, best_err) {
            return true;
        }
        used[i] = false;
    }
    false
}

#[cfg(test)]
pub(crate) mod test_certs {
    use crate::crypto::{self, der_tlv};
    use crate::p384::{p384_ecdsa_der_from_raw, p384_public_from_secret, p384_sign_rfc6979};
    use crate::rsa::{rsa_pkcs1_sign_for_test, HashAlg};

    fn der_seq(parts: &[&[u8]]) -> Vec<u8> { der_tlv(0x30, &parts.concat()) }

    fn der_uint(bytes: &[u8]) -> Vec<u8> {
        let skip = bytes.iter().take_while(|&&b| b == 0).count().min(bytes.len().saturating_sub(1));
        let trimmed = if bytes.is_empty() { &[0u8][..] } else { &bytes[skip..] };
        let mut c = Vec::with_capacity(trimmed.len() + 1);
        if trimmed[0] & 0x80 != 0 { c.push(0); }
        c.extend_from_slice(trimmed);
        der_tlv(0x02, &c)
    }

    fn der_bits(bytes: &[u8]) -> Vec<u8> {
        let mut c = Vec::with_capacity(bytes.len() + 1);
        c.push(0);
        c.extend_from_slice(bytes);
        der_tlv(0x03, &c)
    }

    pub fn der_cn(cn: &str) -> Vec<u8> {
        der_seq(&[&der_tlv(0x31, &der_seq(&[&[0x06, 0x03, 0x55, 0x04, 0x03], &der_tlv(0x0C, cn.as_bytes())]))])
    }

    pub fn spki_p256(pub65: &[u8; 65]) -> Vec<u8> {
        der_seq(&[&der_seq(&[&[0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01], &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]]), &der_bits(pub65)])
    }

    pub fn spki_p384(pub97: &[u8; 97]) -> Vec<u8> {
        der_seq(&[&der_seq(&[&[0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01], &[0x06, 0x05, 0x2B, 0x81, 0x04, 0x00, 0x22]]), &der_bits(pub97)])
    }

    pub fn spki_rsa(n: &[u8], e: &[u8]) -> Vec<u8> {
        let rsa_pub = der_seq(&[&der_uint(n), &der_uint(e)]);
        der_seq(&[&der_seq(&[&[0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01], &[0x05, 0x00]]), &der_bits(&rsa_pub)])
    }

    pub enum Signer<'a> { P256(&'a [u8; 32]), P384(&'a [u8; 48]), RsaSha256 { n: &'a [u8], d: &'a [u8] } }

    pub struct CertSpec<'a> {
        pub serial: u8,
        pub issuer_cn: &'a str,
        pub subject_cn: &'a str,
        pub not_before: &'a [u8],
        pub not_after: &'a [u8],
        pub spki: Vec<u8>,
        pub is_ca: bool,
        pub path_len: Option<u8>,
        pub key_usage_byte: u8,
        pub san_dns: &'a [&'a str],
        pub san_ips: &'a [[u8; 4]],
        pub excluded_dns: &'a [&'a str],
        pub unknown_critical_ext: bool,
    }

    pub fn build_cert(spec: &CertSpec<'_>, signer: &Signer<'_>) -> Vec<u8> {
        let alg_id = match signer {
            Signer::P256(_) => der_seq(&[&[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02]]),
            Signer::P384(_) => der_seq(&[&[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x03]]),
            Signer::RsaSha256 { .. } => der_seq(&[&[0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B], &[0x05, 0x00]]),
        };
        let crit = [0x01, 0x01, 0xFF];
        let mut exts = Vec::new();
        let mut bc_inner = Vec::new();
        if spec.is_ca { bc_inner.extend_from_slice(&crit); }
        if let Some(pl) = spec.path_len { bc_inner.extend_from_slice(&der_tlv(0x02, &[pl])); }
        exts.push(der_seq(&[&[0x06, 0x03, 0x55, 0x1D, 0x13], &crit, &der_tlv(0x04, &der_tlv(0x30, &bc_inner))]));
        exts.push(der_seq(&[&[0x06, 0x03, 0x55, 0x1D, 0x0F], &crit, &der_tlv(0x04, &[0x03, 0x02, 0x00, spec.key_usage_byte])]));
        if !spec.is_ca {
            exts.push(der_seq(&[&[0x06, 0x03, 0x55, 0x1D, 0x25], &der_tlv(0x04, &der_seq(&[&[0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]]))]));
        }
        if !spec.san_dns.is_empty() || !spec.san_ips.is_empty() {
            let mut gns = Vec::new();
            for dns in spec.san_dns { gns.extend_from_slice(&der_tlv(0x82, dns.as_bytes())); }
            for ip in spec.san_ips { gns.extend_from_slice(&der_tlv(0x87, ip)); }
            exts.push(der_seq(&[&[0x06, 0x03, 0x55, 0x1D, 0x11], &der_tlv(0x04, &der_tlv(0x30, &gns))]));
        }
        if !spec.excluded_dns.is_empty() {
            let mut subtrees = Vec::new();
            for ex in spec.excluded_dns { subtrees.extend_from_slice(&der_seq(&[&der_tlv(0x82, ex.as_bytes())])); }
            exts.push(der_seq(&[&[0x06, 0x03, 0x55, 0x1D, 0x1E], &crit, &der_tlv(0x04, &der_seq(&[&der_tlv(0xA1, &subtrees)]))]));
        }
        if spec.unknown_critical_ext {
            exts.push(der_seq(&[&[0x06, 0x04, 0x2A, 0x03, 0x04, 0x05], &crit, &der_tlv(0x04, &[0x05, 0x00])]));
        }
        let exts_concat: Vec<u8> = exts.into_iter().flatten().collect();
        let validity = der_seq(&[&der_tlv(0x17, spec.not_before), &der_tlv(0x17, spec.not_after)]);
        let tbs = der_seq(&[
            &der_tlv(0xA0, &der_tlv(0x02, &[2])), &der_uint(&[spec.serial]), &alg_id,
            &der_cn(spec.issuer_cn), &validity, &der_cn(spec.subject_cn), &spec.spki,
            &der_tlv(0xA3, &der_tlv(0x30, &exts_concat)),
        ]);
        let sig = match signer {
            Signer::P256(d) => crypto::ecdsa_der_from_raw(&crypto::p256_sign_rfc6979(d, &tbs).unwrap()),
            Signer::P384(d) => p384_ecdsa_der_from_raw(&p384_sign_rfc6979(d, &tbs).unwrap()),
            Signer::RsaSha256 { n, d } => rsa_pkcs1_sign_for_test(n, d, HashAlg::Sha256, &crypto::sha256(&tbs)),
        };
        der_seq(&[&tbs, &alg_id, &der_bits(&sig)])
    }

    pub fn p384_pub(d: &[u8; 48]) -> [u8; 97] { p384_public_from_secret(d).unwrap() }
}

#[cfg(test)]
mod tests {
    use super::test_certs::*;
    use super::*;

    const NOW_2026: u64 = 1_796_601_600; // 2026-12-07T00:00:00Z

    fn ca_spec<'a>(serial: u8, iss: &'a str, sub: &'a str, spki: Vec<u8>, is_ca: bool, path_len: Option<u8>, excl: &'a [&'a str]) -> CertSpec<'a> {
        CertSpec { serial, issuer_cn: iss, subject_cn: sub, not_before: b"240101000000Z", not_after: b"350101000000Z", spki, is_ca, path_len, key_usage_byte: 0x04, san_dns: &[], san_ips: &[], excluded_dns: excl, unknown_critical_ext: false }
    }

    #[test]
    fn x509_chain_time_hostname_and_constraints() {
        let (root_d, inter_d, leaf_d) = ([0x11u8; 48], [0x22u8; 32], [0x33u8; 32]);
        let root_pub = p384_pub(&root_d);
        let inter_pub = crypto::p256_public_from_secret(&inter_d).unwrap();
        let leaf_pub = crypto::p256_public_from_secret(&leaf_d).unwrap();

        let root_der = build_cert(&ca_spec(1, "Test Root CA", "Test Root CA", spki_p384(&root_pub), true, Some(1), &[]), &Signer::P384(&root_d));
        let inter_der = build_cert(&ca_spec(2, "Test Root CA", "Test Inter CA", spki_p256(&inter_pub), true, Some(0), &[]), &Signer::P384(&root_d));
        let leaf_der = build_cert(&CertSpec {
            serial: 3, issuer_cn: "Test Inter CA", subject_cn: "ignored-cn.example.org",
            not_before: b"250101000000Z", not_after: b"280101000000Z", spki: spki_p256(&leaf_pub),
            is_ca: false, path_len: None, key_usage_byte: 0x80, san_dns: &["*.example.com"],
            san_ips: &[[192, 0, 2, 10]], excluded_dns: &[], unknown_critical_ext: false,
        }, &Signer::P256(&inter_d));

        let mut roots = RootStore::empty();
        roots.add_cert_der(&root_der).unwrap();

        // Valid 3-cert chain + wildcard + IP SAN; reject multi-label, apex, CN-only.
        assert!(verify_chain(&[&leaf_der, &inter_der], "www.example.com", NOW_2026, &roots).is_ok());
        assert!(verify_chain(&[&leaf_der, &inter_der], "192.0.2.10", NOW_2026, &roots).is_ok());
        assert_eq!(verify_chain(&[&leaf_der, &inter_der], "a.b.example.com", NOW_2026, &roots).unwrap_err(), X509Error::HostnameMismatch);
        assert_eq!(verify_chain(&[&leaf_der, &inter_der], "example.com", NOW_2026, &roots).unwrap_err(), X509Error::HostnameMismatch);
        assert_eq!(verify_chain(&[&leaf_der, &inter_der], "ignored-cn.example.org", NOW_2026, &roots).unwrap_err(), X509Error::HostnameMismatch);

        // Expired & NotYetValid.
        assert!(matches!(verify_chain(&[&leaf_der, &inter_der], "www.example.com", 1_900_000_000, &roots), Err(X509Error::Expired { .. })));
        assert!(matches!(verify_chain(&[&leaf_der, &inter_der], "www.example.com", 1_700_000_000, &roots), Err(X509Error::NotYetValid { .. })));

        // Non-CA intermediate rejected.
        let non_ca = build_cert(&ca_spec(4, "Test Root CA", "Test Inter CA", spki_p256(&inter_pub), false, None, &[]), &Signer::P384(&root_d));
        assert_eq!(verify_chain(&[&leaf_der, &non_ca], "www.example.com", NOW_2026, &roots).unwrap_err(), X509Error::NotACa);

        // pathLen=0 exceeded.
        let sub_d = [0x44u8; 32];
        let sub_pub = crypto::p256_public_from_secret(&sub_d).unwrap();
        let sub_inter = build_cert(&ca_spec(5, "Test Inter CA", "Sub Inter CA", spki_p256(&sub_pub), true, None, &[]), &Signer::P256(&inter_d));
        let sub_leaf = build_cert(&CertSpec {
            serial: 6, issuer_cn: "Sub Inter CA", subject_cn: "sub", not_before: b"250101000000Z", not_after: b"280101000000Z",
            spki: spki_p256(&leaf_pub), is_ca: false, path_len: None, key_usage_byte: 0x80,
            san_dns: &["ok.example.com"], san_ips: &[], excluded_dns: &[], unknown_critical_ext: false,
        }, &Signer::P256(&sub_d));
        assert_eq!(verify_chain(&[&sub_leaf, &sub_inter, &inter_der], "ok.example.com", NOW_2026, &roots).unwrap_err(), X509Error::PathLenExceeded);

        // Unknown critical extension rejected.
        let crit_leaf = build_cert(&CertSpec {
            serial: 7, issuer_cn: "Test Inter CA", subject_cn: "crit", not_before: b"250101000000Z", not_after: b"280101000000Z",
            spki: spki_p256(&leaf_pub), is_ca: false, path_len: None, key_usage_byte: 0x80,
            san_dns: &["crit.example.com"], san_ips: &[], excluded_dns: &[], unknown_critical_ext: true,
        }, &Signer::P256(&inter_d));
        assert_eq!(verify_chain(&[&crit_leaf, &inter_der], "crit.example.com", NOW_2026, &roots).unwrap_err(), X509Error::UnrecognizedCriticalExtension);

        // NameConstraints excluded subtree rejected.
        let nc_inter = build_cert(&ca_spec(8, "Test Root CA", "Test Inter CA", spki_p256(&inter_pub), true, Some(0), &["example.com"]), &Signer::P384(&root_d));
        assert_eq!(verify_chain(&[&leaf_der, &nc_inter], "www.example.com", NOW_2026, &roots).unwrap_err(), X509Error::NameConstraintViolated);

        // IP constraints hold for the leaf's 192.0.2.10; a kind nobody enforces refuses the CA.
        let leaf = parse_cert(&leaf_der).unwrap();
        let subtrees = |kind, bases: &[(u8, &[u8])]| {
            let list: Vec<u8> = bases.iter().flat_map(|(tag, base)| crypto::der_tlv(0x30, &crypto::der_tlv(*tag, base))).collect();
            crypto::der_tlv(0x30, &crypto::der_tlv(kind, &list))
        };
        let check = |ext: &[u8], critical| {
            let mut ca = parse_cert(&inter_der)?;
            parse_name_constraints(ext, critical, &mut ca)?;
            check_name_constraints(&ca, &leaf)
        };
        let (inside, outside) = ([192, 0, 2, 0, 255, 255, 255, 0], [198, 51, 100, 0, 255, 255, 255, 0]);
        let violated = Err(X509Error::NameConstraintViolated);
        assert_eq!(check(&subtrees(0xA0, &[(0x87, &outside), (0x87, &inside)]), true), Ok(()));
        assert_eq!(check(&subtrees(0xA0, &[(0x87, &outside)]), true), violated);
        assert_eq!(check(&subtrees(0xA0, &[(0x87, &[0; 32])]), true), violated, "IPv6 permits no IPv4 address");
        assert_eq!(check(&subtrees(0xA1, &[(0x87, &inside)]), true), violated);
        assert_eq!(check(&subtrees(0xA1, &[(0x87, &outside)]), true), Ok(()));
        assert_eq!(check(&subtrees(0xA0, &[(0x87, &inside[..4])]), true), Err(X509Error::MalformedDer));
        let mail = subtrees(0xA0, &[(0x81, b"example.com")]);
        assert_eq!(check(&mail, true), Err(X509Error::UnrecognizedCriticalExtension));
        assert_eq!(check(&mail, false), Ok(()));

        // RSA-2048 signed chain verification.
        let (n, e, d) = crate::rsa::tests::test_rsa2048_key();
        let rsa_root = build_cert(&ca_spec(9, "RSA Root", "RSA Root", spki_rsa(&n, &e), true, Some(0), &[]), &Signer::RsaSha256 { n: &n, d: &d });
        let rsa_leaf = build_cert(&CertSpec {
            serial: 10, issuer_cn: "RSA Root", subject_cn: "rsa", not_before: b"250101000000Z", not_after: b"280101000000Z",
            spki: spki_rsa(&n, &e), is_ca: false, path_len: None, key_usage_byte: 0x80,
            san_dns: &["rsa.example.net"], san_ips: &[], excluded_dns: &[], unknown_critical_ext: false,
        }, &Signer::RsaSha256 { n: &n, d: &d });
        let mut rsa_roots = RootStore::empty();
        rsa_roots.add_cert_der(&rsa_root).unwrap();
        assert!(verify_chain(&[&rsa_leaf], "rsa.example.net", NOW_2026, &rsa_roots).is_ok());
    }
}
