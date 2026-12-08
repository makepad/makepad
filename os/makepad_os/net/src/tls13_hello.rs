//! TLS ClientHello profiles and RFC 8879 Certificate decoding.
#![forbid(unsafe_code)]

use super::{extension, handshake, prefixed, Reader, TlsClientConfig, TlsError};
use crate::{crypto::sha256, tls13_verify::CLIENT_SIG_SCHEMES};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TlsHelloProfile {
    #[default]
    Safari,
    Chromium,
}

/// Decode one negotiated RFC 8879 algorithm into exactly the requested number of bytes.
pub type CertDecompressor = fn(alg: u16, compressed: &[u8], uncompressed_len: usize) -> Option<Vec<u8>>;

const HS_CLIENT_HELLO: u8 = 1;

pub(crate) const EXT_SERVER_NAME: u16 = 0;
pub(crate) const EXT_STATUS_REQUEST: u16 = 5;
pub(crate) const EXT_SUPPORTED_GROUPS: u16 = 10;
pub(crate) const EXT_EC_POINT_FORMATS: u16 = 11;
pub(crate) const EXT_SIGNATURE_ALGORITHMS: u16 = 13;
pub(crate) const EXT_ALPN: u16 = 16;
pub(crate) const EXT_SIGNED_CERTIFICATE_TIMESTAMP: u16 = 18;
pub(crate) const EXT_EXTENDED_MASTER_SECRET: u16 = 23;
pub(crate) const EXT_SESSION_TICKET: u16 = 35;
pub(crate) const EXT_SUPPORTED_VERSIONS: u16 = 43;
pub(crate) const EXT_COOKIE: u16 = 44;
pub(crate) const EXT_PSK_KEY_EXCHANGE_MODES: u16 = 45;
pub(crate) const EXT_KEY_SHARE: u16 = 51;
pub(crate) const EXT_RENEGOTIATION_INFO: u16 = 0xFF01;

const EXT_PADDING: u16 = 21;
const EXT_COMPRESS_CERTIFICATE: u16 = 27;

pub const fn is_grease(v: u16) -> bool {
    (v & 0x0f0f) == 0x0a0a && (v >> 8) == (v & 0xff)
}

const SAFARI_SUITES: &[u16] = &[
    0x1301, 0x1302, 0x1303, 0xc02c, 0xc02b, 0xcca9, 0xc030, 0xc02f, 0xcca8,
    0xc00a, 0xc009, 0xc014, 0xc013, 0x009d, 0x009c, 0x0035, 0x002f,
];
const CHROMIUM_SUITES: &[u16] = &[
    0x1301, 0x1302, 0x1303, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0xcca9, 0xcca8,
    0xc013, 0xc014, 0x009c, 0x009d, 0x002f, 0x0035,
];

fn grease(random: &[u8; 32]) -> [u16; 5] {
    let seed = sha256(&[b"mkp-tls-grease".as_slice(), random].concat());
    let mut values = std::array::from_fn(|i| u16::from_be_bytes([(seed[i] & 0xf0) | 0x0a; 2]));
    if values[1] == values[2] {
        let b = (values[2] as u8).wrapping_add(0x10);
        values[2] = u16::from_be_bytes([b; 2]);
    }
    debug_assert!(values.iter().copied().all(is_grease));
    values
}

fn codes(out: &mut Vec<u8>, width: usize, list: &[u16]) {
    prefixed(out, width, |out| {
        for code in list { out.extend_from_slice(&code.to_be_bytes()); }
    });
}

