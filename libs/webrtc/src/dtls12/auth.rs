//! Mutual DTLS 1.2 client-auth wire codecs, HelloVerifyRequest cookie handling,
//! and strict SHA-256 SDP certificate fingerprint pinning (RFC 5246, RFC 6347, RFC 8122).

use super::handshake::{self as hs, Failure, Parsed, MALFORMED, UNSUPPORTED};
use super::record::VERSION;
use makepad_network::tls;

pub(super) const HELLO_VERIFY_REQUEST: u8 = 3;
pub(super) const CERTIFICATE_REQUEST: u8 = 13;
pub(super) const CERTIFICATE_VERIFY: u8 = 15;

const CERT_TYPE_ECDSA_SIGN: u8 = 64;
const SIG_ECDSA_SECP256R1_SHA256: u16 = 0x0403;

/// Strictly parses an SDP `a=fingerprint:<algo> <colon-hex>` attribute.
/// Accepts ONLY `sha-256`; explicitly rejects `sha-1`, `md5`, and all other algorithms.
pub fn parse_sdp_fingerprint(algo: &str, colon_hex: &str) -> Option<[u8; 32]> {
    if !algo.trim().eq_ignore_ascii_case("sha-256") {
        return None;
    }
    let mut out = [0u8; 32];
    let mut count = 0usize;
    for part in colon_hex.trim().split(':') {
        if count >= 32 || part.len() != 2 {
            return None;
        }
        out[count] = u8::from_str_radix(part, 16).ok()?;
        count += 1;
    }
    if count == 32 {
        Some(out)
    } else {
        None
    }
}

/// Formats a 32-byte SHA-256 certificate fingerprint in canonical uppercase SDP colon-hex.
pub fn format_sdp_fingerprint(fp: &[u8; 32]) -> String {
    let mut out = String::with_capacity(32 * 3 - 1);
    for (i, b) in fp.iter().enumerate() {
        if i > 0 {
            out.push(':');
        }
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02X}");
    }
    out
}

/// The SHA-256 fingerprints of the certificates a peer may show. Any one of them will do
/// (RFC 8122 section 5); none accepts nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fingerprints(Vec<[u8; 32]>);

impl Fingerprints {
    /// Adds one, once. Their order says nothing.
    pub fn insert(&mut self, fingerprint: [u8; 32]) {
        if let Err(at) = self.0.binary_search(&fingerprint) { self.0.insert(at, fingerprint); }
    }

    pub fn is_empty(&self) -> bool { self.0.is_empty() }
    pub fn iter(&self) -> impl Iterator<Item = &[u8; 32]> { self.0.iter() }

    /// Compares in constant time.
    pub(super) fn accept(&self, cert_der: &[u8]) -> bool {
        let shown = tls::fingerprint(cert_der);
        !cert_der.is_empty() && self.0.iter().fold(false, |found, pin| tls::constant_time_eq(pin, &shown) | found)
    }
}

impl From<[u8; 32]> for Fingerprints {
    fn from(fingerprint: [u8; 32]) -> Self { Self(vec![fingerprint]) }
}

impl FromIterator<[u8; 32]> for Fingerprints {
    fn from_iter<I: IntoIterator<Item = [u8; 32]>>(fingerprints: I) -> Self {
        let mut all = Self::default();
        for fingerprint in fingerprints { all.insert(fingerprint); }
        all
    }
}

/// Encodes a DTLS 1.2 `HelloVerifyRequest` (handshake type 3, RFC 6347 §4.2.1).
pub(super) fn hello_verify_request(cookie: &[u8]) -> Option<Vec<u8>> {
    let len = u8::try_from(cookie.len()).ok()?;
    let mut out = Vec::with_capacity(3 + cookie.len());
    out.extend_from_slice(&VERSION.to_be_bytes());
    out.push(len);
    out.extend_from_slice(cookie);
    Some(out)
}

/// Parses a DTLS `HelloVerifyRequest` (handshake type 3) and returns the cookie bytes.
pub(super) fn parse_hello_verify_request(body: &[u8]) -> Parsed<&[u8]> {
    if body.len() < 3 {
        return Err(MALFORMED);
    }
    let version = u16::from_be_bytes([body[0], body[1]]);
    if !matches!(version, 0xfe00..=0xfeff) {
        return Err(hs::BAD_VERSION);
    }
    let len = usize::from(body[2]);
    let cookie = body.get(3..3 + len).ok_or(MALFORMED)?;
    if 3 + len != body.len() {
        return Err(MALFORMED);
    }
    Ok(cookie)
}

