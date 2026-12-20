#![forbid(unsafe_code)]
use super::{
    invalid,
    wire::{put, put_vec, varint, vector, MAX_VARINT},
    Result,
};
use std::collections::BTreeSet;
use makepad_os_net::tls13::TlsHelloProfile;

#[derive(Clone, Debug)]
pub struct TransportParams {
    pub max_idle_timeout: u64,
    pub max_udp_payload_size: u64,
    pub grease_quic_bit: bool,
    pub grease_param: Option<(u64, Vec<u8>)>,
    pub max_data: u64,
    pub bidi_local: u64,
    pub bidi_remote: u64,
    pub uni_data: u64,
    pub bidi_streams: u64,
    pub uni_streams: u64,
    pub datagram_size: u64,
    pub ack_delay_exponent: u64,
    pub max_ack_delay: u64,
    pub active_cid_limit: u64,
    pub reset_token: Option<[u8; 16]>,
}
fn random_grease_param() -> (u64, Vec<u8>) {
    let mut random = [0; 13];
    if makepad_network::os_random(&mut random).is_err() { random = [0; 13]; }
    let n = 1 + u64::from(u32::from_be_bytes(random[..4].try_into().unwrap()));
    (31 * n + 27, random[5..5 + usize::from(random[4] % 9)].to_vec())
}
/// Chromium's GREASE parameter: any reserved ID, with up to 15 bytes.
fn chromium_grease_param() -> (u64, Vec<u8>) {
    let mut random = [0; 24];
    if makepad_network::os_random(&mut random).is_err() { random = [0; 24]; }
    let n = u64::from_be_bytes(random[..8].try_into().unwrap()) % ((MAX_VARINT - 27) / 31 + 1);
    (31 * n + 27, random[9..9 + usize::from(random[8] % 16)].to_vec())
}

// Numeric wire IDs, local defaults and defaults when a peer omits the parameter
// must agree in both directions. IDs without an integer payload are handled separately.
macro_rules! numeric_params {
    ($($id:literal => $name:ident: $local:literal, $peer:literal;)+) => {
        impl Default for TransportParams {
            fn default() -> Self {
                Self {
                    $($name: $local,)+
                    grease_quic_bit: true,
                    grease_param: Some(random_grease_param()),
                    reset_token: None,
                }
            }
        }
        impl TransportParams {
            const PEER_DEFAULTS: Self = Self {
                $($name: $peer,)+
                grease_quic_bit: false,
                grease_param: None,
                reset_token: None,
            };
            fn numbers(&self) -> impl Iterator<Item = (u64, u64, u64)> {
                [$(($id, self.$name, $peer),)+].into_iter()
            }
            fn number_mut(&mut self, id: u64) -> Option<&mut u64> {
                match id {
                    $($id => Some(&mut self.$name),)+
                    _ => None,
                }
            }
        }
    };
}

numeric_params! {
    1 => max_idle_timeout: 30_000, 0;
    3 => max_udp_payload_size: 1472, 65527;
    4 => max_data: 15_728_640, 0;
    5 => bidi_local: 6_291_456, 0;
    6 => bidi_remote: 6_291_456, 0;
    7 => uni_data: 6_291_456, 0;
    8 => bidi_streams: 100, 0;
    9 => uni_streams: 100, 0;
    10 => ack_delay_exponent: 3, 3;
    11 => max_ack_delay: 25, 25;
    14 => active_cid_limit: 2, 2;
    32 => datagram_size: 65536, 0;
}

impl TransportParams {
    pub fn browser() -> Self {
        Self::browser_for_profile(TlsHelloProfile::Safari)
    }