pub(crate) fn build_client_hello(
    random: &[u8; 32], session_id: &[u8], cfg: &TlsClientConfig,
    group: u16, public_share: &[u8], cookie: Option<&[u8]>,
) -> Vec<u8> {
    let [cipher_grease, ext1, ext2, group_grease, version_grease] = grease(random);
    let mut order = [
        EXT_SERVER_NAME, EXT_EXTENDED_MASTER_SECRET, EXT_RENEGOTIATION_INFO, EXT_SUPPORTED_GROUPS,
        EXT_EC_POINT_FORMATS, EXT_ALPN, EXT_STATUS_REQUEST, EXT_SIGNATURE_ALGORITHMS,
        EXT_SIGNED_CERTIFICATE_TIMESTAMP, EXT_KEY_SHARE, EXT_PSK_KEY_EXCHANGE_MODES,
        EXT_SUPPORTED_VERSIONS, EXT_COMPRESS_CERTIFICATE, EXT_SESSION_TICKET, EXT_COOKIE,
    ];
    let suites = match cfg.hello_profile {
        TlsHelloProfile::Safari => SAFARI_SUITES,
        TlsHelloProfile::Chromium => {
            let seed = sha256(&[b"mkp-ext-perm".as_slice(), random].concat());
            // Shuffle all slots before omitting optional extensions so CH2 can add a cookie.
            for (i, draw) in (1..order.len()).rev().zip(seed.chunks_exact(2)) {
                let j = u16::from_be_bytes([draw[0], draw[1]]) as usize % (i + 1);
                order.swap(i, j);
            }
            CHROMIUM_SUITES
        }
    };
    handshake(HS_CLIENT_HELLO, |m| {
        m.extend_from_slice(&[3, 3]);
        m.extend_from_slice(random);
        prefixed(m, 1, |m| m.extend_from_slice(session_id));
        prefixed(m, 2, |m| {
            m.extend_from_slice(&cipher_grease.to_be_bytes());
            for suite in suites { m.extend_from_slice(&suite.to_be_bytes()); }
        });
        m.extend_from_slice(&[1, 0]);
        prefixed(m, 2, |m| {
            extension(m, ext1, |_| {});
            for id in order {
                match id {
                    EXT_SERVER_NAME => {
                        if let Some(name) = cfg.server_name.as_deref().filter(|n| !n.is_empty() && n.parse::<std::net::IpAddr>().is_err()) {
                            extension(m, id, |m| prefixed(m, 2, |m| {
                                m.push(0);
                                prefixed(m, 2, |m| m.extend_from_slice(name.as_bytes()));
                            }));
                        }
                    }
                    EXT_EXTENDED_MASTER_SECRET | EXT_SIGNED_CERTIFICATE_TIMESTAMP | EXT_SESSION_TICKET => extension(m, id, |_| {}),
                    EXT_RENEGOTIATION_INFO => extension(m, id, |m| m.push(0)),
                    EXT_SUPPORTED_GROUPS => extension(m, id, |m| codes(m, 2, &[group_grease, 0x001d, 0x0017, 0x0018])),
                    EXT_EC_POINT_FORMATS => extension(m, id, |m| m.extend_from_slice(&[1, 0])),
                    EXT_ALPN if !cfg.alpn.is_empty() => extension(m, id, |m| prefixed(m, 2, |m| {
                        for proto in &cfg.alpn { prefixed(m, 1, |m| m.extend_from_slice(proto)); }
                    })),
                    EXT_STATUS_REQUEST => extension(m, id, |m| m.extend_from_slice(&[1, 0, 0, 0, 0])),
                    EXT_SIGNATURE_ALGORITHMS => extension(m, id, |m| codes(m, 2, CLIENT_SIG_SCHEMES)),
                    EXT_KEY_SHARE => extension(m, id, |m| prefixed(m, 2, |m| {
                        m.extend_from_slice(&group_grease.to_be_bytes());
                        m.extend_from_slice(&[0, 1, 0]);
                        m.extend_from_slice(&group.to_be_bytes());
                        prefixed(m, 2, |m| m.extend_from_slice(public_share));
                    })),
                    EXT_PSK_KEY_EXCHANGE_MODES => extension(m, id, |m| m.extend_from_slice(&[1, 1])),
                    EXT_SUPPORTED_VERSIONS => extension(m, id, |m| codes(m, 1, &[version_grease, 0x0304, 0x0303])),
                    EXT_COMPRESS_CERTIFICATE if cfg.cert_decompressor.is_some() && !cfg.cert_compress_algs.is_empty() => {
                        extension(m, id, |m| codes(m, 1, &cfg.cert_compress_algs));
                    }
                    EXT_COOKIE => {
                        if let Some(cookie) = cookie { extension(m, id, |m| prefixed(m, 2, |m| m.extend_from_slice(cookie))); }
                    }
                    _ => {}
                }
            }
            extension(m, ext2, |m| m.push(0));
            if (256..=511).contains(&m.len()) {
                let n = 512usize.saturating_sub(m.len() + 4);
                extension(m, EXT_PADDING, |m| m.resize(m.len() + n, 0));
            }
        });
    })
}