/// Encodes a DTLS 1.2 `CertificateRequest` (handshake type 13, RFC 5246 §7.4.4)
/// requesting an ECDSA P-256 SHA-256 client certificate (WebRTC self-signed mutual auth).
pub(super) fn certificate_request() -> Vec<u8> {
    vec![
        1,
        CERT_TYPE_ECDSA_SIGN, // certificate_types: [ecdsa_sign]
        0,
        2,
        (SIG_ECDSA_SECP256R1_SHA256 >> 8) as u8,
        SIG_ECDSA_SECP256R1_SHA256 as u8, // supported_signature_algorithms
        0,
        0, // certificate_authorities: empty
    ]
}

/// Validates a DTLS 1.2 `CertificateRequest` (handshake type 13) and ensures ECDSA-P256-SHA256 is permitted.
pub(super) fn parse_certificate_request(body: &[u8]) -> Parsed<()> {
    let mut pos = 0usize;
    let types_len = usize::from(*body.get(pos).ok_or(MALFORMED)?);
    pos += 1;
    if types_len == 0 {
        return Err(MALFORMED);
    }
    let types = body.get(pos..pos + types_len).ok_or(MALFORMED)?;
    pos += types_len;

    let sig_hdr = body.get(pos..pos + 2).ok_or(MALFORMED)?;
    let sig_len = usize::from(u16::from_be_bytes([sig_hdr[0], sig_hdr[1]]));
    pos += 2;
    if sig_len == 0 || sig_len % 2 != 0 {
        return Err(MALFORMED);
    }
    let sigs = body.get(pos..pos + sig_len).ok_or(MALFORMED)?;
    pos += sig_len;

    let ca_hdr = body.get(pos..pos + 2).ok_or(MALFORMED)?;
    let ca_len = usize::from(u16::from_be_bytes([ca_hdr[0], ca_hdr[1]]));
    pos += 2;
    let _cas = body.get(pos..pos + ca_len).ok_or(MALFORMED)?;
    pos += ca_len;
    if pos != body.len() {
        return Err(MALFORMED);
    }

    let allows_ecdsa = types.contains(&CERT_TYPE_ECDSA_SIGN);
    let allows_sig = sigs
        .chunks_exact(2)
        .any(|pair| u16::from_be_bytes([pair[0], pair[1]]) == SIG_ECDSA_SECP256R1_SHA256);
    if !allows_ecdsa || !allows_sig {
        return Err(UNSUPPORTED);
    }
    Ok(())
}

