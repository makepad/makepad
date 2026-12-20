//! Clean-room Apple Silicon `PMP` (Performance Management Processor) RTKit `ep = 0x20` protocol,
//! SRAM bootargs TLV patcher, and `PMS_PTS_PTD` dashboard DVFS vote helpers
//! (`docs/hw-specs/apple-m4-ave-avd.md` §9.17, verified on `t8132`).
//!
//! Zero-allocation `#![no_std]` `#![forbid(unsafe_code)]`.
#![forbid(unsafe_code)]

/// Offset of the ASCv6 RTKit mailbox block inside `/arm-io/pmp reg[0]` (`0x3_80e0_8000`).
pub const PMP_ASC_MAILBOX_OFF: u64 = 0x8000;
/// `t8132` `PMS_PTS_PTD` read bank base (`0x3_803c_0000`, 16-byte `{value: u64, ts: u64}` records).
pub const PMP_PTD_READ_BASE_T8132: u64 = 0x3_803c_0000;
/// `t8132` `PMS_PTS_PTD` auto-notifying update (write) bank base (`0x3_803d_0000`, 8-byte writes).
pub const PMP_PTD_WRITE_BASE_T8132: u64 = 0x3_803d_0000;
/// Size of each PTD bank (`64 KiB`).
pub const PMP_PTD_BANK_SIZE: u32 = 0x1_0000;
/// `t8132` post-ready `PMC_DVFM_IF` static voter enable aperture (`0x3_828a_c000`, `§9.17.1`).
pub const PMP_EVENT_CFG_BASE_T8132: u64 = 0x3_828a_c000;
/// `t8132` `PMC_DVFM_IF` live hardware rail state readback (`+0x00=DCS`, `+0x04=SOC`, `+0x08=DISP`).
pub const PMC_RAIL_STATE_PA_T8132: u64 = 0x3_828a_a000;
/// `t8132` `PMC_DVFM_IF` `AP` (Agent 3) direct voter (`+0x00` vote nibbles, `+0x04` ACK `BIT(3)`).
pub const PMC_AP_VOTER_PA_T8132: u64 = 0x3_8280_c000;
/// `t8132` `PMC_DVFM_IF` LTR value register (`0xffff_ffff` default, `§9.17.1`).
pub const PMC_LTR_VAL_PA_T8132: u64 = 0x3_8286_0000;
/// `t8132` `ps_gfx` PMGR register (`AGX` MUST be powered on before starting PMP CPU, `§9.17.1`).
pub const PMP_PS_GFX_PA_T8132: u64 = 0x3_8070_0250;

/// PTD bank offsets (`read = slot * 16`, `write = slot * 8`, `§9.17.2`).
pub const PMP_PTD_STATUS_READ_OFF: u32 = 0x0010; // slot 1 (`BIT(0) == 1` -> READY)
pub const PMP_PTD_DVFS_DCS_READ_OFF: u32 = 0x0080; // slot 8 (`DCS` rail state 0..5)
pub const PMP_PTD_DVFS_SOC_READ_OFF: u32 = 0x0090; // slot 9 (`SOC` rail state 0..3)
pub const PMP_PTD_DVFS_DISP_READ_OFF: u32 = 0x00a0; // slot 10 (`DISP` rail state 0..5)
pub const PMP_PTD_PS_REQ_READ_OFF: u32 = 0x1880; // slot 392
pub const PMP_PTD_PS_REQ_WRITE_OFF: u32 = 0x0c40; // slot 392
pub const PMP_PTD_PS_ACK_READ_OFF: u32 = 0x1900; // slot 400
pub const PMP_PTD_DEV_DVFS_READ_BASE: u32 = 0x1980; // slot 408
pub const PMP_PTD_DEV_DVFS_WRITE_BASE: u32 = 0x0cc0; // slot 408

/// `PMP-STATUS` ready bit (`0x3_803c_0010` bit 0).
pub const PMP_STATUS_READY: u64 = 1 << 0;

/// `SOC-DEV-PS-REQ` / `SOC-DEV-PS-ACK` bit indices (`0..33` `soc-device[]` array index, NOT `id - 1`!, `§9.17.2`).
pub const PMP_PS_BIT_AGX: u32 = 12;
pub const PMP_PS_BIT_DISP: u32 = 15;
pub const PMP_PS_BIT_AVE: u32 = 19;
pub const PMP_PS_BIT_AVD: u32 = 20;
pub const PMP_PS_BIT_MSR: u32 = 21;
pub const PMP_PS_BIT_ATC0: u32 = 24;

