//! 43-bit, 16 KiB 3-level Unified Address Translator (UAT) and `TTBAT`/`GPTBAT` manager.
//!
//! Implements the Apple M4 (`t8132`) AGX G16G page-table layout documented in
//! `docs/hw-specs/apple-m4-agx-g16g.md` (§2): 16 KiB tables (`2,048` 8-byte descriptors),
//! 43-bit canonical `TTBR0`/`TTBR1` virtual address spaces (`L1[41:36] -> L2[35:25] -> L3[24:14]`),
//! `GPTBAT` 64×16B slot management, atomic `map_range`/`unmap_range` with rollback, inherited
//! descriptor restoration, UAT TLB invalidation, and `TtbatSnapshot` save/restore for `KernelKexec`.
#![forbid(unsafe_code)]

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::cell::Cell;

use crate::regs::{AgxMemError, UatMemory, GPTBAT_PA, GPTBAT_PA_LIMIT};

pub const UAT_PAGE_SHIFT: u32 = 14;
pub const UAT_PAGE_SIZE: u64 = 1 << UAT_PAGE_SHIFT; // 16 KiB
pub const UAT_PAGE_MASK: u64 = UAT_PAGE_SIZE - 1;
pub const UAT_ENTRIES_PER_TABLE: usize = 2048;
pub const UAT_L1_ENTRIES: usize = 64;

pub const UAT_VA_BITS: u32 = 42;
/// Inclusive top of canonical `TTBR0` user space (4 TiB).
pub const TTBR0_MAX_VA: u64 = (1u64 << UAT_VA_BITS) - 1;
/// Base of canonical 43-bit `TTBR1` upper half (4 TiB; firmware `rtkit-private-vm` sits at `0xffff_fc00_0000_0000`).
pub const TTBR1_MIN_VA: u64 = !TTBR0_MAX_VA;

pub const TTBAT_SLOTS: usize = 64;
// Internal owner for edits to the independently borrowed global root.
const FIRMWARE: u8 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressSpace {
    slot: u8,
    low: u64,
    high: u64,
}

pub const TTBAT_SLOT_BYTES: usize = 16;
pub const TTBAT_TOTAL_BYTES: usize = TTBAT_SLOTS * TTBAT_SLOT_BYTES;

pub const TTBAT_VALID: u64 = 1 << 0;
pub const TTBAT_PA_MASK_40: u64 = 0x00ff_ffff_c000;
pub const TTBAT_PA_LIMIT_40: u64 = 1u64 << 40;
pub const UAT_PA_ADDR_MASK: u64 = 0x0000_03ff_ffff_c000;
pub const UAT_PA_LIMIT: u64 = 1u64 << 42;

/// L1/L2 table descriptor flags (`VALID | TABLE`).
pub const PDE_TABLE_FLAGS: u64 = 0x3;
/// L3 PTE bits `[11:0]` for `TTBR0` (`VALID | PAGE | AF | nG`) and `TTBR1` (`VALID | PAGE | AF`).
pub const PTE_BASE_TTBR0: u64 = 0xc03;
pub const PTE_BASE_TTBR1: u64 = 0x403;
pub const PTE_VALID_PAGE_MASK: u64 = 0x3;
pub const PTE_OS_GPU_BIT: u64 = 1u64 << 55;
/// Legacy `AGXLegacyGartG16::encodePTEFlags` base (`§2.3`).
pub const LEGACY_GART_PTE_BASE: u64 = 0x00a0_0000_0000_0c03;

/// `kDPRRIndexLookup` mapping 4-bit protection index to 3-bit hardware DPRR index (`§2.3`).
pub const K_DPRR_INDEX_LOOKUP: [u32; 16] = [0, 0, 0, 0, 4, 1, 0, 0, 5, 0, 2, 0, 6, 7, 0, 3];

/// Address width policy for `TTBAT` slot L1 root pointers (`§2.2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtbatAddrMode {
    /// Spec formula `(l1_pa & 0x00ff_ffff_c000)` supporting up to 40-bit PA (`< 1 TiB`).
    Bits40,
    Bits42,
    /// Compatibility spelling for the G16G physical mask.
    Bits48Probe,
}

impl TtbatAddrMode {
    pub const fn limit(self) -> u64 {
        match self {
            Self::Bits40 => TTBAT_PA_LIMIT_40,
            Self::Bits42 | Self::Bits48Probe => UAT_PA_LIMIT,
        }
    }

    pub const fn mask(self) -> u64 {
        match self {
            Self::Bits40 => TTBAT_PA_MASK_40,
            Self::Bits42 | Self::Bits48Probe => UAT_PA_ADDR_MASK,
        }
    }
}

/// Virtual address half (`TTBR0` user/context vs `TTBR1` kernel/firmware).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VaSpace {
    Ttbr0 = 0,
    Ttbr1 = 1,
}

impl VaSpace {
    /// Classifies a canonical 43-bit GPU virtual address, returning `None` for non-canonical VAs.
    pub const fn classify(va: u64) -> Option<Self> {
        if (va >> UAT_VA_BITS) == 0 {
            Some(Self::Ttbr0)
        } else if ((!va) >> UAT_VA_BITS) == 0 {
            Some(Self::Ttbr1)
        } else {
            None
        }
    }
}

/// Memory attribute encoding for `AttrIndx[4:2]` (`§2.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UatMemType {
    NormalCached,
    DeviceMmio,
    UncachedShared,
    RawAttr(u8),
}

impl UatMemType {
    pub const fn try_raw(idx: u8) -> Result<Self, UatError> {
        if idx >= 8 { Err(UatError::InvalidAttrIndex(idx)) } else { Ok(Self::RawAttr(idx)) }
    }

    pub fn attr_bits_checked(self) -> Result<u64, UatError> {
        if let Self::RawAttr(idx) = self {
            if idx >= 8 {
                return Err(UatError::InvalidAttrIndex(idx));
            }
        }
        Ok(self.attr_bits())
    }

    pub const fn attr_bits(self) -> u64 {
        match self {
            Self::NormalCached => 0x0,
            Self::DeviceMmio => 0x4,
            Self::UncachedShared => 0x8,
            Self::RawAttr(idx) => ((idx as u64) & 0x7) << 2,
        }
    }
}

/// Page protection preset mapped through `K_DPRR_INDEX_LOOKUP` (`§2.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UatProt {
    ReadWriteExec,
    UserExec,
    KernelNoExec,
    ReadWriteNoExec,
    ReadOnly,
    RawIndex(u8),
    FirmwareRw, FirmwareRo, GpuRw, GpuRo, GpuWo,
}

impl UatProt {
    pub const fn try_raw(idx: u8) -> Result<Self, UatError> {
        if idx >= 16 { Err(UatError::InvalidProtIndex(idx)) } else { Ok(Self::RawIndex(idx)) }
    }

