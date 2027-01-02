//! Prepare a physical, disjoint destination while the current kernel still works. Only
//! after every fallible memory operation succeeds may the caller acknowledge the handoff.
use super::{dho900_display, dho900_hw::{KernelClock, KernelMmio}, gmac_safe::Gmac, irq, mm_heap, mmu, psci, pstore_console, timer};
use makepad_os_rk3399_soc::tsadc_pwm_wdt::Watchdog;
use core::arch::{asm, global_asm};
use makepad_os_core::{
    arm64::{kexec_image_size, kexec_slot, PteFlags, TIMER_PPI_INTID},
    dtb::DtbMemRegion,
    hal::IrqController,
};

// This code is copied into an identity-mapped RX page. No literals, relocations or stack.
// x0 = destination, x1 = source, x2 = file bytes, x3 = original FDT.
global_asm!(
    r#"
    .pushsection .text.kexec_trampoline,"ax"
    .balign 16
    .global kexec_trampoline
kexec_trampoline:
    mov x8, x0
    mov x9, x2
    mrs x4, sctlr_el1
    bic x4, x4, #1
    bic x4, x4, #4
    dsb sy
    msr sctlr_el1, x4
    isb
    tlbi vmalle1
    dsb sy
    isb
    // A staged Image may follow an unaligned protocol header. Device memory attributes
    // with SCTLR.M=0 require naturally aligned accesses.
    tst x1, #7
    b.ne 2f
1:  cmp x2, #8
    b.lo 2f
    ldr x5, [x1], #8
    str x5, [x0], #8
    sub x2, x2, #8
    b 1b
2:  cbz x2, 4f
3:  ldrb w5, [x1], #1
    strb w5, [x0], #1
    subs x2, x2, #1
    b.ne 3b
4:  dsb sy
    mrs x4, ctr_el0
    ubfx x4, x4, #16, #4
    mov x5, #4
    lsl x5, x5, x4
    mov x6, x8
    add x9, x8, x9
5:  dc civac, x6
    add x6, x6, x5
    cmp x6, x9
    b.lo 5b
    dsb sy
    ic iallu
    dsb sy
    isb
    mov x0, x3
    mov x1, xzr
    mov x2, xzr
    mov x3, xzr
    br x8
    .global kexec_trampoline_end
kexec_trampoline_end:
    .popsection
"#
);

extern "C" {
    static kexec_trampoline: u8;
    static kexec_trampoline_end: u8;
}

/// Reserved at boot, outside the two early TTBR0 block mappings. Reused for all dry runs.
pub struct Trampoline(u64);

impl Trampoline {
    pub fn new() -> Option<Self> {
        let start = core::ptr::addr_of!(kexec_trampoline);
        let len = core::ptr::addr_of!(kexec_trampoline_end) as usize - start as usize;
        if !(4..=4096).contains(&len) {
            return None;
        }
        // Already-mapped frames cannot be replaced with a single RX PTE. Keep them out of
        // consideration during this search, then return them all to the allocator.
        let mut skipped = alloc::vec::Vec::new();
        let result = loop {
            let Some(pa) = mm_heap::alloc_frames_below(0, 1 << 32) else { break None };
            if pa == 0 || mmu::translate(pa).is_some() {
                if skipped.try_reserve(1).is_err() {
                    mm_heap::free_frames(pa, 0);
                    break None;
                }
                skipped.push(pa);
                continue;
            }
            if mmu::map_page(pa, pa, PteFlags::KernelRx).is_err() {
                mm_heap::free_frames(pa, 0);
                break None;
            }
            let va = mmu::phys_to_virt(pa);
            unsafe { core::ptr::copy_nonoverlapping(start, va as *mut u8, len) };
            mmu::dcache_clean_invalidate_range(va, len);
            unsafe { asm!("ic iallu", "dsb sy", "isb", options(nostack)) };
            break Some(Self(pa));
        };
        for pa in skipped {
            mm_heap::free_frames(pa, 0);
        }
        result
    }
}

fn free_slot(size: u64, slots: &[DtbMemRegion], occupied: [DtbMemRegion; 4]) -> Option<u64> {
    let mut all = [DtbMemRegion { base: 0, size: 0 }; 4 + dho900_display::SCANOUT_REGIONS];
    all[..4].copy_from_slice(&occupied);
    all[4..].copy_from_slice(&dho900_display::scanout_for_handoff());
    kexec_slot(size, slots, &all)
}

