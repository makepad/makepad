//! Stock boot selector and power-loss-tolerant strike records for the DHO900 card.
#![forbid(unsafe_code)]

use crate::dwmmc::{dho900_card, DwMmc, ParmTable, SECTOR};
use crate::mmio::MmioSpace;
use crate::{SocError, SocResult};
use makepad_os_core::abi::crc32_ieee;

/// UEFI mixed-endian type GUID 4D4B5053-5452-4F53-0100-44484F393030.
pub const DHO900_USB_STORE_TYPE_GUID: [u8; 16] =
    [0x53, 0x50, 0x4B, 0x4D, 0x52, 0x54, 0x53, 0x4F, 0x01, 0x00, 0x44, 0x48, 0x4F, 0x39, 0x30, 0x30];
/// Microsoft Basic Data Partition type GUID EBD0A0A2-B9E5-4433-87C0-68B6B72699C7.
pub const BASIC_DATA_TYPE_GUID: [u8; 16] =
    [0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7];

pub const BOOT_STRIKE_MAGIC: [u8; 8] = *b"MKPSTRK1";
pub const BOOT_STRIKE_VERSION: u16 = 1;
pub const BOOT_STRIKE_RECORD_LEN: usize = 64;
pub const MISC_STRIKE_SLOT_A_REL_SECTOR: u64 = 128;
pub const MISC_STRIKE_SLOT_B_REL_SECTOR: u64 = 136;
pub const MIN_MAX_STRIKES: u8 = 2;
pub const MAX_MAX_STRIKES: u8 = 5;
pub const DEFAULT_MAX_STRIKES: u8 = 3;
pub const STABILITY_COMMIT_NS: u64 = 21_500_000_000;
pub const KRNL_MAGIC: [u8; 4] = *b"KRNL";
pub const MKPB_MAGIC: [u8; 4] = *b"MKPB";

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootReason {
    InitialInstall = 0,
    BootStarted = 1,
    CommittedStable = 2,
    AutoRevertStrikes = 3,
    FrontPanelEscape = 4,
    UserRequestedRevert = 5,
    OtaRequestedRevert = 6,
    Stage2CorruptFallback = 7,
    /// A person left safe mode from its recovery screen.
    UserClearedStrikes = 8,
}

pub const STRIKE_FLAG_ONE_SHOT_STOCK: u16 = 1 << 0;
pub const STRIKE_FLAG_SAFE_MODE_NEXT: u16 = 1 << 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootStrikeRecord {
    pub magic: [u8; 8],
    pub version: u16,
    pub flags: u16,
    pub strikes: u8,
    pub max_strikes: u8,
    pub last_reason: u8,
    pub last_stage2_src: u8,
    pub seq: u64,
    pub boot_count: u64,
    pub reverts_total: u32,
    pub last_uptime_ms: u32,
    pub last_utc_secs: u64,
    pub active_digest_lo: u64,
    pub reserved: u32,
    pub crc32: u32,
}
const _: () = assert!(core::mem::size_of::<BootStrikeRecord>() == 64);

impl BootStrikeRecord {
    pub fn initial(max_strikes: u8) -> Self {
        Self::initial_at(max_strikes, 1)
    }

    fn initial_at(max_strikes: u8, seq: u64) -> Self {
        let mut record = Self {
            magic: BOOT_STRIKE_MAGIC,
            version: BOOT_STRIKE_VERSION,
            flags: 0,
            strikes: 0,
            max_strikes: max_strikes.clamp(MIN_MAX_STRIKES, MAX_MAX_STRIKES),
            last_reason: BootReason::InitialInstall as u8,
            last_stage2_src: 0,
            seq,
            boot_count: 0,
            reverts_total: 0,
            last_uptime_ms: 0,
            last_utc_secs: 0,
            active_digest_lo: 0,
            reserved: 0,
            crc32: 0,
        };
        record.crc32 = crc32_ieee(&record.payload());
        record
    }