    pub fn table_index_checked(self) -> Result<usize, UatError> {
        if let Self::RawIndex(i) = self {
            if i >= 16 {
                return Err(UatError::InvalidProtIndex(i));
            }
        }
        Ok(self.table_index())
    }

    pub const fn table_index(self) -> usize {
        match self {
            Self::ReadWriteExec => 4,
            Self::UserExec => 5,
            Self::KernelNoExec => 10,
            Self::ReadWriteNoExec => 15,
            Self::ReadOnly => 13,
            Self::FirmwareRw | Self::GpuRw => 10,
            Self::FirmwareRo | Self::GpuRo => 4,
            Self::GpuWo => 5,
            Self::RawIndex(i) => (i as usize) & 0xf,
        }
    }
}

/// Combined mapping attributes for `map_range`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UatMapFlags {
    pub mem_type: UatMemType,
    pub prot: UatProt,
}

impl UatMapFlags {
    pub const FW_PRIV_RW: Self = Self { mem_type: UatMemType::NormalCached, prot: UatProt::FirmwareRw };
    pub const FW_SHARED_RW: Self = Self { mem_type: UatMemType::UncachedShared, prot: UatProt::FirmwareRw };
    pub const FW_SHARED_RO: Self = Self { mem_type: UatMemType::UncachedShared, prot: UatProt::FirmwareRo };
    pub const FW_MMIO_RW: Self = Self { mem_type: UatMemType::DeviceMmio, prot: UatProt::FirmwareRw };
    pub const FW_MMIO_RO: Self = Self { mem_type: UatMemType::DeviceMmio, prot: UatProt::FirmwareRo };
    pub const GPU_SHARED_RW: Self = Self { mem_type: UatMemType::UncachedShared, prot: UatProt::GpuRw };
    pub const GPU_SHARED_RO: Self = Self { mem_type: UatMemType::UncachedShared, prot: UatProt::GpuRo };
    pub const GPU_SHARED_WO: Self = Self { mem_type: UatMemType::UncachedShared, prot: UatProt::GpuWo };

