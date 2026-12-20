//! TLS 1.3 handshake messages have no record layer in QUIC.
//!
#![forbid(unsafe_code)]
use makepad_os_net::{crypto::sha256, tls13::{build_psk_extension, fill_psk_binder, TlsClientConfig,
    TlsError, TlsHelloProfile, EXT_APPLICATION_SETTINGS_NEW as ALPS, EXT_ENCRYPTED_CLIENT_HELLO as ECH, EXT_PRE_SHARED_KEY,
    EXT_TRUST_ANCHORS as TRUST_ANCHORS, GROUP_X25519MLKEM768}, tls13_verify::{TranscriptHash, CLIENT_SIG_SCHEMES}};
use super::{crypto::Suite, invalid, wire::take, Result};
use std::collections::BTreeMap;

/// The ServerHello random that marks a HelloRetryRequest (RFC 8446 4.1.3).
pub(super) const HRR_RANDOM: [u8; 32] = [
    0xCF, 0x21, 0xAD, 0x74, 0xE5, 0x9A, 0x61, 0x11, 0xBE, 0x1D, 0x8C, 0x02, 0x1E, 0x65, 0xB8, 0x91, 0xC2, 0xA2, 0x11,
    0x16, 0x7A, 0xBB, 0x8C, 0x5E, 0x07, 0x9E, 0x09, 0xE2, 0xC8, 0xA8, 0x33, 0x9C,
];
pub(super) fn num(b: &mut &[u8]) -> Result<u16> {
    Ok(u16::from_be_bytes(take(b, 2)?.try_into().unwrap()))
}
pub(super) fn list<'a>(b: &mut &'a [u8], width: usize) -> Result<&'a [u8]> {
    let n = take(b, width)?.iter().fold(0usize, |v, x| v << 8 | *x as usize);
    take(b, n)
}
pub(super) fn push(b: &mut Vec<u8>, width: usize, data: &[u8]) -> Result<()> {
    if data.len() >= 1usize << (8 * width) {
        return Err(invalid("TLS vector too long"));
    }
    b.extend_from_slice(&(data.len() as u32).to_be_bytes()[4 - width..]);
    b.extend(data);
    Ok(())
}
pub(super) fn ext(b: &mut Vec<u8>, kind: u16, data: &[u8]) -> Result<()> {
    b.extend(kind.to_be_bytes());
    push(b, 2, data)
}
pub(super) fn extensions<'a>(b: &mut &'a [u8], client_hello: bool) -> Result<BTreeMap<u16, &'a [u8]>> {
    let mut list_bytes = list(b, 2)?;
    if !b.is_empty() {
        return Err(invalid("trailing hello data"));
    }
    let mut map = BTreeMap::new();
    while !list_bytes.is_empty() {
        let t = num(&mut list_bytes)?;
        let val = list(&mut list_bytes, 2)?;
        if client_hello && t == EXT_PRE_SHARED_KEY && !list_bytes.is_empty() {
            return Err(TlsError::IllegalParameter.into());
        }
        if map.insert(t, val).is_some() {
            return Err(invalid("duplicate TLS extension"));
        }
    }
    Ok(map)
}
pub(super) const H3: &[u8] = b"\x00\x03\x02h3";
/// What Chromium adds to the schemes of [`CLIENT_SIG_SCHEMES`] over QUIC: RSA PKCS#1 with SHA-1,
/// which only ever described certificates and which neither browser accepts in one.
const SIG_RSA_PKCS1_SHA1: u16 = 0x0201;

fn codes(width: usize, list: &[u16]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    push(&mut bytes, width, &list.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<_>>())?;
    Ok(bytes)
}

