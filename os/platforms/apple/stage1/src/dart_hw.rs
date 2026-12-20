//! Single-stream T8110 translation and storage owned by the boot CPU and USB controller, and
//! the guarded MMIO every peripheral access of stage-1 goes through.
use crate::{arch, reach, trace::*, usb_phy::{StartError, StartStage}, Racy};
use core::{arch::global_asm, cell::UnsafeCell, mem::size_of};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_apple_core::{
    apple_adt::{tunable64_u32_entries, AdtView},
    apple_boot_args::AppleBootArgs,
    apple_dart::{self as dart, DartTables, DMA_SLAB_BYTES},
};

pub type Result<T> = core::result::Result<T, &'static str>;

#[repr(C, align(16384))]
struct Slab([u8; DMA_SLAB_BYTES]);
static SLAB: Racy<Slab> = Racy(UnsafeCell::new(Slab([0; DMA_SLAB_BYTES])));
static TABLES: Racy<DartTables> = Racy(UnsafeCell::new(DartTables::EMPTY));

// AT checks translation permissions. A mapped but powered-down peripheral can
// still return a synchronous external abort. Recover only the two faulting
// instructions below. Other exceptions follow Boot #1's fatal reporting path.
// `_start` (entry.rs) installs this table before any Rust runs.
global_asm!(
    r#"
    .section .text.stage1_mmio,"ax"
    .balign 2048
    .global stage1_io_vectors
stage1_io_vectors:
    .irp slot,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    .balign 128
    .if (\slot == 0) || (\slot == 4)
    mov x10, #\slot
    b stage1_io_abort
    .else
    b mkp_stage1_vectors + 128 * \slot
    .endif
    .endr
stage1_io_abort:
    mrs x9, CurrentEL
    cmp x9, #8
    b.eq 1f
    mrs x11, elr_el1
    mrs x12, esr_el1
    b 2f
1:  mrs x11, elr_el2
    mrs x12, esr_el2
2:  ubfx x12, x12, #26, #6
    cmp x12, #0x25
    b.ne 5f
    adr x12, stage1_io_load
    cmp x11, x12
    b.eq 3f
    adr x12, stage1_io_store
    cmp x11, x12
    b.ne 5f
3:  adr x12, stage1_io_error
    cmp x9, #8
    b.eq 4f
    msr elr_el1, x12
    eret
4:  msr elr_el2, x12
    eret
5:  cbnz x10, 6f
    b mkp_stage1_vectors
6:  b mkp_stage1_vectors + 512
stage1_io_error:
    mov x0, #-1
    ret
    .global stage1_io_read
stage1_io_read:
stage1_io_load:
    ldr w0, [x0]
    ret
    .global stage1_io_write
stage1_io_write:
stage1_io_store:
    str w1, [x0]
    dsb sy
    mov x0, #0
    ret
"#
);
extern "C" {
    fn stage1_io_read(addr: usize) -> u64;
    fn stage1_io_write(addr: usize, value: u32) -> u64;
}

#[derive(Clone, Copy)]
pub struct Registers {
    base: usize,
    len: u32,
}
impl Registers {
    pub fn base(self) -> usize { self.base }
    pub fn len(self) -> u32 { self.len }

    /// `args` (iBoot's linear map) is optional: without it only a flat or identity mapping works.
    pub fn map(r: DtbMemRegion, len: u32, args: Option<&AppleBootArgs>) -> Result<Self> {
        if r.base == 0 || r.base & 3 != 0 || r.size < u64::from(len) || !matches!(arch::current_el(), 1 | 2) {
            return Err("invalid ADT register window");
        }
        let base = reach(r.base, len.into(), true, args, arch::mmu_on()).addr().ok_or("MMIO unmapped")?;
        Ok(Self { base, len })
    }
    /// Validates a span for guarded reads at its supplied VA (flat PA with the MMU off).
    pub fn map_va_ro(va: u64, len: u32) -> Result<Self> {
        if va == 0 || va & 3 != 0 || len == 0 || !matches!(arch::current_el(), 1 | 2) {
            return Err("invalid VA window");
        }
        let end = va.checked_add(u64::from(len) - 1).ok_or("VA overflow")?;
        if arch::mmu_on() {
            if arch::translate(va, false).is_none() || arch::translate(end, false).is_none() {
                return Err("VA unmapped");
            }
            let mut off = 4096 - (va & 4095);
            while off < u64::from(len) {
                if arch::translate(va + off, false).is_none() {
                    return Err("VA interior page unmapped");
                }
                off += 4096;
            }
        } else if end >= (1u64 << 48) {
            return Err("PA out of 48-bit range");
        }
        Ok(Self { base: va as usize, len })
    }