    pub const NORMAL_RW: Self = Self { mem_type: UatMemType::NormalCached, prot: UatProt::ReadWriteNoExec };
    pub const NORMAL_RO: Self = Self { mem_type: UatMemType::NormalCached, prot: UatProt::ReadOnly };
    pub const NORMAL_EXEC: Self = Self { mem_type: UatMemType::NormalCached, prot: UatProt::UserExec };
    pub const SHARED_RW: Self = Self { mem_type: UatMemType::UncachedShared, prot: UatProt::ReadWriteNoExec };
    pub const DEVICE_RW: Self = Self { mem_type: UatMemType::DeviceMmio, prot: UatProt::ReadWriteNoExec };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UatError {
    InvalidContext(u8),
    ReservedFirmwareSlot,
    ContextStillBound(u8),
    InvalidVa(u64),
    InvalidPa(u64),
    InvalidSize(u64),
    InvalidProtIndex(u8),
    InvalidAttrIndex(u8),
    UnalignedAddress(u64),
    AlreadyMapped(u64),
    NotMapped(u64),
    InvalidDescriptor(u64),
    Memory(AgxMemError),
}

impl From<AgxMemError> for UatError {
    fn from(e: AgxMemError) -> Self {
        Self::Memory(e)
    }
}

#[inline]
pub const fn va_indices(va: u64) -> (usize, usize, usize, u64) {
    let l1 = ((va >> 36) & 0x3f) as usize;
    let l2 = ((va >> 25) & 0x7ff) as usize;
    let l3 = ((va >> 14) & 0x7ff) as usize;
    let off = va & UAT_PAGE_MASK;
    (l1, l2, l3, off)
}

/// Encodes one 64-bit `TTBAT` (`GPTBAT`) slot entry using the 42-bit mask (`§2.2`).
pub fn encode_ttbat_entry(l1_table_pa: u64, ctx_id: u8) -> Result<u64, UatError> {
    encode_ttbat_entry_with_mode(l1_table_pa, ctx_id, TtbatAddrMode::Bits42)
}

/// Encodes one 64-bit `TTBAT` slot entry using the G16G mask under its former API name.
pub fn encode_ttbat_entry_48bit(l1_table_pa: u64, ctx_id: u8) -> Result<u64, UatError> {
    encode_ttbat_entry_with_mode(l1_table_pa, ctx_id, TtbatAddrMode::Bits48Probe)
}

pub fn encode_ttbat_entry_with_mode(
    l1_table_pa: u64,
    ctx_id: u8,
    mode: TtbatAddrMode,
) -> Result<u64, UatError> {
    check_ctx(ctx_id)?;
    if l1_table_pa & UAT_PAGE_MASK != 0 {
        return Err(UatError::UnalignedAddress(l1_table_pa));
    }
    if l1_table_pa >= mode.limit() {
        return Err(UatError::InvalidPa(l1_table_pa));
    }
    Ok((l1_table_pa & mode.mask()) | (u64::from(ctx_id) << 48) | TTBAT_VALID)
}

/// Decodes `(l1_table_pa, ctx_id)` from a `TTBAT` entry if `VALID` is set.
pub const fn decode_ttbat_entry(entry: u64) -> Option<(u64, u8)> {
    decode_ttbat_entry_with_mode(entry, TtbatAddrMode::Bits48Probe)
}

pub const fn decode_ttbat_entry_with_mode(entry: u64, mode: TtbatAddrMode) -> Option<(u64, u8)> {
    if entry & TTBAT_VALID == 0 {
        return None;
    }
    let pa = entry & mode.mask();
    let ctx = ((entry >> 48) & 0xff) as u8;
    Some((pa, ctx))
}

/// Encodes an L1 or L2 table descriptor (`§2.3`).
pub fn encode_table_desc(next_level_pa: u64) -> Result<u64, UatError> {
    if next_level_pa & UAT_PAGE_MASK != 0 {
        return Err(UatError::UnalignedAddress(next_level_pa));
    }
    if next_level_pa >= UAT_PA_LIMIT {
        return Err(UatError::InvalidPa(next_level_pa));
    }
    Ok((next_level_pa & UAT_PA_ADDR_MASK) | PDE_TABLE_FLAGS)
}

/// Encodes L3 PTE permission/attribute bits (`§2.3`).
pub const fn encode_pte_flags(mem_type: UatMemType, ttbr: VaSpace, prot: UatProt) -> u64 {
    let fixed = match prot {
        UatProt::FirmwareRw => 0x00c0_0000_0000_0443,
        UatProt::FirmwareRo => 0x0080_0000_0000_0443,
        UatProt::GpuRw => 0x00c0_0000_0000_0c83,
        UatProt::GpuRo => 0x0080_0000_0000_0c83,
        UatProt::GpuWo => 0x00a0_0000_0000_0c83,
        UatProt::ReadWriteNoExec | UatProt::KernelNoExec => match ttbr {
            VaSpace::Ttbr0 => 0x00c0_0000_0000_0c83,
            VaSpace::Ttbr1 => 0x00c0_0000_0000_0443,
        },
        UatProt::ReadOnly => match ttbr {
            VaSpace::Ttbr0 => 0x0080_0000_0000_0c83,
            VaSpace::Ttbr1 => 0x0080_0000_0000_0443,
        },
        _ => 0,
    };
    if fixed != 0 { return fixed | mem_type.attr_bits(); }
    let idx = K_DPRR_INDEX_LOOKUP[prot.table_index()] as u64;
    let base = match ttbr {
        VaSpace::Ttbr0 => PTE_BASE_TTBR0,
        VaSpace::Ttbr1 => PTE_BASE_TTBR1,
    };
    let ap = (idx << 4) & 0xc0;
    let pxn = (idx & 1) << 53;
    let uxn = ((idx >> 1) & 1) << 54;
    base | mem_type.attr_bits() | ap | pxn | uxn | PTE_OS_GPU_BIT
}

/// Encodes a full L3 leaf page descriptor (`pa | flags`), validating raw enum ranges and PA.
pub fn encode_l3_pte(pa: u64, ttbr: VaSpace, flags: UatMapFlags) -> Result<u64, UatError> {
    if pa & UAT_PAGE_MASK != 0 {
        return Err(UatError::UnalignedAddress(pa));
    }
    if pa >= UAT_PA_LIMIT {
        return Err(UatError::InvalidPa(pa));
    }
    let _ = flags.mem_type.attr_bits_checked()?;
    let _ = flags.prot.table_index_checked()?;
    Ok((pa & UAT_PA_ADDR_MASK) | encode_pte_flags(flags.mem_type, ttbr, flags.prot))
}

/// Encodes legacy `AGXLegacyGartG16::encodePTEFlags(noexec)` (`§2.3`).
pub const fn encode_legacy_gart_pte_flags(noexec: bool) -> u64 {
    LEGACY_GART_PTE_BASE | ((2 - (noexec as u64)) << 54)
}

/// ARMv8.4 maintenance supplied by the platform. Cache line addresses are physical.
pub trait UatBarrierOps {
    fn dc_cvac(&self, line_pa: u64);
    fn dsb_oshst(&self);
    fn dsb_osh(&self);
    fn isb(&self);
    fn aside1os(&self, operand: u64);
    fn vae1os(&self, operand: u64);
    fn vaae1os(&self, operand: u64);
}

fn clean(mem: &impl UatMemory, pa: u64, bytes: usize) {
    for line in ((pa & !63)..(pa + bytes as u64)).step_by(64) {
        mem.dc_cvac(line);
    }
}

pub fn initialize_cold_handoff(mem: &mut impl UatMemory, pa: u64) -> Result<(), UatError> {
    encode_table_desc(pa)?;
    mem.write_u64(pa, crate::regs::GFX_HANDOFF_MAGIC)?;
    mem.write_u32(pa + 0x18, u32::MAX)?;
    mem.write_u64(pa + 0x640, 0)?;
    clean(mem, pa, UAT_PAGE_SIZE as usize);
    mem.dsb_sy();
    Ok(())
}

pub fn flush_range(mem: &impl UatMemory, asid: Option<u8>, va: u64, bytes: u64) -> Result<(), UatError> {
    validate_range(asid.unwrap_or(0), va, bytes)?;
    for page in 0..(bytes >> UAT_PAGE_SHIFT) {
        let op = ((va + page * UAT_PAGE_SIZE) >> 12) & 0x0000_0fff_ffff_fffc;
        match asid {
            Some(id) => mem.vae1os(op | (u64::from(id) << 48)),
            None => mem.vaae1os(op),
        }
    }
    mem.dsb_sy();
    Ok(())
}

/// The caller holds the slot idle until both roots have been published (§2.2).
fn replace_slot<M: UatMemory>(mem: &mut M, base: u64, slot: u8, words: [u64; 2]) -> Result<(), UatError> {
    let old = [mem.read_u64(base)?, mem.read_u64(base + 8)?];
    let write = |mem: &mut M, pair: [u64; 2]| {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&pair[0].to_le_bytes());
        bytes[8..].copy_from_slice(&pair[1].to_le_bytes());
        UatMemory::write_bytes(mem, base, &bytes)
    };
    let invalid = [old[0] & !1, old[1] & !1];
    let invalidate = |mem: &M| {
        clean(mem, base, 16);
        UatBarrierOps::dsb_oshst(mem);
        mem.aside1os(u64::from(slot) << 48);
        mem.dsb_osh();
        mem.isb();
    };
    let result = write(mem, invalid).and_then(|()| {
        invalidate(mem);
        write(mem, words)
    });
    if let Err(err) = result {
        // Keep the slot idle on a bus error. Repeat the break before restoring either root.
        let cleared = write(mem, invalid);
        invalidate(mem);
        cleared?;
        let restored = write(mem, old);
        clean(mem, base, 16);
        mem.dsb_sy();
        restored?;
        return Err(err.into());
    }
    clean(mem, base, 16);
    mem.dsb_sy();
    Ok(())
}

/// Saved `GPTBAT` table (`64` slots × `[ttbr0, ttbr1]`) for warm `KernelKexec` restoration (§2.2, §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TtbatSnapshot {
    pub slots: [(u64, u64); TTBAT_SLOTS],
}

impl TtbatSnapshot {
    pub fn capture(mem: &impl UatMemory, gptbat_pa: u64) -> Result<Self, UatError> {
        let mut slots = [(0u64, 0u64); TTBAT_SLOTS];
        for (i, slot) in slots.iter_mut().enumerate() {
            let base = gptbat_pa + (i * TTBAT_SLOT_BYTES) as u64;
            slot.0 = mem.read_u64(base)?;
            slot.1 = mem.read_u64(base + 8)?;
        }
        Ok(Self { slots })
    }

