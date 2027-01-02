//! Hardware contracts shared by the Apple boot path and host tests.
#![forbid(unsafe_code)]

use makepad_os_apple_core::apple_adt::{AdtNode, AdtView};
use makepad_os_apple_core::apple_boot_args::{AppleBootArgs, BOOT_ARGS_MIN_LEN};
use makepad_os_apple_core::apple_dart::{self as dart, DMA_IOVA_BASE};
use makepad_os_apple_core::apple_dwc3::depcmd_regs;
use makepad_os_apple_core::apple_silicon::{soc_for_chip, AicGen, AicLayout, AicNode, AppleSupport, PAGE_SIZE_16K};
use makepad_os_core::abi::ota::APPLE_STAGE2_VHE;
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::safe_hw::{poll_bounded, PollError};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

pub const EP_COUNT: usize = 6;
pub const EVENT_OFF: usize = 0;
pub const TRB_OFF: usize = 4096;
pub const TRB_STRIDE: usize = 512;
pub const BUF_OFF: [usize; EP_COUNT] = [8192, 12288, 16384, 32768, 0, 0];
pub const CAPACITY: [usize; EP_COUNT] = [4096, 4096, 16384, 32768, 0, 0];
pub const PING_CAP_HOTLOAD_OK: u32 = 1 << 3;
pub const PING_CAP_REPORTED: u32 = 1 << 4;
pub const PING_CAP_AP_WDT_OK: u32 = 1 << 5;

#[derive(Clone, Copy)]
pub struct HostMode {
    pub el: u8,
    pub mmu: bool,
    pub vhe: bool,
}

impl HostMode {
    /// Only EL2 may inspect HCR. SCTLR_EL1 selects the host SCTLR under VHE.
    pub fn sample(current_el: u64, sctlr: u64, read_hcr: impl FnOnce() -> u64) -> Self {
        const E2H_TGE: u64 = (1 << 34) | (1 << 27);
        let el = ((current_el >> 2) & 3) as u8;
        let vhe = el == 2 && read_hcr() & E2H_TGE == E2H_TGE;
        Self { el, mmu: sctlr & 1 != 0, vhe }
    }

    /// Both kexec and the secondary launch require the running kernel's
    /// translation regime, including VHE for the EL2 register aliases.
    pub fn kernel_el(self) -> Option<u64> {
        (self.mmu && (self.el == 1 || self.vhe)).then_some(u64::from(self.el))
    }

    pub fn ping(self, chip: u16, kexec: bool, watchdog: bool) -> u32 {
        let mut detail = u32::from(chip) << 16 | PING_CAP_REPORTED | u32::from(self.el);
        if watchdog { detail |= PING_CAP_AP_WDT_OK; }
        if self.mmu {
            detail |= 1 << 2;
            if self.vhe { detail |= APPLE_STAGE2_VHE; }
        }
        if kexec && self.kernel_el().is_some() { detail |= PING_CAP_HOTLOAD_OK; }
        detail
    }
}

