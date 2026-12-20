use crate::*;
use makepad_base64::{base64_decode, base64_encode, BASE64_URL_SAFE};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyFormat {
    Raw,
    /// `raw` for secret keys only.
    RawSecret,
    /// `raw` for public keys only.
    RawPublic,
    /// The seed of a post-quantum private key.
    RawSeed,
    Jwk,
    Spki,
    Pkcs8,
}
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct JsonWebKey {
    pub fields: BTreeMap<String, String>,
    pub ext: Option<bool>,
    pub key_ops: Option<KeyUsages>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportData {
    Bytes(Vec<u8>),
    Jwk(JsonWebKey),
}
pub type ExportData = ImportData;

const EC_OID: &[u8] = &[42, 134, 72, 206, 61, 2, 1];
const P256_OID: &[u8] = &[42, 134, 72, 206, 61, 3, 1, 7];
const P384_OID: &[u8] = &[43, 129, 4, 0, 34];
const RSA_OID: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 1, 1];
const P521_OID: &[u8] = &[43, 129, 4, 0, 35];
fn curve_oid(c: NamedCurve) -> &'static [u8] {
    match c {
        NamedCurve::P256 => P256_OID,
        NamedCurve::P384 => P384_OID,
        NamedCurve::P521 => P521_OID,
    }
}
fn okp_oid(c: OkpCurve) -> [u8; 3] {
    [43, 101, c.arc()]
}