    fn addr(self, off: u32) -> Result<usize> {
        if off & 3 != 0 || off.checked_add(4).is_none_or(|end| end > self.len) {
            return Err("register outside ADT window");
        }
        Ok(self.base + off as usize)
    }
    pub fn read(self, off: u32) -> Result<u32> {
        u32::try_from(unsafe { stage1_io_read(self.addr(off)?) }).map_err(|_| "MMIO read aborted")
    }
    pub fn write(self, off: u32, val: u32) -> Result<()> {
        if unsafe { stage1_io_write(self.addr(off)?, val) } == 0 {
            Ok(())
        } else {
            Err("MMIO write aborted")
        }
    }
    pub fn update(self, off: u32, mask: u32, val: u32) -> Result<()> {
        self.write(off, (self.read(off)? & !mask) | val)
    }
    pub fn wait(self, off: u32, mask: u32, value: u32, error: &'static str) -> Result<u32> {
        self.wait_ticks(off, mask, value, crate::timer_freq() / 20, error)
    }
    pub fn wait_ticks(self, off: u32, mask: u32, value: u32, ticks: u64, error: &'static str) -> Result<u32> {
        let last = self.poll_ticks(off, mask, value, ticks)?;
        if last & mask == value { Ok(last) } else { Err(error) }
    }
    /// Returns the last sample on timeout. A bus abort remains an error.
    pub fn poll_ticks(self, off: u32, mask: u32, value: u32, ticks: u64) -> Result<u32> {
        let start = arch::cntpct();
        loop {
            let v = self.read(off)?;
            if v & mask == value || arch::cntpct().wrapping_sub(start) >= ticks {
                return Ok(v);
            }
        }
    }
}

/// A physically contiguous, 16 KiB aligned span in stage-1's own writable image. With the MMU
/// off every address is physical (flat), so `AT` is not used at all.
fn physical(va: usize, len: usize) -> Result<u64> {
    if !arch::mmu_on() {
        if va % 0x4000 != 0 {
            return Err("DMA storage misaligned");
        }
        (va as u64).checked_add(len as u64).ok_or("DMA storage out of range")?;
        return Ok(va as u64);
    }
    let va = va as u64;
    let pa = arch::translate(va, true).ok_or("DMA storage unmapped")?;
    if pa & 0x3fff != 0 {
        return Err("DMA storage misaligned");
    }
    for off in (0..len as u64).step_by(4096) {
        if arch::translate(va + off, true) != pa.checked_add(off) {
            return Err("DMA storage not contiguous");
        }
    }
    Ok(pa)
}

/// Writes cached stores out for the DART's table walker and the controller (MMU on), or just
/// completes them (MMU off: Device accesses, nothing cached).
fn publish(va: usize, len: usize) {
    if arch::mmu_on() {
        arch::clean_dcache(va, len);
    } else {
        arch::dsb();
    }
}

/// The SIDs of `mask`, lowest first.
fn sids(mask: u32) -> impl Iterator<Item = u8> {
    (0..32u8).filter(move |&s| (mask >> s) & 1 != 0)
}

/// Physical width, virtual width, and number of streams implemented by this instance.
fn validate_instance(r: Registers, sid_mask: u32, dma_end: u64) -> Result<(u8, u8, u32)> {
    let (p1, p3, p4) = (r.read(dart::PARAMS1)?, r.read(dart::PARAMS3)?, r.read(dart::PARAMS4)?);
    let prot = r.read(dart::PROTECT)?;
    let (pa_bits, va_bits) = dart::address_widths(p3);
    let max_sid = 31 - sid_mask.leading_zeros();
    if !(36..=48).contains(&pa_bits)
        || dma_end > (1u64 << pa_bits)
        || !(32..=47).contains(&va_bits)
        || (p1 >> 24) & 15 != 14
        || max_sid >= p4 & 0x1ff
        || prot & 1 != 0
    {
        return Err("unsupported or locked DART");
    }
    Ok((pa_bits, va_bits, p4 & 0x1ff))
}