/// One-shot masks require disjoint, complete lists of owned device lines.
pub fn valid_media_irqs(layout: AicLayout, scaler: &[u32], ave: &[u32]) -> bool {
    if scaler.is_empty() || ave.is_empty() { return false; }
    let lines = scaler.iter().chain(ave);
    lines.clone().enumerate().all(|(i, &id)| {
        id != 0 && layout.mask_word(id, true).is_some()
            && !lines.clone().take(i).any(|&earlier| earlier == id)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsbDartPlan {
    pub dwc3_base: u64,
    pub dwc3_len: u32,
    pub dart_llt_base: u64,
    pub dart_blk_base: Option<u64>,
    pub sid_mask: u32,
    pub iova_base: u64,
}

pub fn resolve_usb_dart_plan(dtb: &DtbView, chip: u16) -> Result<UsbDartPlan, &'static str> {
    let n = dtb.find_node(|n| n.is_enabled() && n.is_compatible("makepad,apple-usb-drd")).ok_or("no USB device port")?;
    let defaults = soc_for_chip(chip).and_then(|s| s.usb_dart_defaults);
    let sid = n.prop("apple,dart-sid").and_then(|p| p.as_u32()).ok_or("no USB DART SID")?;
    let sid_mask = match n.prop("apple,dart-sid-mask") {
        Some(p) => p.as_u32().ok_or("invalid USB DART SID mask")?,
        None => 1u32.checked_shl(sid).ok_or("USB DART SID out of range")? | defaults.map_or(0, |d| d.extra_sids),
    };
    if sid_mask == 0 { return Err("empty USB DART SID mask"); }
    let dart_len = dart::ttbr((31 - sid_mask.leading_zeros()) as u8) + 4;
    let window = |name, len| {
        let (base, size) = n.reg_by_name(name)?;
        (base != 0 && base & 3 == 0 && size >= u64::from(len) && base.checked_add(size).is_some()).then_some(base)
    };
    let dwc3_len = depcmd_regs((EP_COUNT - 1) as u8)[3] + 4;
    let dwc3_base = window("dwc3", dwc3_len).ok_or("missing or short DWC3 window")?;
    let dart_llt_base = window("dart", dart_len).ok_or("missing or short DART window")?;
    let dart_blk_base = if n.prop("reg-names").is_some_and(|p| p.strings().any(|s| s == "dart-blk")) {
        Some(window("dart-blk", dart_len).ok_or("invalid DARTBLK window")?)
    } else if let Some(d) = defaults {
        Some(dart_llt_base.checked_add(d.blk_offset).ok_or("DARTBLK overflow")?)
    } else { None };
    let iova_base = match n.prop("apple,dart-vm-base") {
        Some(p) => p.as_u64().ok_or("invalid USB DART VM base")?,
        None => defaults.map_or(u64::from(DMA_IOVA_BASE), |d| d.vm_base),
    };
    Ok(UsbDartPlan { dwc3_base, dwc3_len, dart_llt_base, dart_blk_base, sid_mask, iova_base })
}

pub fn effective_aic_event(node: AicNode) -> Option<DtbMemRegion> {
    let core = node.registers;
    let offset = match (node.gen, node.event) {
        (AicGen::V1, _) => 0x2004,
        (_, Some(r)) => return (r.base & 3 == 0 && r.size >= 4 && r.base.checked_add(r.size).is_some()).then_some(r),
        (AicGen::V3, None) => 0x40000,
        (AicGen::V2, None) => return None,
    };
    core.base.checked_add(core.size)?;
    (offset + 4 <= core.size).then(|| DtbMemRegion { base: core.base + offset, size: 4 })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BringupPolicy {
    pub smc: bool,
    pub smp: bool,
    pub pcie: bool,
    pub usb_host: bool,
    pub ans_nvme: bool,
}
impl BringupPolicy {
    /// Stages proven on this exact chip. SMC telemetry needs no write support.
    pub fn for_chip(chip: u16) -> Self {
        let s = AppleSupport::for_chip(chip);
        Self {
            smc: s.smc.allows_probe(),
            smp: s.smp.allows_writes(),
            pcie: s.pcie.allows_writes(),
            usb_host: s.usb_host.allows_writes(),
            ans_nvme: s.ans_nvme.allows_writes(),
        }
    }
}

/// Two bits per 16 KiB page, indexed from full DRAM, including firmware carveouts.
/// See docs/hw-specs/apple-m4-el2-gxf-sptm.md §2.2.
#[derive(Clone, Copy, Debug)]
pub struct Sapt {
    pub pa: u64,
    pub entries: u64,
    pub mapped: u64,
}

impl Sapt {
    const PAGE: u64 = PAGE_SIZE_16K as u64;

    pub fn find(adt: &AdtView, reserved: &[DtbMemRegion]) -> Result<Self, &'static str> {
        let node = adt.find_path("/arm-io/sapt").ok_or("missing SAPT")?;
        let dram = adt.dram_region().ok_or("missing DRAM bounds")?;
        let pa = adt_number(&node, "table-address")?;
        let entries = adt_number(&node, "n-entries")?;
        Self::checked(pa, entries, dram, reserved).ok_or("invalid SAPT bounds")
    }

    fn checked(pa: u64, entries: u64, dram: DtbMemRegion, reserved: &[DtbMemRegion]) -> Option<Self> {
        if pa == 0 || pa % Self::PAGE != 0 || dram.base % Self::PAGE != 0
            || entries == 0 || entries.checked_mul(Self::PAGE)? != dram.size { return None; }
        let mapped = entries.div_ceil(4).checked_next_multiple_of(Self::PAGE)?;
        let end = pa.checked_add(mapped)?;
        if pa < dram.base || end > dram.base.checked_add(dram.size)? { return None; }
        let covered = reserved.iter().any(|r| r.base <= pa && r.base.checked_add(r.size).is_some_and(|hi| end <= hi));
        covered.then_some(Self { pa, entries, mapped })
    }

    pub fn bytes(self) -> usize { self.entries.div_ceil(4) as usize }

    /// The last byte includes any padding bits. No writes into page-alignment slack.
    pub fn clear(self, mut store: impl FnMut(usize, u8), sync: impl FnOnce()) {
        for offset in 0..self.bytes() { store(offset, 0); }
        sync();
    }
}

/// A single physical (base, size) pair in the firmware memory map.
pub fn adt_region(node: &AdtNode, key: &str) -> Option<DtbMemRegion> {
    let v = node.prop(key)?;
    let base = u64::from_le_bytes(v.get(..8)?.try_into().ok()?);
    let size = u64::from_le_bytes(v[8..].try_into().ok()?);
    base.checked_add(size)?;
    (size != 0 && base < 1 << 63).then_some(DtbMemRegion { base, size })
}

/// Installed loaders may reserve only the ADT BootArgs entry. Check that the
/// header itself is reserved DRAM before reading it, then use its live bounds.
pub fn boot_data_region(
    adt: &AdtView, reserved: &[DtbMemRegion],
    read: impl FnOnce(u64, &mut [u8; BOOT_ARGS_MIN_LEN]) -> Result<(), &'static str>,
) -> Result<DtbMemRegion, &'static str> {
    let map = adt.find_path("/chosen/memory-map").ok_or("missing firmware memory map")?;
    let header = adt_region(&map, "BootArgs").ok_or("missing BootArgs")?;
    let dram = adt.dram_region().ok_or("missing DRAM")?;
    let contains = |r: &DtbMemRegion| r.base <= header.base &&
        r.base.checked_add(r.size).is_some_and(|end| header.base + header.size <= end);
    if header.size < BOOT_ARGS_MIN_LEN as u64 || header.base & 7 != 0
        || !contains(&dram) || !reserved.iter().any(contains) {
        return Err("invalid BootArgs reservation");
    }
    let mut bytes = [0; BOOT_ARGS_MIN_LEN];
    read(header.base, &mut bytes)?;
    let args = AppleBootArgs::parse(&bytes).map_err(|_| "invalid BootArgs")?;
    let tree = adt_region(&map, "DeviceTree").ok_or("missing DeviceTree")?;
    if args.device_tree_pa() != Some(tree.base) || u64::from(args.device_tree_len) > tree.size {
        return Err("BootArgs and ADT disagree");
    }
    args.boot_data_region(header.base)
        .filter(|r| r.size >= header.size && r.base + r.size <= dram.base + dram.size)
        .ok_or("invalid boot data bounds")
}

/// CTRR and RORGN each name the first and last protected 4 KiB page.
/// Reserve every intersected kernel page, even outside the firmware allocation.
pub fn hw_ro_regions(
    ctrr_lo: u64, ctrr_hi: u64, rorgn_lo: u64, rorgn_hi: u64, dram: DtbMemRegion,
) -> [Option<DtbMemRegion>; 2] {
    const GRANULE: u64 = 0x1000;
    const PAGE: u64 = PAGE_SIZE_16K as u64;
    [(ctrr_lo, ctrr_hi), (rorgn_lo, rorgn_hi)].map(|(lo, hi)| {
        // A missing register reads as zero or all ones. Reject each pair independently.
        if lo == 0 || hi < lo || (lo | hi) & (GRANULE - 1) != 0 { return None; }
        let base = lo & !(PAGE - 1);
        let end = hi.checked_add(GRANULE)?.checked_next_multiple_of(PAGE)?;
        if base < dram.base || end > dram.base.checked_add(dram.size)? { return None; }
        Some(DtbMemRegion { base, size: end - base })
    })
}

pub fn adt_number(node: &AdtNode, key: &str) -> Result<u64, &'static str> {
    let v = node.prop(key).ok_or("missing ADT number")?;
    if let Ok(bytes) = v.try_into() { return Ok(u64::from_le_bytes(bytes)); }
    v.try_into().map(u32::from_le_bytes).map(u64::from).map_err(|_| "invalid ADT number")
}

