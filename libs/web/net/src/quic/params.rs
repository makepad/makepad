#![forbid(unsafe_code)]
use super::{
    invalid,
    wire::{put, put_vec, varint, vector, MAX_VARINT},
    Result,
};
use std::collections::BTreeSet;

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

impl Default for TransportParams {
    fn default() -> Self {
        Self {
            max_idle_timeout: 30_000,
            max_udp_payload_size: 1472,
            grease_quic_bit: true,
            grease_param: Some(random_grease_param()),
            max_data: 15_728_640,
            bidi_local: 6_291_456,
            bidi_remote: 6_291_456,
            uni_data: 6_291_456,
            bidi_streams: 100,
            uni_streams: 100,
            datagram_size: 65536,
            ack_delay_exponent: 3,
            max_ack_delay: 25,
            active_cid_limit: 2,
            reset_token: None,
        }
    }
}
impl TransportParams {
    pub fn browser() -> Self {
        Self { max_idle_timeout: 60_000, datagram_size: 0, ..Self::default() }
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
    pub(super) fn encode(&self, scid: &[u8], original: Option<&[u8]>, retry: Option<&[u8]>) -> Result<Vec<u8>> {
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
        for (k, v) in [
            (1, self.max_idle_timeout),
            (3, self.max_udp_payload_size),
            (4, self.max_data),
            (5, self.bidi_local),
            (6, self.bidi_remote),
            (7, self.uni_data),
            (8, self.bidi_streams),
            (9, self.uni_streams),
            (10, self.ack_delay_exponent),
            (11, self.max_ack_delay),
            (14, self.active_cid_limit),
            (32, self.datagram_size),
        ] {
            if matches!((k, v), (1, 0) | (3, 65527) | (32, 0)) { continue; }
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
        let mut p = Self {
            max_idle_timeout: 0,
            max_udp_payload_size: 65527,
            grease_quic_bit: false,
            grease_param: None,
            max_data: 0,
            bidi_local: 0,
            bidi_remote: 0,
            uni_data: 0,
            bidi_streams: 0,
            uni_streams: 0,
            datagram_size: 0,
            ack_delay_exponent: 3,
            max_ack_delay: 25,
            active_cid_limit: 2,
            reset_token: None,
        };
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
                1 | 3..=11 | 14 | 32 => {
                    let n = varint(&mut v)?;
                    if !v.is_empty() {
                        return Err(invalid("transport parameter trailing data"));
                    }
                    match k {
                        1 => p.max_idle_timeout = n,
                        3 => p.max_udp_payload_size = n,
                        4 => p.max_data = n,
                        5 => p.bidi_local = n,
                        6 => p.bidi_remote = n,
                        7 => p.uni_data = n,
                        8 => p.bidi_streams = n,
                        9 => p.uni_streams = n,
                        10 => p.ack_delay_exponent = n,
                        11 => p.max_ack_delay = n,
                        14 if n < 2 => return Err(invalid("invalid active CID limit")),
                        14 => p.active_cid_limit = n,
                        32 => p.datagram_size = n,
                        _ => {}
                    }
                }
                0x2ab2 => {
                    if !v.is_empty() { return Err(invalid("invalid grease_quic_bit")); }
                    p.grease_quic_bit = true;
                }
                id if id >= 27 && (id - 27) % 31 == 0 && p.grease_param.is_none() => {
                    p.grease_param = Some((id, v.to_vec()));
                }
                _ => {}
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
    fn quic_transport_params_browser_defaults_and_grease_bit() -> Result<()> {
        let p = TransportParams::browser();
        let encoded = p.encode(b"client", None, None)?;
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