    pub fn browser_for_profile(profile: TlsHelloProfile) -> Self {
        match profile {
            TlsHelloProfile::Safari => Self { max_idle_timeout: 60_000, datagram_size: 0, ..Self::default() },
            // Three HTTP/3 critical streams in addition to the application stream budget.
            TlsHelloProfile::Chromium => Self {
                uni_streams: 103, grease_quic_bit: false, grease_param: Some(chromium_grease_param()), ..Self::default()
            },
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.max_idle_timeout > MAX_VARINT || !(1200..=65527).contains(&self.max_udp_payload_size)
            || self.grease_param.as_ref().is_some_and(|(k, _)| *k < 27 || *k > MAX_VARINT || (*k - 27) % 31 != 0)
            || self.bidi_streams > 1 << 60
            || self.uni_streams > 1 << 60
            || self.ack_delay_exponent > 20
            || self.max_ack_delay >= 1 << 14
            || !(2..=MAX_VARINT).contains(&self.active_cid_limit)
            || [self.max_data, self.uni_data, self.bidi_local, self.bidi_remote, self.datagram_size]
                .iter()
                .any(|n| *n > MAX_VARINT)
        {
            return Err(invalid("invalid QUIC transport parameters"));
        }
        Ok(())
    }
    pub(super) fn encode_client(&self, scid: &[u8], profile: TlsHelloProfile) -> Result<Vec<u8>> {
        self.encode(scid, None, None, profile == TlsHelloProfile::Chromium)
    }
    pub(super) fn encode_server(&self, scid: &[u8], original: &[u8], retry: Option<&[u8]>) -> Result<Vec<u8>> {
        self.encode(scid, Some(original), retry, false)
    }
    fn encode(&self, scid: &[u8], original: Option<&[u8]>, retry: Option<&[u8]>, chromium: bool) -> Result<Vec<u8>> {
        self.validate()?;
        let mut fields = vec![(15, scid.to_vec())];
        if let Some(id) = original { fields.push((0, id.to_vec())); }
        if let Some(token) = self.reset_token {
            if original.is_none() { return Err(invalid("client cannot send reset token")); }
            fields.push((2, token.to_vec()));
        }
        if let Some(id) = retry { fields.push((16, id.to_vec())); }
        if self.grease_quic_bit { fields.push((0x2ab2, Vec::new())); }
        if let Some(param) = &self.grease_param { fields.push(param.clone()); }
        if chromium {
            // RFC 9368 version_information: version 1 chosen, a reserved one and 1 available.
            let mut reserved = [0; 4];
            makepad_network::os_random(&mut reserved)?;
            fields.push((0x11, [[0, 0, 0, 1], reserved.map(|b| b & 0xf0 | 0x0a), [0, 0, 0, 1]].concat()));
            // Chromium's connection options. This one says that it takes HTTP/3 ORIGIN frames.
            fields.push((0x3128, b"ORIG".to_vec()));
        }
        for (k, v, default) in self.numbers() {
            if v == default && (matches!(k, 1 | 3 | 32) || chromium && matches!(k, 10 | 11 | 14)) {
                continue;
            }
            let mut value = Vec::new();
            put(&mut value, v)?;
            fields.push((k, value));
        }
        let mut draws = vec![0; fields.len() * 2];
        if makepad_network::os_random(&mut draws).is_ok() {
            for (i, draw) in (1..fields.len()).rev().zip(draws.chunks_exact(2)) {
                let j = u16::from_be_bytes([draw[0], draw[1]]) as usize % (i + 1);
                fields.swap(i, j);
            }
        }
        let mut b = Vec::new();
        for (id, value) in fields {
            put(&mut b, id)?;
            put_vec(&mut b, &value)?;
        }
        Ok(b)
    }
    pub(super) fn decode(
        mut b: &[u8],
        scid: &[u8],
        original: Option<&[u8]>,
        retry: Option<&[u8]>,
    ) -> Result<Self> {
        let mut p = Self::PEER_DEFAULTS;
        let mut seen = BTreeSet::new();
        while !b.is_empty() {
            let k = varint(&mut b)?;
            let mut v = vector(&mut b)?;
            if !seen.insert(k) {
                return Err(invalid("duplicate transport parameter"));
            }
            match k {
                0 if original != Some(v) => return Err(invalid("original destination CID mismatch")),
                15 if v != scid => return Err(invalid("initial source CID mismatch")),
                16 if retry != Some(v) => return Err(invalid("retry source CID mismatch")),
                2 if original.is_none() || v.len() != 16 => return Err(invalid("invalid reset token")),
                2 => p.reset_token = Some(v.try_into().unwrap()),
                12 if !v.is_empty() => return Err(invalid("invalid disable_active_migration")),
                13 if original.is_none() => return Err(invalid("unexpected preferred address")),
                // RFC 9368 §4: whole versions, the first of them the one in use.
                0x11 if v.len() % 4 != 0 || v.get(..4) != Some(&[0, 0, 0, 1]) => {
                    return Err(invalid("invalid version information"));
                }
                0x2ab2 => {
                    if !v.is_empty() { return Err(invalid("invalid grease_quic_bit")); }
                    p.grease_quic_bit = true;
                }
                id if id >= 27 && (id - 27) % 31 == 0 && p.grease_param.is_none() => {
                    p.grease_param = Some((id, v.to_vec()));
                }
                _ => {
                    let Some(field) = p.number_mut(k) else { continue };
                    let n = varint(&mut v)?;
                    if !v.is_empty() {
                        return Err(invalid("transport parameter trailing data"));
                    }
                    if k == 14 && n < 2 {
                        return Err(invalid("invalid active CID limit"));
                    }
                    *field = n;
                }
            }
        }
        if !seen.contains(&15)
            || original.is_some() && !seen.contains(&0)
            || retry.is_some() && !seen.contains(&16)
        {
            return Err(invalid("missing connection ID parameter"));
        }
        p.validate()?;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quic::{crypto::initial_keys, wire::{self, Frame, Header, Kind}, Connection, Event, TlsClientConfig};

    #[test]
    fn chromium_transport_parameters_omit_defaults_and_preserve_explicit_limits() -> Result<()> {
        let profile = TlsHelloProfile::Chromium;
        let mut p = TransportParams::browser_for_profile(profile);
        let encoded = p.encode_client(&[], profile)?;
        let mut fields = encoded.as_slice();
        let mut sent = Vec::new();
        while !fields.is_empty() {
            let id = varint(&mut fields)?;
            let value = vector(&mut fields)?;
            sent.push(id);
            match id {
                0x11 => assert!(value.len() == 12 && value[..4] == value[8..] && value[4..8].iter().all(|b| b & 15 == 10)),
                0x3128 => assert_eq!(value, b"ORIG"),
                _ => {}
            }
        }
        sent.sort();
        let grease = p.grease_param.clone().unwrap();
        assert!((grease.0 - 27) % 31 == 0 && grease.1.len() < 16);
        sent.retain(|id| *id != grease.0);
        assert_eq!(sent, [1, 3, 4, 5, 6, 7, 8, 9, 15, 0x11, 0x20, 0x3128]);
        let peer = TransportParams::decode(&encoded, &[], None, None)?;
        assert_eq!((peer.max_idle_timeout, peer.max_udp_payload_size), (30_000, 1472));
        assert_eq!((peer.bidi_streams, peer.uni_streams, peer.datagram_size), (100, 103, 65_536));
        assert_eq!(peer.max_data, 15_728_640);
        assert_eq!((peer.bidi_local, peer.bidi_remote, peer.uni_data), (6_291_456, 6_291_456, 6_291_456));
        assert!(!peer.grease_quic_bit);
        assert_eq!(p.grease_param, peer.grease_param);
        p.ack_delay_exponent = 2;
        p.max_ack_delay = 10;
        p.active_cid_limit = 5;
        let peer = TransportParams::decode(&p.encode_client(&[], profile)?, &[], None, None)?;
        assert_eq!((peer.ack_delay_exponent, peer.max_ack_delay, peer.active_cid_limit), (2, 10, 5));
        Ok(())
    }

    #[test]
    fn quic_transport_params_browser_defaults_and_grease_bit() -> Result<()> {
        let p = TransportParams::browser();
        let encoded = p.encode_client(b"client", TlsHelloProfile::Safari)?;
        let decoded = TransportParams::decode(&encoded, b"client", None, None)?;
        assert_eq!((decoded.max_idle_timeout, decoded.max_udp_payload_size), (60_000, 1472));
        assert_eq!(decoded.max_data, 15_728_640);
        assert_eq!((decoded.bidi_local, decoded.bidi_remote, decoded.uni_data), (6_291_456, 6_291_456, 6_291_456));
        assert_eq!(decoded.datagram_size, 0);
        assert!(decoded.grease_quic_bit);
        assert_eq!(p.grease_param, decoded.grease_param);
        let (id, value) = decoded.grease_param.unwrap();
        assert!(id >= 58 && (id - 27) % 31 == 0 && value.len() <= 8);
        let mut malformed = vec![15, 0];
        put(&mut malformed, 0x2ab2)?;
        put_vec(&mut malformed, &[0])?;
        assert!(TransportParams::decode(&malformed, &[], None, None).is_err());

        for allow in [true, false] {
            let mut client = Connection::client(TlsClientConfig::insecure(None), TransportParams { grease_quic_bit: allow, ..p.clone() })?;
            let first = client.transmit(0)?.unwrap();
            let ch = Header::parse(&first, 0)?;
            let (_, sk) = initial_keys(ch.dcid);
            let mut frames = Vec::new();
            Frame::Close { code: 0, frame: Some(0), reason: vec![] }.encode(&mut frames)?;
            let mut h = wire::header(Kind::Initial, ch.scid, b"server", &[], 0, 4, frames.len() + 16, false)?;
            h[0] &= !0x40; // authenticate the cleared bit as part of the header
            let packet = sk.seal(h, 0, &frames)?;
            assert!(Header::parse(&packet, 0).is_err());
            client.receive(1, &packet)?;
            assert_eq!(matches!(client.next_event(), Some(Event::Closed { .. })), allow);
        }
        Ok(())
    }
}