/// `ech` is the GREASE `encrypted_client_hello` body of a Chromium hello.
pub(super) fn client_hello(
    random: &[u8; 32], group: u16, key: &[u8], hybrid: Option<&[u8]>, ech: &[u8], cfg: &TlsClientConfig, params: &[u8],
    cookie: Option<&[u8]>, prefix: Option<&TranscriptHash>,
) -> Result<Vec<u8>> {
    let chromium = cfg.hello_profile == TlsHelloProfile::Chromium;
    let seed = sha256(&[b"mkp-tls-grease".as_slice(), random].concat());
    let grease = |i: usize| (seed[i] & 0xf0) | 0x0a;
    let ext1 = grease(1);
    let mut ext2 = grease(2);
    if ext1 == ext2 { ext2 = ext2.wrapping_add(0x10); }
    let grease_group = u16::from_be_bytes([grease(3); 2]);
    // Chromium leaves GREASE out of its QUIC hello.
    let codes = |width: usize, lead: u16, list: &[u16]| {
        codes(width, &(!chromium).then_some(lead).into_iter().chain(list.iter().copied()).collect::<Vec<_>>())
    };
    let mut b = vec![3, 3];
    b.extend(random);
    b.push(0); // QUIC never uses the TLS legacy session ID
    b.extend(codes(2, u16::from_be_bytes([grease(0); 2]), &[0x1301, 0x1302, 0x1303])?);
    b.extend([1, 0]);
    let mut order = [0, 10, 16, 5, 13, 18, 51, 45, 43, 27, 35, 57, 44];
    if chromium {
        order = [0, 10, 16, 13, 51, 45, 43, 27, 57, 44, ALPS, ECH, TRUST_ANCHORS];
        let seed = sha256(&[b"mkp-ext-perm".as_slice(), random].concat());
        for (i, draw) in (1..order.len()).rev().zip(seed.chunks_exact(2)) {
            let j = u16::from_be_bytes([draw[0], draw[1]]) as usize % (i + 1);
            order.swap(i, j);
        }
    }
    let mut e = Vec::new();
    if !chromium { ext(&mut e, u16::from_be_bytes([ext1; 2]), &[])?; }
    for id in order {
        match id {
            0 => {
                if let Some(host) = cfg.server_name.as_deref().filter(|h| !h.is_empty() && h.parse::<std::net::IpAddr>().is_err()) {
                    let mut entry = vec![0];
                    push(&mut entry, 2, host.as_bytes())?;
                    let mut names = Vec::new();
                    push(&mut names, 2, &entry)?;
                    ext(&mut e, id, &names)?;
                }
            }
            10 if chromium => ext(&mut e, id, &codes(2, grease_group, &[GROUP_X25519MLKEM768, 29, 23, 24])?)?,
            10 => ext(&mut e, id, &codes(2, grease_group, &[29, 23, 24])?)?,
            16 => ext(&mut e, id, H3)?,
            5 => ext(&mut e, id, &[1, 0, 0, 0, 0])?,
            13 => {
                let last = chromium.then_some(SIG_RSA_PKCS1_SHA1);
                let schemes: Vec<_> = CLIENT_SIG_SCHEMES.iter().copied().chain(last).collect();
                ext(&mut e, id, &self::codes(2, &schemes)?)?;
            }
            ALPS => ext(&mut e, id, H3)?,
            ECH => ext(&mut e, id, ech)?,
            // An empty list names no anchor but still asks the server which ones it has.
            TRUST_ANCHORS => ext(&mut e, id, &[0, 0])?,
            18 | 35 => ext(&mut e, id, &[])?,
            51 => {
                let mut entries = Vec::new();
                if !chromium {
                    entries.extend(grease_group.to_be_bytes());
                    entries.extend([0, 1, 0]);
                }
                if let Some(offer) = hybrid {
                    entries.extend(GROUP_X25519MLKEM768.to_be_bytes());
                    push(&mut entries, 2, offer)?;
                }
                entries.extend(group.to_be_bytes());
                push(&mut entries, 2, key)?;
                let mut shares = Vec::new();
                push(&mut shares, 2, &entries)?;
                ext(&mut e, id, &shares)?;
            }
            45 => ext(&mut e, id, &[1, 1])?,
            43 => ext(&mut e, id, &codes(1, u16::from_be_bytes([grease(4); 2]), &[0x0304])?)?,
            27 if cfg.cert_decompressor.is_some() && !cfg.cert_compress_algs.is_empty() => {
                ext(&mut e, id, &self::codes(1, &cfg.cert_compress_algs)?)?;
            }
            57 => ext(&mut e, id, params)?,
            44 => {
                if let Some(cookie) = cookie {
                    let mut data = Vec::new();
                    push(&mut data, 2, cookie)?;
                    ext(&mut e, id, &data)?;
                }
            }
            _ => {}
        }
    }
    if !chromium { ext(&mut e, u16::from_be_bytes([ext2; 2]), &[0])?; }
    if let Some(ticket) = &cfg.resumption_ticket {
        let psk = build_psk_extension(ticket);
        let unpadded = 4 + b.len() + 2 + e.len() + psk.len();
        if (256..=511).contains(&unpadded) {
            ext(&mut e, 21, &vec![0; 512usize.saturating_sub(unpadded + 4)])?;
        }
        e.extend(psk);
    }
    push(&mut b, 2, &e)?;
    let mut message = vec![1];
    push(&mut message, 3, &b)?;
    if let Some(ticket) = &cfg.resumption_ticket { fill_psk_binder(&mut message, ticket, prefix); }
    Ok(message)
}