pub(super) fn parse_certificate_chain(body: &[u8]) -> Result<Vec<Vec<u8>>, TlsError> {
    let mut r = Reader(body);
    r.vec8()?;
    let mut entries = Reader(r.vec24()?);
    r.end()?;
    let mut chain = Vec::new();
    while !entries.done() {
        let cert = entries.vec24()?;
        entries.vec16()?;
        if !cert.is_empty() { chain.push(cert.to_vec()); }
    }
    if chain.is_empty() { return Err(TlsError::DecodeError); }
    Ok(chain)
}

/// Decode the body of a wire CompressedCertificate. The transcript still uses the original message.
pub fn decompress_certificate(body: &[u8], cfg: &TlsClientConfig, max_len: usize) -> Result<Vec<u8>, TlsError> {
    let decode = cfg.cert_decompressor.filter(|_| !cfg.cert_compress_algs.is_empty()).ok_or(TlsError::UnexpectedMessage)?;
    let mut r = Reader(body);
    let alg = r.u16()?;
    let len = r.u24()?;
    let compressed = r.vec24()?;
    r.end()?;
    if compressed.is_empty() { return Err(TlsError::DecodeError); }
    if !cfg.cert_compress_algs.contains(&alg) { return Err(TlsError::IllegalParameter); }
    if len == 0 || len > max_len { return Err(TlsError::DecodeError); }
    decode(alg, compressed, len).filter(|out| out.len() == len).ok_or(TlsError::BadCertificate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{plain_record, TlsConn, CT_HANDSHAKE, HS_SERVER_HELLO};

    fn extensions(hello: &[u8]) -> Vec<(u16, &[u8])> {
        let mut r = Reader(&hello[4..]);
        r.take(34).unwrap();
        r.vec8().unwrap();
        r.vec16().unwrap();
        r.vec8().unwrap();
        let mut list = Reader(r.vec16().unwrap());
        r.end().unwrap();
        let mut result = Vec::new();
        while !list.done() { result.push((list.u16().unwrap(), list.vec16().unwrap())); }
        result
    }

    #[test]
    fn tls13_client_hello_grease_invariants_and_rfc7685_padding() {
        let mut cfg = TlsClientConfig::insecure(Some("localhost".into()));
        let hello = |cfg: &TlsClientConfig, seed| build_client_hello(&[seed; 32], &[1; 32], cfg, 29, &[7; 32], None);
        let compression = |cfg: &TlsClientConfig| {
            let msg = hello(cfg, 7);
            extensions(&msg).into_iter().find(|e| e.0 == EXT_COMPRESS_CERTIFICATE).map(|e| e.1.to_vec())
        };
        cfg.cert_compress_algs = vec![1, 2];
        assert_eq!(compression(&cfg), None, "no decoder installed");
        cfg.cert_decompressor = Some(|_, _, _| None);
        assert_eq!(compression(&cfg), Some(vec![4, 0, 1, 0, 2]));
        cfg.cert_compress_algs.clear();
        assert_eq!(compression(&cfg), None, "no algorithms enabled");
        let mut orders = Vec::new();
        for seed in 0..8 {
            cfg.hello_profile = TlsHelloProfile::Chromium;
            let msg = hello(&cfg, seed);
            let parsed = TlsConn::parse_client_hello(&msg[4..]).unwrap();
            let exts = extensions(&msg);
            let ids: Vec<_> = exts.iter().map(|(id, _)| *id).filter(|id| *id != EXT_PADDING).collect();
            for id in [parsed.suites[0], parsed.versions[0], parsed.groups[0], ids[0], *ids.last().unwrap()] {
                assert!(is_grease(id), "unexpected GREASE code {id:#x}");
            }
            assert_ne!(ids.first(), ids.last());
            assert_eq!(parsed.shares[0], (parsed.groups[0], vec![0]));
            assert_eq!(&parsed.versions[1..], &[0x0304, 0x0303]);
            assert_eq!(exts[0].1, &[] as &[u8]);
            assert_eq!(exts.iter().find(|e| e.0 == *ids.last().unwrap()).unwrap().1, [0]);
            orders.push(ids[1..ids.len() - 1].to_vec());
        }
        assert!(orders.windows(2).any(|p| p[0] != p[1]));
        cfg.hello_profile = TlsHelloProfile::Safari;
        let mut checked = Vec::new();
        for n in 1usize..=310 {
            cfg.alpn = vec![vec![b'a'; n.min(200)], vec![b'b'; n.saturating_sub(200) + 1]];
            let msg = build_client_hello(&[0; 32], &[], &cfg, 29, &[7; 32], None);
            let exts = extensions(&msg);
            let pad = exts.iter().find(|e| e.0 == EXT_PADDING);
            let unpadded = msg.len() - pad.map_or(0, |e| 4 + e.1.len());
            assert_eq!(pad.is_some(), (256..=511).contains(&unpadded));
            if let Some((_, bytes)) = pad {
                assert_eq!(exts.last().unwrap().0, EXT_PADDING);
                assert!(bytes.iter().all(|b| *b == 0));
                assert_eq!(msg.len(), 512.max(unpadded + 4));
                checked.push(unpadded);
            }
        }
        for n in [256, 508, 509, 510, 511] { assert!(checked.contains(&n), "padding boundary {n}"); }
    }

    #[test]
    fn tls13_compressed_certificate_alerts() {
        let mut cfg = TlsClientConfig::insecure(None);
        let bytes = [0, 1, 0, 0, 1, 0, 0, 1, 42];
        let decode = |body: &[u8], cfg: &TlsClientConfig| decompress_certificate(body, cfg, 256 << 10);
        assert_eq!(decode(&bytes, &cfg), Err(TlsError::UnexpectedMessage));
        cfg.cert_compress_algs = vec![1];
        assert_eq!(decode(&bytes, &cfg), Err(TlsError::UnexpectedMessage));
        cfg.cert_decompressor = Some(|_, bytes, _| Some(bytes.to_vec()));
        assert_eq!(decode(&bytes, &cfg), Ok(vec![42]));
        for n in 0..bytes.len() { assert_eq!(decode(&bytes[..n], &cfg), Err(TlsError::DecodeError)); }
        for (index, replacement, expected) in [
            (1, 2, TlsError::IllegalParameter), (4, 0, TlsError::DecodeError),
            (2, 4, TlsError::DecodeError), (4, 2, TlsError::BadCertificate),
        ] {
            let mut invalid = bytes;
            invalid[index] = replacement;
            assert_eq!(decode(&invalid, &cfg), Err(expected));
        }
        let mut extra = bytes.to_vec();
        extra.push(0);
        assert_eq!(decode(&extra, &cfg), Err(TlsError::DecodeError));
        cfg.cert_decompressor = Some(|_, _, _| None);
        assert_eq!(decode(&bytes, &cfg), Err(TlsError::BadCertificate));
    }

    #[test]
    fn tls13_client_hello_tcp_offers_0x0304_and_0x0303_and_rejects_tls12_server_hello() {
        for extension_vector in [false, true] {
            let mut conn = TlsConn::new_client(TlsClientConfig::insecure(None), [1; 32], [2; 32], [3; 32]).unwrap();
            let mut first_flight = Vec::new();
            conn.take_wire(&mut first_flight);
            let hello = TlsConn::parse_client_hello(&first_flight[9..]).unwrap();
            assert!(hello.suites.contains(&0xc02b));
            assert_eq!(&hello.versions[1..], &[0x0304, 0x0303]);
            let sh = handshake(HS_SERVER_HELLO, |m| {
                m.extend_from_slice(&[3, 3]);
                m.extend_from_slice(&[0x42; 32]);
                prefixed(m, 1, |m| m.extend_from_slice(&conn.session_id));
                m.extend_from_slice(&[0xc0, 0x2b, 0]);
                if extension_vector { m.extend_from_slice(&[0, 0]); }
            });
            let mut record = Vec::new();
            plain_record(&mut record, CT_HANDSHAKE, 0x0303, &sh);
            assert_eq!(conn.feed_wire(&record), Err(TlsError::ProtocolVersion));
        }
    }
}