/// Steady-state pre-vote mask written to `SOC-DEV-PS-REQ` (`0x3_803d_0c40`) BEFORE asserting
/// `CPU_RUN` using 0-based `soc-device[]` indices (`§9.17.1`):
/// `DCS(0) | AMCC(1) | SOC-NI0..5(2..7) | SOC-AON(8) | SOC-REST(9) | EACC0(10) | PACC0(11) |
/// AGX(12) | DISP(15) | DISPEXT1(17) | ATC0..3(24..27) | ANS(28) | PCIE(29)` = `0x3f02_9fff`.
pub const PMP_STEADY_PS_REQ_T8132: u64 = 0x3f02_9fff;

/// `SOC-DEV-DVFS` slot indices (`§9.17.2`).
pub const PMP_DVFS_SLOT_AGX: u32 = 2;
pub const PMP_DVFS_SLOT_DISP: u32 = 5;
pub const PMP_DVFS_SLOT_AVE: u32 = 9;
pub const PMP_DVFS_SLOT_AVD: u32 = 10;
pub const PMP_DVFS_SLOT_MSR: u32 = 11;

/// `SOC-DEV-DVFS` perf levels (`bits[4:0]`, `§9.17.4`):
/// `0 = SOC_VMIN (660 mV)`, `1 = SOC_VNOM (670 mV)`, `2 = SOC_VMAX (760 mV)`, `3 = SOC_VOVD (790 mV)`.
pub const PMP_PERF_OFF_OR_VMIN: u8 = 0;
pub const PMP_PERF_VNOM: u8 = 1;
pub const PMP_PERF_VMAX: u8 = 2;
pub const PMP_PERF_VOVD: u8 = 3;
/// Max `DCS` DRAM fabric floor (`bits[51:48]`, `0..5` = `DCS_F1..DCS_F6` `595..870 mV`).
pub const PMP_DCS_MAX: u8 = 5;

/// PMP RTKit application endpoint number (`§9.17.3`).
pub const PMP_EP_APP: u8 = 0x20;
/// Fixed `ADVERTISE_DONE` (`0x36 -> 0x37`) return value on `t8132`.
pub const PMP_ADVERTISE_DONE_VAL_T8132: u64 = 8;

/// PMP SRAM header offsets pointing to the bootargs TLV table (`§9.17.1` / `§9.17.3`).
pub const PMP_SRAM_BOOTARGS_OFF_HDR: usize = 0x22c;
pub const PMP_SRAM_BOOTARGS_LEN_HDR: usize = 0x230;
pub const PMP_TLV_BDID: u32 = 0x4244_4944; // 'BDID'
pub const PMP_TLV_DVID: u32 = 0x4456_4944; // 'DVID'
pub const PMP_TLV_DCAP: u32 = 0x4443_4150; // 'DCAP'

/// `SOC-DEV-DVFS` write-bank byte offset for `dvfs_slot` (`0x0cc0 + slot * 8`).
pub const fn pmp_dvfs_write_off(dvfs_slot: u32) -> u32 {
    PMP_PTD_DEV_DVFS_WRITE_BASE + dvfs_slot * 8
}

/// `SOC-DEV-DVFS` read-bank byte offset for `dvfs_slot` (`0x1980 + slot * 16`).
pub const fn pmp_dvfs_read_off(dvfs_slot: u32) -> u32 {
    PMP_PTD_DEV_DVFS_READ_BASE + dvfs_slot * 16
}

/// Encodes one 64-bit `SOC-DEV-DVFS` PTD vote word (`§9.17.4`):
/// `bit[61] = 1`, `bits[51:48] = dcs_state`, `bits[4:0] = perf_level`.
pub const fn pmp_dvfs_vote_word(perf_level: u8, dcs_state: u8) -> u64 {
    (1u64 << 61) | (((dcs_state as u64) & 0xf) << 48) | ((perf_level as u64) & 0x1f)
}