pub(super) fn server_hello(random: &[u8; 32], group: u16, key: Option<&[u8]>, session: &[u8], suite: Suite, resumed: bool) -> Result<Vec<u8>> {
    let mut b = vec![3, 3];
    b.extend(random);
    push(&mut b, 1, session)?;
    b.extend(suite.code().to_be_bytes());
    b.push(0);
    let mut e = Vec::new();
    ext(&mut e, 43, &[3, 4])?;
    let mut share = group.to_be_bytes().to_vec();
    if let Some(key) = key { push(&mut share, 2, key)?; }
    ext(&mut e, 51, &share)?;
    if resumed { ext(&mut e, EXT_PRE_SHARED_KEY, &[0, 0])?; }
    push(&mut b, 2, &e)?;
    Ok(b)
}

pub(super) struct Hello<'a> {
    pub group: u16,
    pub key: Option<&'a [u8]>,
    pub session: &'a [u8],
    pub suite: Suite,
    pub params: Option<&'a [u8]>,
    pub is_hrr: bool,
    pub cookie: Option<&'a [u8]>,
    pub selected_identity: Option<u16>,
    #[cfg(test)]
    pub psk_offer: Option<&'a [u8]>,
}
fn required<'a>(e: &BTreeMap<u16, &'a [u8]>, k: u16) -> Result<&'a [u8]> {
    e.get(&k).copied().ok_or_else(|| invalid("missing TLS extension"))
}
fn vector_codes(b: &[u8], width: usize) -> Result<&[u8]> {
    let mut b = b;
    let codes = list(&mut b, width)?;
    if !b.is_empty() || codes.len() % 2 != 0 {
        return Err(invalid("invalid TLS code list"));
    }
    Ok(codes)
}
pub(super) fn parse_hello(mut b: &[u8], client: bool, prefer_group: Option<u16>) -> Result<Hello<'_>> {
    if num(&mut b)? != 0x303 {
        return Err(TlsError::ProtocolVersion.into());
    }
    let random = take(&mut b, 32)?;
    let is_hrr = !client && random == HRR_RANDOM;
    let session = list(&mut b, 1)?;
    if session.len() > 32 || !client && !session.is_empty() {
        return Err(invalid("invalid session ID"));
    }
    let suites = if client { list(&mut b, 2)? } else { take(&mut b, 2)? };
    if suites.len() % 2 != 0 {
        return Err(invalid("odd cipher suite list"));
    }
    let comp = if client { list(&mut b, 1)? } else { take(&mut b, 1)? };
    if comp != [0] {
        return Err(invalid("TLS compression"));
    }
    if !client && b.is_empty() { return Err(TlsError::ProtocolVersion.into()); }
    let e = extensions(&mut b, client)?;
    let psk = e.get(&EXT_PRE_SHARED_KEY).copied();
    let selected_identity = match (client, psk) {
        (false, Some([a, b])) if !is_hrr => Some(u16::from_be_bytes([*a, *b])),
        (false, Some(_)) => return Err(TlsError::IllegalParameter.into()),
        _ => None,
    };
    let versions = e.get(&43).copied().ok_or(TlsError::ProtocolVersion)?;
    if !client && versions != [3, 4] { return Err(TlsError::ProtocolVersion.into()); }
    let suite = suites
        .chunks_exact(2)
        .find_map(|s| Suite::from_code(u16::from_be_bytes([s[0], s[1]])))
        .ok_or_else(|| invalid("no shared TLS cipher"))?;
    let mut shares = e.get(&51).copied().ok_or(TlsError::IllegalParameter)?;
    let group = if client {
        if !vector_codes(versions, 1)?.chunks_exact(2).any(|s| s == [3, 4])
            || !vector_codes(required(&e, 13)?, 2)?.chunks_exact(2).any(|s| s == [4, 3])
        {
            return Err(invalid("no compatible TLS parameters"));
        }
        let mut alpn = required(&e, 16)?;
        let mut protocols = list(&mut alpn, 2)?;
        let mut found = false;
        while !protocols.is_empty() {
            found |= list(&mut protocols, 1)? == b"h3";
        }
        if !found || !alpn.is_empty() {
            return Err(invalid("missing h3 ALPN"));
        }
        let entries = list(&mut shares, 2)?;
        if !shares.is_empty() {
            return Err(invalid("trailing key shares"));
        }
        shares = entries;
        let groups = vector_codes(required(&e, 10)?, 2)?;
        prefer_group.into_iter().chain([GROUP_X25519MLKEM768, 29, 23, 24])
            .find(|g| groups.chunks_exact(2).any(|bytes| bytes == g.to_be_bytes()))
            .ok_or_else(|| invalid("no supported group"))?
    } else {
        num(&mut shares).map_err(|_| TlsError::IllegalParameter)?
    };
    let expected_len = match group {
        GROUP_X25519MLKEM768 => if client { 1216 } else { 1120 },
        29 => 32, 23 => 65, 24 => 97, _ => return Err(TlsError::IllegalParameter.into()),
    };
    let key = if client {
        let mut selected = None;
        while !shares.is_empty() {
            let offered = num(&mut shares)?;
            let key = list(&mut shares, 2)?;
            if offered == group && selected.replace(key).is_some() { return Err(invalid("duplicate key share")); }
        }
        selected
    } else if is_hrr { None } else { Some(list(&mut shares, 2).map_err(|_| TlsError::IllegalParameter)?) };
    if !shares.is_empty() || key.is_some_and(|k| k.len() != expected_len) { return Err(TlsError::IllegalParameter.into()); }
    let cookie = match e.get(&44).copied() {
        Some(mut data) if is_hrr || client => {
            let cookie = list(&mut data, 2)?;
            if cookie.is_empty() || !data.is_empty() { return Err(invalid("invalid TLS cookie")); }
            Some(cookie)
        }
        Some(_) => return Err(invalid("unexpected TLS cookie")),
        None => None,
    };
    let params = if client { Some(required(&e, 57)?) } else { None };
    Ok(Hello { group, key, session, suite, params, is_hrr, cookie, selected_identity,
        #[cfg(test)]
        psk_offer: psk.filter(|_| client && e.get(&45).is_some_and(|m| m.first().is_some_and(|&n|
            usize::from(n) + 1 == m.len() && m[1..].contains(&1)))),
    })
}
