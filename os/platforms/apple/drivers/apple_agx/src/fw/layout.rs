//! Public M1–M3 baseline `InitData` sub-structures: `RegionB`, `RegionC`, `FWStatus`, queue
//! stats, `BufferMgrCtl`, `AGXHWDataShared1`, and the UAT level table.
//!
//! Field order and sizes follow `docs/hw-specs/apple-m4-agx-g16g.md` §3.2 (`[PUBLIC-HW-DOC]`).
//! Their placement inside the `HAL 200` / `G16G` regions (`RegionB` is `0x2658` B) is a §6 P2
//! probe item; every layout here is packed, with no implicit alignment padding.
#![forbid(unsafe_code)]

use super::{FwError, REGION_B_SIZE};
use crate::ring::{
    array_prefix, read_u32_le, read_u64_le, ChannelInfo, CHANNEL_INFO_BYTES, FW_CHANNEL_COUNT,
};
use crate::uat::{UAT_ENTRIES_PER_TABLE, UAT_L1_ENTRIES, UAT_PAGE_SHIFT, UAT_PAGE_SIZE, UAT_PA_ADDR_MASK};

pub const UAT_LEVEL_INFO_BYTES: usize = 0x20;
pub const UAT_LEVEL_COUNT: usize = 3;
pub const BUFFER_MGR_CTL_ENTRY_BYTES: usize = 0x10;
/// Entries in `InitData_BufferMgrCtl`.
pub const BUFFER_MGR_CTL_COUNT: usize = 127;
pub const BUFFER_MGR_CTL_BYTES: usize = BUFFER_MGR_CTL_ENTRY_BYTES * BUFFER_MGR_CTL_COUNT;
/// Baseline `InitData_RegionC` prefix; version-gated `u32` debug/trace fields follow it.
pub const REGION_C_BASELINE_BYTES: usize = 0x24;
pub const FW_STATUS_BYTES: usize = 0x80;
pub const GPU_QUEUE_STATS_TA_BYTES: usize = 0x18;
pub const GPU_QUEUE_STATS_3D_BYTES: usize = 0x24;
/// `InitData_GPUQueueStats3D` size once firmware inserts `pad4` (`V >= V13_0B4`).
pub const GPU_QUEUE_STATS_3D_PAD4_BYTES: usize = 0x28;
/// Channels carried by `RegionB`: `TA_0..Stats`; `FWCtl` lives in [`FwStatusBaseline`].
pub const REGION_B_CHANNEL_COUNT: usize = FW_CHANNEL_COUNT;
pub const REGION_B_BASELINE_BYTES: usize = 0x1fc;
pub const HW_DATA_SHARED1_BYTES: usize = 0xa8;

const REGION_B_ADDRS_OFF: usize = 0x160;
const REGION_B_UAT_OFF: usize = 0x198;
const REGION_B_LEVELS_OFF: usize = 0x19c;

const _: () = assert!(REGION_B_CHANNEL_COUNT * CHANNEL_INFO_BYTES + 0x50 == REGION_B_ADDRS_OFF);
const _: () = assert!(REGION_B_LEVELS_OFF + UAT_LEVEL_COUNT * UAT_LEVEL_INFO_BYTES == REGION_B_BASELINE_BYTES);
const _: () = assert!(REGION_B_BASELINE_BYTES <= REGION_B_SIZE);

/// One `UatLevelInfo` record (`0x20` B) describing a UAT translation level to the firmware.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UatLevelInfo {
    pub unk_3: u8,
    pub unk_1: u8,
    pub unk_2: u8,
    pub index_shift: u8,
    pub num_entries: u16,
    pub unk_4: u16,
    pub unk_8: u64,
    pub phys_mask: u64,
    pub index_mask: u64,
}

impl UatLevelInfo {
    /// Baseline record (`unk_3 = 8`, `unk_1 = unk_2 = 14`, `unk_4 = 0x4000`, `unk_8 = 1`) for a level
    /// indexing `num_entries` entries at `VA >> index_shift`, with the §2.3 descriptor PA mask.
    const fn baseline(index_shift: u8, num_entries: u16) -> Self {
        Self {
            unk_3: 8,
            unk_1: 14,
            unk_2: 14,
            index_shift,
            num_entries,
            unk_4: 0x4000,
            unk_8: 1,
            phys_mask: UAT_PA_ADDR_MASK,
            index_mask: ((num_entries as u64) - 1) << index_shift,
        }
    }