/// Called once per second. Sample twice as often while a telemetry reader is active.
pub(super) fn smc_sample_due(sec: u64, asked_ns: u64, now_ns: u64) -> bool {
    sec % 4 == 0 || sec % 2 == 0 && asked_ns != 0 && now_ns.saturating_sub(asked_ns) < 5_000_000_000
}

/// One service thread requests samples, one worker exclusively owns the session
/// from a successful start until it publishes STOPPED. Stop supersedes queued work.
pub(super) struct SmcSamples(AtomicU32);

impl SmcSamples {
    const STOPPED: u32 = 0;
    const IDLE: u32 = 1;
    const REQUESTED: u32 = 2;
    const STOPPING: u32 = 3;

    pub(super) const fn new() -> Self { Self(AtomicU32::new(Self::STOPPED)) }

    pub(super) fn start(&self, spawn: impl FnOnce() -> bool) -> bool {
        self.0.store(Self::IDLE, Ordering::Release);
        if spawn() { return true; }
        self.0.store(Self::STOPPED, Ordering::Release);
        false
    }

    pub(super) fn request(&self, wake: impl FnOnce(*const u32)) {
        if self.0.compare_exchange(Self::IDLE, Self::REQUESTED, Ordering::Release, Ordering::Relaxed).is_ok() {
            wake(self.0.as_ptr());
        }
    }

    pub(super) fn next(&self, mut park: impl FnMut(*const u32, u32)) -> bool {
        loop {
            // Consume before sampling. A later request or stop survives the entire refresh.
            match self.0.compare_exchange(Self::REQUESTED, Self::IDLE, Ordering::Acquire, Ordering::Acquire) {
                Ok(_) => return true,
                Err(Self::IDLE) => park(self.0.as_ptr(), Self::IDLE),
                Err(_) => return false,
            }
        }
    }

    pub(super) fn finish(&self, wake: impl FnOnce(*const u32)) {
        if self.0.swap(Self::STOPPED, Ordering::Release) == Self::STOPPING {
            wake(self.0.as_ptr());
        }
    }

    pub(super) fn close_and_drain(
        &self,
        now: impl Fn() -> u64,
        wake: impl FnOnce(*const u32),
        mut park: impl FnMut(*const u32, u32, i64),
    ) -> bool {
        // Allow one refresh plus RTKit's one-second error shutdown within the five-second watchdog.
        let deadline = now().saturating_add(2_000_000_000);
        if self.0.try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
            matches!(s, Self::IDLE | Self::REQUESTED).then_some(Self::STOPPING)
        }).is_ok() {
            wake(self.0.as_ptr());
        }
        while self.0.load(Ordering::Acquire) != Self::STOPPED {
            let left = deadline.saturating_sub(now());
            if left == 0 { return self.0.load(Ordering::Acquire) == Self::STOPPED; }
            park(self.0.as_ptr(), Self::STOPPING, left as i64);
        }
        true
    }
}

/// Exclusive access to a resident media device, including open and health checks.
/// The two low bits of the aligned Box pointer keep admission and ownership in
/// one atomic, so a close cannot race between validating the pointer and claiming it.
pub(super) struct ResidentMedia(AtomicUsize);
pub(super) struct MediaCall<'a> { device: &'a ResidentMedia }

impl ResidentMedia {
    const BUSY: usize = 1;
    const CLOSED: usize = 2;

    pub(super) const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    fn claim(&self, ptr: usize) -> Option<MediaCall<'_>> {
        self.0.compare_exchange(ptr, ptr | Self::BUSY, Ordering::Acquire, Ordering::Relaxed).ok()?;
        Some(MediaCall { device: self })
    }

    pub(super) fn begin_open(&self) -> Option<MediaCall<'_>> {
        self.claim(0)
    }

    pub(super) fn enter(&self, ctx: u64) -> Option<MediaCall<'_>> {
        if ctx == 0 || ctx as usize & (Self::BUSY | Self::CLOSED) != 0 {
            return None;
        }
        self.claim(ctx as usize)
    }

    pub(super) fn close_and_drain(&self, now: impl Fn() -> u64) -> Result<(), PollError> {
        if self.0.fetch_or(Self::CLOSED, Ordering::AcqRel) & Self::BUSY == 0 {
            return Ok(());
        }
        // Both stages of an overlapping frame may still be active. A timeout
        // leaves admission closed and the original allocation pinned.
        poll_bounded(now, 2_000_000_000, 200_000_000,
            || Ok((self.0.load(Ordering::Acquire) & Self::BUSY == 0).then_some(())),
            core::hint::spin_loop,
        )
    }

    pub(super) fn take_closed(&self) -> Option<usize> {
        self.0.try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
            (state & (Self::CLOSED | Self::BUSY) == Self::CLOSED).then_some(Self::CLOSED)
        }).ok().map(|state| state & !Self::CLOSED)
    }
}

impl MediaCall<'_> {
    pub(super) fn publish(self, ptr: usize) {
        assert_eq!(ptr & (ResidentMedia::BUSY | ResidentMedia::CLOSED), 0);
        self.device.0.fetch_or(ptr, Ordering::Release);
    }
}

impl Drop for MediaCall<'_> {
    fn drop(&mut self) {
        self.device.0.fetch_and(!ResidentMedia::BUSY, Ordering::Release);
    }
}

pub const WDT_RESET_CHANNELS: [u32; 3] = [0x10, 0, 0x20];
pub const WDT_CLOCK_HZ: u32 = 24_000_000;
pub const WDT_RECOVERY_SECS: u32 = 30;
pub const WDT_RECOVERY_CHANNEL: u32 = WDT_RESET_CHANNELS[0];
pub const WDT_RECOVERY_MAX_SECS: u32 = 170;

/// One six-write group per reset attempt, with a settling delay between groups.
pub fn wdt_reset_writes(bite_ticks: u32) -> impl Iterator<Item = [(u32, u32); 6]> {
    let [wd1, wd0, wd2] = WDT_RESET_CHANNELS;
    [Some((wd1, bite_ticks)), (bite_ticks != 0).then_some((wd1, 0)), Some((wd0, bite_ticks)), Some((wd2, bite_ticks))]
        .into_iter().flatten().map(|(base, bite)| {
            [(base + 12, 0), (base, 0), (base + 4, bite), (base + 8, bite), (base + 12, 4), (base, 0)]
        })
}