/// Encodes a DTLS 1.2 `CertificateVerify` (handshake type 15, RFC 5246 §7.4.8).
pub(super) fn certificate_verify(signature: &[u8]) -> Option<Vec<u8>> {
    let len = u16::try_from(signature.len()).ok()?;
    let mut out = Vec::with_capacity(4 + signature.len());
    out.extend_from_slice(&SIG_ECDSA_SECP256R1_SHA256.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(signature);
    Some(out)
}

/// Parses a DTLS 1.2 `CertificateVerify` (handshake type 15), returning the ASN.1 DER ECDSA signature.
pub(super) fn parse_certificate_verify(body: &[u8]) -> Parsed<&[u8]> {
    if body.len() < 4 {
        return Err(MALFORMED);
    }
    let sig_alg = u16::from_be_bytes([body[0], body[1]]);
    if sig_alg != SIG_ECDSA_SECP256R1_SHA256 {
        return Err(UNSUPPORTED);
    }
    let len = usize::from(u16::from_be_bytes([body[2], body[3]]));
    if len == 0 {
        return Err(MALFORMED);
    }
    let sig = body.get(4..4 + len).ok_or(MALFORMED)?;
    if 4 + len != body.len() {
        return Err(MALFORMED);
    }
    Ok(sig)
}

/// Builds a DTLS 1.2 `ClientHello` carrying a `HelloVerifyRequest` cookie and optional `use_srtp`.
pub(super) fn client_hello_with_cookie(random: &[u8; 32], cookie: &[u8], srtp: bool) -> Parsed<Vec<u8>> {
    let cookie_len = u8::try_from(cookie.len()).map_err(|_| MALFORMED)?;
    let mut base = hs::client_hello(random);
    if srtp {
        hs::offer_srtp(&mut base, hs::SRTP_SELECTION);
    }
    // Layout of hs::client_hello: version(2) + random(32) + session_id_len(1=0) + cookie_len(1=0) + rest
    if base.len() < 36 || base[34] != 0 || base[35] != 0 {
        return Err(Failure(80, "invalid client hello template"));
    }
    let mut out = Vec::with_capacity(base.len() + cookie.len());
    out.extend_from_slice(&base[..35]);
    out.push(cookie_len);
    out.extend_from_slice(cookie);
    out.extend_from_slice(&base[36..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_accepts_only_sha256_and_rejects_weak_hashes() {
        let fp = [0xABu8; 32];
        let text = format_sdp_fingerprint(&fp);
        assert_eq!(parse_sdp_fingerprint("sha-256", &text), Some(fp));
        assert_eq!(parse_sdp_fingerprint("SHA-256", &text.to_lowercase()), Some(fp));
        assert_eq!(parse_sdp_fingerprint("sha-1", &text), None);
        assert_eq!(parse_sdp_fingerprint("md5", &text), None);
        assert_eq!(parse_sdp_fingerprint("sha-512", &text), None);
        assert_eq!(parse_sdp_fingerprint("sha-256", "AB:CD"), None);
        assert_eq!(parse_sdp_fingerprint("sha-256", "ZZ:00"), None);
    }

    #[test]
    fn dtls12_mutual_auth_and_hello_verify_cookie() {
        use super::super::{Client, DtlsClose, DtlsEvent, DtlsServer, ServerIdentity};

        let server_id = ServerIdentity::generate().unwrap();
        let client_id = ServerIdentity::generate().unwrap();
        let cookie = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04];

        // 1. Successful mutual auth + HelloVerifyRequest cookie round-trip + SRTP key export.
        let mut server = DtlsServer::with_mutual_auth_and_cookie(
            &server_id,
            Some(client_id.fingerprint()),
            Some(cookie.clone()),
            0,
        )
        .unwrap();
        let mut client =
            Client::with_identity(server_id.fingerprint(), &client_id, true, 0).unwrap();

        let mut saw_hvr = false;
        for step in 0..8 {
            let mut moved = false;
            while let Some(pkt) = client.transmit() {
                moved = true;
                server.receive(&pkt, step * 10).unwrap();
            }
            while let Some(pkt) = server.transmit() {
                moved = true;
                if pkt.len() > 13 && pkt[0] == 22 && pkt[13] == HELLO_VERIFY_REQUEST {
                    saw_hvr = true;
                }
                client.receive(&pkt, step * 10).unwrap();
            }
            if !moved {
                break;
            }
        }
        assert!(saw_hvr, "HelloVerifyRequest cookie round-trip must occur");
        assert_eq!(server.state(), DtlsEvent::Open);
        assert_eq!(client.state(), DtlsEvent::Open);

        let sk = server.srtp_keys().expect("server SRTP keys exported");
        let ck = client.srtp_keys().expect("client SRTP keys exported");
        assert_eq!(sk.local(), ck.remote());
        assert_eq!(sk.remote(), ck.local());

        // Verify encrypted application data works both directions after mutual auth + HVR.
        client.write(b"mutual-ping").unwrap();
        let d = client.transmit().unwrap();
        server.receive(&d, 100).unwrap();
        assert_eq!(server.read().as_deref(), Some(&b"mutual-ping"[..]));

        server.write(b"mutual-pong").unwrap();
        let d = server.transmit().unwrap();
        client.receive(&d, 110).unwrap();
        assert_eq!(client.read().as_deref(), Some(&b"mutual-pong"[..]));

        // 2. Mismatched client fingerprint must fail handshake on server with BadPin + fatal alert.
        let mut wrong_client_pin = client_id.fingerprint();
        wrong_client_pin[0] ^= 0xFF;
        let mut bad_server =
            DtlsServer::with_remote_fingerprint(&server_id, wrong_client_pin, 0).unwrap();
        let mut client2 =
            Client::with_identity(server_id.fingerprint(), &client_id, true, 0).unwrap();

        let mut server_err = Ok(());
        let mut client_err = Ok(());
        for step in 0..8 {
            while let Some(pkt) = client2.transmit() {
                if server_err.is_ok() {
                    server_err = bad_server.receive(&pkt, step * 10);
                }
            }
            while let Some(pkt) = bad_server.transmit() {
                if client_err.is_ok() {
                    client_err = client2.receive(&pkt, step * 10);
                }
            }
        }
        assert_eq!(server_err, Err(DtlsClose::BadPin));
        assert_eq!(bad_server.state(), DtlsEvent::Closed(DtlsClose::BadPin));
        assert_eq!(client_err, Err(DtlsClose::PeerAlert(42)));
        assert!(bad_server.srtp_keys().is_none());
        assert!(client2.srtp_keys().is_none());

        // 3. A wrong server fingerprint: a client with an identity tells the server why.
        let mut wrong_server_pin = server_id.fingerprint();
        wrong_server_pin[0] ^= 0xFF;
        let mut server3 = DtlsServer::with_remote_fingerprint(&server_id, client_id.fingerprint(), 0).unwrap();
        let mut client3 = Client::with_identity(wrong_server_pin, &client_id, true, 0).unwrap();
        for step in 0..8 {
            while let Some(pkt) = client3.transmit() { let _ = server3.receive(&pkt, step * 10); }
            while let Some(pkt) = server3.transmit() { let _ = client3.receive(&pkt, step * 10); }
        }
        assert_eq!(client3.state(), DtlsEvent::Closed(DtlsClose::BadPin));
        assert_eq!(server3.state(), DtlsEvent::Closed(DtlsClose::PeerAlert(42)));
        assert!(client3.peer_certificate().is_none());
    }
}