/// Whether an image that takes `size` bytes in memory has a destination, before it is read back.
pub fn has_destination(size: u64, slots: &[DtbMemRegion], dtb: DtbMemRegion) -> bool {
    let cur = DtbMemRegion { base: mmu::kernel_pa(), size: mmu::kernel_image_len() };
    let none = DtbMemRegion { base: 0, size: 0 };
    free_slot(size, slots, [cur, dtb, none, none]).is_some()
}

pub struct Prepared<'a> {
    trampoline: &'a Trampoline,
    image: &'a [u8],
    src_pa: u64,
    dst: DtbMemRegion,
    dtb: DtbMemRegion,
}

impl<'a> Prepared<'a> {
    /// The large staging allocation is one contiguous buddy block in the direct map. The image
    /// never lands on what the VOPs scan (`dho900_display::scanout_for_handoff`).
    pub fn new(trampoline: &'a Trampoline, image: &'a [u8], slots: &[DtbMemRegion], dtb: DtbMemRegion) -> Option<Self> {
        let size = kexec_image_size(image)?;
        let src_pa = (image.as_ptr() as u64).checked_sub(makepad_os_core::abi::VA_HHDM_BASE)?;
        let src = DtbMemRegion { base: src_pa, size: image.len() as u64 };
        let cur = DtbMemRegion { base: mmu::kernel_pa(), size: mmu::kernel_image_len() };
        let page = DtbMemRegion { base: trampoline.0, size: 4096 };
        let base = free_slot(size, slots, [src, cur, dtb, page])?;
        Some(Self { trampoline, image, src_pa, dst: DtbMemRegion { base, size }, dtb })
    }
}

/// How long the GPU's owner gets to leave it idle for a moment.
const GPU_IDLE_NS: u64 = 1_000_000_000;

/// Whether a handoff will be able to stop the GPU: its domain powered, clocked and out of bus
/// idle, a Mali-T860 answering, and its job slots seen empty. Asks nothing of the GPU's owner,
/// which goes on drawing. Call before a trial is armed or an attempt spent: `quiesce` runs when
/// neither can be taken back.
pub fn gpu_can_quiesce() -> bool {
    if !super::dho900_hw::init_gpu_power_only() {
        kprintln!("[kexec] the GPU's power domain does not come up");
        return false;
    }
    let gpu = KernelMmio::new(makepad_os_mali::GPU_BASE);
    let clock = super::dho900_hw::SleepClock;
    let idle = makepad_os_mali::poll(&clock, GPU_IDLE_NS, 1_000_000, || makepad_os_mali::jm::slots_idle(&gpu));
    if !idle { kprintln!("[kexec] the GPU was not idle once in {} ms", GPU_IDLE_NS / 1_000_000); }
    idle
}

/// No other CPU can be programming the hardware. Never take PMU_LOCK or
/// a driver mutex here, as its owner may already be offline. Stopping the
/// job slots ends the GPU's DMA; its bus stays up (see the PMU module).
///
/// True only on evidence: the domain is off, its bus idle or the whole GPU held in reset, or
/// the job manager confirms the stop. Stopped clocks alone are none: a job waits behind them.
fn stop_gpu() -> bool {
    use makepad_os_rk3399_soc::{
        cru_grf::{hiword, CRU_BASE, CRU_CLKGATE_CON0, CRU_SOFTRST_CON0, PMU_BASE},
        mmio::MmioSpace,
        pmu::{bus_idle, IDLE_GPU, PD_GPU, PMU_PWRDN_CON, PMU_PWRDN_ST},
    };
    const RESETS: u16 = 0x000f;
    let io = super::rk3399_boot::soc_mmio();
    let power = io.read32(PMU_BASE + PMU_PWRDN_ST);
    let request = io.read32(PMU_BASE + PMU_PWRDN_CON);
    if power == u32::MAX || request == u32::MAX || (request ^ power) & PD_GPU != 0 { return false; }
    if power & PD_GPU != 0 || bus_idle(&io) & IDLE_GPU != 0 { return true; }
    let reset = CRU_BASE + CRU_SOFTRST_CON0 + 10 * 4;
    if io.read32(reset) & u32::from(RESETS) != 0 {
        // Its registers do not answer half in reset. All of it in reset does no DMA.
        io.write32(reset, hiword(RESETS, RESETS));
        timer::delay_us(10);
        return io.read32(reset) & u32::from(RESETS) == u32::from(RESETS);
    }
    let gates = CRU_BASE + CRU_CLKGATE_CON0;
    io.write32(gates + 13 * 4, hiword(0x0007, 0));
    io.write32(gates + 30 * 4, hiword(0x0f00, 0));
    timer::delay_us(10);
    makepad_os_mali::jm::quiesce(&KernelMmio::new(makepad_os_mali::GPU_BASE), &KernelClock).is_ok()
}

