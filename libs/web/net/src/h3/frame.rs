#![forbid(unsafe_code)]
use crate::quic::{
    invalid,
    wire::{put, varint},
    Result,
};
use std::collections::BTreeMap;
pub const DATA: u64 = 0;
pub const HEADERS: u64 = 1;
pub const CANCEL_PUSH: u64 = 3;
pub const SETTINGS: u64 = 4;
pub const GOAWAY: u64 = 7;
pub const MAX_PUSH_ID: u64 = 13;
pub const ENABLE_CONNECT_PROTOCOL: u64 = 8;
pub const H3_DATAGRAM: u64 = 0x33;
/// WebTransport draft setting used with the "webtransport" extended CONNECT.
pub const ENABLE_WEBTRANSPORT: u64 = 0x2b603742;
pub fn encode(kind: u64, data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    put(&mut out, kind)?;
    put(&mut out, data.len() as u64)?;
    out.extend(data);
    Ok(out)
}
pub const QPACK_MAX_TABLE_CAPACITY: u64 = 0x01;
pub const MAX_FIELD_SECTION_SIZE: u64 = 0x06;
pub const QPACK_BLOCKED_STREAMS: u64 = 0x07;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H3SettingsConfig {
    pub max_field_section_size: Option<u64>,
    pub qpack_max_table_capacity: u64,
    pub qpack_blocked_streams: u64,
    pub enable_connect: bool,
    pub enable_datagram: bool,
    pub enable_webtransport: bool,
    /// A reserved setting (RFC 9114 §7.2.4.1): identifier and value.
    pub grease: Option<(u64, u64)>,
}

impl H3SettingsConfig {
    pub fn browser() -> Self {
        let seed = random();
        Self {
            enable_datagram: false, enable_webtransport: false,
            grease: Some((grease_id(seed & 0x0fff_ffff), (seed >> 32) & 0xffff)), ..Self::webtransport()
        }
    }

    pub fn chromium() -> Self {
        let seed = random();
        Self {
            max_field_section_size: Some(crate::NetLimits::default().max_head_bytes as u64), qpack_max_table_capacity: 65_536, qpack_blocked_streams: 100,
            enable_connect: false, enable_datagram: true, enable_webtransport: false,
            grease: Some((grease_id(seed & u64::from(u32::MAX)), seed >> 32)),
        }
    }

    pub fn webtransport() -> Self {
        Self {
            max_field_section_size: Some(crate::NetLimits::default().max_head_bytes as u64), qpack_max_table_capacity: 0, qpack_blocked_streams: 0,
            enable_connect: true, enable_datagram: true, enable_webtransport: true, grease: None,
        }
    }
}

impl Default for H3SettingsConfig {
    fn default() -> Self { Self::browser() }
}

pub const fn is_grease_id(id: u64) -> bool { id >= 0x21 && (id - 0x21) % 0x1f == 0 }
/// The n-th reserved identifier of a setting, frame or stream.
pub const fn grease_id(n: u64) -> u64 { 0x1f * n + 0x21 }
pub(crate) fn random() -> u64 {
    let mut bytes = [0; 8];
    if makepad_network::os_random(&mut bytes).is_err() { bytes = [0; 8]; }
    u64::from_le_bytes(bytes)
}

pub fn settings(datagrams: bool) -> Result<Vec<u8>> {
    settings_with_config(&H3SettingsConfig {
        enable_datagram: datagrams, enable_webtransport: datagrams, ..H3SettingsConfig::webtransport()
    })
}

pub fn settings_with_config(cfg: &H3SettingsConfig) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    for (id, value) in [
        (QPACK_MAX_TABLE_CAPACITY, Some(cfg.qpack_max_table_capacity)),
        (MAX_FIELD_SECTION_SIZE, cfg.max_field_section_size),
        (QPACK_BLOCKED_STREAMS, Some(cfg.qpack_blocked_streams)),
        (ENABLE_CONNECT_PROTOCOL, cfg.enable_connect.then_some(1)),
        (H3_DATAGRAM, cfg.enable_datagram.then_some(1)),
        (ENABLE_WEBTRANSPORT, cfg.enable_webtransport.then_some(1)),
    ] {
        if let Some(value) = value {
            put(&mut data, id)?;
            put(&mut data, value)?;
        }
    }
    if let Some((id, value)) = cfg.grease {
        put(&mut data, id)?;
        put(&mut data, value)?;
    }
    encode(SETTINGS, &data)
}
pub fn decode_settings(mut data: &[u8]) -> Result<BTreeMap<u64, u64>> {
    let mut map = BTreeMap::new();
    while !data.is_empty() {
        let k = varint(&mut data)?;
        let v = varint(&mut data)?;
        if matches!(k, 2..=5)
            || matches!(k, ENABLE_CONNECT_PROTOCOL | H3_DATAGRAM | ENABLE_WEBTRANSPORT) && v > 1
            || map.insert(k, v).is_some()
        {
            return Err(invalid("invalid HTTP/3 SETTINGS"));
        }
    }
    Ok(map)
}
pub fn id_frame(kind: u64, id: u64) -> Result<Vec<u8>> {
    let mut b = Vec::new();
    put(&mut b, id)?;
    encode(kind, &b)
}
pub(crate) fn single_id(mut b: &[u8]) -> Result<u64> {
    let id = varint(&mut b)?;
    if !b.is_empty() {
        return Err(invalid("trailing HTTP/3 frame bytes"));
    }
    Ok(id)
}
/// Consume a complete varint or leave the partial prefix in the caller's buffer.
pub(crate) fn prefix(buf: &[u8]) -> Option<(u64, usize)> {
    let mut b = buf;
    let v = varint(&mut b).ok()?;
    Some((v, buf.len() - b.len()))
}