    fn payload(&self) -> [u8; 60] {
        let mut out = [0; 60];
        out[..8].copy_from_slice(&self.magic);
        out[8..10].copy_from_slice(&self.version.to_le_bytes());
        out[10..12].copy_from_slice(&self.flags.to_le_bytes());
        out[12..16].copy_from_slice(&[self.strikes, self.max_strikes, self.last_reason, self.last_stage2_src]);
        out[16..24].copy_from_slice(&self.seq.to_le_bytes());
        out[24..32].copy_from_slice(&self.boot_count.to_le_bytes());
        out[32..36].copy_from_slice(&self.reverts_total.to_le_bytes());
        out[36..40].copy_from_slice(&self.last_uptime_ms.to_le_bytes());
        out[40..48].copy_from_slice(&self.last_utc_secs.to_le_bytes());
        out[48..56].copy_from_slice(&self.active_digest_lo.to_le_bytes());
        out[56..60].copy_from_slice(&self.reserved.to_le_bytes());
        out
    }

    pub fn encode_sector(&self) -> [u8; SECTOR] {
        let mut out = [0; SECTOR];
        out[..60].copy_from_slice(&self.payload());
        let crc = crc32_ieee(&out[..60]);
        out[60..64].copy_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn decode_sector(sec: &[u8]) -> Option<Self> {
        let sec = sec.get(..BOOT_STRIKE_RECORD_LEN)?;
        let record = Self {
            magic: sec[..8].try_into().ok()?,
            version: u16::from_le_bytes(sec[8..10].try_into().ok()?),
            flags: u16::from_le_bytes(sec[10..12].try_into().ok()?),
            strikes: sec[12],
            max_strikes: sec[13],
            last_reason: sec[14],
            last_stage2_src: sec[15],
            seq: u64::from_le_bytes(sec[16..24].try_into().ok()?),
            boot_count: u64::from_le_bytes(sec[24..32].try_into().ok()?),
            reverts_total: u32::from_le_bytes(sec[32..36].try_into().ok()?),
            last_uptime_ms: u32::from_le_bytes(sec[36..40].try_into().ok()?),
            last_utc_secs: u64::from_le_bytes(sec[40..48].try_into().ok()?),
            active_digest_lo: u64::from_le_bytes(sec[48..56].try_into().ok()?),
            reserved: u32::from_le_bytes(sec[56..60].try_into().ok()?),
            crc32: u32::from_le_bytes(sec[60..64].try_into().ok()?),
        };
        (record.magic == BOOT_STRIKE_MAGIC
            && record.version == BOOT_STRIKE_VERSION
            && (MIN_MAX_STRIKES..=MAX_MAX_STRIKES).contains(&record.max_strikes)
            && record.reserved == 0
            && record.crc32 == crc32_ieee(&sec[..60]))
        .then_some(record)
    }

    fn next_seq(&self) -> SocResult<u64> {
        self.seq.checked_add(1).ok_or(SocError::Corrupt)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrikeSlot {
    A,
    B,
}

impl StrikeSlot {
    pub const fn rel_sector(self) -> u64 {
        match self {
            Self::A => MISC_STRIKE_SLOT_A_REL_SECTOR,
            Self::B => MISC_STRIKE_SLOT_B_REL_SECTOR,
        }
    }

    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

/// Returns the current record and the slot to overwrite on the next update.
pub fn resolve_ab_sectors(sec_a: &[u8], sec_b: &[u8]) -> (BootStrikeRecord, StrikeSlot) {
    match (BootStrikeRecord::decode_sector(sec_a), BootStrikeRecord::decode_sector(sec_b)) {
        (Some(a), Some(b)) if b.seq > a.seq => (b, StrikeSlot::A),
        (Some(a), _) => (a, StrikeSlot::B),
        (None, Some(b)) => (b, StrikeSlot::A),
        (None, None) => (BootStrikeRecord::initial_at(DEFAULT_MAX_STRIKES, 0), StrikeSlot::A),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrikeOutcome {
    /// The new strike has been persisted and read back.
    Proceed { strikes: u8, max_strikes: u8, safe_mode: bool, seq: u64 },
    /// The caller must revert to Stock Android before launching Stage-2.
    MustRevert { strikes: u8, max_strikes: u8, seq: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevertReport {
    pub used_backup_sector_copy: bool,
    pub reverts_total: u32,
    pub new_seq: u64,
}

pub fn verify_dho900_for_boot_control(table: &ParmTable) -> SocResult<(u64, u64, u64)> {
    table.verify_dho900()?;
    let misc = table.find("misc").ok_or(SocError::Corrupt)?;
    let backup = table.find("backup").ok_or(SocError::Corrupt)?;
    if backup.lba != dho900_card::BACKUP_LBA
        || !backup.sectors.is_some_and(|s| s >= dho900_card::BOOT_SECTORS)
        || !misc.sectors.is_some_and(|s| s > MISC_STRIKE_SLOT_B_REL_SECTOR)
    {
        return Err(SocError::Corrupt);
    }
    Ok((misc.lba, dho900_card::BOOT_LBA, backup.lba))
}

fn read_sector<M: MmioSpace>(mmc: &mut DwMmc<M>, lba: u64) -> SocResult<[u8; SECTOR]> {
    let mut sec = [0; SECTOR];
    mmc.read_sectors(lba, &mut sec)?;
    Ok(sec)
}

/// Stage-2 may change boot control only with a Makepad selector and a valid on-card strike record.
pub fn stage1_installed<M: MmioSpace>(mmc: &mut DwMmc<M>, table: &ParmTable) -> SocResult<bool> {
    let (misc, boot, _) = verify_dho900_for_boot_control(table)?;
    if read_sector(mmc, boot)?[..4] != MKPB_MAGIC {
        return Ok(false);
    }
    let a = read_sector(mmc, misc + StrikeSlot::A.rel_sector())?;
    let b = read_sector(mmc, misc + StrikeSlot::B.rel_sector())?;
    Ok(BootStrikeRecord::decode_sector(&a).is_some() || BootStrikeRecord::decode_sector(&b).is_some())
}

fn read_slots<M: MmioSpace>(mmc: &mut DwMmc<M>, misc: u64) -> SocResult<(BootStrikeRecord, StrikeSlot)> {
    let a = read_sector(mmc, misc + StrikeSlot::A.rel_sector())?;
    let b = read_sector(mmc, misc + StrikeSlot::B.rel_sector())?;
    Ok(resolve_ab_sectors(&a, &b))
}

pub fn read_active_strike_record<M: MmioSpace>(
    mmc: &mut DwMmc<M>,
    table: &ParmTable,
) -> SocResult<(BootStrikeRecord, StrikeSlot)> {
    let (misc, _, _) = verify_dho900_for_boot_control(table)?;
    read_slots(mmc, misc)
}

fn write_sector_verified<M: MmioSpace>(mmc: &mut DwMmc<M>, lba: u64, data: &[u8; SECTOR]) -> SocResult<()> {
    let mut error = SocError::Io;
    for _ in 0..3 {
        match mmc.write_sectors(lba, data).and_then(|()| read_sector(mmc, lba)) {
            Ok(verify) if verify == *data => return Ok(()),
            Ok(_) => error = SocError::Io,
            Err(e @ (SocError::Timeout | SocError::Crc | SocError::Io | SocError::Nak)) => error = e,
            Err(e) => return Err(e),
        }
    }
    Err(error)
}

pub fn begin_boot_attempt<M: MmioSpace>(
    mmc: &mut DwMmc<M>,
    table: &ParmTable,
    utc_secs: u64,
) -> SocResult<StrikeOutcome> {
    let (misc, _, _) = verify_dho900_for_boot_control(table)?;
    let (mut next, slot) = read_slots(mmc, misc)?;
    if next.strikes >= next.max_strikes {
        return Ok(StrikeOutcome::MustRevert { strikes: next.strikes, max_strikes: next.max_strikes, seq: next.seq });
    }
    next.strikes = next.strikes.saturating_add(1);
    let safe_mode = next.strikes >= 2 || next.flags & STRIKE_FLAG_SAFE_MODE_NEXT != 0;
    next.flags &= !STRIKE_FLAG_SAFE_MODE_NEXT;
    next.seq = next.next_seq()?;
    next.boot_count = next.boot_count.saturating_add(1);
    next.last_reason = BootReason::BootStarted as u8;
    next.last_utc_secs = utc_secs;
    write_sector_verified(mmc, misc + slot.rel_sector(), &next.encode_sector())?;
    Ok(StrikeOutcome::Proceed { strikes: next.strikes, max_strikes: next.max_strikes, safe_mode, seq: next.seq })
}

/// Request the factory Stage-2 on the next boot. Preserve all strike and lifetime counters.
pub fn arm_safe_mode_next<M: MmioSpace>(mmc: &mut DwMmc<M>, table: &ParmTable, utc_secs: u64) -> SocResult<u64> {
    if !stage1_installed(mmc, table)? {
        return Err(SocError::NoDevice);
    }
    let (misc, _, _) = verify_dho900_for_boot_control(table)?;
    let (mut next, slot) = read_slots(mmc, misc)?;
    next.flags |= STRIKE_FLAG_SAFE_MODE_NEXT;
    next.seq = next.next_seq()?;
    next.last_utc_secs = utc_secs;
    write_sector_verified(mmc, misc + slot.rel_sector(), &next.encode_sector())?;
    Ok(next.seq)
}

/// A person left safe mode: the next boot starts with no strikes and no safe-mode request.
/// Lifetime counters stay. Only with Stage-1 installed (`NoDevice` otherwise, nothing written).
pub fn clear_strikes_by_user<M: MmioSpace>(mmc: &mut DwMmc<M>, table: &ParmTable, utc_secs: u64) -> SocResult<u64> {
    if !stage1_installed(mmc, table)? {
        return Err(SocError::NoDevice);
    }
    let (misc, _, _) = verify_dho900_for_boot_control(table)?;
    let (mut next, slot) = read_slots(mmc, misc)?;
    next.seq = next.next_seq()?;
    next.strikes = 0;
    next.flags &= !STRIKE_FLAG_SAFE_MODE_NEXT;
    next.last_reason = BootReason::UserClearedStrikes as u8;
    next.last_utc_secs = utc_secs;
    write_sector_verified(mmc, misc + slot.rel_sector(), &next.encode_sector())?;
    Ok(next.seq)
}

/// Called once Stage-2 has reached the stability deadline.
pub fn commit_boot_stable<M: MmioSpace>(
    mmc: &mut DwMmc<M>,
    table: &ParmTable,
    uptime_ms: u32,
    stage2_src: u8,
    digest_lo: u64,
    utc_secs: u64,
) -> SocResult<u64> {
    let (misc, _, _) = verify_dho900_for_boot_control(table)?;
    let (mut next, slot) = read_slots(mmc, misc)?;
    next.seq = next.next_seq()?;
    next.strikes = 0;
    next.flags = 0;
    next.last_reason = BootReason::CommittedStable as u8;
    next.last_stage2_src = stage2_src;
    next.last_uptime_ms = uptime_ms;
    next.last_utc_secs = utc_secs;
    next.active_digest_lo = digest_lo;
    write_sector_verified(mmc, misc + slot.rel_sector(), &next.encode_sector())?;
    Ok(next.seq)
}

fn stock_header_valid(sec: &[u8; SECTOR]) -> bool {
    sec[..4] == KRNL_MAGIC && u32::from_le_bytes(sec[4..8].try_into().unwrap()) >= 0x1000
}

pub fn make_boot_sector_with_magic(stock_sector0: &[u8; SECTOR], magic: [u8; 4]) -> [u8; SECTOR] {
    let mut sec = *stock_sector0;
    sec[..4].copy_from_slice(&magic);
    sec
}

pub fn revert_to_stock_android<M: MmioSpace>(
    mmc: &mut DwMmc<M>,
    table: &ParmTable,
    reason: BootReason,
    utc_secs: u64,
) -> SocResult<RevertReport> {
    let (misc, boot, backup) = verify_dho900_for_boot_control(table)?;
    let boot_sec = read_sector(mmc, boot)?;
    if boot_sec[..4] == KRNL_MAGIC {
        return Err(SocError::NoDevice);
    }
    let backup_sec = read_sector(mmc, backup)?;
    let backup_valid = stock_header_valid(&backup_sec);
    let used_backup_sector_copy = backup_valid && boot_sec[4..] != backup_sec[4..];
    let target = if used_backup_sector_copy {
        backup_sec
    } else if backup_valid || boot_sec[..4] == MKPB_MAGIC {
        make_boot_sector_with_magic(&boot_sec, KRNL_MAGIC)
    } else {
        return Err(SocError::Corrupt);
    };
    write_sector_verified(mmc, boot, &target)?;

    let (mut next, slot) = read_slots(mmc, misc)?;
    next.seq = next.next_seq()?;
    next.strikes = 0;
    next.flags = 0;
    next.reverts_total = next.reverts_total.saturating_add(1);
    next.last_reason = reason as u8;
    next.last_utc_secs = utc_secs;
    write_sector_verified(mmc, misc + slot.rel_sector(), &next.encode_sector())?;
    Ok(RevertReport { used_backup_sector_copy, reverts_total: next.reverts_total, new_seq: next.seq })
}

pub fn activate_makepad_boot<M: MmioSpace>(
    mmc: &mut DwMmc<M>,
    table: &ParmTable,
    max_strikes: u8,
    utc_secs: u64,
) -> SocResult<u64> {
    let (misc, boot, backup) = verify_dho900_for_boot_control(table)?;
    let backup_sec = read_sector(mmc, backup)?;
    let boot_sec = read_sector(mmc, boot)?;
    if !stock_header_valid(&backup_sec)
        || boot_sec[4..] != backup_sec[4..]
        || (boot_sec[..4] != KRNL_MAGIC && boot_sec[..4] != MKPB_MAGIC)
    {
        return Err(SocError::Corrupt);
    }

    let (active, slot) = read_slots(mmc, misc)?;
    let mut next = BootStrikeRecord::initial_at(max_strikes, active.next_seq()?);
    next.boot_count = active.boot_count;
    next.reverts_total = active.reverts_total;
    next.last_utc_secs = utc_secs;
    write_sector_verified(mmc, misc + slot.rel_sector(), &next.encode_sector())?;
    write_sector_verified(mmc, boot, &make_boot_sector_with_magic(&boot_sec, MKPB_MAGIC))?;
    Ok(next.seq)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dwmmc::dho900_card::{BACKUP_LBA, BOOT_LBA, MISC_LBA};
    use crate::dwmmc::tests::{stock_card, stock_host, Card};
    use crate::dwmmc::{CMD, SDMMC_BASE};
    use crate::mmio::MockMmio;

    fn stock_boot(m: &MockMmio<Card>) -> [u8; SECTOR] {
        let mut sec = core::array::from_fn(|i| i as u8);
        sec[..4].copy_from_slice(&KRNL_MAGIC);
        sec[4..8].copy_from_slice(&0x10000u32.to_le_bytes());
        let mut card = m.dev.borrow_mut();
        card.write_bytes(BOOT_LBA, &sec);
        card.write_bytes(BACKUP_LBA, &sec);
        sec
    }

    fn assert_no_write_commands(m: &MockMmio<Card>) {
        assert!(m.writes_to(SDMMC_BASE + CMD).iter().all(|cmd| !matches!(cmd & 63, 24 | 25)));
    }

    #[test]
    fn dho900_usb_store_guid_matches_canonical_mixed_endian_uuid() {
        let g = DHO900_USB_STORE_TYPE_GUID;
        assert_eq!(u32::from_le_bytes(g[..4].try_into().unwrap()), 0x4D4B5053);
        assert_eq!(u16::from_le_bytes(g[4..6].try_into().unwrap()), 0x5452);
        assert_eq!(u16::from_le_bytes(g[6..8].try_into().unwrap()), 0x4F53);
        assert_eq!(u64::from_be_bytes(g[8..].try_into().unwrap()), 0x0100_44484F393030);
    }

    #[test]
    fn ab_strike_progression_and_revert_on_fourth_boot() {
        let m = stock_card();
        let stock = stock_boot(&m);
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        assert_eq!(activate_makepad_boot(&mut host, &table, 3, 10), Ok(1));
        assert_eq!(m.dev.borrow().sector(BOOT_LBA), make_boot_sector_with_magic(&stock, MKPB_MAGIC));
        for strikes in 1..=3 {
            assert_eq!(
                begin_boot_attempt(&mut host, &table, 10 + u64::from(strikes)),
                Ok(StrikeOutcome::Proceed {
                    strikes,
                    max_strikes: 3,
                    safe_mode: strikes >= 2,
                    seq: 1 + u64::from(strikes),
                })
            );
        }
        m.clear_writes();
        assert_eq!(
            begin_boot_attempt(&mut host, &table, 14),
            Ok(StrikeOutcome::MustRevert { strikes: 3, max_strikes: 3, seq: 4 })
        );
        assert_no_write_commands(&m);
        assert_eq!(
            revert_to_stock_android(&mut host, &table, BootReason::AutoRevertStrikes, 14),
            Ok(RevertReport { used_backup_sector_copy: false, reverts_total: 1, new_seq: 5 })
        );
        let (r, slot) = read_active_strike_record(&mut host, &table).unwrap();
        assert_eq!(
            (r.strikes, r.boot_count, r.last_reason, r.last_utc_secs, slot),
            (0, 3, BootReason::AutoRevertStrikes as u8, 14, StrikeSlot::B)
        );
        assert_eq!(m.dev.borrow().sector(BOOT_LBA), stock);
        assert_eq!(m.dev.borrow().sector(BACKUP_LBA), stock);
        assert_eq!(activate_makepad_boot(&mut host, &table, 3, 20), Ok(6));
        let (r, _) = read_active_strike_record(&mut host, &table).unwrap();
        assert_eq!((r.boot_count, r.reverts_total), (3, 1), "reactivation preserves lifetime counters");
    }

    #[test]
    fn activation_requires_a_verified_full_sector_before_switching_boot() {
        let m = stock_card();
        let stock = stock_boot(&m);
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        let a = MISC_LBA + StrikeSlot::A.rel_sector();
        let b = MISC_LBA + StrikeSlot::B.rel_sector();
        // Damage just byte 511. The record's own CRC cannot detect this mismatch.
        m.dev.borrow_mut().torn_writes_left = 3;
        assert_eq!(activate_makepad_boot(&mut host, &table, 3, 0), Err(SocError::Io));
        assert_eq!(m.dev.borrow().written_runs, [(a, 1); 3]);
        assert_eq!(m.dev.borrow().sector(BOOT_LBA), stock);
        m.dev.borrow_mut().written_runs.clear();
        m.dev.borrow_mut().torn_writes_left = 1;
        assert_eq!(activate_makepad_boot(&mut host, &table, 3, 1), Ok(2));
        assert_eq!(m.dev.borrow().written_runs, [(b, 1), (b, 1), (BOOT_LBA, 1)]);
    }

    #[test]
    fn arm_safe_mode_next_applies_once_on_first_strike() {
        let m = stock_card();
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        assert_eq!(arm_safe_mode_next(&mut host, &table, 0), Err(SocError::NoDevice));
        assert_no_write_commands(&m);
        stock_boot(&m);
        assert_eq!(activate_makepad_boot(&mut host, &table, 3, 1), Ok(1));
        let seq = arm_safe_mode_next(&mut host, &table, 7).unwrap();
        let (r, _) = read_active_strike_record(&mut host, &table).unwrap();
        assert_eq!((r.seq, r.strikes, r.last_utc_secs), (seq, 0, 7));
        assert_ne!(r.flags & STRIKE_FLAG_SAFE_MODE_NEXT, 0);
        assert!(matches!(begin_boot_attempt(&mut host, &table, 8),
            Ok(StrikeOutcome::Proceed { strikes: 1, safe_mode: true, .. })));
        assert_eq!(read_active_strike_record(&mut host, &table).unwrap().0.flags & STRIKE_FLAG_SAFE_MODE_NEXT, 0);
    }

    #[test]
    fn user_clears_strikes_from_safe_mode_and_keeps_counters() {
        let m = stock_card();
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        assert_eq!(clear_strikes_by_user(&mut host, &table, 1), Err(SocError::NoDevice), "a stock card");
        assert_no_write_commands(&m);
        stock_boot(&m);
        assert_eq!(activate_makepad_boot(&mut host, &table, 3, 1), Ok(1));
        for _ in 0..2 { begin_boot_attempt(&mut host, &table, 2).unwrap(); }
        arm_safe_mode_next(&mut host, &table, 3).unwrap();
        let seq = clear_strikes_by_user(&mut host, &table, 9).unwrap();
        let (r, _) = read_active_strike_record(&mut host, &table).unwrap();
        assert_eq!((r.seq, r.strikes, r.flags, r.boot_count, r.last_reason, r.last_utc_secs),
            (seq, 0, 0, 2, BootReason::UserClearedStrikes as u8, 9));
        assert_eq!(begin_boot_attempt(&mut host, &table, 10),
            Ok(StrikeOutcome::Proceed { strikes: 1, max_strikes: 3, safe_mode: false, seq: seq + 1 }), "a normal boot");
    }

    #[test]
    fn commit_stable_resets_strikes_and_ping_pongs_ab_slots() {
        let m = stock_card();
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        let mut record = BootStrikeRecord::initial(255);
        record.flags = STRIKE_FLAG_ONE_SHOT_STOCK | STRIKE_FLAG_SAFE_MODE_NEXT;
        let a = MISC_LBA + StrikeSlot::A.rel_sector();
        let b = MISC_LBA + StrikeSlot::B.rel_sector();
        m.dev.borrow_mut().write_bytes(a, &record.encode_sector());
        let mut before = m.dev.borrow().sectors.clone();
        assert_eq!(
            begin_boot_attempt(&mut host, &table, 1),
            Ok(StrikeOutcome::Proceed { strikes: 1, max_strikes: 5, safe_mode: true, seq: 2 })
        );
        let (started, slot) = read_active_strike_record(&mut host, &table).unwrap();
        assert_eq!((slot, started.flags), (StrikeSlot::A, STRIKE_FLAG_ONE_SHOT_STOCK));
        assert_eq!(commit_boot_stable(&mut host, &table, 21_500, 2, 0x1234, 25), Ok(3));
        let (stable, slot) = read_active_strike_record(&mut host, &table).unwrap();
        assert_eq!(
            (slot, stable.flags, stable.strikes, stable.boot_count, stable.last_reason),
            (StrikeSlot::B, 0, 0, 1, BootReason::CommittedStable as u8)
        );
        assert_eq!(
            (stable.last_uptime_ms, stable.last_stage2_src, stable.active_digest_lo, stable.last_utc_secs),
            (21_500, 2, 0x1234, 25)
        );
        before.insert(a, stable.encode_sector());
        before.insert(b, started.encode_sector());
        assert_eq!(m.dev.borrow().sectors, before);
    }

    #[test]
    fn torn_slot_b_recovers_from_slot_a() {
        let m = stock_card();
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        let a = BootStrikeRecord::initial_at(0, 5);
        let sec = a.encode_sector();
        assert_eq!(a.max_strikes, 2);
        assert_eq!(BootStrikeRecord::decode_sector(&sec[..64]), Some(a));
        assert!(sec[64..].iter().all(|&b| b == 0));
        assert_eq!(resolve_ab_sectors(&sec, &sec), (a, StrikeSlot::B));
        let mut torn = BootStrikeRecord::initial_at(3, 6).encode_sector();
        torn[40] ^= 0xFF;
        m.dev.borrow_mut().write_bytes(MISC_LBA + StrikeSlot::A.rel_sector(), &sec);
        m.dev.borrow_mut().write_bytes(MISC_LBA + StrikeSlot::B.rel_sector(), &torn);
        assert_eq!(read_active_strike_record(&mut host, &table), Ok((a, StrikeSlot::B)));
        assert_eq!(commit_boot_stable(&mut host, &table, 21_500, 0, 0, 25), Ok(6));
        let (r, slot) = read_active_strike_record(&mut host, &table).unwrap();
        assert_eq!((r.seq, slot), (6, StrikeSlot::A));
        assert_eq!(m.dev.borrow().sector(MISC_LBA + slot.rel_sector()), sec);
    }

    #[test]
    fn stock_card_with_mismatched_backup_refuses_revert_and_safe_mode_with_zero_writes() {
        let m = stock_card();
        let mut boot = stock_boot(&m);
        boot[511] ^= 1;
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        for valid_record in [false, true] {
            m.dev.borrow_mut().write_bytes(BOOT_LBA, &boot);
            if valid_record {
                let record = BootStrikeRecord::initial(3).encode_sector();
                m.dev.borrow_mut().write_bytes(MISC_LBA + StrikeSlot::B.rel_sector(), &record);
            }
            let before = m.dev.borrow().sectors.clone();
            m.clear_writes();
            assert_eq!(stage1_installed(&mut host, &table), Ok(false));
            assert_eq!(revert_to_stock_android(&mut host, &table, BootReason::UserRequestedRevert, 1), Err(SocError::NoDevice));
            assert_eq!(arm_safe_mode_next(&mut host, &table, 1), Err(SocError::NoDevice));
            assert_no_write_commands(&m);
            assert_eq!(m.dev.borrow().sectors, before);

            // With the selector switched, only a valid record (including B alone) counts.
            m.dev.borrow_mut().write_bytes(BOOT_LBA, &make_boot_sector_with_magic(&boot, MKPB_MAGIC));
            assert_eq!(stage1_installed(&mut host, &table), Ok(valid_record));
            assert_no_write_commands(&m);
        }
    }

    #[test]
    fn revert_recovers_torn_boot_sector_from_backup_without_touching_backup() {
        let m = stock_card();
        let stock = stock_boot(&m);
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        let mut torn = make_boot_sector_with_magic(&stock, MKPB_MAGIC);
        torn[511] ^= 1;
        m.dev.borrow_mut().write_bytes(BOOT_LBA, &torn);
        m.clear_writes();
        assert_eq!(activate_makepad_boot(&mut host, &table, 3, 1), Err(SocError::Corrupt));
        assert_no_write_commands(&m);
        let mut expected = m.dev.borrow().sectors.clone();
        let report = revert_to_stock_android(&mut host, &table, BootReason::FrontPanelEscape, 2).unwrap();
        assert!(report.used_backup_sector_copy);
        assert_eq!(m.dev.borrow().written_runs, [(BOOT_LBA, 1), (MISC_LBA + StrikeSlot::A.rel_sector(), 1)]);
        expected.insert(BOOT_LBA, stock);
        let slot = MISC_LBA + StrikeSlot::A.rel_sector();
        expected.insert(slot, m.dev.borrow().sector(slot));
        assert_eq!(m.dev.borrow().sectors, expected);
        m.clear_writes();
        assert_eq!(
            revert_to_stock_android(&mut host, &table, BootReason::UserRequestedRevert, 3),
            Err(SocError::NoDevice)
        );
        assert_no_write_commands(&m);
        // Without a usable backup, repair only a recognizable Makepad selector.
        m.dev.borrow_mut().write_bytes(BOOT_LBA, &[0xAA; SECTOR]);
        m.dev.borrow_mut().write_bytes(BACKUP_LBA, &[0; SECTOR]);
        assert_eq!(
            revert_to_stock_android(&mut host, &table, BootReason::UserRequestedRevert, 3),
            Err(SocError::Corrupt)
        );
        assert_no_write_commands(&m);
        m.dev.borrow_mut().write_bytes(BOOT_LBA, &torn);
        let report = revert_to_stock_android(&mut host, &table, BootReason::UserRequestedRevert, 3).unwrap();
        assert!(!report.used_backup_sector_copy);
        assert_eq!(m.dev.borrow().sector(BOOT_LBA), make_boot_sector_with_magic(&torn, KRNL_MAGIC));
    }

    #[test]
    fn refuses_all_writes_when_parm_invalid() {
        let m = stock_card();
        stock_boot(&m);
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        for name in ["boot", "misc", "backup", "short backup", "missing backup"] {
            let mut bad = table.clone();
            match name {
                "short backup" => {
                    bad.parts.iter_mut().find(|p| p.name == "backup").unwrap().sectors =
                        Some(dho900_card::BOOT_SECTORS - 1)
                }
                "missing backup" => bad.parts.retain(|p| p.name != "backup"),
                _ => bad.parts.iter_mut().find(|p| p.name == name).unwrap().lba += 1,
            }
            assert_eq!(read_active_strike_record(&mut host, &bad), Err(SocError::Corrupt));
            assert_eq!(begin_boot_attempt(&mut host, &bad, 0), Err(SocError::Corrupt));
            assert_eq!(commit_boot_stable(&mut host, &bad, 21_500, 0, 0, 0), Err(SocError::Corrupt));
            assert_eq!(activate_makepad_boot(&mut host, &bad, 3, 0), Err(SocError::Corrupt));
            assert_eq!(
                revert_to_stock_android(&mut host, &bad, BootReason::AutoRevertStrikes, 0),
                Err(SocError::Corrupt)
            );
        }
        assert_no_write_commands(&m);
    }
}