/// `VENC-AVE-VMAX` / `MSR-SOC-VMAX` (`SOC_VMAX = 2`, `760 mV`) with `DCS_F6 = 5` (`0x2005_0000_0000_0002`).
pub const PMP_VOTE_VMAX_DCS5: u64 = pmp_dvfs_vote_word(PMP_PERF_VMAX, PMP_DCS_MAX);
/// `SOC_VOVD = 3` (`790 mV` overdrive) with `DCS_F6 = 5` (`0x2005_0000_0000_0003`).
pub const PMP_VOTE_VOVD_DCS5: u64 = pmp_dvfs_vote_word(PMP_PERF_VOVD, PMP_DCS_MAX);
/// `VENC-AVE-VMAX` / `MSR-SOC-VMAX` without forcing `DCS` (`0x2000_0000_0000_0002`).
pub const PMP_VOTE_VMAX_ONLY: u64 = pmp_dvfs_vote_word(PMP_PERF_VMAX, 0);
/// Idle / drop DVFS vote (`0x2000_0000_0000_0000`).
pub const PMP_VOTE_DROP: u64 = pmp_dvfs_vote_word(PMP_PERF_OFF_OR_VMIN, 0);

/// Encodes the 32-bit `PMC_DVFM_IF` `AP` (Agent 3) voter register (`0x3_8280_c000`, `§9.17.4`):
/// `bits[3:0] = dcs (0..5)`, `bits[7:4] = soc (0..3)`, `bits[11:8] = disp (0..5)`.
pub const fn pmc_ap_vote_word(dcs: u8, soc: u8, disp: u8) -> u32 {
    ((dcs as u32) & 0xf) | (((soc as u32) & 0xf) << 4) | (((disp as u32) & 0xf) << 8)
}

/// Decoded `PMP` `ep = 0x20` request message (`§9.17.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmpAppReq {
    /// `0x10`: request PIO IOVA table (`0x11 << 48 | table_iova_or_0`).
    GetIovaTable,
    /// `0x12`: allocate zeroed DMA buffer of `bytes` (`0x13 << 48 | iova`).
    Malloc { bytes: usize },
    /// `0x14`: free DMA buffer at `iova` (`0x15 << 48`).
    Free { iova: u64 },
    /// `0x30`: register value transfer buffer pointer at `iova` (`0x31 << 48`).
    SetBuf { desc_iova: u64 },
    /// `0x32`: register one IOReg/ADT property descriptor at `iova` (`0x33 << 48 | size`).
    RegisterIoreg { desc_iova: u64 },
    /// `0x34`: fetch registered IOReg property by `wire_index` (`0x35 << 48 | size`).
    SetIoreg { wire_index: u16 },
    /// `0x36`: finish property advertisement (`0x37 << 48 | 8`).
    AdvertiseDone,
    /// Unrecognized opcode (replied with `(opc | 1) << 48`).
    Unknown { opc: u8, payload: u64 },
}

impl PmpAppReq {
    pub const fn decode(msg: u64) -> Self {
        let opc = ((msg >> 48) & 0xff) as u8;
        let payload = msg & 0xffff_ffff_ffff;
        match opc {
            0x10 => Self::GetIovaTable,
            0x12 => Self::Malloc { bytes: (msg & 0xff_ffff) as usize },
            0x14 => Self::Free { iova: payload },
            0x30 => Self::SetBuf { desc_iova: payload },
            0x32 => Self::RegisterIoreg { desc_iova: payload },
            0x34 => Self::SetIoreg { wire_index: (msg & 0xffff) as u16 },
            0x36 => Self::AdvertiseDone,
            _ => Self::Unknown { opc, payload },
        }
    }
}

/// Encodes a `PMP` `ep = 0x20` reply word (`((opc | 1) << 48) | (payload & 0xffff_ffff_ffff)`).
pub const fn pmp_app_reply(req_opc: u8, payload: u64) -> u64 {
    (((req_opc | 1) as u64) << 48) | (payload & 0xffff_ffff_ffff)
}

/// `t8132` monitor property overrides for `REGISTER_IOREG (0x32)` (`size == 4` -> `1u32`, `§9.17.3`).
pub fn pmp_t8132_monitor_override(name: &str, size: u32) -> Option<u32> {
    if size != 4 {
        return None;
    }
    match name {
        "dcs-monitor" | "disp-monitor" | "dispext0-monitor" | "dispext1-monitor" => Some(1),
        _ => None,
    }
}

/// Summary of PMP SRAM bootargs TLV entries patched before asserting `CPU_RUN`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PmpBootargsPatch {
    pub tlv_off: u32,
    pub tlv_len: u32,
    pub entries_seen: u32,
    pub patched_bdid: bool,
    pub patched_dvid: bool,
    pub saw_dcap_len: u32,
}

