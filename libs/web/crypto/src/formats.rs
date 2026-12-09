use crate::*;
use makepad_base64::{base64_decode, base64_encode, BASE64_URL_SAFE};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyFormat {
    Raw,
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
fn curve_oid(c: NamedCurve) -> &'static [u8] {
    match c {
        NamedCurve::P256 => P256_OID,
        NamedCurve::P384 => P384_OID,
    }
}
fn curve_name(c: NamedCurve) -> &'static str {
    match c {
        NamedCurve::P256 => "P-256",
        NamedCurve::P384 => "P-384",
    }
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
            }
        ),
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
        _ => Err(ACCESS),
    }
}
fn raw_public(curve: NamedCurve, q: &[u8]) -> Result<KeyMaterial> {
    if !ec::valid(curve, q) {
        return Err(DATA);
    }
    Ok(KeyMaterial::EcPublic { curve, point_uncompressed: q.to_vec() })
}
fn raw_private(curve: NamedCurve, d: &[u8], q: Option<&[u8]>) -> Result<KeyMaterial> {
    let computed = ec::public(curve, d)?;
    if q.is_some_and(|q| !ct_eq(q, &computed)) {
        return Err(DATA);
    }
    Ok(KeyMaterial::EcPrivate { curve, d: SecretBytes(d.to_vec()), pub_uncompressed: computed })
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
        _ => Err(DATA),
    }
}
fn decode_jwk(j: &JsonWebKey, alg: &KeyAlgorithm) -> Result<KeyMaterial> {
    match (alg, j.text("kty")?) {
        (KeyAlgorithm::Aes { .. } | KeyAlgorithm::Hmac { .. }, "oct") => {
            Ok(KeyMaterial::Secret(SecretBytes(j.decode("k")?)))
        }
        (KeyAlgorithm::Ec { curve, .. }, "EC") if j.text("crv")? == curve_name(*curve) => {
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
pub fn import_key(
    format: KeyFormat,
    data: &ImportData,
    params: &ImportParams,
    extractable: bool,
    usages: KeyUsages,
) -> Result<StoredCryptoKey> {
    let supported = match params {
        KeyAlgorithm::Rsa { .. } => format != KeyFormat::Raw,
        KeyAlgorithm::Ec { .. } => true,
        KeyAlgorithm::Aes { .. } | KeyAlgorithm::Hmac { .. } => matches!(format, KeyFormat::Raw | KeyFormat::Jwk),
        KeyAlgorithm::Hkdf | KeyAlgorithm::Pbkdf2 => format == KeyFormat::Raw,
    };
    if !supported {
        return Err(CryptoError::NotSupported("Unsupported key format"));
    }
    if matches!(data, ImportData::Bytes(b) if b.len() > MAX_BYTES) {
        return Err(OP);
    }
    let mut algorithm = params.clone();
    let mut material = match (format, data) {
        (KeyFormat::Raw, ImportData::Bytes(b)) => match params {
            KeyAlgorithm::Ec { curve, .. } => raw_public(*curve, b)?,
            KeyAlgorithm::Rsa { .. } => return Err(CryptoError::NotSupported("RSA raw format")),
            _ => KeyMaterial::Secret(SecretBytes(b.clone())),
        },
        (KeyFormat::Pkcs8 | KeyFormat::Spki, ImportData::Bytes(b)) => decode_der(format, b, params)?,
        (KeyFormat::Jwk, ImportData::Jwk(j)) => decode_jwk(j, params)?,
        _ => return Err(DATA),
    };
    let key_type = match &mut material {
        KeyMaterial::Secret(s) => {
            let bits = s.0.len().checked_mul(8).ok_or(DATA)?;
            match &mut algorithm {
                KeyAlgorithm::Hmac { length_bits, .. } => {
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
                KeyAlgorithm::Pbkdf2 | KeyAlgorithm::Hkdf if extractable => {
                    return Err(CryptoError::SyntaxError("KDF keys must be non-extractable"))
                }
                KeyAlgorithm::Pbkdf2 | KeyAlgorithm::Hkdf => (),
                _ => return Err(DATA),
            }
            KeyType::Secret
        }
        KeyMaterial::EcPublic { .. } => KeyType::Public,
        KeyMaterial::EcPrivate { .. } => KeyType::Private,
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
    if usages.0 & !algorithm.allowed(key_type) != 0 || (key_type != KeyType::Public && usages.0 == 0) {
        return Err(CryptoError::SyntaxError("Invalid key usages"));
    }
    if let ImportData::Jwk(j) = data {
        if extractable && j.ext == Some(false) || j.key_ops.is_some_and(|u| usages.0 & !u.0 != 0) {
            return Err(DATA);
        }
        if let Some(usage) = j.fields.get("use").filter(|_| usages.0 != 0) {
            let expected = if usages.0 & (KeyUsages::SIGN | KeyUsages::VERIFY) != 0 { "sig" } else { "enc" };
            if usage != expected {
                return Err(DATA);
            }
        }
        if let Some(name) = j.fields.get("alg") {
            let expected = match params {
                KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve } => Some(format!("ES{}", curve.bytes() * 8)),
                KeyAlgorithm::Ec { kind: EcAlgKind::Ecdh, .. } => None,
                _ => jose(&algorithm),
            };
            if expected.is_some_and(|s| s != *name) {
                return Err(DATA);
            }
        }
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
            j.set("crv", curve_name(*curve));
            let (x, y) = q[1..].split_at(curve.bytes());
            j.encode("x", x);
            j.encode("y", y);
            if let KeyMaterial::EcPrivate { d, .. } = &key.material {
                j.encode("d", &d.0)
            }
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
    if !key.extractable {
        return Err(ACCESS);
    }
    if format == KeyFormat::Jwk {
        return Ok(ExportData::Jwk(jwk(key)));
    }
    let bytes = match (format, &key.material) {
        (KeyFormat::Raw, KeyMaterial::Secret(s)) => s.0.clone(),
        (KeyFormat::Raw, KeyMaterial::EcPublic { point_uncompressed, .. }) => point_uncompressed.clone(),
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