    pub fn encode(&self) -> [u8; UAT_LEVEL_INFO_BYTES] {
        let mut out = [0u8; UAT_LEVEL_INFO_BYTES];
        out[0x00] = self.unk_3;
        out[0x01] = self.unk_1;
        out[0x02] = self.unk_2;
        out[0x03] = self.index_shift;
        out[0x04..0x06].copy_from_slice(&self.num_entries.to_le_bytes());
        out[0x06..0x08].copy_from_slice(&self.unk_4.to_le_bytes());
        out[0x08..0x10].copy_from_slice(&self.unk_8.to_le_bytes());
        out[0x10..0x18].copy_from_slice(&self.phys_mask.to_le_bytes());
        out[0x18..0x20].copy_from_slice(&self.index_mask.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, FwError> {
        let raw = prefix::<UAT_LEVEL_INFO_BYTES>(src)?;
        Ok(Self {
            unk_3: raw[0x00],
            unk_1: raw[0x01],
            unk_2: raw[0x02],
            index_shift: raw[0x03],
            num_entries: read_u16_le(raw, 0x04),
            unk_4: read_u16_le(raw, 0x06),
            unk_8: read_u64_le(raw, 0x08),
            phys_mask: read_u64_le(raw, 0x10),
            index_mask: read_u64_le(raw, 0x18),
        })
    }
}

/// M4 43-bit, 16 KiB UAT levels (§2.1): L1 `VA[41:36]` (64 entries), L2 `VA[35:25]` and
/// L3 `VA[24:14]` (2048 entries each).
pub const fn m4_43bit_levels() -> [UatLevelInfo; UAT_LEVEL_COUNT] {
    [
        UatLevelInfo::baseline(36, UAT_L1_ENTRIES as u16),
        UatLevelInfo::baseline(25, UAT_ENTRIES_PER_TABLE as u16),
        UatLevelInfo::baseline(UAT_PAGE_SHIFT as u8, UAT_ENTRIES_PER_TABLE as u16),
    ]
}

/// One `BufferMgrCtl` entry (`16` B); `InitData_BufferMgrCtl` holds [`BUFFER_MGR_CTL_COUNT`] of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferMgrCtlEntry {
    pub unk_0: u32,
    pub unk_4: u32,
    pub unk_8: u32,
    pub unk_c: u32,
}

impl BufferMgrCtlEntry {
    pub fn encode(&self) -> [u8; BUFFER_MGR_CTL_ENTRY_BYTES] {
        let mut out = [0u8; BUFFER_MGR_CTL_ENTRY_BYTES];
        for (i, word) in [self.unk_0, self.unk_4, self.unk_8, self.unk_c].iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, FwError> {
        let raw = prefix::<BUFFER_MGR_CTL_ENTRY_BYTES>(src)?;
        Ok(Self {
            unk_0: read_u32_le(raw, 0x00),
            unk_4: read_u32_le(raw, 0x04),
            unk_8: read_u32_le(raw, 0x08),
            unk_c: read_u32_le(raw, 0x0c),
        })
    }
}

/// Decodes the full `127`-entry `InitData_BufferMgrCtl` table (`0x7f0` B).
pub fn decode_buffer_mgr_ctl_table(src: &[u8]) -> Result<[BufferMgrCtlEntry; BUFFER_MGR_CTL_COUNT], FwError> {
    let raw = prefix::<BUFFER_MGR_CTL_BYTES>(src)?;
    let mut entries = [BufferMgrCtlEntry::default(); BUFFER_MGR_CTL_COUNT];
    for (i, entry) in entries.iter_mut().enumerate() {
        *entry = BufferMgrCtlEntry::decode(&raw[i * BUFFER_MGR_CTL_ENTRY_BYTES..])?;
    }
    Ok(entries)
}

/// `InitData_RegionC` baseline prefix (`ktrace_enable`, then `0x20` opaque bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RegionCBaseline {
    pub ktrace_enable: u32,
    pub unk_4: [u8; 0x20],
}

impl RegionCBaseline {
    pub fn encode(&self) -> [u8; REGION_C_BASELINE_BYTES] {
        let mut out = [0u8; REGION_C_BASELINE_BYTES];
        out[0x00..0x04].copy_from_slice(&self.ktrace_enable.to_le_bytes());
        out[0x04..0x24].copy_from_slice(&self.unk_4);
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, FwError> {
        let raw = prefix::<REGION_C_BASELINE_BYTES>(src)?;
        let mut unk_4 = [0u8; 0x20];
        unk_4.copy_from_slice(&raw[0x04..0x24]);
        Ok(Self { ktrace_enable: read_u32_le(raw, 0x00), unk_4 })
    }
}

/// `InitData_FWStatus` (`0x80` B): the `FWCtl` channel, then seven `u32` fields each padded to 16 B.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FwStatusBaseline {
    pub fwctl_channel: ChannelInfo,
    pub halt_count: u32,
    pub halted: u32,
    pub resume: u32,
    pub unk_40: u32,
    pub unk_ctr: u32,
    pub unk_60: u32,
    pub unk_70: u32,
}

impl FwStatusBaseline {
    const fn padded_words(&self) -> [u32; 7] {
        [self.halt_count, self.halted, self.resume, self.unk_40, self.unk_ctr, self.unk_60, self.unk_70]
    }