fn r32_le(buf: &[u8], off: usize) -> Option<u32> {
    let s = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn w32_le(buf: &mut [u8], off: usize, v: u32) {
    if let Some(s) = buf.get_mut(off..off + 4) {
        s.copy_from_slice(&v.to_le_bytes());
    }
}

/// Walks an already-extracted PMP bootargs TLV byte slice (`sram[tlv_off .. tlv_off + tlv_len]`)
/// and patches `'BDID'` and `'DVID'` in place (`§9.17.3`). Safe for `Device_nGnRnE` MMIO callers
/// that copy aligned `u32` words out, patch, and write back.
pub fn patch_pmp_bootargs_slice(
    tlvs: &mut [u8],
    tlv_off: u32,
    board_id: u32,
    dram_vendor_id: u32,
) -> PmpBootargsPatch {
    let mut out = PmpBootargsPatch { tlv_off, tlv_len: tlvs.len() as u32, ..PmpBootargsPatch::default() };
    let mut pos = 0usize;
    let end = tlvs.len();
    while pos + 8 <= end {
        let key = r32_le(tlvs, pos).unwrap_or(0);
        let len = r32_le(tlvs, pos + 4).unwrap_or(0) as usize;
        if key == 0 && len == 0 {
            break;
        }
        let val_pos = pos + 8;
        let Some(next) = val_pos.checked_add(len) else {
            break;
        };
        if next > end {
            break;
        }
        out.entries_seen += 1;
        match key {
            PMP_TLV_BDID if len == 4 && board_id != 0 => {
                w32_le(tlvs, val_pos, board_id);
                out.patched_bdid = true;
            }
            PMP_TLV_DVID if len == 4 && dram_vendor_id != 0 => {
                w32_le(tlvs, val_pos, dram_vendor_id);
                out.patched_dvid = true;
            }
            PMP_TLV_DCAP => {
                out.saw_dcap_len = len as u32;
            }
            _ => {}
        }
        pos = next;
    }
    out
}

/// Walks the PMP SRAM bootargs TLV table (`off = u32(sram+0x22c)`, `len = u32(sram+0x230)`)
/// and patches `'BDID'` and `'DVID'` in place (`§9.17.3`). Leaves `'DCAP'` intact unless
/// overridden (iBoot populates `'DCAP'` directly).
pub fn patch_pmp_bootargs_tlvs(
    sram: &mut [u8],
    board_id: u32,
    dram_vendor_id: u32,
) -> Result<PmpBootargsPatch, &'static str> {
    let tlv_off = r32_le(sram, PMP_SRAM_BOOTARGS_OFF_HDR).ok_or("PMP SRAM too short for bootargs header")?;
    let tlv_len = r32_le(sram, PMP_SRAM_BOOTARGS_LEN_HDR).ok_or("PMP SRAM too short for bootargs header")?;
    let start = tlv_off as usize;
    let end = start.checked_add(tlv_len as usize).ok_or("PMP bootargs TLV overflow")?;
    if end > sram.len() || tlv_len == 0 {
        return Err("PMP bootargs TLV range out of SRAM bounds");
    }
    Ok(patch_pmp_bootargs_slice(&mut sram[start..end], tlv_off, board_id, dram_vendor_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn ptd_addresses_and_dvfs_vote_words_match_t8132_spec() {
        assert_eq!(PMP_STEADY_PS_REQ_T8132, 0x3f02_9fff);
        assert_eq!(PMP_STEADY_PS_REQ_T8132 | (1u64 << PMP_PS_BIT_AVE) | (1u64 << PMP_PS_BIT_MSR), 0x3f2a_9fff);
        assert_eq!(PMP_PTD_WRITE_BASE_T8132 + u64::from(pmp_dvfs_write_off(PMP_DVFS_SLOT_AGX)), 0x3_803d_0cd0);
        assert_eq!(PMP_PTD_WRITE_BASE_T8132 + u64::from(pmp_dvfs_write_off(PMP_DVFS_SLOT_AVE)), 0x3_803d_0d08);
        assert_eq!(PMP_PTD_WRITE_BASE_T8132 + u64::from(pmp_dvfs_write_off(PMP_DVFS_SLOT_AVD)), 0x3_803d_0d10);
        assert_eq!(PMP_PTD_WRITE_BASE_T8132 + u64::from(pmp_dvfs_write_off(PMP_DVFS_SLOT_MSR)), 0x3_803d_0d18);
        assert_eq!(PMP_PTD_READ_BASE_T8132 + u64::from(pmp_dvfs_read_off(PMP_DVFS_SLOT_AVE)), 0x3_803c_1a10);
        assert_eq!(PMP_PTD_READ_BASE_T8132 + u64::from(pmp_dvfs_read_off(PMP_DVFS_SLOT_MSR)), 0x3_803c_1a30);

        assert_eq!(PMP_VOTE_VMAX_DCS5, 0x2005_0000_0000_0002);
        assert_eq!(PMP_VOTE_VOVD_DCS5, 0x2005_0000_0000_0003);
        assert_eq!(PMP_VOTE_VMAX_ONLY, 0x2000_0000_0000_0002);
        assert_eq!(PMP_VOTE_DROP, 0x2000_0000_0000_0000);
        assert_eq!(pmp_dvfs_vote_word(PMP_PERF_VNOM, 3), 0x2003_0000_0000_0001);
        assert_eq!(pmc_ap_vote_word(5, 2, 0), 0x0025);
        assert_eq!(pmc_ap_vote_word(5, 3, 0), 0x0035);
    }

    #[test]
    fn pmp_ep20_codec_and_monitor_overrides_match_spec() {
        assert_eq!(PmpAppReq::decode(0x0010_0000_0000_0000), PmpAppReq::GetIovaTable);
        assert_eq!(PmpAppReq::decode(0x0012_0000_0000_4000), PmpAppReq::Malloc { bytes: 0x4000 });
        assert_eq!(PmpAppReq::decode(0x0014_0100_0002_0000), PmpAppReq::Free { iova: 0x0100_0002_0000 });
        assert_eq!(PmpAppReq::decode(0x0030_0100_0004_0000), PmpAppReq::SetBuf { desc_iova: 0x0100_0004_0000 });
        assert_eq!(PmpAppReq::decode(0x0032_0100_0005_0000), PmpAppReq::RegisterIoreg { desc_iova: 0x0100_0005_0000 });
        assert_eq!(PmpAppReq::decode(0x0034_0000_0000_0017), PmpAppReq::SetIoreg { wire_index: 0x17 });
        assert_eq!(PmpAppReq::decode(0x0036_0000_0000_0000), PmpAppReq::AdvertiseDone);

        assert_eq!(pmp_app_reply(0x10, 0), 0x0011_0000_0000_0000);
        assert_eq!(pmp_app_reply(0x32, 0x1040), 0x0033_0000_0000_1040);
        assert_eq!(pmp_app_reply(0x36, PMP_ADVERTISE_DONE_VAL_T8132), 0x0037_0000_0000_0008);

        assert_eq!(pmp_t8132_monitor_override("dcs-monitor", 4), Some(1));
        assert_eq!(pmp_t8132_monitor_override("disp-monitor", 4), Some(1));
        assert_eq!(pmp_t8132_monitor_override("dispext0-monitor", 4), Some(1));
        assert_eq!(pmp_t8132_monitor_override("dispext1-monitor", 4), Some(1));
        assert_eq!(pmp_t8132_monitor_override("dcs-monitor", 8), None);
        assert_eq!(pmp_t8132_monitor_override("soc-device", 0), None);
    }

    #[test]
    fn patch_pmp_bootargs_tlvs_updates_bdid_and_dvid() {
        let mut sram = vec![0u8; 0x1000];
        w32_le(&mut sram, PMP_SRAM_BOOTARGS_OFF_HDR, 0x400);
        w32_le(&mut sram, PMP_SRAM_BOOTARGS_LEN_HDR, 40);
        // Entry 0: 'BDID' len=4 val=0
        w32_le(&mut sram, 0x400, PMP_TLV_BDID);
        w32_le(&mut sram, 0x404, 4);
        w32_le(&mut sram, 0x408, 0);
        // Entry 1: 'DVID' len=4 val=0
        w32_le(&mut sram, 0x40c, PMP_TLV_DVID);
        w32_le(&mut sram, 0x410, 4);
        w32_le(&mut sram, 0x414, 0);
        // Entry 2: 'DCAP' len=8 val=0x1234
        w32_le(&mut sram, 0x418, PMP_TLV_DCAP);
        w32_le(&mut sram, 0x41c, 8);
        w32_le(&mut sram, 0x420, 0x1234);

        let patch = patch_pmp_bootargs_tlvs(&mut sram, 0x2a, 0x6).unwrap();
        assert_eq!(patch.entries_seen, 3);
        assert!(patch.patched_bdid);
        assert!(patch.patched_dvid);
        assert_eq!(patch.saw_dcap_len, 8);
        assert_eq!(r32_le(&sram, 0x408), Some(0x2a));
        assert_eq!(r32_le(&sram, 0x414), Some(0x6));
        assert_eq!(r32_le(&sram, 0x420), Some(0x1234));
    }
}