/// How often a handoff looks whether the store is free: between two transfers of its readers.
const STORE_POLL_US: u64 = 50;

/// All callers finish storage flushes, OTA replies and boot-control writes
/// while the workers still run. Once parked, every teardown is lock-free.
fn quiesce(nic: &mut Gmac) -> bool {
    // The store is taken while its holder can still finish: one parked inside a transfer never
    // lets go. Taken for good, so no reader starts another.
    let wdt = Watchdog::new(super::rk3399_boot::soc_mmio());
    let store = wdt.wait_for_store(|| super::rk3399_sd::take_store_for_handoff().then_some(()),
        pstore_console::faulted, || super::dho900_hw::sleep_us(STORE_POLL_US)).is_ok();
    // SAFETY: terminal handoff on core 0, with no return to the scheduler.
    unsafe { asm!("msr daifset, #0xf", "isb", options(nostack)) };
    timer::stop();
    if let Some(gic) = irq::gic() { gic.disable(TIMER_PPI_INTID); }
    if !psci::park_secondaries() { return false; }

    // Try every master even if one fails. A stranded transfer requires a
    // full reset, never a jump into memory which may still be bus-owned.
    // The VOPs keep scanning out: a reading master cannot corrupt the next kernel, and
    // `Prepared::new` kept the image off what they read.
    let mut quiet = true;
    for (name, stopped) in [
        ("store", store),
        ("gpu", stop_gpu()),
        ("network", nic.drain_and_stop()),
        ("sd", super::sd_idmac_mem::quiesce_for_handoff()),
        ("usb host", super::dwc3_usb::quiesce()),
        ("encoder", super::vepu::quiesce()),
        ("usb device", super::dwc3_gadget::quiesce()),
        ("pcie", super::dho900_hw::quiesce_pcie_for_handoff()),
    ] {
        if stopped { continue; }
        quiet = false;
        // SAFETY: the other cores are parked and this one's interrupts are masked.
        unsafe { pstore_console::note_unquiet(name) };
    }
    // Last, so that nothing a device raised while it stopped is left for the next kernel.
    if let Some(gic) = irq::gic() { gic.quiet_for_handoff(); }
    // SAFETY: complete device writes before cache maintenance and RAM reuse.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    quiet && !pstore_console::faulted()
}

pub fn exec_arm64_image(nic: &mut Gmac, plan: Prepared<'_>) -> ! {
    if !quiesce(nic) { psci::system_reset(); }
    // SAFETY: interrupts are masked (`daifset #0xf`), `park_secondaries()` confirmed all other
    // cores offline, and the `dwc3_usb` and `dwc3_gadget` quiesces halted USB DMA; this core is the sole writer.
    unsafe { pstore_console::handoff_after_quiesce() };
    mmu::dcache_clean_invalidate_range(plan.image.as_ptr() as u64, plan.image.len());
    mmu::dcache_clean_invalidate_range(mmu::phys_to_virt(plan.dst.base), plan.dst.size as usize);
    mmu::dcache_clean_invalidate_range(mmu::phys_to_virt(plan.dtb.base), plan.dtb.size as usize);
    unsafe {
        asm!("ic iallu","dsb sy","isb","br {entry}",entry=in(reg) plan.trampoline.0,
            in("x0") plan.dst.base,in("x1") plan.src_pa,in("x2") plan.image.len(),
            in("x3") plan.dtb.base,options(noreturn))
    }
}

pub fn quiesce_and_reset(nic: &mut Gmac) -> ! {
    let _ = quiesce(nic);
    psci::system_reset();
}
