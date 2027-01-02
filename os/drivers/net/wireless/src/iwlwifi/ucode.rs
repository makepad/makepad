//! The Intel `IWL\n` TLV firmware image (`iwlwifi-*.ucode`) and where it comes from.
//!
//! Firmware is never bundled or downloaded: the user puts the file into makepad-store's
//! `/firmware/`, and [`load_ucode`] reads it through a [`FirmwareStore`]. A missing file is an
//! [`IwlError::FirmwareMissing`] that names the newest expected file name, and the NIC stays
//! quiescent; nothing else fails.
//!
//! The format is Intel's, used under the BSD-3-Clause option of its driver
//! (`THIRD_PARTY_NOTICES.md` at the repo root).
//!
//! Layout (little-endian): a 88-byte header (`zero`, `magic`, 64 bytes of human-readable
//! version, `ver`, `build`, 8 ignored bytes), then TLVs of `type: u32`, `length: u32` and
//! `length` bytes padded to 4. A section TLV's first 4 bytes are its load address. Every length
//! is checked against the bytes that are there before it is used, so a broken or hostile file
//! is refused and never read past its end.
//!
//! Cost: one pass over the TLV headers; section data is borrowed, not copied.
#![forbid(unsafe_code)]

use super::regs::IwlPciId;
use super::IwlError;
use alloc::string::String;
use alloc::vec::Vec;

pub const IWL_TLV_UCODE_MAGIC: u32 = 0x0A4C_5749; // "IWL\n"
pub const IWL_TLV_HEADER_LEN: usize = 88;

pub const IWL_UCODE_TLV_SEC_RT: u32 = 19;
pub const IWL_UCODE_TLV_SEC_INIT: u32 = 20;
pub const IWL_UCODE_TLV_SEC_WOWLAN: u32 = 21;
pub const IWL_UCODE_TLV_API_CHANGES_SET: u32 = 29;
pub const IWL_UCODE_TLV_IML: u32 = 52;

/// Section load addresses that split the runtime image: LMAC sections come before the first,
/// UMAC sections after it, paging sections after the second.
pub const CPU1_CPU2_SEPARATOR_SECTION: u32 = 0xFFFF_CCCC;
pub const PAGING_SEPARATOR_SECTION: u32 = 0xAAAA_BBBB;

pub use crate::firmware::FirmwareStore;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UcodeSection<'a> {
    pub target_addr: u32,
    pub data: &'a [u8],
}

impl UcodeSection<'_> {
    pub const fn is_separator(&self) -> bool {
        self.target_addr == CPU1_CPU2_SEPARATOR_SECTION || self.target_addr == PAGING_SEPARATOR_SECTION
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedUcode<'a> {
    pub human_readable: &'a str,
    pub build: u32,
    pub iml: Option<&'a [u8]>,
    pub rt_sections: Vec<UcodeSection<'a>>,
    pub api_flags: [u8; 16],
}

/// The runtime image split as the context info lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RtImage<'s, 'a> {
    pub lmac: Vec<&'s UcodeSection<'a>>,
    pub umac: Vec<&'s UcodeSection<'a>>,
    pub paging: Vec<&'s UcodeSection<'a>>,
}

impl<'a> ParsedUcode<'a> {
    /// Whether API flag `bit` (0..128) is set.
    pub fn has_api(&self, bit: usize) -> bool {
        bit < 128 && self.api_flags[bit / 8] >> (bit % 8) & 1 != 0
    }

    /// LMAC, UMAC and paging sections, split at the separator sections (which are dropped).
    pub fn rt_image(&self) -> RtImage<'_, 'a> {
        let mut img = RtImage::default();
        let mut part = 0;
        for s in &self.rt_sections {
            match s.target_addr {
                CPU1_CPU2_SEPARATOR_SECTION => part = part.max(1),
                PAGING_SEPARATOR_SECTION => part = 2,
                _ => match part {
                    0 => img.lmac.push(s),
                    1 => img.umac.push(s),
                    _ => img.paging.push(s),
                },
            }
        }
        img
    }
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn parse_iwl_tlv_ucode(bytes: &[u8]) -> Result<ParsedUcode<'_>, IwlError> {
    if bytes.len() < IWL_TLV_HEADER_LEN {
        return Err(IwlError::Truncated);
    }
    if le32(bytes, 0) != 0 || le32(bytes, 4) != IWL_TLV_UCODE_MAGIC {
        return Err(IwlError::BadMagic);
    }
    let name = &bytes[8..72];
    let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
    let human_readable = core::str::from_utf8(name).map_err(|_| IwlError::BadTlv { tlv_type: 0 })?;
    let build = le32(bytes, 76);
    let mut out = ParsedUcode { human_readable, build, iml: None, rt_sections: Vec::new(), api_flags: [0; 16] };
    let mut at = IWL_TLV_HEADER_LEN;
    while at < bytes.len() {
        if bytes.len() - at < 8 {
            return Err(IwlError::Truncated);
        }
        let tlv_type = le32(bytes, at);
        let len = le32(bytes, at + 4) as usize;
        let body_at = at + 8;
        if len > bytes.len() - body_at {
            return Err(IwlError::Truncated);
        }
        let body = &bytes[body_at..body_at + len];
        match tlv_type {
            IWL_UCODE_TLV_SEC_RT => {
                if len < 4 {
                    return Err(IwlError::BadTlv { tlv_type });
                }
                out.rt_sections.push(UcodeSection { target_addr: le32(body, 0), data: &body[4..] });
            }
            IWL_UCODE_TLV_API_CHANGES_SET => {
                if len != 8 {
                    return Err(IwlError::BadTlv { tlv_type });
                }
                let index = le32(body, 0) as usize;
                // Flag words past the 128 bits this driver knows are about APIs it does not use.
                if index < 4 {
                    out.api_flags[index * 4..index * 4 + 4].copy_from_slice(&body[4..8]);
                }
            }
            IWL_UCODE_TLV_IML => out.iml = Some(body),
            // INIT and WoWLAN images, capabilities, debug and every newer TLV are not needed to
            // run: skipped by length.
            _ => {}
        }
        // The last TLV may end without its padding.
        at = (body_at + len.next_multiple_of(4)).min(bytes.len());
    }
    if out.rt_image().lmac.is_empty() {
        return Err(IwlError::NoRuntimeImage);
    }
    Ok(out)
}

/// The store path of `id`'s firmware for API version `api`.
pub fn firmware_path(id: &IwlPciId, api: u16) -> String {
    alloc::format!("/firmware/{}-{}.ucode", id.fw_stem, api)
}

/// Reads `id`'s firmware, newest API first. The error names the newest file the user can add.
pub fn load_ucode(store: &dyn FirmwareStore, id: &'static IwlPciId) -> Result<(u16, Vec<u8>), IwlError> {
    for api in (id.api_min..=id.api_max).rev() {
        if let Some(bytes) = store.load_firmware(&firmware_path(id, api)) {
            return Ok((api, bytes));
        }
    }
    Err(IwlError::FirmwareMissing { id })
}