const BOUNDS: u32 = 0x300;
const PA_MIN: u32 = 0x308;
const PA_MAX: u32 = 0x310;

/// All streams are disabled. Keep the bounds control until the programmed live
/// limits cover every table and slab page. A guarded access failure stops this pass.
fn apply_dart_tunables(r: Registers, bytes: &[u8], dma_start: u64, dma_end: u64) -> u8 {
    let mut applied = 0u8;
    let unlocked = || r.read(dart::PROTECT).is_ok_and(|p| p & 1 == 0);
    for bounds_pass in [false, true] {
        if bounds_pass {
            let (Ok(lo), Ok(hi)) = (r.read(PA_MIN), r.read(PA_MAX)) else { break };
            let lo_pa = u64::from((lo & 0x3fff_fffc) >> 2) << 14;
            let hi_pa = (u64::from((hi & 0x3fff_fffc) >> 2) + 1) << 14;
            if lo_pa > dma_start || dma_end > hi_pa { break; }
        }
        for (off, mask, val) in tunable64_u32_entries(bytes) {
            if !(0x20c..0x400).contains(&off) || (off == BOUNDS) != bounds_pass { continue; }
            let Ok(cur) = r.read(off) else { return applied };
            let next = (cur & !mask) | (val & mask);
            if next != cur && r.write(off, next).is_err() { return applied; }
            applied = applied.saturating_add(1);
        }
        if !unlocked() { return 0; }
    }
    applied
}

/// The streams of one T8110 DART that DWC3's DMA can arrive on (its SID and every hardware SID
/// the ADT `remap` sends to it), programmed identically in each translation instance it has
/// (`DARTLLT` and, on T8132, `DARTBLK`).
pub struct Dart {
    primary: Registers,
    secondary: Option<Registers>,
    sid_mask: u32,
    iova_base: u64,
    tunables_applied: u8,
    tcr_readback: (u8, u8),
}
impl Dart {
    /// Called only with DWC3 stopped and in reset/halt, before its event ring is installed.
    /// A second instance that is unmapped or fails its own validation is logged and left alone.
    pub fn enable(
        primary: DtbMemRegion,
        secondary: Option<DtbMemRegion>,
        sid_mask: u32,
        vm_base: u64,
        adt: Option<&AdtView>,
        args: Option<&AppleBootArgs>,
        history: &mut History,
    ) -> core::result::Result<Self, StartError> {
        if sid_mask == 0 {
            return Err(StartStage::Dart.error("empty DART SID mask"));
        }
        let max_sid = (31 - sid_mask.leading_zeros()) as u8;
        let len = dart::ttbr(max_sid) + 4;
        let regs = Registers::map(primary, len, args).map_err(|e| StartStage::MmuUnmapped.error(e))?;
        let tunables = [0, 1].map(|i| adt.and_then(|a| a.dart_tunables(primary.base, i)));
        Self::configure(regs, secondary, sid_mask, vm_base, tunables, args, history)
            .map_err(|e| StartStage::Dart.error(e))
    }

