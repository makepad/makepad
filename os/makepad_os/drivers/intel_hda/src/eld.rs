//! EDID-like data exported by an HDMI or DisplayPort codec pin.
use crate::HdaError;
use alloc::{string::String, vec::Vec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EldConnType {
    Hdmi,
    DisplayPort,
    Reserved(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShortAudioDesc {
    pub format_code: u8,
    pub max_channels: u8,
    pub sample_rates: u8,
    /// LPCM depth flags; other formats carry codec-specific data here.
    pub bit_depths: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HdmiEld {
    pub version: u8,
    pub conn_type: EldConnType,
    pub manufacturer_id: u16,
    pub product_id: u16,
    pub port_id: u64,
    pub monitor_name: String,
    pub sads: Vec<ShortAudioDesc>,
}

pub fn parse_eld(bytes: &[u8]) -> Result<HdmiEld, HdaError> {
    let bad = HdaError::EldMalformed;
    if bytes.len() < 20 || bytes[0] >> 3 != 2 {
        return Err(bad);
    }
    let baseline = bytes.get(..4 + usize::from(bytes[2]) * 4).ok_or(bad)?;
    let name_len = usize::from(bytes[4] & 31);
    if name_len > 16 {
        return Err(bad);
    }
    let name = baseline.get(20..20 + name_len).ok_or(bad)?;
    let start = 20 + name_len;
    let desc = baseline.get(start..start + usize::from(bytes[5] >> 4) * 3).ok_or(bad)?;
    Ok(HdmiEld {
        version: 2,
        conn_type: match (bytes[5] >> 2) & 3 {
            0 => EldConnType::Hdmi,
            1 => EldConnType::DisplayPort,
            n => EldConnType::Reserved(n),
        },
        manufacturer_id: u16::from_be_bytes([bytes[16], bytes[17]]),
        product_id: u16::from_le_bytes([bytes[18], bytes[19]]),
        port_id: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        monitor_name: String::from_utf8_lossy(name).trim_end_matches(['\0', ' ', '\n']).into(),
        sads: desc
            .chunks_exact(3)
            .map(|d| ShortAudioDesc {
                format_code: (d[0] >> 3) & 15,
                max_channels: (d[0] & 7) + 1,
                sample_rates: d[1] & 127,
                bit_depths: d[2],
            })
            .collect(),
    })
}