fn tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let n = value.len();
    let mut out = vec![tag];
    if n < 128 {
        out.push(n as u8)
    } else {
        let be = n.to_be_bytes();
        let len = strip(&be);
        out.push(128 | len.len() as u8);
        out.extend_from_slice(len);
    }
    out.extend_from_slice(value);
    out
}
fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}
fn strip(b: &[u8]) -> &[u8] {
    &b[b.iter().position(|v| *v != 0).unwrap_or(b.len())..]
}
fn uint(b: &[u8]) -> Vec<u8> {
    let b = strip(b);
    if b.is_empty() || b[0] & 128 != 0 {
        tlv(2, &[&[0], b].concat())
    } else {
        tlv(2, b)
    }
}
fn bit_string(b: &[u8]) -> Vec<u8> {
    tlv(3, &[&[0], b].concat())
}
struct Der<'a>(&'a [u8]);
impl<'a> Der<'a> {
    fn take(&mut self, tag: u8) -> Result<&'a [u8]> {
        let [actual, first, rest @ ..] = self.0 else { return Err(DATA) };
        if *actual != tag {
            return Err(DATA);
        }
        let (n, body) = if *first < 128 {
            (usize::from(*first), rest)
        } else {
            let count = usize::from(first & 127);
            if count == 0 || count > size_of::<usize>() {
                return Err(DATA);
            }
            let (len, rest) = rest.split_at_checked(count).ok_or(DATA)?;
            let n = len.iter().fold(0usize, |acc, b| (acc << 8) | usize::from(*b));
            if len[0] == 0 || n < 128 {
                return Err(DATA);
            }
            (n, rest)
        };
        let (value, tail) = body.split_at_checked(n).ok_or(DATA)?;
        self.0 = tail;
        Ok(value)
    }
    fn integer(&mut self) -> Result<&'a [u8]> {
        let b = self.take(2)?;
        if b.is_empty() || b[0] & 128 != 0 || (b.len() > 1 && b[0] == 0 && b[1] & 128 == 0) {
            return Err(DATA);
        }
        Ok(if b.len() > 1 && b[0] == 0 { &b[1..] } else { b })
    }
    fn end(&self) -> Result<()> {
        self.0.is_empty().then_some(()).ok_or(DATA)
    }
    fn only(b: &'a [u8], tag: u8) -> Result<Der<'a>> {
        let mut d = Self(b);
        let inner = d.take(tag)?;
        d.end()?;
        Ok(Self(inner))
    }
    fn bits(&mut self) -> Result<&'a [u8]> {
        self.take(3)?.strip_prefix(&[0]).ok_or(DATA)
    }
}
impl JsonWebKey {
    fn text(&self, key: &str) -> Result<&str> {
        self.fields.get(key).map(String::as_str).ok_or(DATA)
    }
    fn set(&mut self, key: &str, val: &str) {
        self.fields.insert(key.into(), val.into());
    }
    fn encode(&mut self, key: &str, bytes: &[u8]) {
        self.set(key, &b64(bytes))
    }
    fn decode(&self, key: &str) -> Result<Vec<u8>> {
        let s = self.text(key)?;
        if s.len() > MAX_BYTES {
            return Err(OP);
        }
        let mut padded = s.as_bytes().to_vec();
        padded.resize(s.len().next_multiple_of(4), b'=');
        let b = base64_decode(&padded).map_err(|_| DATA)?;
        if b64(&b) != s {
            return Err(DATA);
        }
        Ok(b)
    }
}
fn b64(b: &[u8]) -> String {
    String::from_utf8(base64_encode(b, &BASE64_URL_SAFE)).unwrap().trim_end_matches('=').to_string()
}
fn jose(alg: &KeyAlgorithm) -> Option<String> {
    let suffix = |h: HashAlg| if h == HashAlg::Sha1 { "1".to_string() } else { (h.bytes() * 8).to_string() };
    Some(match alg {
        KeyAlgorithm::Aes { mode, length_bits } => format!(
            "A{length_bits}{}",
            match mode {
                AesMode::Gcm => "GCM",
                AesMode::Cbc => "CBC",
                AesMode::Kw => "KW",
                AesMode::Ctr => "CTR",
                AesMode::Ocb => "OCB",
            }
        ),
        KeyAlgorithm::ChaCha20Poly1305 => "C20P".into(),
        KeyAlgorithm::Kmac { strength, .. } => format!("K{strength}"),
        KeyAlgorithm::Okp { curve } if curve.signs() => curve.name().into(),
        KeyAlgorithm::Pq { kind } => kind.name().into(),
        KeyAlgorithm::Hmac { hash, .. } => format!("HS{}", suffix(*hash)),
        KeyAlgorithm::Rsa { kind, hash, .. } => match kind {
            RsaAlgKind::Oaep if *hash == HashAlg::Sha1 => "RSA-OAEP".into(),
            RsaAlgKind::Oaep => format!("RSA-OAEP-{}", suffix(*hash)),
            RsaAlgKind::Pss => format!("PS{}", suffix(*hash)),
            RsaAlgKind::Pkcs1 => format!("RS{}", suffix(*hash)),
        },
        _ => return None,
    })
}
fn algorithm_id(alg: &KeyAlgorithm) -> Result<Vec<u8>> {
    match alg {
        KeyAlgorithm::Rsa { .. } => Ok(seq(&[tlv(6, RSA_OID), tlv(5, &[])])),
        KeyAlgorithm::Ec { curve, .. } => Ok(seq(&[tlv(6, EC_OID), tlv(6, curve_oid(*curve))])),
        KeyAlgorithm::Okp { curve } => Ok(seq(&[tlv(6, &okp_oid(*curve))])),
        KeyAlgorithm::Pq { kind } => Ok(seq(&[tlv(6, &kind.oid().ok_or(ACCESS)?)])),
        _ => Err(ACCESS),
    }
}
fn raw_public(curve: NamedCurve, q: &[u8]) -> Result<KeyMaterial> {
    Ok(KeyMaterial::EcPublic { curve, point_uncompressed: ec::uncompressed(curve, q)? })
}
fn raw_private(curve: NamedCurve, d: &[u8], q: Option<&[u8]>) -> Result<KeyMaterial> {
    let computed = ec::public(curve, d)?;
    if let Some(q) = q {
        if !ct_eq(&ec::uncompressed(curve, q)?, &computed) {
            return Err(DATA);
        }
    }
    Ok(KeyMaterial::EcPrivate { curve, d: SecretBytes(d.to_vec()), pub_uncompressed: computed })
}
/// The `privateKey` of an ML-KEM or ML-DSA PKCS#8: a seed, or the seed with the expanded
/// key it stands for. An expanded key on its own cannot be turned back into a seed.
fn pq_private(kind: PqKind, payload: &[u8]) -> Result<KeyMaterial> {
    let mut der = Der(payload);
    let seed = match payload.first() {
        Some(0x80) => der.take(0x80)?,
        Some(0x30) => {
            let mut both = Der(der.take(0x30)?);
            let seed = both.take(4)?;
            let expanded = both.take(4)?;
            both.end()?;
            if seed.len() != kind.seed_len() || kind.expanded(seed).as_deref() != Some(expanded) {
                return Err(DATA);
            }
            seed
        }
        Some(4) if Some(der.take(4)?.len()) == kind.expanded_len() => {
            der.end()?;
            return Err(CryptoError::NotSupported("A private key without its seed"));
        }
        _ => return Err(DATA),
    };
    der.end()?;
    pq_from_seed(kind, seed, None)
}
fn pq_from_seed(kind: PqKind, seed: &[u8], public: Option<&[u8]>) -> Result<KeyMaterial> {
    let computed = pq::public(kind, seed)?;
    if public.is_some_and(|p| p != computed) {
        return Err(DATA);
    }
    Ok(KeyMaterial::PqPrivate { seed: SecretBytes(seed.to_vec()), public: computed })
}
fn pq_public(kind: PqKind, public: &[u8]) -> Result<KeyMaterial> {
    kind.check_public(public)?;
    Ok(KeyMaterial::PqPublic { public: public.to_vec() })
}
fn decode_der(format: KeyFormat, data: &[u8], alg: &KeyAlgorithm) -> Result<KeyMaterial> {
    let mut der = Der::only(data, 0x30)?;
    if format == KeyFormat::Pkcs8 && der.integer()? != [0] {
        return Err(DATA);
    }
    let mut id = Der(der.take(0x30)?);
    let oid = id.take(6)?;
    let private = format == KeyFormat::Pkcs8;
    let payload = if private { der.take(4)? } else { der.bits()? };
    der.end()?;
    match alg {
        KeyAlgorithm::Rsa { .. } if oid == RSA_OID => {
            if !id.take(5)?.is_empty() {
                return Err(DATA);
            }
            id.end()?;
            let mut s = Der::only(payload, 0x30)?;
            if private && s.integer()? != [0] {
                return Err(DATA);
            }
            let n = s.integer()?.to_vec();
            let e = s.integer()?.to_vec();
            let key = if private {
                let mut next = || s.integer().map(|b| SecretBytes(b.to_vec()));
                KeyMaterial::RsaPrivate {
                    n,
                    e,
                    d: next()?,
                    p: next()?,
                    q: next()?,
                    dp: next()?,
                    dq: next()?,
                    qi: next()?,
                }
            } else {
                KeyMaterial::RsaPublic { n, e }
            };
            s.end()?;
            Ok(key)
        }
        KeyAlgorithm::Ec { curve, .. } if oid == EC_OID => {
            if id.take(6)? != curve_oid(*curve) {
                return Err(DATA);
            }
            id.end()?;
            if !private {
                return raw_public(*curve, payload);
            }
            let mut s = Der::only(payload, 0x30)?;
            if s.integer()? != [1] {
                return Err(DATA);
            }
            let d = s.take(4)?;
            if s.0.first() == Some(&0xa0) && Der::only(s.take(0xa0)?, 6)?.0 != curve_oid(*curve) {
                return Err(DATA);
            }
            let q = if s.0.first() == Some(&0xa1) {
                let mut explicit = Der(s.take(0xa1)?);
                let q = explicit.bits()?;
                explicit.end()?;
                Some(q)
            } else {
                None
            };
            s.end()?;
            raw_private(*curve, d, q)
        }
        KeyAlgorithm::Pq { kind } if kind.oid().is_some_and(|expected| oid == expected) => {
            id.end()?;
            if private {
                pq_private(*kind, payload)
            } else {
                pq_public(*kind, payload)
            }
        }
        KeyAlgorithm::Okp { curve } if oid == okp_oid(*curve) => {
            id.end()?;
            if private {
                okp::private(*curve, Der::only(payload, 4)?.0, None)
            } else {
                okp::public(*curve, payload)
            }
        }
        _ => Err(DATA),
    }
}
fn decode_jwk(j: &JsonWebKey, alg: &KeyAlgorithm) -> Result<KeyMaterial> {
    match (alg, j.text("kty")?) {
        (
            KeyAlgorithm::Aes { .. }
            | KeyAlgorithm::ChaCha20Poly1305
            | KeyAlgorithm::Hmac { .. }
            | KeyAlgorithm::Kmac { .. },
            "oct",
        ) => {
            Ok(KeyMaterial::Secret(SecretBytes(j.decode("k")?)))
        }
        (KeyAlgorithm::Pq { kind }, "AKP") if j.text("alg")? == kind.name() => {
            let public = j.decode("pub")?;
            if j.fields.contains_key("priv") {
                pq_from_seed(*kind, &j.decode("priv")?, Some(&public))
            } else {
                pq_public(*kind, &public)
            }
        }
        (KeyAlgorithm::Okp { curve }, "OKP") if j.text("crv")? == curve.name() => {
            let x = j.decode("x")?;
            if j.fields.contains_key("d") {
                okp::private(*curve, &j.decode("d")?, Some(&x))
            } else {
                okp::public(*curve, &x)
            }
        }
        (KeyAlgorithm::Ec { curve, .. }, "EC") if j.text("crv")? == curve.name() => {
            let (x, y) = (j.decode("x")?, j.decode("y")?);
            if x.len() != curve.bytes() || y.len() != curve.bytes() {
                return Err(DATA);
            }
            let q = [vec![4], x, y].concat();
            if j.fields.contains_key("d") {
                raw_private(*curve, &j.decode("d")?, Some(&q))
            } else {
                raw_public(*curve, &q)
            }
        }
        (KeyAlgorithm::Rsa { .. }, "RSA") => {
            let num = |name| {
                let v = j.decode(name)?;
                if v.is_empty() || v[0] == 0 {
                    Err(DATA)
                } else {
                    Ok(v)
                }
            };
            let n = num("n")?;
            let e = num("e")?;
            if j.fields.contains_key("d") {
                let s = |name| num(name).map(SecretBytes);
                Ok(KeyMaterial::RsaPrivate {
                    n,
                    e,
                    d: s("d")?,
                    p: s("p")?,
                    q: s("q")?,
                    dp: s("dp")?,
                    dq: s("dq")?,
                    qi: s("qi")?,
                })
            } else {
                Ok(KeyMaterial::RsaPublic { n, e })
            }
        }
        _ => Err(DATA),
    }
}
/// Whether the algorithm registers the format for import and export.
pub(crate) fn registered(alg: &KeyAlgorithm, format: KeyFormat) -> bool {
    use KeyFormat::*;
    match alg {
        KeyAlgorithm::Rsa { .. } => matches!(format, Jwk | Spki | Pkcs8),
        KeyAlgorithm::Ec { .. } | KeyAlgorithm::Okp { .. } => matches!(format, Raw | RawPublic | Jwk | Spki | Pkcs8),
        KeyAlgorithm::Aes { mode: AesMode::Ocb, .. }
        | KeyAlgorithm::ChaCha20Poly1305
        | KeyAlgorithm::Kmac { .. } => matches!(format, RawSecret | Jwk),
        KeyAlgorithm::Aes { .. } | KeyAlgorithm::Hmac { .. } => matches!(format, Raw | RawSecret | Jwk),
        KeyAlgorithm::Hkdf | KeyAlgorithm::Pbkdf2 => matches!(format, Raw | RawSecret),
        KeyAlgorithm::Argon2 { .. } => format == RawSecret,
        KeyAlgorithm::Pq { kind } => match format {
            Jwk | RawPublic | RawSeed => true,
            Spki | Pkcs8 => !kind.is_hybrid(),
            Raw | RawSecret => false,
        },
    }
}
/// The checks on the members of a JWK that are about the request rather than the key bytes.
fn check_jwk(j: &JsonWebKey, alg: &KeyAlgorithm, extractable: bool, usages: KeyUsages) -> Result<()> {
    if extractable && j.ext == Some(false) || j.key_ops.is_some_and(|u| usages.0 & !u.0 != 0) {
        return Err(DATA);
    }
    let public_use = match alg {
        KeyAlgorithm::Pq { kind } if !kind.is_kem() => "sig",
        KeyAlgorithm::Okp { curve } if curve.signs() => "sig",
        KeyAlgorithm::Kmac { .. }
        | KeyAlgorithm::Hmac { .. }
        | KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, .. }
        | KeyAlgorithm::Rsa { kind: RsaAlgKind::Pss | RsaAlgKind::Pkcs1, .. } => "sig",
        _ => "enc",
    };
    if usages.0 != 0 && j.fields.get("use").is_some_and(|u| u != public_use) {
        return Err(DATA);
    }
    // AES names depend on the key length, which the caller checks once it has it.
    if let Some(name) = j.fields.get("alg").filter(|_| !matches!(alg, KeyAlgorithm::Aes { .. })) {
        let expected = match alg {
            KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve } => Some(
                match curve {
                    NamedCurve::P256 => "ES256",
                    NamedCurve::P384 => "ES384",
                    NamedCurve::P521 => "ES512",
                }
                .to_string(),
            ),
            _ => jose(alg),
        };
        let eddsa = name == "EdDSA" && matches!(alg, KeyAlgorithm::Okp { curve } if curve.signs());
        if !eddsa && expected.is_some_and(|s| s != *name) {
            return Err(DATA);
        }
    }
    Ok(())
}
pub fn import_key(
    format: KeyFormat,
    data: &ImportData,
    params: &ImportParams,
    extractable: bool,
    usages: KeyUsages,
) -> Result<StoredCryptoKey> {
    if !registered(params, format) {
        return Err(CryptoError::NotSupported("Unsupported key format"));
    }
    if matches!(data, ImportData::Bytes(b) if b.len() > MAX_BYTES) {
        return Err(OP);
    }
    // The format decides which half of a pair this is, so bad usages are reported before the
    // key data is looked at.
    let private_member = if matches!(params, KeyAlgorithm::Pq { .. }) { "priv" } else { "d" };
    let expected = match (format, data) {
        _ if !params.is_asymmetric() => KeyType::Secret,
        (KeyFormat::Pkcs8 | KeyFormat::RawSeed, _) => KeyType::Private,
        (KeyFormat::Jwk, ImportData::Jwk(j)) if j.fields.contains_key(private_member) => KeyType::Private,
        _ => KeyType::Public,
    };
    let bad_usages = CryptoError::SyntaxError("Invalid key usages");
    if usages.0 & !params.allowed(expected) != 0 {
        return Err(bad_usages);
    }
    if params.is_kdf() && extractable {
        return Err(CryptoError::SyntaxError("KDF keys must be non-extractable"));
    }
    let mut algorithm = params.clone();
    let mut material = match (format, data) {
        (KeyFormat::RawSeed, ImportData::Bytes(b)) => match params {
            KeyAlgorithm::Pq { kind } => pq_from_seed(*kind, b, None)?,
            _ => return Err(DATA),
        },
        (KeyFormat::Raw | KeyFormat::RawSecret | KeyFormat::RawPublic, ImportData::Bytes(b)) => match params {
            KeyAlgorithm::Pq { kind } => pq_public(*kind, b)?,
            KeyAlgorithm::Ec { curve, .. } => raw_public(*curve, b)?,
            KeyAlgorithm::Okp { curve } => okp::public(*curve, b)?,
            KeyAlgorithm::Rsa { .. } => return Err(CryptoError::NotSupported("RSA raw format")),
            _ => KeyMaterial::Secret(SecretBytes(b.clone())),
        },
        (KeyFormat::Pkcs8 | KeyFormat::Spki, ImportData::Bytes(b)) => decode_der(format, b, params)?,
        (KeyFormat::Jwk, ImportData::Jwk(j)) => {
            check_jwk(j, params, extractable, usages)?;
            decode_jwk(j, params)?
        }
        _ => return Err(DATA),
    };
    let key_type = match &mut material {
        KeyMaterial::Secret(s) => {
            let bits = s.0.len().checked_mul(8).ok_or(DATA)?;
            match &mut algorithm {
                KeyAlgorithm::Hmac { length_bits, .. } | KeyAlgorithm::Kmac { length_bits, .. } => {
                    if bits == 0 || *length_bits > bits || (*length_bits != 0 && *length_bits <= bits - 8) {
                        return Err(DATA);
                    }
                    if *length_bits == 0 {
                        *length_bits = bits
                    }
                    if *length_bits % 8 != 0 {
                        *s.0.last_mut().unwrap() &= 255 << (8 - *length_bits % 8)
                    }
                }
                KeyAlgorithm::Aes { length_bits, .. } if matches!(bits, 128 | 192 | 256) => *length_bits = bits as u16,
                KeyAlgorithm::Pbkdf2 | KeyAlgorithm::Hkdf | KeyAlgorithm::Argon2 { .. } => (),
                KeyAlgorithm::ChaCha20Poly1305 if bits == 256 => (),
                _ => return Err(DATA),
            }
            // The `alg` of a JWK names the key length, known only now.
            if let ImportData::Jwk(j) = data {
                if j.fields.get("alg").is_some_and(|name| jose(&algorithm).is_some_and(|s| s != *name)) {
                    return Err(DATA);
                }
            }
            KeyType::Secret
        }
        KeyMaterial::EcPublic { .. } | KeyMaterial::OkpPublic { .. } | KeyMaterial::PqPublic { .. } => KeyType::Public,
        KeyMaterial::EcPrivate { .. } | KeyMaterial::OkpPrivate { .. } | KeyMaterial::PqPrivate { .. } => {
            KeyType::Private
        }
        KeyMaterial::RsaPublic { n, e } | KeyMaterial::RsaPrivate { n, e, .. } => {
            let KeyAlgorithm::Rsa { modulus_length, public_exponent, .. } = &mut algorithm else { return Err(DATA) };
            *modulus_length = rsa::public_bits(n, e)? as u16;
            public_exponent.clone_from(e);
            if matches!(material, KeyMaterial::RsaPrivate { .. }) {
                rsa::validate_private(&material)?;
                KeyType::Private
            } else {
                KeyType::Public
            }
        }
    };
    if key_type != KeyType::Public && usages.0 == 0 {
        return Err(bad_usages);
    }
    Ok(StoredCryptoKey { key_type, extractable, algorithm, usages, material })
}
fn jwk(key: &StoredCryptoKey) -> JsonWebKey {
    let mut j = JsonWebKey { ext: Some(key.extractable), key_ops: Some(key.usages), ..Default::default() };
    if let Some(alg) = jose(&key.algorithm) {
        j.set("alg", &alg)
    }
    match &key.material {
        KeyMaterial::Secret(s) => {
            j.set("kty", "oct");
            j.encode("k", &s.0)
        }
        KeyMaterial::EcPublic { curve, point_uncompressed: q }
        | KeyMaterial::EcPrivate { curve, pub_uncompressed: q, .. } => {
            j.set("kty", "EC");
            j.set("crv", curve.name());
            let (x, y) = q[1..].split_at(curve.bytes());
            j.encode("x", x);
            j.encode("y", y);
            if let KeyMaterial::EcPrivate { d, .. } = &key.material {
                j.encode("d", &d.0)
            }
        }
        KeyMaterial::OkpPublic { curve, x } | KeyMaterial::OkpPrivate { curve, x, .. } => {
            j.set("kty", "OKP");
            j.set("crv", curve.name());
            j.encode("x", x);
            if let KeyMaterial::OkpPrivate { d, .. } = &key.material {
                j.encode("d", &d.0)
            }
        }
        KeyMaterial::PqPublic { public } => {
            j.set("kty", "AKP");
            j.encode("pub", public)
        }
        KeyMaterial::PqPrivate { seed, public } => {
            j.set("kty", "AKP");
            j.encode("pub", public);
            j.encode("priv", &seed.0)
        }
        KeyMaterial::RsaPublic { n, e } | KeyMaterial::RsaPrivate { n, e, .. } => {
            j.set("kty", "RSA");
            j.encode("n", strip(n));
            j.encode("e", strip(e));
            if let KeyMaterial::RsaPrivate { d, p, q, dp, dq, qi, .. } = &key.material {
                for (name, num) in [("d", d), ("p", p), ("q", q), ("dp", dp), ("dq", dq), ("qi", qi)] {
                    j.encode(name, strip(&num.0))
                }
            }
        }
    }
    j
}
pub fn export_key(format: KeyFormat, key: &StoredCryptoKey) -> Result<ExportData> {
    if key.algorithm.is_kdf() || !registered(&key.algorithm, format) {
        return Err(CryptoError::NotSupported("Unsupported key format"));
    }
    if !key.extractable {
        return Err(ACCESS);
    }
    if format == KeyFormat::Jwk {
        return Ok(ExportData::Jwk(jwk(key)));
    }
    let bytes = match (format, &key.material) {
        (KeyFormat::Raw | KeyFormat::RawSecret, KeyMaterial::Secret(s)) => s.0.clone(),
        (KeyFormat::Raw | KeyFormat::RawPublic, KeyMaterial::EcPublic { point_uncompressed, .. }) => {
            point_uncompressed.clone()
        }
        (KeyFormat::Raw | KeyFormat::RawPublic, KeyMaterial::OkpPublic { x, .. }) => x.clone(),
        (KeyFormat::RawPublic, KeyMaterial::PqPublic { public }) => public.clone(),
        (KeyFormat::RawSeed, KeyMaterial::PqPrivate { seed, .. }) => seed.0.clone(),
        (KeyFormat::Spki, KeyMaterial::PqPublic { public }) => {
            seq(&[algorithm_id(&key.algorithm)?, bit_string(public)])
        }
        (KeyFormat::Pkcs8, KeyMaterial::PqPrivate { seed, .. }) => {
            seq(&[uint(&[0]), algorithm_id(&key.algorithm)?, tlv(4, &tlv(0x80, &seed.0))])
        }
        (KeyFormat::Spki, KeyMaterial::OkpPublic { x, .. }) => seq(&[algorithm_id(&key.algorithm)?, bit_string(x)]),
        (KeyFormat::Pkcs8, KeyMaterial::OkpPrivate { d, .. }) => {
            seq(&[uint(&[0]), algorithm_id(&key.algorithm)?, tlv(4, &tlv(4, &d.0))])
        }
        (KeyFormat::Spki, KeyMaterial::EcPublic { point_uncompressed, .. }) => {
            seq(&[algorithm_id(&key.algorithm)?, bit_string(point_uncompressed)])
        }
        (KeyFormat::Spki, KeyMaterial::RsaPublic { n, e }) => {
            seq(&[algorithm_id(&key.algorithm)?, bit_string(&seq(&[uint(n), uint(e)]))])
        }
        (KeyFormat::Pkcs8, KeyMaterial::EcPrivate { d, pub_uncompressed, .. }) => {
            let inner = seq(&[uint(&[1]), tlv(4, &d.0), tlv(0xa1, &bit_string(pub_uncompressed))]);
            seq(&[uint(&[0]), algorithm_id(&key.algorithm)?, tlv(4, &inner)])
        }
        (KeyFormat::Pkcs8, KeyMaterial::RsaPrivate { n, e, d, p, q, dp, dq, qi }) => {
            let inner = seq(&[
                uint(&[0]),
                uint(n),
                uint(e),
                uint(&d.0),
                uint(&p.0),
                uint(&q.0),
                uint(&dp.0),
                uint(&dq.0),
                uint(&qi.0),
            ]);
            seq(&[uint(&[0]), algorithm_id(&key.algorithm)?, tlv(4, &inner)])
        }
        _ => return Err(ACCESS),
    };
    Ok(ExportData::Bytes(bytes))
}