    fn configure(regs: Registers, secondary: Option<DtbMemRegion>, sid_mask: u32, vm_base: u64,
        tunables: [Option<&[u8]>; 2], args: Option<&AppleBootArgs>, history: &mut History) -> Result<Self> {
        let tables = TABLES.0.get();
        let table_pa = physical(tables as usize, size_of::<DartTables>())?;
        let slab_pa = physical(Self::slab() as usize, DMA_SLAB_BYTES)?;
        let table_end = table_pa.checked_add(size_of::<DartTables>() as u64).ok_or("DART table PA overflow")?;
        let slab_end = slab_pa.checked_add(DMA_SLAB_BYTES as u64).ok_or("DMA slab PA overflow")?;
        let dma_end = table_end.max(slab_end);
        let dma_start = table_pa.min(slab_pa);
        trace_word(W_DART_PARAMS3, regs.read(dart::PARAMS3).unwrap_or(u32::MAX));
        let (pa_bits, va_bits, num_sids) = validate_instance(regs, sid_mask, dma_end)?;
        let secondary = secondary.and_then(|r| {
            let s = Registers::map(r, regs.len, args).ok()?;
            match validate_instance(s, sid_mask, dma_end) {
                Ok((_, va, num_sids)) => Some((s, va, num_sids)),
                Err(e) => {
                    note!("DART {:#x}: {e}: skipped", r.base);
                    None
                }
            }
        });
        let effective_va = secondary.map_or(va_bits, |(_, va, _)| va_bits.min(va));
        let valid_vm_base = vm_base >= 0x4000 && vm_base % 0x4000 == 0
            && vm_base.checked_add(DMA_SLAB_BYTES as u64).is_some_and(|end|
                end <= (1u64 << effective_va) && vm_base >> 25 == (end - 1) >> 25);
        let iova_base = if valid_vm_base { vm_base } else { u64::from(dart::DMA_IOVA_BASE) };
        unsafe { (*tables).map_dma_slab_at(table_pa, slab_pa, iova_base, effective_va) }
            .map_err(|_| "invalid DART table addresses")?;
        trace_word(W_IOVA_BASE_HI, (iova_base >> 32) as u32);
        publish(tables as usize, size_of::<DartTables>());
        publish(Self::slab() as usize, DMA_SLAB_BYTES);
        let config_for = |va| -> Result<(u32, u32)> {
            let root = dart::ttbr_for_va_bits(table_pa, va).map_err(|_| "invalid DART root table")?;
            let mode = dart::tcr_for_va_bits(va).map_err(|_| "unsupported DART VA width")?;
            Ok((root, mode))
        };
        let (primary_root, primary_mode) = config_for(va_bits)?;
        let secondary = match secondary {
            Some((s, va, num_sids)) => {
                let (root, mode) = config_for(va)?;
                Some((s, root, mode, num_sids))
            }
            None => None,
        };
        let mut this = Self { primary: regs, secondary: secondary.map(|(s, ..)| s), sid_mask,
            iova_base, tunables_applied: 0, tcr_readback: (0, 0) };
        let mut llt_bounds = [0; 4];
        let mut llt_emask = [0; 2];
        let mut install = |instance: usize, r: Registers, root: u32, mode: u32, num_sids: u32| -> Result<()> {
            for s in sids(sid_mask) { disable_sid(r, s)?; }
            let sample = |off| r.read(off).unwrap_or(u32::MAX);
            let emask_pre = sample(dart::ERROR_MASK);
            let bounds_pre = sample(BOUNDS);
            if instance == 0 { history.record_first_dart_pre(bounds_pre, emask_pre); }
            if let Ok(e) = r.read(dart::ERROR) {
                if e != 0 {
                    if e & (1 << 31) != 0 { Self::record_fault(r, e, history); }
                    let _ = r.write(dart::ERROR, e);
                }
            }
            let _ = r.write(dart::ERROR_MASK, 0);
            let emask_post = sample(dart::ERROR_MASK);
            let banks = num_sids.min(256).div_ceil(32);
            if (0..banks).all(|b| r.read(dart::ENABLE_STREAMS + 4 * b) == Ok(0)) {
                if let Some(bytes) = tunables[instance] {
                    let applied = apply_dart_tunables(r, bytes, dma_start, dma_end);
                    this.tunables_applied = this.tunables_applied.saturating_add(applied);
                }
            }
            if instance == 0 {
                let [post, lo, hi] = [BOUNDS, PA_MIN, PA_MAX].map(sample);
                llt_bounds = [bounds_pre, post, lo, hi];
                llt_emask = [emask_pre, emask_post];
                trace_word(W_DART_BOUNDS_POST, post);
                trace_word(W_DART_LO, lo);
                trace_word(W_DART_HI, hi);
            }
            for s in sids(sid_mask) {
                r.write(dart::ttbr(s), root)?;
                r.write(dart::tcr(s), mode)?;
                let (tcr, ttbr) = (r.read(dart::tcr(s))?, r.read(dart::ttbr(s))?);
                if tcr & dart::TCR_MASK != mode || ttbr & dart::TTBR_READBACK_MASK != root {
                    return Err("DART rejected root or translate mode");
                }
                if instance == 0 { this.tcr_readback.0 = tcr as u8; } else { this.tcr_readback.1 = tcr as u8; }
                flush_sid(r, s)?;
            }
            r.write(dart::ENABLE_STREAMS, sid_mask)?;
            let enabled = r.read(dart::ENABLE_STREAMS)?;
            if instance == 0 { trace_word(W_DART_ENABLE, enabled); }
            if enabled & sid_mask != sid_mask {
                return Err("DART rejected stream enable");
            }
            for s in sids(sid_mask) { flush_sid(r, s)?; }
            Ok(())
        };
        let installed = install(0, regs, primary_root, primary_mode, num_sids)
            .and_then(|_| secondary.map_or(Ok(()), |(s, root, mode, n)| install(1, s, root, mode, n)));
        if let Err(e) = installed {
            this.disable_and_flush().map_err(|_| crate::dwc3_hw::DMA_STOP_FAILED)?;
            return Err(e);
        }
        let [b_pre, b_post, lo, hi] = llt_bounds;
        let [em_pre, em_post] = llt_emask;
        let (llt_tcr, blk_tcr) = this.tcr_readback;
        note!("DART pa={pa_bits} va={va_bits} tcr={llt_tcr:#x}/{blk_tcr:#x} em={em_pre:#x}->{em_post:#x} b={b_pre:#x}->{b_post:#x} lo={lo:#x} hi={hi:#x} tun={}", this.tunables_applied);
        note!("DART sids={sid_mask:#x} iova={iova_base:#x} ttbr={primary_root:#x}");
        Ok(this)
    }
    pub fn iova_base(&self) -> u64 { self.iova_base }
    pub fn tunables_applied(&self) -> u8 { self.tunables_applied }
    pub fn tcr_readback(&self) -> (u8, u8) { self.tcr_readback }
    pub fn raw_errors(&self) -> (u32, u32) {
        let sample = |r: Registers| r.read(dart::ERROR).unwrap_or(u32::MAX);
        (sample(self.primary), self.secondary.map_or(0, sample))
    }
    fn each(&self, mut f: impl FnMut(Registers) -> Result<()>) -> Result<()> {
        f(self.primary)?;
        self.secondary.map_or(Ok(()), f)
    }
    fn record_fault(r: Registers, error: u32, history: &mut History) -> (bool, u32, u32) {
        let [lo, hi] = [dart::ERROR_ADDR_LO, dart::ERROR_ADDR_HI].map(|off| r.read(off).unwrap_or(u32::MAX));
        (history.record_first_dart_fault(error, lo, hi), lo, hi)
    }
    /// Logs any latched fault. A fault on one of this DART's SIDs is fatal for USB; another
    /// stream's fault is logged and cleared.
    pub fn check_fault(&self, history: &mut History) -> Result<()> {
        self.each(|r| {
            let v = r.read(dart::ERROR)?;
            if v == 0 { return Ok(()); }
            let (updated, lo, hi) = Self::record_fault(r, v, history);
            let fsid = (v >> 20) & 0xff;
            let flagged = v & (1 << 31) != 0;
            if updated || flagged { note!("DART fault ERR={v:#x} SID={fsid} IOVA={hi:#x}_{lo:08x}"); }
            if !flagged { return Ok(()); }
            if fsid < 32 && (self.sid_mask >> fsid) & 1 != 0 {
                return Err("USB DART translation fault");
            }
            r.write(dart::ERROR, v)
        })
    }
    pub fn slab() -> *mut u8 {
        SLAB.0.get().cast()
    }
    /// Every SID in both instances is tried; the first error is returned.
    pub fn disable_and_flush(&self) -> Result<()> {
        let mut first = Ok(());
        for r in core::iter::once(self.primary).chain(self.secondary) {
            for s in sids(self.sid_mask) {
                let done = disable_sid(r, s);
                if first.is_ok() {
                    first = done;
                }
            }
        }
        first
    }
}

fn flush_sid(r: Registers, sid: u8) -> Result<()> {
    let wait = || r.wait(dart::TLB_CMD, dart::TLB_BUSY, 0, "DART TLB timeout");
    wait()?;
    r.write(dart::TLB_CMD, dart::flush_sid(sid))?;
    wait().map(|_| ())
}
fn disable_sid(r: Registers, sid: u8) -> Result<()> {
    let (bank, mask) = dart::stream_bit(sid);
    r.write(dart::DISABLE_STREAMS + bank, mask)?;
    r.write(dart::tcr(sid), 0)?;
    r.write(dart::ttbr(sid), 0)?;
    if r.read(dart::tcr(sid))? & dart::TCR_MASK != 0 || r.read(dart::ttbr(sid))? & dart::TTBR_READBACK_MASK != 0 {
        return Err("DART stream still active");
    }
    flush_sid(r, sid)
}