    /// Restores modified `GPTBAT` slots, cleans D-cache, and invalidates UAT TLBs.
    pub fn restore(
        &self,
        mem: &mut impl UatMemory,
        gptbat_pa: u64,
    ) -> Result<(), UatError> {
        for (i, &(ttbr0, ttbr1)) in self.slots.iter().enumerate() {
            let base = gptbat_pa + (i * TTBAT_SLOT_BYTES) as u64;
            let cur0 = mem.read_u64(base)?;
            let cur1 = mem.read_u64(base + 8)?;
            if cur0 != ttbr0 || cur1 != ttbr1 {
                replace_slot(mem, base, i as u8, [ttbr0, ttbr1])?;
            }
        }
        mem.aside1os(0);
        mem.dsb_sy();
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranslatedPage {
    pub space: VaSpace,
    pub phys_addr: u64,
    pub page_pa: u64,
    pub pte: u64,
}

#[derive(Default)]
struct TxUndo {
    new_tables: Vec<u64>,
    previous_slot: Option<[u64; 2]>,
    entry_writes: Vec<(u64, u64)>,
    inherited_first_writes: Vec<(u64, u64)>,
}

/// A firmware-context leaf this manager wrote: its descriptor and where it lives.
#[derive(Clone, Copy)]
struct Leaf {
    pte: u64,
    entry_pa: u64,
}

/// 43-bit 16 KiB 3-level UAT page-table and `TTBAT` manager with atomic rollback.
pub struct UatTableManager {
    firmware_root: Option<u64>,
    staging: Option<AddressSpace>,
    firmware_edits: BTreeSet<u64>,
    context_users: [u32; TTBAT_SLOTS],
    gptbat_pa: u64,
    ttbat_mode: TtbatAddrMode,
    owned_tables: BTreeMap<u8, BTreeSet<u64>>,
    buffers: BTreeMap<u8, BTreeSet<u64>>,
    /// Original descriptor values `(entry_pa, old_val)` written into pre-existing unowned tables.
    inherited_undo: BTreeMap<u8, BTreeMap<u64, u64>>,
    /// Firmware-context leaves this manager installed, by page VA: the rings, stamps and
    /// notifiers polled every turn resolve without reading table memory. Pages the firmware
    /// mapped itself, and client slots, are walked.
    firmware_leaves: BTreeMap<u64, Leaf>,
    /// Client slots with new leaves whose TLB invalidation waits for the next submission.
    stale_slots: Cell<u64>,
}

impl UatTableManager {
    pub fn new(gptbat_pa: u64) -> Result<Self, UatError> {
        Self::new_with_mode(gptbat_pa, TtbatAddrMode::Bits42)
    }

    pub fn new_with_mode(gptbat_pa: u64, ttbat_mode: TtbatAddrMode) -> Result<Self, UatError> {
        if gptbat_pa & UAT_PAGE_MASK != 0 {
            return Err(UatError::UnalignedAddress(gptbat_pa));
        }
        if gptbat_pa >= GPTBAT_PA_LIMIT {
            return Err(UatError::InvalidPa(gptbat_pa));
        }
        Ok(Self {
            gptbat_pa,
            ttbat_mode,
            firmware_root: None,
            staging: None,
            firmware_edits: BTreeSet::new(),
            context_users: [0; TTBAT_SLOTS],
            owned_tables: BTreeMap::new(),
            buffers: BTreeMap::new(),
            inherited_undo: BTreeMap::new(),
            firmware_leaves: BTreeMap::new(),
            stale_slots: Cell::new(0),
        })
    }

    pub fn new_default() -> Self {
        Self {
            gptbat_pa: GPTBAT_PA,
            ttbat_mode: TtbatAddrMode::Bits42,
            firmware_root: None,
            staging: None,
            firmware_edits: BTreeSet::new(),
            context_users: [0; TTBAT_SLOTS],
            owned_tables: BTreeMap::new(),
            buffers: BTreeMap::new(),
            inherited_undo: BTreeMap::new(),
            firmware_leaves: BTreeMap::new(),
            stale_slots: Cell::new(0),
        }
    }

    pub fn resolve(&self, mem: &impl UatMemory, slot: Option<u8>, va: u64) -> Result<u64, UatError> {
        let page = match slot {
            Some(id) => self.translate(mem, id, va)?,
            None => self.translate_firmware(mem, va)?,
        };
        Ok(page.phys_addr)
    }

    pub fn write_virtual(&self, mem: &mut impl UatMemory, slot: Option<u8>, mut va: u64, mut src: &[u8])
        -> Result<(), UatError>
    {
        while !src.is_empty() {
            let pa = self.resolve(mem, slot, va)?;
            let n = src.len().min((UAT_PAGE_SIZE - (va & UAT_PAGE_MASK)) as usize);
            mem.write_bytes(pa, &src[..n])?;
            src = &src[n..];
            if !src.is_empty() { va = va.checked_add(n as u64).ok_or(UatError::InvalidVa(va))?; }
        }
        Ok(())
    }

    /// The manager owns every successfully installed page until quiescent teardown,
    /// including the installed prefix if a later page fails.
    pub fn allocate_buffer(&mut self, mem: &mut impl UatMemory, slot: Option<u8>, va: u64, size: u64,
        flags: UatMapFlags) -> Result<(), UatError>
    {
        validate_range(slot.unwrap_or(0), va, size)?;
        for off in (0..size).step_by(UAT_PAGE_SIZE as usize) {
            let pa = mem.alloc_page_16k()?;
            let result = match slot {
                Some(id) => self.map_range(mem, id, va + off, pa, UAT_PAGE_SIZE, flags),
                None => self.map_firmware(mem, va + off, pa, UAT_PAGE_SIZE, flags),
            };
            if let Err(err) = result {
                if matches!(self.resolve(mem, slot, va+off), Err(UatError::NotMapped(_))) {
                    mem.free_page_16k(pa)?;
                } else {
                    self.buffers.entry(slot.unwrap_or(FIRMWARE)).or_default().insert(pa);
                }
                return Err(err);
            }
            self.buffers.entry(slot.unwrap_or(FIRMWARE)).or_default().insert(pa);
        }
        Ok(())
    }

    pub fn from_boot_regions(ttbat: u64, firmware_root: u64) -> Result<Self, UatError> {
        encode_table_desc(firmware_root)?;
        if ttbat == firmware_root { return Err(UatError::InvalidPa(firmware_root)); }
        let mut manager = Self::new(ttbat)?;
        manager.firmware_root = Some(firmware_root);
        Ok(manager)
    }

    /// Allocate detached roots. Render and compute spaces may alternate in the same slot.
    pub fn new_address_space(&mut self, mem: &mut impl UatMemory, slot: u8) -> Result<AddressSpace, UatError> {
        check_ctx(slot)?;
        let mut tx = TxUndo::default();
        let mut allocate = || -> Result<u64, UatError> {
            let pa = mem.alloc_page_16k()?;
            tx.new_tables.push(pa);
            encode_ttbat_entry_with_mode(pa, slot, self.ttbat_mode)?;
            clean(mem, pa, UAT_PAGE_SIZE as usize);
            Ok(pa)
        };
        let pair = allocate().and_then(|low| Ok(AddressSpace { slot, low, high: allocate()? }));
        match pair {
            Ok(space) => {
                self.owned_tables.entry(slot).or_default().extend(tx.new_tables);
                mem.dsb_sy();
                Ok(space)
            }
            Err(err) => { self.rollback_tx(mem, slot, &tx, None); Err(err) }
        }
    }

    pub(crate) fn populate_detached<T, E>(&mut self, space: AddressSpace,
        populate: impl FnOnce(&mut Self) -> Result<T,E>) -> Result<T,E>
    {
        let saved = self.staging.replace(space);
        let result = populate(self);
        self.staging = saved;
        result
    }

    pub fn bind_space(&mut self, mem: &mut impl UatMemory, space: AddressSpace) -> Result<(), UatError> {
        if !self.owned_tables.get(&space.slot).is_some_and(|s| s.contains(&space.low) && s.contains(&space.high)) {
            return Err(UatError::InvalidPa(space.low));
        }
        self.bind_slot(mem, space.slot, Some(space.low), Some(space.high))
    }

    pub fn retain_slot(&mut self, slot: u8) -> Result<(), UatError> {
        check_ctx(slot)?;
        let count = &mut self.context_users[usize::from(slot)];
        *count = count.checked_add(1).ok_or(UatError::ContextStillBound(slot))?;
        Ok(())
    }

    pub fn release_slot(&mut self, slot: u8) -> Result<(), UatError> {
        check_ctx(slot)?;
        let count = &mut self.context_users[usize::from(slot)];
        *count = count.checked_sub(1).ok_or(UatError::InvalidContext(slot))?;
        Ok(())
    }

    pub const fn gptbat_pa(&self) -> u64 {
        self.gptbat_pa
    }

    pub const fn ttbat_mode(&self) -> TtbatAddrMode {
        self.ttbat_mode
    }

    pub fn owned_table_count(&self, ctx_id: u8) -> usize {
        self.owned_tables.get(&ctx_id).map_or(0, BTreeSet::len)
    }

    /// Atomically binds pre-populated L1 tables into `GPTBAT` slot `ctx_id`.
    pub fn bind_slot(
        &mut self,
        mem: &mut impl UatMemory,
        ctx_id: u8,
        ttbr0_l1_pa: Option<u64>,
        ttbr1_l1_pa: Option<u64>,
    ) -> Result<(), UatError> {
        check_ctx(ctx_id)?;
        if self.context_users[usize::from(ctx_id)] != 0 { return Err(UatError::ContextStillBound(ctx_id)); }
        let w0 = match ttbr0_l1_pa {
            Some(pa) => encode_ttbat_entry_with_mode(pa, ctx_id, self.ttbat_mode)?,
            None => 0,
        };
        let w1 = match ttbr1_l1_pa {
            Some(pa) => encode_ttbat_entry_with_mode(pa, ctx_id, self.ttbat_mode)?,
            None => 0,
        };
        let slot_pa = self.slot_pa(ctx_id);
        replace_slot(mem, slot_pa, ctx_id, [w0, w1])
    }

    /// Atomically maps `[va, va + size)` -> `[pa, pa + size)` in context `ctx_id`.
    pub fn map_range(
        &mut self,
        mem: &mut impl UatMemory,
        ctx_id: u8,
        va: u64,
        pa: u64,
        size: u64,
        flags: UatMapFlags,
    ) -> Result<(), UatError> {
        check_ctx(ctx_id)?;
        self.map_internal(mem, ctx_id, va, pa, size, flags)
    }

    pub fn map_firmware(&mut self, mem: &mut impl UatMemory, va: u64, pa: u64, size: u64, flags: UatMapFlags)
        -> Result<(), UatError>
    {
        if self.firmware_root.is_none() || validate_range(0, va, size)? != VaSpace::Ttbr1 {
            return Err(UatError::InvalidVa(va));
        }
        self.map_internal(mem, FIRMWARE, va, pa, size, flags)
    }

    fn map_internal(&mut self, mem: &mut impl UatMemory, ctx_id: u8, va: u64, pa: u64,
        size: u64, flags: UatMapFlags) -> Result<(), UatError>
    {
        let space = validate_range(if ctx_id == FIRMWARE { 0 } else { ctx_id }, va, size)?;
        if pa & UAT_PAGE_MASK != 0 {
            return Err(UatError::UnalignedAddress(pa));
        }
        let Some(pa_last) = size.checked_sub(1).and_then(|d| pa.checked_add(d)) else {
            return Err(UatError::InvalidPa(pa));
        };
        if pa_last >= UAT_PA_LIMIT {
            return Err(UatError::InvalidPa(pa_last));
        }

        let pages = size >> UAT_PAGE_SHIFT;
        let mut tx = TxUndo::default();
        let mut leaves = Vec::new();
        if let Err(err) = self.map_range_tx(mem, ctx_id, space, va, pa, pages, flags, &mut tx, &mut leaves) {
            self.rollback_tx(mem, ctx_id, &tx, Some((va, size)));
            return Err(err);
        }

        let owned = self.owned_tables.entry(ctx_id).or_default();
        for t in tx.new_tables {
            owned.insert(t);
        }
        self.record_inherited_undo(ctx_id, &tx.inherited_first_writes);
        for (i, leaf) in (0u64..).zip(leaves) {
            self.firmware_leaves.insert(va + (i << UAT_PAGE_SHIFT), leaf);
        }
        mem.dsb_sy();
        match ctx_id {
            FIRMWARE => {
                for i in 0..pages { self.firmware_edits.insert(va + i * UAT_PAGE_SIZE); }
                flush_range(mem, None, va, size)
            }
            // The firmware walks slot 0 on its own, outside any submission.
            0 => flush_range(mem, Some(0), va, size),
            // A fresh client page is first used by a later submission: one ASID
            // invalidation before its doorbell covers every page mapped meanwhile.
            _ => {
                self.stale_slots.set(self.stale_slots.get() | 1 << ctx_id);
                Ok(())
            }
        }
    }

    /// Installs the leaves, collecting firmware-context ones into `leaves`. A page that is
    /// already mapped fails the whole range, which the caller rolls back.
    fn map_range_tx(
        &self,
        mem: &mut impl UatMemory,
        ctx_id: u8,
        space: VaSpace,
        va: u64,
        pa: u64,
        pages: u64,
        flags: UatMapFlags,
        tx: &mut TxUndo,
        leaves: &mut Vec<Leaf>,
    ) -> Result<(), UatError> {
        let l1_pa = self.ensure_l1_root_tx(mem, ctx_id, space, tx)?;
        let mut leaf_table = None;
        for i in 0..pages {
            let cur_va = va + (i << UAT_PAGE_SHIFT);
            let cur_pa = pa + (i << UAT_PAGE_SHIFT);
            let (l1_idx, l2_idx, l3_idx, _) = va_indices(cur_va);
            let l3_pa = match leaf_table {
                Some((l1, l2, table)) if (l1, l2) == (l1_idx, l2_idx) => table,
                _ => {
                    let l2_pa = self.ensure_child_table_tx(mem, ctx_id, l1_pa, l1_idx, tx)?;
                    let table = self.ensure_child_table_tx(mem, ctx_id, l2_pa, l2_idx, tx)?;
                    leaf_table = Some((l1_idx, l2_idx, table));
                    table
                }
            };
            let bits = encode_l3_pte(cur_pa, space, flags)?;
            let pte = if ctx_id == FIRMWARE { bits & !(1 << 11) } else { bits | (1 << 11) };
            let entry_pa = l3_pa + (l3_idx as u64) * 8;
            let old_val = mem.read_u64(entry_pa)?;
            if old_val & TTBAT_VALID != 0 {
                return Err(UatError::AlreadyMapped(cur_va));
            }
            mem.write_u64(entry_pa, pte)?;
            tx.entry_writes.push((entry_pa, old_val));
            if !self.is_owned_or_new(ctx_id, l3_pa, tx) {
                tx.inherited_first_writes.push((entry_pa, old_val));
            }
            clean(mem, entry_pa, 8);
            if ctx_id == FIRMWARE {
                leaves.push(Leaf { pte, entry_pa });
            }
        }
        Ok(())
    }

    /// Atomically unmaps `[va, va + size)` from context `ctx_id`.
    pub fn unmap_range(
        &mut self,
        mem: &mut impl UatMemory,
        ctx_id: u8,
        va: u64,
        size: u64,
    ) -> Result<(), UatError> {
        check_ctx(ctx_id)?;
        self.unmap_internal(mem, ctx_id, va, size)
    }

    pub fn unmap_firmware(&mut self, mem: &mut impl UatMemory, va: u64, size: u64) -> Result<(), UatError> {
        if validate_range(0, va, size)? != VaSpace::Ttbr1 || self.firmware_root.is_none() {
            return Err(UatError::InvalidVa(va));
        }
        self.unmap_internal(mem, FIRMWARE, va, size)
    }

    fn unmap_internal(&mut self, mem: &mut impl UatMemory, ctx_id: u8, va: u64, size: u64) -> Result<(), UatError> {
        let space = validate_range(if ctx_id == FIRMWARE { 0 } else { ctx_id }, va, size)?;
        let pages = size >> UAT_PAGE_SHIFT;
        let mut tx = TxUndo::default();
        let res = (|| -> Result<(), UatError> {
            let l1_pa = self.read_root_pa(mem, ctx_id, space)?.ok_or(UatError::NotMapped(va))?;
            let mut leaf_table = None;
            for i in 0..pages {
                let cur_va = va + (i << UAT_PAGE_SHIFT);
                let (l1_idx, l2_idx, l3_idx, _) = va_indices(cur_va);
                let l3_pa = match leaf_table {
                    Some((l1, l2, table)) if (l1, l2) == (l1_idx, l2_idx) => table,
                    _ => {
                        let l2_pa = read_child_table(mem, l1_pa, l1_idx)?.ok_or(UatError::NotMapped(cur_va))?;
                        let table = read_child_table(mem, l2_pa, l2_idx)?.ok_or(UatError::NotMapped(cur_va))?;
                        leaf_table = Some((l1_idx, l2_idx, table));
                        table
                    }
                };
                let entry_pa = l3_pa + (l3_idx as u64) * 8;
                let old_val = mem.read_u64(entry_pa)?;
                if old_val & TTBAT_VALID == 0 {
                    return Err(UatError::NotMapped(cur_va));
                }
                if (old_val & PTE_VALID_PAGE_MASK) != PDE_TABLE_FLAGS {
                    return Err(UatError::InvalidDescriptor(old_val));
                }
                mem.write_u64(entry_pa, 0)?;
                tx.entry_writes.push((entry_pa, old_val));
                if !self.is_owned_or_new(ctx_id, l3_pa, &tx) {
                    tx.inherited_first_writes.push((entry_pa, old_val));
                }
                clean(mem, entry_pa, 8);
            }
            Ok(())
        })();

        if let Err(err) = res {
            self.rollback_tx(mem, ctx_id, &tx, Some((va, size)));
            return Err(err);
        }
        self.record_inherited_undo(ctx_id, &tx.inherited_first_writes);
        mem.dsb_sy();
        if ctx_id == FIRMWARE {
            for i in 0..pages {
                self.firmware_leaves.remove(&(va + i * UAT_PAGE_SIZE));
                self.firmware_edits.insert(va + i * UAT_PAGE_SIZE);
            }
            flush_range(mem, None, va, size)
        } else {
            flush_range(mem, Some(ctx_id), va, size)
        }
    }

    pub fn translate(
        &self,
        mem: &impl UatMemory,
        ctx_id: u8,
        va: u64,
    ) -> Result<TranslatedPage, UatError> {
        check_ctx(ctx_id)?;
        self.translate_internal(mem, ctx_id, va)
    }

    pub fn translate_firmware(&self, mem: &impl UatMemory, va: u64) -> Result<TranslatedPage, UatError> {
        if VaSpace::classify(va) != Some(VaSpace::Ttbr1) { return Err(UatError::InvalidVa(va)); }
        self.translate_internal(mem, FIRMWARE, va)
    }

    fn translate_internal(&self, mem: &impl UatMemory, ctx_id: u8, va: u64) -> Result<TranslatedPage, UatError> {
        let space = VaSpace::classify(va).ok_or(UatError::InvalidVa(va))?;
        let pte = self
            .lookup_l3_pte(mem, ctx_id, space, va)?
            .ok_or(UatError::NotMapped(va))?;
        let page_pa = pte & UAT_PA_ADDR_MASK;
        let offset = va & UAT_PAGE_MASK;
        Ok(TranslatedPage {
            space,
            phys_addr: page_pa | offset,
            page_pa,
            pte,
        })
    }

    pub fn invalidate_tlb(
        &self,
        mem: &impl UatMemory,
        ctx_id: u8,
    ) -> Result<(), UatError> {
        check_ctx(ctx_id)?;
        mem.dsb_sy();
        mem.aside1os(u64::from(ctx_id) << 48);
        mem.dsb_sy();
        self.stale_slots.set(self.stale_slots.get() & !(1 << ctx_id));
        Ok(())
    }

    /// Invalidates the TLB of every client slot that gained pages since the last submission:
    /// one `tlbi aside1os` per slot and one `dsb sy`, however many pages were mapped.
    /// Every doorbell that can start client work runs this first.
    pub fn flush_stale(&self, mem: &impl UatMemory) {
        let mut stale = self.stale_slots.replace(0);
        if stale == 0 {
            return;
        }
        while stale != 0 {
            mem.aside1os(u64::from(stale.trailing_zeros()) << 48);
            stale &= stale - 1;
        }
        mem.dsb_sy();
    }

    /// Clears a transient user context (`ctx_id != 0`), invalidates TLB, and frees owned tables.
    pub fn clear_context(
        &mut self,
        mem: &mut impl UatMemory,
        ctx_id: u8,
    ) -> Result<(), UatError> {
        if ctx_id == 0 {
            return Err(UatError::ReservedFirmwareSlot);
        }
        check_ctx(ctx_id)?;
        self.bind_slot(mem, ctx_id, None, None)?;
        self.revert_context_inherited_writes(mem, ctx_id)?;
        self.free_context_tables(mem, ctx_id)
    }

    /// Reverts all inherited descriptor writes, restores `snapshot`, invalidates TLBs, and
    /// only then frees every table owned by this manager (§2.2, §3.1).
    pub fn restore_and_release(
        &mut self,
        mem: &mut impl UatMemory,
        snapshot: &TtbatSnapshot,
    ) -> Result<(), UatError> {
        if let Some(slot) = self.context_users.iter().position(|&n| n != 0) {
            return Err(UatError::ContextStillBound(slot as u8));
        }
        for (i,&(low,high)) in snapshot.slots.iter().enumerate() {
            for word in [low,high] {
                if let Some((root,_)) = decode_ttbat_entry(word) {
                    if self.owned_tables.values().any(|set| set.contains(&root)) {
                        return Err(UatError::ContextStillBound(i as u8));
                    }
                }
            }
        }
        let inh_ctxs: Vec<u8> = self
            .inherited_undo
            .iter()
            .filter(|(_, entries)| !entries.is_empty())
            .map(|(&ctx_id, _)| ctx_id)
            .collect();
        for &ctx_id in &inh_ctxs {
            self.revert_context_inherited_writes(mem, ctx_id)?;
        }
        snapshot.restore(mem, self.gptbat_pa)?;
        mem.dsb_sy();
        let owned_ctxs: Vec<u8> = self.owned_tables.keys().copied().collect();
        for ctx_id in owned_ctxs {
            self.free_context_tables(mem, ctx_id)?;
        }
        Ok(())
    }

    /// Frees every table and page of a manager whose GPU has slept since: the roots that reached
    /// them are gone, and so may be the tables of others it wrote into, which it leaves alone.
    pub fn forget(&mut self, mem: &mut impl UatMemory) -> Result<(), UatError> {
        for sets in [&mut self.owned_tables, &mut self.buffers] {
            for pages in sets.values_mut() {
                while let Some(&pa) = pages.first() {
                    mem.free_page_16k(pa)?;
                    pages.remove(&pa);
                }
            }
            sets.clear();
        }
        self.inherited_undo.clear();
        self.firmware_edits.clear();
        self.firmware_leaves.clear();
        self.context_users = [0; TTBAT_SLOTS];
        self.stale_slots.set(0);
        Ok(())
    }

    /// Frees tables only after all contexts have been cleared/restored via `clear_context` or `restore_and_release`.
    pub fn free_all_tables(&mut self, mem: &mut impl UatMemory) -> Result<(), UatError> {
        if let Some(id) = self.context_users.iter().position(|&n| n != 0) {
            return Err(UatError::ContextStillBound(id as u8));
        }
        if !self.firmware_edits.is_empty() { return Err(UatError::ContextStillBound(FIRMWARE)); }
        for (&ctx_id, entries) in &self.inherited_undo {
            if !entries.is_empty() {
                return Err(UatError::ContextStillBound(ctx_id));
            }
        }
        for (&ctx_id, tables) in &self.owned_tables {
            if !tables.is_empty() && !self.is_slot_detached(mem, ctx_id)? {
                return Err(UatError::ContextStillBound(ctx_id));
            }
        }
        let owned_ctxs: Vec<u8> = self.owned_tables.keys().copied().collect();
        for ctx_id in owned_ctxs {
            self.free_context_tables(mem, ctx_id)?;
        }
        Ok(())
    }

    fn revert_context_inherited_writes(&mut self, mem: &mut impl UatMemory, ctx_id: u8) -> Result<(), UatError> {
        let Some(entries) = self.inherited_undo.get(&ctx_id) else {
            return Ok(());
        };
        for (&entry_pa, &orig_val) in entries {
            mem.write_u64(entry_pa, orig_val)?;
            clean(mem, entry_pa, 8);
        }
        self.firmware_leaves.retain(|_, leaf| !entries.contains_key(&leaf.entry_pa));
        mem.dsb_sy();
        if ctx_id == FIRMWARE {
            for &va in &self.firmware_edits { flush_range(mem, None, va, UAT_PAGE_SIZE)?; }
            self.firmware_edits.clear();
        } else {
            mem.aside1os(u64::from(ctx_id) << 48);
            mem.dsb_sy();
        }
        self.inherited_undo.remove(&ctx_id);
        Ok(())
    }

    fn free_context_tables(&mut self, mem: &mut impl UatMemory, ctx_id: u8) -> Result<(), UatError> {
        let Some(tables) = self.owned_tables.get_mut(&ctx_id) else {
            return Ok(());
        };
        self.firmware_leaves.retain(|_, leaf| !tables.contains(&(leaf.entry_pa & !UAT_PAGE_MASK)));
        let to_free: Vec<u64> = tables.iter().copied().collect();
        for pa in to_free {
            mem.free_page_16k(pa)?;
            tables.remove(&pa);
        }
        if let Some(pages) = self.buffers.get_mut(&ctx_id) {
            while let Some(&pa) = pages.first() {
                mem.free_page_16k(pa)?;
                pages.remove(&pa);
            }
        }
        self.buffers.remove(&ctx_id);
        self.owned_tables.remove(&ctx_id);
        Ok(())
    }

    fn is_slot_detached(&self, mem: &impl UatMemory, ctx_id: u8) -> Result<bool, UatError> {
        if ctx_id == FIRMWARE { return Ok(self.firmware_edits.is_empty()); }
        let slot_pa = self.slot_pa(ctx_id);
        let w0 = mem.read_u64(slot_pa)?;
        let w1 = mem.read_u64(slot_pa + 8)?;
        let owned = self.owned_tables.get(&ctx_id);
        let has_inh = self.inherited_undo.get(&ctx_id).is_some_and(|m| !m.is_empty());
        if has_inh {
            return Ok(false);
        }
        let points_to_owned = |word: u64| -> bool {
            let Some((pa, _)) = decode_ttbat_entry_with_mode(word, self.ttbat_mode) else {
                return false;
            };
            owned.is_some_and(|set| set.contains(&pa))
        };
        Ok(!points_to_owned(w0) && !points_to_owned(w1))
    }

    fn is_owned_or_new(&self, ctx_id: u8, table_pa: u64, tx: &TxUndo) -> bool {
        self.owned_tables.get(&ctx_id).is_some_and(|s| s.contains(&table_pa))
            || tx.new_tables.contains(&table_pa)
    }

    fn record_inherited_undo(&mut self, ctx_id: u8, writes: &[(u64, u64)]) {
        if writes.is_empty() {
            return;
        }
        let inh = self.inherited_undo.entry(ctx_id).or_default();
        for &(entry_pa, old_val) in writes {
            inh.entry(entry_pa).or_insert(old_val);
        }
    }

    fn rollback_tx(&mut self, mem: &mut impl UatMemory, ctx_id: u8, tx: &TxUndo, range: Option<(u64,u64)>) {
        let mut write_failed = false;
        for &(entry_pa, old_val) in tx.entry_writes.iter().rev() {
            if mem.write_u64(entry_pa, old_val).is_err() {
                write_failed = true;
            } else {
                clean(mem, entry_pa, 8);
            }
        }
        mem.dsb_sy();
        if let Some(words) = tx.previous_slot {
            write_failed |= replace_slot(mem, self.slot_pa(ctx_id), ctx_id, words).is_err();
        }
        if let Some((va, size)) = range {
            let asid = if ctx_id == FIRMWARE { None } else { Some(ctx_id) };
            write_failed |= flush_range(mem, asid, va, size).is_err();
        }
        if write_failed {
            // Retain allocated tables and undo records so hardware never references a freed page.
            let owned = self.owned_tables.entry(ctx_id).or_default();
            for &pa in &tx.new_tables {
                owned.insert(pa);
            }
            self.record_inherited_undo(ctx_id, &tx.inherited_first_writes);
            return;
        }
        for &pa in tx.new_tables.iter().rev() {
            let _ = mem.free_page_16k(pa);
        }
    }

    fn slot_pa(&self, ctx_id: u8) -> u64 {
        self.gptbat_pa + u64::from(ctx_id) * (TTBAT_SLOT_BYTES as u64)
    }

    fn read_root_pa(
        &self,
        mem: &impl UatMemory,
        ctx_id: u8,
        space: VaSpace,
    ) -> Result<Option<u64>, UatError> {
        if ctx_id == FIRMWARE { return Ok(self.firmware_root); }
        if let Some(staged) = self.staging.filter(|s| s.slot == ctx_id) {
            return Ok(Some(match space { VaSpace::Ttbr0 => staged.low, VaSpace::Ttbr1 => staged.high }));
        }
        let off = match space {
            VaSpace::Ttbr0 => 0u64,
            VaSpace::Ttbr1 => 8u64,
        };
        let entry = mem.read_u64(self.slot_pa(ctx_id) + off)?;
        Ok(decode_ttbat_entry_with_mode(entry, self.ttbat_mode).map(|(pa, _)| pa))
    }

    fn ensure_l1_root_tx(
        &self,
        mem: &mut impl UatMemory,
        ctx_id: u8,
        space: VaSpace,
        tx: &mut TxUndo,
    ) -> Result<u64, UatError> {
        if let Some(existing) = self.read_root_pa(mem, ctx_id, space)? {
            return Ok(existing);
        }
        if self.context_users[usize::from(ctx_id)] != 0 { return Err(UatError::ContextStillBound(ctx_id)); }
        let base = self.slot_pa(ctx_id);
        let mut words = [mem.read_u64(base)?, mem.read_u64(base + 8)?];
        let l1_pa = mem.alloc_page_16k()?;
        tx.new_tables.push(l1_pa);
        let entry = encode_ttbat_entry_with_mode(l1_pa, ctx_id, self.ttbat_mode)?;
        clean(mem, l1_pa, UAT_PAGE_SIZE as usize);
        mem.dsb_sy();
        tx.previous_slot = Some(words);
        words[space as usize] = entry;
        replace_slot(mem, base, ctx_id, words)?;
        Ok(l1_pa)
    }

    fn ensure_child_table_tx(
        &self,
        mem: &mut impl UatMemory,
        ctx_id: u8,
        parent_pa: u64,
        idx: usize,
        tx: &mut TxUndo,
    ) -> Result<u64, UatError> {
        if let Some(existing) = read_child_table(mem, parent_pa, idx)? {
            return Ok(existing);
        }
        let child_pa = mem.alloc_page_16k()?;
        tx.new_tables.push(child_pa);
        let desc = encode_table_desc(child_pa)?;
        clean(mem, child_pa, UAT_PAGE_SIZE as usize);
        mem.dsb_sy();
        let entry_pa = parent_pa + (idx as u64) * 8;
        let old_val = mem.read_u64(entry_pa)?;
        mem.write_u64(entry_pa, desc)?;
        tx.entry_writes.push((entry_pa, old_val));
        if !self.is_owned_or_new(ctx_id, parent_pa, tx) {
            tx.inherited_first_writes.push((entry_pa, old_val));
        }
        clean(mem, entry_pa, 8);
        Ok(child_pa)
    }

    fn lookup_l3_pte(
        &self,
        mem: &impl UatMemory,
        ctx_id: u8,
        space: VaSpace,
        va: u64,
    ) -> Result<Option<u64>, UatError> {
        let Some(l1_pa) = self.read_root_pa(mem, ctx_id, space)? else {
            return Ok(None);
        };
        if ctx_id == FIRMWARE {
            if let Some(leaf) = self.firmware_leaves.get(&(va & !UAT_PAGE_MASK)) {
                return Ok(Some(leaf.pte));
            }
        }
        let (l1_idx, l2_idx, l3_idx, _) = va_indices(va);
        let Some(l2_pa) = read_child_table(mem, l1_pa, l1_idx)? else {
            return Ok(None);
        };
        let Some(l3_pa) = read_child_table(mem, l2_pa, l2_idx)? else {
            return Ok(None);
        };
        let pte = mem.read_u64(l3_pa + (l3_idx as u64) * 8)?;
        if pte & TTBAT_VALID == 0 {
            return Ok(None);
        }
        if (pte & PTE_VALID_PAGE_MASK) != PDE_TABLE_FLAGS {
            return Err(UatError::InvalidDescriptor(pte));
        }
        Ok(Some(pte))
    }
}

fn read_child_table(mem: &impl UatMemory, table_pa: u64, idx: usize) -> Result<Option<u64>, UatError> {
    let desc = mem.read_u64(table_pa + (idx as u64) * 8)?;
    if desc & TTBAT_VALID == 0 {
        return Ok(None);
    }
    if (desc & PTE_VALID_PAGE_MASK) != PDE_TABLE_FLAGS {
        return Err(UatError::InvalidDescriptor(desc));
    }
    Ok(Some(desc & UAT_PA_ADDR_MASK))
}

const fn check_ctx(ctx_id: u8) -> Result<(), UatError> {
    if (ctx_id as usize) >= TTBAT_SLOTS {
        Err(UatError::InvalidContext(ctx_id))
    } else {
        Ok(())
    }
}

const fn validate_range(ctx_id: u8, va: u64, size: u64) -> Result<VaSpace, UatError> {
    if (ctx_id as usize) >= TTBAT_SLOTS {
        return Err(UatError::InvalidContext(ctx_id));
    }
    if size == 0 || (size & UAT_PAGE_MASK) != 0 {
        return Err(UatError::InvalidSize(size));
    }
    if (va & UAT_PAGE_MASK) != 0 {
        return Err(UatError::UnalignedAddress(va));
    }
    let Some(space_start) = VaSpace::classify(va) else {
        return Err(UatError::InvalidVa(va));
    };
    let Some(last_byte) = va.checked_add(size - 1) else {
        return Err(UatError::InvalidVa(va));
    };
    let Some(space_end) = VaSpace::classify(last_byte) else {
        return Err(UatError::InvalidVa(last_byte));
    };
    if (space_start as u8) != (space_end as u8) {
        return Err(UatError::InvalidVa(last_byte));
    }
    Ok(space_start)
}

#[cfg(test)]
mod tests;