/// Since when the GPU owes the display a frame, or is lost (monotonic ns, `u64::MAX`: neither).
pub struct GpuDeadline {
    frame: AtomicU64,
    lost: AtomicU64,
}

impl GpuDeadline {
    pub const fn new() -> Self {
        Self { frame: AtomicU64::new(u64::MAX), lost: AtomicU64::new(u64::MAX) }
    }

    /// `slot` is what the swapchain answered to an acquire, returned as the bridge's answer. The
    /// bridge holds one buffer until it presents or releases it. A refused acquire owes nothing:
    /// an unplugged monitor may never free a buffer.
    pub fn acquired(&self, slot: Option<usize>, now: u64) -> i32 {
        let Some(slot) = slot else { return -1 };
        let _ = self.frame.compare_exchange(u64::MAX, now, Ordering::Release, Ordering::Relaxed);
        slot as i32
    }

    /// The buffer was presented or released.
    pub fn returned(&self) { self.frame.store(u64::MAX, Ordering::Release); }

    /// The GPU is lost and cannot start again. No later frame stops this deadline.
    pub fn lose(&self, now: u64) {
        let _ = self.lost.compare_exchange(u64::MAX, now, Ordering::Release, Ordering::Relaxed);
    }

    pub fn since(&self) -> u64 {
        self.frame.load(Ordering::Acquire).min(self.lost.load(Ordering::Acquire))
    }
}

/// Do not extend an outstanding stall by rearming for a fresh interval every tick.
/// A compositor without an acquired buffer has no pending GPU deadline.
pub fn recovery_seconds(now: u64, ui: u64, store: u64, gpu_started: u64) -> Option<u32> {
    let age = now.saturating_sub(ui.min(store).min(gpu_started)) / 1_000_000_000;
    (age < u64::from(WDT_RECOVERY_SECS)).then(|| WDT_RECOVERY_SECS - age as u32)
}