    pub fn encode(&self) -> [u8; FW_STATUS_BYTES] {
        let mut out = [0u8; FW_STATUS_BYTES];
        out[0x00..0x10].copy_from_slice(&self.fwctl_channel.encode());
        for (i, word) in self.padded_words().iter().enumerate() {
            let off = 0x10 * (i + 1);
            out[off..off + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, FwError> {
        let raw = prefix::<FW_STATUS_BYTES>(src)?;
        let word = |i: usize| read_u32_le(raw, 0x10 * (i + 1));
        Ok(Self {
            fwctl_channel: ChannelInfo::decode(raw)?,
            halt_count: word(0),
            halted: word(1),
            resume: word(2),
            unk_40: word(3),
            unk_ctr: word(4),
            unk_60: word(5),
            unk_70: word(6),
        })
    }
}

/// `InitData_GPUQueueStatsTA` (`0x18` B, one per queue inside `InitData_GPUStatsTA`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuQueueStatsTa {
    pub busy: u32,
    pub unk_4: u32,
    pub cur_cmdqueue: u64,
    pub cur_count: u32,
    pub unk_14: u32,
}

impl GpuQueueStatsTa {
    pub fn encode(&self) -> [u8; GPU_QUEUE_STATS_TA_BYTES] {
        let mut out = [0u8; GPU_QUEUE_STATS_TA_BYTES];
        out[0x00..0x04].copy_from_slice(&self.busy.to_le_bytes());
        out[0x04..0x08].copy_from_slice(&self.unk_4.to_le_bytes());
        out[0x08..0x10].copy_from_slice(&self.cur_cmdqueue.to_le_bytes());
        out[0x10..0x14].copy_from_slice(&self.cur_count.to_le_bytes());
        out[0x14..0x18].copy_from_slice(&self.unk_14.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, FwError> {
        let raw = prefix::<GPU_QUEUE_STATS_TA_BYTES>(src)?;
        Ok(Self {
            busy: read_u32_le(raw, 0x00),
            unk_4: read_u32_le(raw, 0x04),
            cur_cmdqueue: read_u64_le(raw, 0x08),
            cur_count: read_u32_le(raw, 0x10),
            unk_14: read_u32_le(raw, 0x14),
        })
    }
}

/// `InitData_GPUQueueStats3D`: `0x24` B, or `0x28` B when `pad4` is present at `+0x04`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuQueueStats3d {
    pub busy: u32,
    /// `Some` on the `0x28`-byte layout, which shifts every later field by 4 bytes.
    pub pad4: Option<u32>,
    pub cur_cmdqueue: u64,
    pub unk_c: u32,
    pub unk_10: u32,
    pub unk_14: [u8; 0x10],
}

impl GpuQueueStats3d {
    pub const fn byte_size(&self) -> usize {
        if self.pad4.is_some() { GPU_QUEUE_STATS_3D_PAD4_BYTES } else { GPU_QUEUE_STATS_3D_BYTES }
    }

    /// Writes the record to `dst[..byte_size()]` and returns that size.
    pub fn encode(&self, dst: &mut [u8]) -> Result<usize, FwError> {
        let size = self.byte_size();
        let got = dst.len();
        let out = dst.get_mut(..size).ok_or(FwError::BufferTooSmall { needed: size, got })?;
        out.fill(0);
        out[0x00..0x04].copy_from_slice(&self.busy.to_le_bytes());
        if let Some(pad4) = self.pad4 {
            out[0x04..0x08].copy_from_slice(&pad4.to_le_bytes());
        }
        let base = size - GPU_QUEUE_STATS_3D_BYTES;
        out[base + 0x04..base + 0x0c].copy_from_slice(&self.cur_cmdqueue.to_le_bytes());
        out[base + 0x0c..base + 0x10].copy_from_slice(&self.unk_c.to_le_bytes());
        out[base + 0x10..base + 0x14].copy_from_slice(&self.unk_10.to_le_bytes());
        out[base + 0x14..base + 0x24].copy_from_slice(&self.unk_14);
        Ok(size)
    }

    /// Decodes the `0x28`-byte layout when `has_pad4`, else the `0x24`-byte layout.
    pub fn decode(src: &[u8], has_pad4: bool) -> Result<Self, FwError> {
        let size = if has_pad4 { GPU_QUEUE_STATS_3D_PAD4_BYTES } else { GPU_QUEUE_STATS_3D_BYTES };
        let raw = src.get(..size).ok_or(FwError::BufferTooSmall { needed: size, got: src.len() })?;
        let base = size - GPU_QUEUE_STATS_3D_BYTES;
        let mut unk_14 = [0u8; 0x10];
        unk_14.copy_from_slice(&raw[base + 0x14..base + 0x24]);
        Ok(Self {
            busy: read_u32_le(raw, 0x00),
            pad4: has_pad4.then(|| read_u32_le(raw, 0x04)),
            cur_cmdqueue: read_u64_le(raw, base + 0x04),
            unk_c: read_u32_le(raw, base + 0x0c),
            unk_10: read_u32_le(raw, base + 0x10),
            unk_14,
        })
    }
}

/// `InitData_RegionB` baseline prefix (`0x1fc` B, M1–M3 field order): 17 channels, a `0x50`-byte
/// zero pad, seven `u64` words, and the UAT geometry the firmware walks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionBBaseline {
    pub channels: [ChannelInfo; REGION_B_CHANNEL_COUNT],
    pub unk_160: u64,
    pub unk_168: u64,
    pub stats_ta_addr: u64,
    pub stats_3d_addr: u64,
    pub stats_cp_addr: u64,
    pub region_c_addr: u64,
    pub fw_status_addr: u64,
    pub uat_page_size: u16,
    pub uat_page_bits: u8,
    pub uat_num_levels: u8,
    pub uat_level_info: [UatLevelInfo; UAT_LEVEL_COUNT],
}

/// Zero channels and addresses with the M4 16 KiB, 3-level UAT geometry.
impl Default for RegionBBaseline {
    fn default() -> Self {
        Self {
            channels: [ChannelInfo::default(); REGION_B_CHANNEL_COUNT],
            unk_160: 0,
            unk_168: 0,
            stats_ta_addr: 0,
            stats_3d_addr: 0,
            stats_cp_addr: 0,
            region_c_addr: 0,
            fw_status_addr: 0,
            uat_page_size: UAT_PAGE_SIZE as u16,
            uat_page_bits: UAT_PAGE_SHIFT as u8,
            uat_num_levels: UAT_LEVEL_COUNT as u8,
            uat_level_info: m4_43bit_levels(),
        }
    }
}

impl RegionBBaseline {
    const fn addr_words(&self) -> [u64; 7] {
        [
            self.unk_160, self.unk_168, self.stats_ta_addr, self.stats_3d_addr, self.stats_cp_addr,
            self.region_c_addr, self.fw_status_addr,
        ]
    }

    pub fn encode(&self) -> [u8; REGION_B_BASELINE_BYTES] {
        let mut out = [0u8; REGION_B_BASELINE_BYTES];
        for (i, channel) in self.channels.iter().enumerate() {
            let off = i * CHANNEL_INFO_BYTES;
            out[off..off + CHANNEL_INFO_BYTES].copy_from_slice(&channel.encode());
        }
        for (i, word) in self.addr_words().iter().enumerate() {
            let off = REGION_B_ADDRS_OFF + 8 * i;
            out[off..off + 8].copy_from_slice(&word.to_le_bytes());
        }
        out[REGION_B_UAT_OFF..REGION_B_UAT_OFF + 2].copy_from_slice(&self.uat_page_size.to_le_bytes());
        out[REGION_B_UAT_OFF + 2] = self.uat_page_bits;
        out[REGION_B_UAT_OFF + 3] = self.uat_num_levels;
        for (i, level) in self.uat_level_info.iter().enumerate() {
            let off = REGION_B_LEVELS_OFF + i * UAT_LEVEL_INFO_BYTES;
            out[off..off + UAT_LEVEL_INFO_BYTES].copy_from_slice(&level.encode());
        }
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, FwError> {
        let raw = prefix::<REGION_B_BASELINE_BYTES>(src)?;
        let mut channels = [ChannelInfo::default(); REGION_B_CHANNEL_COUNT];
        for (i, channel) in channels.iter_mut().enumerate() {
            *channel = ChannelInfo::decode(&raw[i * CHANNEL_INFO_BYTES..])?;
        }
        let mut uat_level_info = [UatLevelInfo::default(); UAT_LEVEL_COUNT];
        for (i, level) in uat_level_info.iter_mut().enumerate() {
            *level = UatLevelInfo::decode(&raw[REGION_B_LEVELS_OFF + i * UAT_LEVEL_INFO_BYTES..])?;
        }
        let addr = |i: usize| read_u64_le(raw, REGION_B_ADDRS_OFF + 8 * i);
        Ok(Self {
            channels,
            unk_160: addr(0),
            unk_168: addr(1),
            stats_ta_addr: addr(2),
            stats_3d_addr: addr(3),
            stats_cp_addr: addr(4),
            region_c_addr: addr(5),
            fw_status_addr: addr(6),
            uat_page_size: read_u16_le(raw, REGION_B_UAT_OFF),
            uat_page_bits: raw[REGION_B_UAT_OFF + 2],
            uat_num_levels: raw[REGION_B_UAT_OFF + 3],
            uat_level_info,
        })
    }
}

/// `AGXHWDataShared1` (`0xa8` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgxHwDataShared1 {
    pub table: [i32; 16],
    pub unk_44: [u8; 0x60],
    pub unk_a4: u32,
    pub unk_a8: u32,
}

impl AgxHwDataShared1 {
    pub fn encode(&self) -> [u8; HW_DATA_SHARED1_BYTES] {
        let mut out = [0u8; HW_DATA_SHARED1_BYTES];
        for (i, entry) in self.table.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&entry.to_le_bytes());
        }
        out[0x40..0xa0].copy_from_slice(&self.unk_44);
        out[0xa0..0xa4].copy_from_slice(&self.unk_a4.to_le_bytes());
        out[0xa4..0xa8].copy_from_slice(&self.unk_a8.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, FwError> {
        let raw = prefix::<HW_DATA_SHARED1_BYTES>(src)?;
        let mut unk_44 = [0u8; 0x60];
        unk_44.copy_from_slice(&raw[0x40..0xa0]);
        Ok(Self {
            table: core::array::from_fn(|i| {
                i32::from_le_bytes([raw[i * 4], raw[i * 4 + 1], raw[i * 4 + 2], raw[i * 4 + 3]])
            }),
            unk_44,
            unk_a4: read_u32_le(raw, 0xa0),
            unk_a8: read_u32_le(raw, 0xa4),
        })
    }
}

fn prefix<const N: usize>(src: &[u8]) -> Result<&[u8; N], FwError> {
    array_prefix::<N>(src).ok_or(FwError::BufferTooSmall { needed: N, got: src.len() })
}

fn read_u16_le(src: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([src[off], src[off + 1]])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uat::{va_indices, UAT_VA_BITS};

    #[test]
    fn m4_uat_levels_cover_the_43bit_va_exactly() {
        let levels = m4_43bit_levels();
        assert_eq!(levels.map(|l| (l.index_shift, l.num_entries)), [(36, 64), (25, 2048), (14, 2048)]);
        let va_mask = ((1u64 << UAT_VA_BITS) - 1) & !(UAT_PAGE_SIZE - 1);
        assert_eq!(levels.iter().fold(0, |acc, l| acc | l.index_mask), va_mask);
        assert_eq!(levels[0].index_mask & levels[1].index_mask, 0);
        assert_eq!(levels[1].index_mask & levels[2].index_mask, 0);

        // Each level's mask selects the same index `va_indices` computes.
        let va = 0x0000_03a5_a5a5_c000u64;
        let (l1, l2, l3, _) = va_indices(va);
        let idx = |l: &UatLevelInfo| ((va & l.index_mask) >> l.index_shift) as usize;
        assert_eq!([idx(&levels[0]), idx(&levels[1]), idx(&levels[2])], [l1, l2, l3]);

        let raw = levels[2].encode();
        assert_eq!(raw[0..8], [8, 14, 14, 14, 0x00, 0x08, 0x00, 0x40]);
        assert_eq!(raw[0x08..0x10], 1u64.to_le_bytes());
        assert_eq!(raw[0x10..0x18], UAT_PA_ADDR_MASK.to_le_bytes());
        assert_eq!(UatLevelInfo::decode(&raw), Ok(levels[2]));
        assert_eq!(
            UatLevelInfo::decode(&raw[..0x1f]),
            Err(FwError::BufferTooSmall { needed: 0x20, got: 0x1f })
        );
    }

    #[test]
    fn small_init_data_records_roundtrip() {
        let ctl = BufferMgrCtlEntry { unk_0: 1, unk_4: 2, unk_8: 3, unk_c: 0xdead_beef };
        let raw = ctl.encode();
        assert_eq!(raw[0x0c..0x10], [0xef, 0xbe, 0xad, 0xde]);
        assert_eq!(BufferMgrCtlEntry::decode(&raw), Ok(ctl));
        assert_eq!(BUFFER_MGR_CTL_BYTES, 0x7f0);
        let mut table_raw = [0u8; BUFFER_MGR_CTL_BYTES];
        table_raw[0..BUFFER_MGR_CTL_ENTRY_BYTES].copy_from_slice(&raw);
        let last_off = (BUFFER_MGR_CTL_COUNT - 1) * BUFFER_MGR_CTL_ENTRY_BYTES;
        table_raw[last_off..last_off + BUFFER_MGR_CTL_ENTRY_BYTES].copy_from_slice(&raw);
        let table = decode_buffer_mgr_ctl_table(&table_raw).unwrap();
        assert_eq!(table[0], ctl);
        assert_eq!(table[BUFFER_MGR_CTL_COUNT - 1], ctl);
        assert_eq!(
            decode_buffer_mgr_ctl_table(&table_raw[..BUFFER_MGR_CTL_BYTES - 1]),
            Err(FwError::BufferTooSmall { needed: BUFFER_MGR_CTL_BYTES, got: BUFFER_MGR_CTL_BYTES - 1 })
        );

        let region_c = RegionCBaseline { ktrace_enable: 1, unk_4: [0x77; 0x20] };
        let raw = region_c.encode();
        assert_eq!((raw[0], raw[0x04], raw[0x23]), (1, 0x77, 0x77));
        assert_eq!(RegionCBaseline::decode(&raw), Ok(region_c));

        let status = FwStatusBaseline {
            fwctl_channel: ChannelInfo { state_addr: 0x1000, ringbuffer_addr: 0x2000 },
            halt_count: 1,
            halted: 2,
            resume: 3,
            unk_40: 4,
            unk_ctr: 5,
            unk_60: 6,
            unk_70: 7,
        };
        let raw = status.encode();
        for (off, val) in [(0x10, 1), (0x20, 2), (0x30, 3), (0x40, 4), (0x50, 5), (0x60, 6), (0x70, 7)] {
            assert_eq!(raw[off], val, "FWStatus word at {off:#x}");
            assert!(raw[off + 1..off + 0x10].iter().all(|&b| b == 0));
        }
        assert_eq!(raw[0x08..0x10], 0x2000u64.to_le_bytes());
        assert_eq!(FwStatusBaseline::decode(&raw), Ok(status));

        let ta = GpuQueueStatsTa { busy: 1, unk_4: 2, cur_cmdqueue: 0xffff_fc00_0001_0000, cur_count: 4, unk_14: 5 };
        let raw = ta.encode();
        assert_eq!(raw[0x10], 4);
        assert_eq!(GpuQueueStatsTa::decode(&raw), Ok(ta));

        let shared = AgxHwDataShared1 {
            table: core::array::from_fn(|i| i as i32 - 8),
            unk_44: [0x44; 0x60],
            unk_a4: 0xa4,
            unk_a8: 0xa8,
        };
        let raw = shared.encode();
        assert_eq!(raw[0..4], (-8i32).to_le_bytes());
        assert_eq!((raw[0x40], raw[0x9f], raw[0xa0], raw[0xa4]), (0x44, 0x44, 0xa4, 0xa8));
        assert_eq!(AgxHwDataShared1::decode(&raw), Ok(shared));
    }

    #[test]
    fn queue_stats_3d_pad4_shifts_later_fields() {
        let plain = GpuQueueStats3d {
            busy: 1,
            pad4: None,
            cur_cmdqueue: 0x1122_3344_5566_7788,
            unk_c: 0xc,
            unk_10: 0x10,
            unk_14: [0x14; 0x10],
        };
        let mut buf = [0xffu8; GPU_QUEUE_STATS_3D_PAD4_BYTES];
        assert_eq!(plain.encode(&mut buf), Ok(0x24));
        assert_eq!(buf[0x04..0x0c], 0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!((buf[0x0c], buf[0x10], buf[0x23], buf[0x24]), (0x0c, 0x10, 0x14, 0xff));
        assert_eq!(GpuQueueStats3d::decode(&buf, false), Ok(plain));

        let padded = GpuQueueStats3d { pad4: Some(0xaaaa), ..plain };
        assert_eq!(padded.encode(&mut buf), Ok(0x28));
        assert_eq!(buf[0x04..0x08], [0xaa, 0xaa, 0, 0]);
        assert_eq!(buf[0x08..0x10], 0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!((buf[0x10], buf[0x14], buf[0x27]), (0x0c, 0x10, 0x14));
        assert_eq!(GpuQueueStats3d::decode(&buf, true), Ok(padded));
        assert_eq!(
            GpuQueueStats3d::decode(&buf[..0x24], true),
            Err(FwError::BufferTooSmall { needed: 0x28, got: 0x24 })
        );
    }

    #[test]
    fn region_b_baseline_field_offsets_and_roundtrip() {
        let mut region_b = RegionBBaseline::default();
        for (i, channel) in region_b.channels.iter_mut().enumerate() {
            *channel = ChannelInfo { state_addr: 0x1000 + i as u64, ringbuffer_addr: 0x2000 + i as u64 };
        }
        region_b.unk_160 = 0x160;
        region_b.stats_ta_addr = 0xffff_fc00_0000_0170;
        region_b.fw_status_addr = 0xffff_fc00_0000_0190;

        let raw = region_b.encode();
        assert_eq!(raw.len(), 0x1fc);
        // Channel 16 (`Stats`) is the last entry, followed by the 0x50-byte zero pad.
        assert_eq!(raw[0x100..0x108], 0x1010u64.to_le_bytes());
        assert!(raw[0x110..0x160].iter().all(|&b| b == 0));
        assert_eq!(raw[0x160..0x168], 0x160u64.to_le_bytes());
        assert_eq!(raw[0x170..0x178], 0xffff_fc00_0000_0170u64.to_le_bytes());
        assert_eq!(raw[0x190..0x198], 0xffff_fc00_0000_0190u64.to_le_bytes());
        assert_eq!(raw[0x198..0x19c], [0x00, 0x40, 14, 3]);
        assert_eq!(raw[0x19c..0x1bc], m4_43bit_levels()[0].encode());
        assert_eq!(raw[0x1dc..0x1fc], m4_43bit_levels()[2].encode());
        assert_eq!(RegionBBaseline::decode(&raw), Ok(region_b));
        assert_eq!(
            RegionBBaseline::decode(&raw[..0x1fb]),
            Err(FwError::BufferTooSmall { needed: 0x1fc, got: 0x1fb })
        );
    }
}