/// Six-write sequence arming WD1 (`0x10..0x1c`, 24 MHz) for a bounded recovery reset.
pub fn wdt_recovery_writes(secs: u32) -> [(u32, u32); 6] {
    let bite = secs.clamp(1, WDT_RECOVERY_MAX_SECS).saturating_mul(WDT_CLOCK_HZ);
    let base = WDT_RECOVERY_CHANNEL;
    [(base + 12, 0), (base, 0), (base + 4, bite), (base + 8, bite), (base + 12, 4), (base, 0)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_apple_core::apple_adt::synthesize_apple_fdt;
    use makepad_os_apple_core::apple_dart::{DartTables, DMA_SLAB_BYTES, T8132_USB_VM_BASE};
    use makepad_os_apple_core::apple_silicon::APPLE_SOC_TABLE;

    #[test]
    fn stage2_pings_preserve_el1_and_require_both_vhe_bits_at_el2() {
        let el1 = HostMode::sample(1 << 2, 1, || panic!("EL1 cannot read HCR_EL2"));
        assert_eq!(el1.kernel_el(), Some(1));
        assert_eq!(el1.ping(0x8132, true, true), 0x8132_003d);
        let e2h = 1u64 << 34;
        let tge = 1u64 << 27;
        for hcr in [0, e2h, tge] {
            let mode = HostMode::sample(2 << 2, 1, || hcr);
            assert!(!mode.vhe);
            assert_eq!(mode.kernel_el(), None);
            assert_eq!(mode.ping(0x8132, true, true), 0x8132_0036);
        }
        let vhe = HostMode::sample(2 << 2, 1, || e2h | tge | (1 << 31));
        assert_eq!(vhe.kernel_el(), Some(2));
        assert_eq!(vhe.ping(0x8132, true, true), 0x8132_013e);
        assert_eq!(vhe.ping(0x8132, false, false), 0x8132_0116);
        let off = HostMode::sample(2 << 2, 0, || e2h | tge);
        assert_eq!(off.kernel_el(), None);
        assert_eq!(off.ping(0x8132, true, true), 0x8132_0032);
    }

    #[test]
    fn only_a_held_buffer_or_a_lost_gpu_starts_the_gpu_deadline() {
        const S: u64 = 1_000_000_000;
        let gpu = GpuDeadline::new();
        // The UI and the store are healthy throughout.
        let left = |now| recovery_seconds(now, now, now, gpu.since());
        for n in 1..=100 {
            assert_eq!(gpu.acquired(None, n * S), -1);
            assert_eq!(left(n * S), Some(WDT_RECOVERY_SECS), "no buffer is free, nothing is drawn");
        }

        assert_eq!(gpu.acquired(Some(2), 100 * S), 2);
        assert_eq!(gpu.acquired(None, 110 * S), -1);
        assert_eq!(gpu.acquired(Some(3), 110 * S), 3);
        assert_eq!(left(120 * S), Some(WDT_RECOVERY_SECS - 20), "asking again does not renew it");
        assert_eq!(left(130 * S), None);
        gpu.returned();
        assert_eq!(left(130 * S), Some(WDT_RECOVERY_SECS));

        // Lost with every buffer taken: neither a refused acquire nor a returned buffer stops it.
        gpu.lose(200 * S);
        assert_eq!(gpu.acquired(None, 205 * S), -1);
        gpu.returned();
        gpu.lose(210 * S);
        assert_eq!(left(229 * S), Some(1));
        assert_eq!(left(230 * S), None);
    }

    #[test]
    fn media_irq_masks_are_exclusive_and_in_range() {
        let layout = AicLayout::from_info(AicGen::V3, 128, 128).unwrap();
        assert!(valid_media_irqs(layout, &[31, 32], &[64, 127]));
        assert!(!valid_media_irqs(layout, &[], &[31]));
        assert!(!valid_media_irqs(layout, &[31], &[]));
        assert!(!valid_media_irqs(layout, &[31], &[31]));
        assert!(!valid_media_irqs(layout, &[31, 31], &[64]));
        assert!(!valid_media_irqs(layout, &[31], &[0]));
        assert!(!valid_media_irqs(layout, &[31], &[128]));
        assert!(!valid_media_irqs(layout, &[31], &[0x10001]));
    }

    fn adt_node(name: &str, props: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = ((props.len() + 1) as u32).to_le_bytes().to_vec();
        bytes.extend((children.len() as u32).to_le_bytes());
        let name = [name.as_bytes(), &[0]].concat();
        for (key, value) in core::iter::once(("name", name.as_slice())).chain(props.iter().copied()) {
            let mut field = [0; 32];
            field[..key.len()].copy_from_slice(key.as_bytes());
            bytes.extend(field);
            bytes.extend((value.len() as u32).to_le_bytes());
            bytes.extend(value);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
        }
        for child in children { bytes.extend(child); }
        bytes
    }

    #[test]
    fn memory_map_requires_one_complete_physical_pair() {
        let pair = |base: u64, size: u64| [base.to_le_bytes(), size.to_le_bytes()].concat();
        let bytes = adt_node("memory-map", &[
            ("BootArgs", &pair(1 << 40, 0x4000)), ("short", &[0; 7]), ("empty", &[0; 16]),
            ("multiple", &[1; 32]), ("virtual", &pair(1 << 63, 1)), ("wrap", &pair(1, u64::MAX)),
        ], &[]);
        let adt = AdtView::parse(&bytes).unwrap();
        let map = adt.find_path("/").unwrap();
        assert_eq!(adt_region(&map, "BootArgs"), Some(DtbMemRegion { base: 1 << 40, size: 0x4000 }));
        for key in ["missing", "short", "empty", "multiple", "virtual", "wrap"] {
            assert_eq!(adt_region(&map, key), None);
        }
    }

    #[test]
    fn hw_ro_regions_cover_inclusive_t8132_page_bases() {
        let dram = DtbMemRegion { base: 1 << 40, size: 1 << 30 };
        let [ctrr, rorgn] = hw_ro_regions(
            0x100_03bd_4000, 0x100_03bd_f000, 0x100_0315_0000, 0x100_0321_f000, dram,
        );
        let ctrr = ctrr.unwrap();
        let rorgn = rorgn.unwrap();
        assert_eq!(ctrr.base..ctrr.base + ctrr.size, 0x100_03bd_4000..0x100_03be_0000);
        assert_eq!(ctrr.size, 48 * 1024);
        assert_eq!(rorgn.base..rorgn.base + rorgn.size, 0x100_0315_0000..0x100_0322_0000);
    }

    #[test]
    fn hw_ro_regions_round_outwards_and_skip_only_invalid_pairs() {
        let base = 1 << 40;
        let dram = DtbMemRegion { base, size: 0x8000 };
        let page = Some(DtbMemRegion { base, size: 0x4000 });
        assert_eq!(hw_ro_regions(base + 0x3000, base + 0x4000, base, base, dram), [Some(dram), page]);
        for (lo, hi) in [
            (0, 0), (0, base), (base, 0), (u64::MAX, u64::MAX), (u64::MAX, base), (base, u64::MAX),
            (base + 0x1000, base), (base + 1, base + 0x1000), (base, base + 1),
            (base - 0x1000, base), (base, base + dram.size), (base, u64::MAX - 0xfff),
            (base, u64::MAX - 0x1fff),
        ] {
            assert_eq!(hw_ro_regions(lo, hi, base, base, dram), [None, page]);
            assert_eq!(hw_ro_regions(base, base, lo, hi, dram), [page, None]);
        }
        let partial = DtbMemRegion { base: base + 0x1000, size: 0x6000 };
        assert_eq!(hw_ro_regions(base + 0x1000, base + 0x2000, base + 0x4000, base + 0x5000, partial), [None; 2]);
        assert_eq!(hw_ro_regions(base, base, 0, 0, DtbMemRegion { base, size: u64::MAX }), [None; 2]);
    }

    #[test]
    fn firmware_tail_is_excluded_with_both_old_and_extended_fdt_reservations() {
        let ram = 1u64 << 40;
        let size = 1u64 << 30;
        let base = ram + 0x3a6_0000;
        let page = PAGE_SIZE_16K as u64;
        let tree = ram + 0x2fe_0000;
        let pair = |addr: u64| [addr.to_le_bytes(), page.to_le_bytes()].concat();
        let map = adt_node("memory-map", &[("DeviceTree", &pair(tree)), ("BootArgs", &pair(base))], &[]);
        let chosen = adt_node("chosen", &[("chip-id", &0x8132u32.to_le_bytes()),
            ("dram-base", &ram.to_le_bytes()), ("dram-size", &size.to_le_bytes())], &[map]);
        let raw = adt_node("device-tree", &[], &[chosen, adt_node("arm-io", &[("ranges", &[])], &[])]);
        let adt = AdtView::parse(&raw).unwrap();
        let mut fdt = [0; 4096];
        let len = synthesize_apple_fdt(&adt, None, ram, size, &[], &mut fdt).unwrap();
        let dtb = DtbView::parse(&fdt[..len]).unwrap();
        let reserved = dtb.reserved_regions();
        let read = |top: u64, device_tree: u64| boot_data_region(&adt, reserved.as_slice(), |pa, bytes| {
            assert_eq!(pa, base);
            for (off, value) in [(8, ram), (16, ram), (24, size), (32, top), (0x60, device_tree), (0x68, page)] {
                bytes[off..off+8].copy_from_slice(&value.to_le_bytes());
            }
            Ok(())
        });
        let top = base + 4 * page;
        let data = read(top, tree).unwrap();
        assert_eq!(data, DtbMemRegion { base, size: 4 * page });
        let old = dtb.usable_memory(&[]);
        assert!(old.as_slice().iter().any(|r| r.base == base + page));
        let usable = dtb.usable_memory(&[data]);
        assert_eq!(old.total_bytes() - usable.total_bytes(), 3 * page);
        assert!(usable.as_slice().iter().all(|r| r.base >= top || r.base + r.size <= base));
        assert!(usable.as_slice().iter().any(|r| r.base == top));
        // CTRR overlaps boot data here. RORGN covers a separate page above it.
        let [ctrr, rorgn] = hw_ro_regions(base + page, top - 0x1000, top + page, top + page,
            adt.dram_region().unwrap()).map(Option::unwrap_or_default);
        let protected = dtb.usable_memory(&[data, ctrr, rorgn]);
        assert_eq!(usable.total_bytes() - protected.total_bytes(), page);
        assert!(protected.as_slice().contains(&DtbMemRegion { base: top, size: page }));
        assert!(protected.as_slice().iter().any(|r| r.base == top + 2 * page));
        let len = synthesize_apple_fdt(&adt, None, ram, size, &[data], &mut fdt).unwrap();
        let extended = DtbView::parse(&fdt[..len]).unwrap();
        assert_eq!(extended.usable_memory(&[]), usable);
        assert_eq!(extended.usable_memory(&[data]), usable);
        assert_eq!(read(base + 7 * page, tree).unwrap().size, 7 * page);
        assert!(read(top, tree + page).is_err());
        for invalid in [base - 1, base, base + page - 1, ram + size + 1, u64::MAX] {
            assert!(read(invalid, tree).is_err());
        }
        assert!(boot_data_region(&adt, &[], |_, _| panic!("unreserved read")).is_err());
    }

    #[test]
    fn sapt_maps_the_full_dram_bitmap_including_a_partial_byte() {
        let base = 1u64 << 40;
        let pa = base + 4 * Sapt::PAGE;
        let chosen = adt_node("chosen", &[("dram-base", &base.to_le_bytes()),
            ("dram-size", &(5 * Sapt::PAGE).to_le_bytes())], &[]);
        let table = adt_node("sapt", &[("table-address", &pa.to_le_bytes()), ("n-entries", &5u64.to_le_bytes())], &[]);
        let tree = adt_node("device-tree", &[], &[chosen, adt_node("arm-io", &[], &[table])]);
        let adt = AdtView::parse(&tree).unwrap();
        let sapt = Sapt::find(&adt, &[DtbMemRegion { base: pa, size: Sapt::PAGE }]).unwrap();
        assert_eq!((sapt.pa, sapt.entries, sapt.bytes(), sapt.mapped), (pa, 5, 2, Sapt::PAGE));
        assert!(Sapt::find(&adt, &[DtbMemRegion { base: pa, size: sapt.bytes() as u64 }]).is_err());
        for entries in 1..=8 {
            let dram = DtbMemRegion { base, size: entries * Sapt::PAGE };
            let table = Sapt::checked(base, entries, dram, &[dram]).unwrap();
            let mut bitmap = [0xff; 3];
            table.clear(|offset, v| bitmap[offset] = v, || {});
            assert_eq!(bitmap, if entries <= 4 { [0, 0xff, 0xff] } else { [0, 0, 0xff] });
        }
    }

    #[test]
    fn sapt_rejects_bad_counts_and_unreserved_or_overflowing_mappings() {
        let dram = DtbMemRegion { base: 1 << 40, size: 1 << 34 };
        let entries = dram.size / Sapt::PAGE;
        let bytes = entries / 4;
        let pa = dram.base + dram.size - bytes;
        let valid = |addr, n, size| Sapt::checked(addr, n, dram, &[DtbMemRegion { base: pa, size }]).is_some();
        assert!(valid(pa, entries, bytes));
        assert!(!valid(pa, entries, bytes - 1));
        assert!(!valid(pa + 1, entries, bytes + 1));
        assert!(!valid(pa + Sapt::PAGE, entries, bytes + Sapt::PAGE));
        assert!(!valid(pa, 0, bytes));
        assert!(!valid(pa, entries - 1, bytes));
        assert!(!valid(pa, u64::MAX, bytes));
        assert!(!valid(pa, entries, u64::MAX));
        assert!(Sapt::checked(pa, entries, dram, &[]).is_none());
    }

    #[test]
    fn sapt_sync_follows_last_clear_before_gpu_handoff() {
        use core::cell::Cell;
        let dram = DtbMemRegion { base: 1 << 40, size: 9 * Sapt::PAGE };
        let t = Sapt::checked(dram.base, 9, dram, &[dram]).unwrap();
        let bytes = Cell::new([0xff; 4]);
        let synced = Cell::new(false);
        t.clear(|offset, v| {
            assert!(!synced.get());
            let mut b = bytes.get();
            b[offset] = v;
            bytes.set(b);
        }, || {
            assert_eq!(bytes.get(), [0, 0, 0, 0xff]);
            assert!(!synced.replace(true));
        });
        assert!(synced.get());
        assert_eq!(bytes.get(), [0, 0, 0, 0xff]);
    }

    #[test]
    fn m0_usb_dart_plan_derives_t8132_defaults_from_v11_fdt() {
        let reg = |base: u64| [base.to_le_bytes(), 0x10000u64.to_le_bytes()].concat();
        let port = adt_node("usb-drd0", &[("reg", &reg(0x4_0228_0000)), ("dart-sid", &1u32.to_le_bytes())], &[]);
        let dart = adt_node("dart-usb0", &[("reg", &reg(0x4_02f0_0000))], &[]);
        let chosen = adt_node("chosen", &[("chip-id", &0x8132u32.to_le_bytes())], &[]);
        let wdt = adt_node("wdt", &[("reg", &reg(0x3_882b_0000))], &[]);
        let io = adt_node("arm-io", &[("ranges", &[])], &[port, dart, wdt]);
        let adt = adt_node("device-tree", &[], &[chosen, io]);
        let mut fdt = [0; 4096];
        let len = synthesize_apple_fdt(&AdtView::parse(&adt).unwrap(), None, 1 << 40, 1 << 30, &[], &mut fdt).unwrap();
        let tree = DtbView::parse(&fdt[..len]).unwrap();
        let wdt = tree.find_by_compatible("apple,wdt").unwrap();
        assert_eq!(wdt.reg(0).unwrap().0, 0x3_882b_0000);
        assert!(wdt.reg_by_name("ap-deadline").is_none() && wdt.reg_by_name("ap-config").is_none());
        let plan = resolve_usb_dart_plan(&tree, 0x8132).unwrap();
        assert_eq!((plan.dwc3_base, plan.dwc3_len), (0x4_0228_0000, 0xc860));
        assert_eq!((plan.dart_llt_base, plan.dart_blk_base), (0x4_02f0_0000, Some(0x4_02f8_0000)));
        assert_eq!((plan.sid_mask, plan.iova_base), (3, 0x100_0000_4000));
        let other = resolve_usb_dart_plan(&tree, 0x8112).unwrap();
        assert_eq!((other.dart_blk_base, other.sid_mask, other.iova_base), (None, 2, 0x4000));
        assert_eq!((PING_CAP_REPORTED, PING_CAP_AP_WDT_OK), (0x10, 0x20));
    }

    #[test]
    fn m0_usb_dart_plan_prefers_explicit_fdt_override_properties() {
        // A v17 FDT with the three named windows and an explicit stream mask and DMA base.
        let mut blob = vec![0u8; 56];
        let mut names = Vec::new();
        fn prop(blob: &mut Vec<u8>, names: &mut Vec<u8>, name: &str, value: &[u8]) {
            for word in [3, value.len() as u32, names.len() as u32] { blob.extend(word.to_be_bytes()); }
            names.extend(name.bytes().chain([0]));
            blob.extend(value);
            blob.resize(blob.len().next_multiple_of(4), 0);
        }
        blob.extend([1u32.to_be_bytes(), [0; 4]].concat());
        prop(&mut blob, &mut names, "#address-cells", &2u32.to_be_bytes());
        prop(&mut blob, &mut names, "#size-cells", &2u32.to_be_bytes());
        blob.extend([1u32.to_be_bytes(), *b"usb\0"].concat());
        let regs: Vec<_> = [0x4_0228_0000u64, 0x10000, 0x4_02f0_0000, 0x10000, 0x4_0310_0000, 0x10000]
            .into_iter().flat_map(u64::to_be_bytes).collect();
        prop(&mut blob, &mut names, "compatible", b"makepad,apple-usb-drd\0");
        prop(&mut blob, &mut names, "reg", &regs);
        prop(&mut blob, &mut names, "reg-names", b"dwc3\0dart\0dart-blk\0");
        prop(&mut blob, &mut names, "apple,dart-sid", &1u32.to_be_bytes());
        prop(&mut blob, &mut names, "apple,dart-sid-mask", &0x82u32.to_be_bytes());
        prop(&mut blob, &mut names, "apple,dart-vm-base", &0x110_0000_8000u64.to_be_bytes());
        blob.extend([2u32, 2, 9].into_iter().flat_map(u32::to_be_bytes));
        let strings = blob.len() as u32;
        blob.extend(&names);
        let header = [0xd00dfeed, blob.len() as u32, 56, strings, 40, 17, 16, 0, names.len() as u32, strings - 56];
        for (dst, word) in blob.chunks_exact_mut(4).zip(header) { dst.copy_from_slice(&word.to_be_bytes()); }
        let p = resolve_usb_dart_plan(&DtbView::parse(&blob).unwrap(), 0x8132).unwrap();
        assert_eq!((p.dart_blk_base, p.sid_mask, p.iova_base), (Some(0x4_0310_0000), 0x82, 0x110_0000_8000));
    }

    #[test]
    fn m0_usb_slab_offsets_disjoint_and_within_64k() {
        let mut tables = DartTables::EMPTY;
        let slab = 0x100_0002_0000;
        tables.map_dma_slab_at(slab - 0x10000, slab, T8132_USB_VM_BASE, 42).unwrap();
        let mut ranges = vec![(EVENT_OFF, 4096), (TRB_OFF, EP_COUNT * TRB_STRIDE)];
        ranges.extend(BUF_OFF.into_iter().zip(CAPACITY).filter(|&(_, len)| len != 0));
        ranges.sort_unstable();
        let mut previous_end = 0;
        for (off, len) in ranges {
            assert!(off >= previous_end && off + len <= DMA_SLAB_BYTES);
            for pos in [off, off + len - 1] {
                let iova = T8132_USB_VM_BASE + pos as u64;
                let entry = u64::from_le(tables.leaves[((iova >> 14) & 0x7ff) as usize]);
                let pa = ((entry & 0x3f_ffff_fc00) << 4) | (iova & 0x3fff);
                assert_eq!(pa, slab + pos as u64);
            }
            previous_end = off + len;
        }
    }

    #[test]
    fn m0_aic3_resolves_default_iack_offset_0x40000() {
        let mut node = AicNode { gen: AicGen::V3, registers: DtbMemRegion { base: 0x3_8100_0000, size: 0x1cc000 }, event: None, die_count: 1 };
        assert_eq!(AicLayout::from_info(node.gen, 64, 64).unwrap().lines, 64);
        assert_eq!(effective_aic_event(node), Some(DtbMemRegion { base: 0x3_8104_0000, size: 4 }));
        node.registers.size = 0x40003;
        assert_eq!(effective_aic_event(node), None);
        node.event = Some(DtbMemRegion { base: 0x4000, size: 4 });
        assert_eq!(effective_aic_event(node), node.event);
    }

    #[test]
    fn m0_bringup_policy_enables_only_proven_chips() {
        for chip in APPLE_SOC_TABLE.iter().map(|s| s.chip).chain([0, 0x6003, 0x6010, 0x6051]) {
            let p = BringupPolicy::for_chip(chip);
            assert_eq!([p.smc, p.smp, p.pcie, p.usb_host, p.ans_nvme], [chip == 0x8132; 5], "chip {chip:x}");
        }
    }

    #[test]
    fn smc_samples_follow_log_and_reader_cadence() {
        let now = 10_000_000_000;
        for sec in 1..=8 {
            assert_eq!(smc_sample_due(sec, 0, now), sec % 4 == 0);
            assert_eq!(smc_sample_due(sec, now - 4_999_999_999, now), sec % 2 == 0);
            assert_eq!(smc_sample_due(sec, now - 5_000_000_000, now), sec % 4 == 0);
        }
        assert!(!smc_sample_due(2, 0, 2_000_000_000));
    }

    #[test]
    fn smc_samples_coalesce_across_sleep_and_refresh() {
        let samples = SmcSamples::new();
        assert!(!samples.start(|| false));
        samples.request(|_| panic!("failed spawn must not wake a worker"));
        assert!(!samples.next(|_, _| panic!("spawn did not roll back")));
        assert!(samples.start(|| true));
        let mut parks = 0;
        let mut wakes = 0;
        assert!(samples.next(|word, seen| {
            assert_eq!(samples.0.load(Ordering::Acquire), seen);
            parks += 1;
            if parks == 1 { return; } // Spurious wake.
            assert_eq!(parks, 2);
            samples.request(|key| { assert_eq!(key, word); wakes += 1; });
            samples.request(|_| panic!("duplicate wake before park"));
            assert_ne!(samples.0.load(Ordering::Acquire), seen);
        }));
        samples.request(|_| wakes += 1);
        samples.request(|_| panic!("duplicate wake during refresh"));
        assert!(samples.next(|_, _| panic!("lost pending request")));
        assert_eq!(wakes, 2);
        // A failed refresh retires the worker without waiting for shutdown.
        samples.finish(|_| panic!("no stop waiter"));
        samples.request(|_| panic!("revived failed worker"));
        assert!(samples.close_and_drain(|| 0, |_| panic!("already stopped"), |_, _, _| panic!("already drained")));
    }

    #[test]
    fn smc_stop_supersedes_pending_samples_and_waits_for_release() {
        for (active, queued) in [(false, false), (false, true), (true, false), (true, true)] {
            let samples = SmcSamples::new();
            assert!(samples.start(|| true));
            if active {
                samples.request(|_| {});
                assert!(samples.next(|_, _| panic!("sample should be ready")));
            }
            if queued { samples.request(|_| {}); }
            let mut wakes = 0;
            let mut releases = 0;
            assert!(samples.close_and_drain(|| 0, |_| wakes += 1, |word, seen, left| {
                assert_eq!(samples.0.load(Ordering::Acquire), seen);
                assert!(left > 0);
                samples.request(|_| panic!("request during stop"));
                assert!(!samples.next(|_, _| panic!("stop must prevent sleeping")));
                samples.finish(|key| { assert_eq!(key, word); releases += 1; });
            }));
            assert_eq!((wakes, releases), (1, 1));
        }
    }

    #[test]
    fn smc_stop_can_finish_before_the_service_parks() {
        let samples = SmcSamples::new();
        assert!(samples.start(|| true));
        assert!(samples.close_and_drain(|| 0, |word| {
            assert!(!samples.next(|_, _| panic!("stop before worker entry")));
            samples.finish(|key| assert_eq!(key, word));
        }, |_, _, _| panic!("already drained")));
    }

    #[test]
    fn smc_shutdown_timeout_keeps_the_session_with_the_worker() {
        use core::cell::Cell;
        let samples = SmcSamples::new();
        assert!(samples.start(|| true));
        let now = Cell::new(0);
        assert!(!samples.close_and_drain(|| now.get(), |_| {}, |_, _, left| {
            assert_eq!(left as u64, 2_000_000_000 - now.get());
            now.set(now.get() + 1_000_000_000);
        }));
        assert_eq!(now.get(), 2_000_000_000);
        samples.request(|_| panic!("stop must remain closed"));
        assert_eq!(samples.0.load(Ordering::Acquire), SmcSamples::STOPPING);
    }

    #[test]
    fn resident_media_holds_a_slow_frame_through_close() {
        use core::cell::Cell;
        let media = ResidentMedia::new();
        let ctx = 0x4000;
        media.begin_open().unwrap().publish(ctx);
        assert!(media.take_closed().is_none());
        assert!(media.enter(0).is_none());
        assert!(media.enter(ctx as u64 + 4).is_none());
        let frame = Cell::new(media.enter(ctx as u64));
        assert!(media.enter(ctx as u64).is_none(), "health checks must not alias a frame");
        let time = Cell::new(0);
        media.close_and_drain(|| {
            let at = time.get();
            if at == 500_000_000 {
                assert!(media.take_closed().is_none());
                drop(frame.take());
            }
            time.set(at + 100_000_000);
            at
        }).unwrap();
        assert!(time.get() > 500_000_000);
        assert!(media.enter(ctx as u64).is_none());
        assert_eq!(media.take_closed(), Some(ctx));
        assert_eq!(media.take_closed(), Some(0));
        assert!(media.begin_open().is_none());
    }

    #[test]
    fn resident_media_timeout_retains_an_opening_device() {
        let media = ResidentMedia::new();
        let opening = media.begin_open().unwrap();
        let now = core::cell::Cell::new(0);
        assert_eq!(media.close_and_drain(|| now.replace(2_000_000_000)), Err(PollError::Timeout));
        assert_eq!(media.take_closed(), None);
        opening.publish(0x8000);
        assert!(media.enter(0x8000).is_none());
        assert_eq!(media.take_closed(), Some(0x8000));
    }

    #[test]
    fn m0_wdt_reset_channel_sequence() {
        for bite in [0, 1, 37] {
            let mut steps = wdt_reset_writes(bite);
            let mut attempts = vec![(0x10, bite)];
            if bite != 0 { attempts.push((0x10, 0)); }
            attempts.extend([(0x00, bite), (0x20, bite)]);
            for (base, b) in attempts {
                assert_eq!(steps.next(), Some([(base + 12, 0), (base, 0), (base + 4, b), (base + 8, b), (base + 12, 4), (base, 0)]));
            }
            assert_eq!(steps.next(), None);
        }
    }

    #[test]
    fn watchdog_tracks_ui_pending_gpu_and_storage_independently() {
        let sec = 1_000_000_000;
        let now = 60 * sec;
        assert_eq!(recovery_seconds(now, now, now, u64::MAX), Some(30));
        assert_eq!(recovery_seconds(now, now - 7 * sec, now, u64::MAX), Some(23));
        assert_eq!(recovery_seconds(now, now, now - 29 * sec, now), Some(1));
        assert_eq!(recovery_seconds(now, now, now, now - 30 * sec), None);
        assert_eq!(recovery_seconds(now, now, 0, u64::MAX), None);
        assert_eq!(recovery_seconds(now, 0, now, u64::MAX), None);
    }

    #[test]
    fn m3_wdt_recovery_writes_arm_wd1_with_clamped_24mhz_ticks() {
        let expect = |bite| [(0x1c, 0), (0x10, 0), (0x14, bite), (0x18, bite), (0x1c, 4), (0x10, 0)];
        assert_eq!(wdt_recovery_writes(WDT_RECOVERY_SECS), expect(30 * WDT_CLOCK_HZ));
        assert_eq!(wdt_recovery_writes(0), expect(WDT_CLOCK_HZ));
        assert_eq!(wdt_recovery_writes(999), expect(WDT_RECOVERY_MAX_SECS * WDT_CLOCK_HZ));
    }
}
