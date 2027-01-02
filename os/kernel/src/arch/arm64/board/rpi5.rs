//! Raspberry Pi 5. Hardware contracts in docs/hw-specs/rpi5-bcm2712-soc.md
//! and docs/hw-specs/rpi5-rp1-io.md. All MMIO uses translated CPU addresses.
use super::{Arm64Board, FramebufferInfo, HalError, PteFlags, VirtioInputEvent};
use super::super::{boot_prof, boot_store, irq, jit_image_load, mm_heap, mmu, pal_arm64,
    psci, sched_arm64, store_mmap, timer, update, Arm64, MAX_CPUS};
use core::{arch::asm, ptr, sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering}};
use makepad_os_core::{
    abi::{reboot_mode_check, BOOT_FLAG_SAFE_MODE, BOOT_FLAG_TRIAL_BOOT, DMA_FLAG_BELOW_4G, REBOOT_NORMAL, REBOOT_RETRY_NORMAL},
    arm64::BLOCK_2M, drv::PhysMmio as Registers, dtb::{DtbMemRegion as Region, DtbView},
    hal::Arch, lockdep::rank, sync::IrqSpinLock,
};
use mailbox::{ArmClock, Mailbox, Reply, Tag, ARM_CLOCK};
use memory::{GIB, AXI};
use pm_wdog::Watchdog;

pub mod console;
mod crash_ring;
mod fb_console;
mod mailbox;
mod memory;
pub mod peripherals;
mod pm_wdog;
mod rp1;
pub mod sdhci;
mod uart_pl011;

pub(in crate::arch::arm64) struct Board;

impl Arm64Board for Board {
    const LEAF: u64 = mmu::PAGE_SIZE;
    fn translate(va: u64) -> Option<u64> { mmu::translate(va) }

    fn map_frame(va: u64, pa: u64, flags: PteFlags) -> Result<(), HalError> {
        mmu::map_page_owned(va, pa, flags, true)
    }

    fn release_mmap_pages(base: u64, len: u64) -> u64 {
        let mut freed = 0;
        mmu::unmap_range_batched(base, len, |pa| { mm_heap::free_frames(pa, 0); freed += 1; });
        freed
    }

    fn release_mmap_tables(base: u64, len: u64) {
        mmu::prune_tables(base, len);
    }

    fn protect_mmap_pages(base: u64, len: u64, flags: Option<PteFlags>, retain: bool) -> Result<(), HalError> {
        if flags.is_none() && !retain {
            Self::release_mmap_pages(base, len);
            return Ok(());
        }
        mmu::protect_range_batched(base, len, flags, retain, |pa| mm_heap::free_frames(pa, 0))
    }

    fn framebuffer() -> (FramebufferInfo, u64) { console::framebuffer() }

    fn poll_input_events(events: &mut [VirtioInputEvent], timeout_ns: i64) -> i64 {
        peripherals::poll_input_events(events, timeout_ns)
    }

    fn reboot(mode: u32, boot_flags: u32) -> i32 {
        if let Err(e) = reboot_mode_check(mode, boot_flags) { return e; }
        if !matches!(mode, REBOOT_NORMAL | REBOOT_RETRY_NORMAL) {
            return -pal_arm64::errno(HalError::Unsupported);
        }
        jit_image_load::abort_preload();
        if let Err(e) = update::UpdateCaller::Responder.with_store(|store| store.flush()) {
            return -pal_arm64::errno(e);
        }
        match mode {
            REBOOT_NORMAL => reboot_normal(),
            _ => reboot_to_tryboot(),
        }
    }

    fn dma_alloc(len: usize, flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32 {
        if len == 0 || len > mm_heap::PAGE << (mm_heap::MAX_ORDER - 1) { return -12; }
        let order = mm_heap::order_for(len, mm_heap::PAGE);
        let pa = if flags & DMA_FLAG_BELOW_4G != 0 {
            mm_heap::alloc_frames_below(order, 4 * GIB)
        } else {
            mm_heap::alloc_frames(order)
        };
        let Some(pa) = pa else { return -12 };
        let bytes = Self::LEAF << order;
        // SAFETY: fresh, exclusively owned contiguous frames.
        unsafe { ptr::write_bytes(mmu::phys_to_virt(pa) as *mut u8, 0, bytes as usize) };
        let va = match mmu::map_dma_nc(pa, bytes) {
            Ok(va) => va,
            Err(e) => {
                mm_heap::free_frames(pa, order);
                return -pal_arm64::errno(e);
            }
        };
        let mut list = pal_arm64::DMA.lock();
        if list.try_reserve(1).is_err() {
            drop(list);
            Self::release_dma_alias(va, pa, order);
            mm_heap::free_frames(pa, order);
            return -12;
        }
        list.push(pal_arm64::DmaBuf { va, pa, order, pins: 0 });
        // SAFETY: PAL supplies aligned kernel temporaries. RP1 adds its
        // inbound offset when creating its own device descriptors.
        unsafe { out_va.write(va); out_dma.write(pa); }
        0
    }

    fn release_dma_alias(va: u64, _pa: u64, order: usize) {
        mmu::unmap_dma_nc(va, Self::LEAF << order);
    }
}

static PM: IrqSpinLock<Option<Watchdog<Registers>>, Arm64> = IrqSpinLock::new(None);
static MAIL: sched_arm64::KMutex<Option<Mailbox<Registers>>, { rank::KMUTEX_HW_BUS }> = sched_arm64::KMutex::new(None);
static RUNNING: AtomicBool = AtomicBool::new(false);
static LAST_KICK: AtomicU64 = AtomicU64::new(0);
/// When the resident image began to load.
static LAUNCHED: AtomicU64 = AtomicU64::new(0);
const WINDOW_MS: u32 = 15_000;

fn property(tag: Tag) -> Option<Reply> {
    MAIL.lock().as_mut()?.call(tag, timer::monotonic_ns).ok()
}

fn property_value(tag: Tag) -> Option<u32> { property(tag)?.value() }

/// Raises the ARM clock to the firmware's maximum unless something throttles.
/// `None`: there is nothing to raise, so nothing to watch.
fn init_arm_clock() -> Option<ArmClock> {
    let current = property_value(Tag::ClockRate(ARM_CLOCK));
    let measured = property_value(Tag::MeasuredClockRate(ARM_CLOCK));
    let max = property_value(Tag::MaxClockRate(ARM_CLOCK));
    let throttled = property_value(Tag::Throttled);
    kprintln!("[clocks] ARM current {:?} measured {:?} max {:?} Hz, throttled {:x?}", current, measured, max, throttled);
    let mut clock = ArmClock::new(current, max)?;
    if !poll_arm_clock(&mut clock) { kprintln!("[clocks] ARM stays at the boot rate"); }
    Some(clock)
}

fn poll_arm_clock(clock: &mut ArmClock) -> bool {
    let Some(change) = clock.poll(property_value) else { return false };
    kprintln!("[clocks] ARM asked {} set {:?} measured {:?} Hz, throttled {:#x}",
        change.asked_hz, change.set_hz, change.measured_hz, change.throttled.0);
    true
}

/// A mailbox call can take 100 ms, so the throttle bits get a thread of their own.
extern "C" fn watch_arm_clock(arg: *mut u8) {
    const PERIOD_NS: i64 = 1_000_000_000;
    // SAFETY: start transferred the clock to this thread.
    let mut clock = unsafe { alloc::boxed::Box::from_raw(arg.cast::<ArmClock>()) };
    let never = AtomicU32::new(0);
    loop {
        sched_arm64::futex_wait(never.as_ptr(), 0, PERIOD_NS);
        poll_arm_clock(&mut clock);
    }
}

pub fn soc_temp_mc() -> Option<i32> {
    property(Tag::Temperature(0))?.value()?.try_into().ok()
}

/// BSP physical timer only. A wedged probe or missing resident image never gets here, and a
/// launch without a first frame is kept alive for `pm_wdog::LAUNCH_NS` only.
pub fn heartbeat() {
    if !RUNNING.load(Ordering::Acquire) { return; }
    let now = timer::monotonic_ns();
    if !pm_wdog::reload_due(now, LAST_KICK.load(Ordering::Relaxed), LAUNCHED.load(Ordering::Relaxed), pal_arm64::app_first_frame_seen(),
        pal_arm64::app_verified(), pal_arm64::app_unhealthy()) { return; }
    if let Some(slot) = PM.try_lock() {
        if let Some(wd) = slot.as_ref().filter(|_| RUNNING.load(Ordering::Acquire) && !console::faulted()) {
            wd.kick(WINDOW_MS);
            LAST_KICK.store(now, Ordering::Relaxed);
        }
    }
}

fn stop_heartbeat() { RUNNING.store(false, Ordering::Release); }

pub(in crate::arch::arm64) fn boot_progress() {
    if let Some(wd) = PM.lock().as_ref().filter(|_| !console::faulted()) {
        wd.kick(WINDOW_MS);
        LAST_KICK.store(timer::monotonic_ns(), Ordering::Relaxed);
    }
}

fn panic_reset() -> ! {
    if let Some(slot) = PM.try_lock() {
        if let Some(wd) = slot.as_ref() {
            wd.arm(2000);
        } else {
            psci::system_reset();
        }
    }
    loop { Arm64::halt(); }
}

fn reboot_to_tryboot() -> i32 {
    if MAIL.lock().is_none() { return -update::SU_ENOENT; }
    if property(Tag::SetRebootFlags(1)) != Some(Reply::Value(1)) { return -update::SU_EIO; }
    reset()
}

fn reboot_normal() -> ! {
    let _ = property(Tag::SetRebootFlags(0));
    reset()
}

fn reset() -> ! {
    let _guard = sched_arm64::defer_preemption();
    stop_heartbeat();
    if let Some(wd) = PM.lock().as_ref() {
        wd.disarm();
        wd.arm(1000);
    }
    if super::super::core_index() == 0 { let _ = psci::park_secondaries(); }
    let _ = psci::system_reset2(0, 0);
    if let Some(wd) = PM.lock().as_ref() { wd.reset(); }
    psci::system_reset()
}

fn tree(pa: u64) -> Result<DtbView<'static>, HalError> {
    let limit = ((pa & !(BLOCK_2M - 1)) + 2 * BLOCK_2M).min(4 * GIB);
    if pa == 0 || pa % 8 != 0 || pa >= limit || limit - pa < 40 { return Err(HalError::InvalidArg); }
    // SAFETY: entry installed both identity blocks containing this FDT.
    let len = u32::from_be(unsafe { ((pa + 4) as *const u32).read_volatile() }) as u64;
    if !(40..=limit - pa).contains(&len) { return Err(HalError::InvalidArg); }
    // SAFETY: this range stays reserved, and all FDT users finish before TTBR0 teardown.
    DtbView::parse(unsafe { core::slice::from_raw_parts(pa as *const u8, len as usize) })
}

fn registers(pa: u64, len: usize) -> Result<Registers, HalError> {
    if pa < AXI || pa % 4 != 0 || pa.checked_add(len as u64).is_none_or(|e| e > 1 << 40) {
        return Err(HalError::InvalidArg);
    }
    let va = mmu::map_mmio(pa, len as u64)?;
    // SAFETY: each caller takes ownership of a different enabled device.
    Ok(unsafe { Registers::new(va as usize, len) })
}

fn install_memory(dtb: &DtbView, dtb_pa: u64) -> Result<(u64, Region), HalError> {
    let banks = dtb.memory_regions();
    let reserved = dtb.reserved_regions();
    if banks.dropped != 0 || reserved.dropped != 0 { return Err(HalError::InvalidArg); }
    memory::validate_banks(banks.as_slice())?;
    let initrd = dtb.chosen_initrd().map_or_else(Region::default, |(s, e)| Region { base: s, size: e - s });
    let fb = dtb.find_simple_framebuffer();
    // Never let a malformed firmware handoff return live scanout to the buddy.
    if fb.is_none() && dtb.find_node(|n| n.is_compatible("simple-framebuffer") && n.is_enabled()).is_some() {
        return Err(HalError::InvalidArg);
    }
    let mut held = [
        Region { base: mmu::kernel_pa(), size: mmu::kernel_image_len() },
        Region { base: dtb_pa, size: dtb.total_size() as u64 },
        initrd,
        fb.map_or_else(Region::default, |f| Region { base: f.phys_base, size: f.size }),
        Region::default(),
    ];
    for (i, &span) in held.iter().enumerate().take(4) {
        if span.size == 0 { continue; }
        if (i < 3 && !memory::contains(banks.as_slice(), span))
            || held[..i].iter().any(|&r| memory::overlaps(r, span)) { return Err(HalError::InvalidArg); }
    }
    let pinned = dtb.find_node(|n| n.depth == 2 && n.parent_name() == "reserved-memory"
        && n.is_enabled() && n.is_compatible("makepad,crash-ring"));
    let ring = if let Some(node) = pinned {
        let (base, size) = node.reg(0).ok_or(HalError::InvalidArg)?;
        let slot = Region { base, size: crash_ring::BYTES as u64 };
        if size < slot.size || base % mmu::PAGE_SIZE != 0 || !memory::contains(banks.as_slice(), slot)
            || held.iter().any(|&r| memory::overlaps(r, slot))
            || reserved.as_slice().iter().any(|&r| r != (Region { base, size }) && memory::overlaps(r, slot)) {
            return Err(HalError::InvalidArg);
        }
        slot
    } else {
        memory::ring_slot(dtb.usable_memory(&held).as_slice()).ok_or(HalError::OutOfMemory)?
    };
    held[4] = ring;
    let free = dtb.usable_memory(&held);
    if free.dropped != 0 { return Err(HalError::OutOfMemory); }
    mmu::map_range(mmu::phys_to_virt(ring.base), ring.base, ring.size, PteFlags::KernelRw)?;
    // SAFETY: the ring is mapped WB and excluded from every allocator and scanout.
    let bytes = unsafe { core::slice::from_raw_parts_mut(mmu::phys_to_virt(ring.base) as *mut u8, crash_ring::BYTES) };
    console::set_ring(crash_ring::CrashRing::open(bytes).ok_or(HalError::InvalidArg)?);
    for range in free.as_slice().iter().copied().filter_map(memory::pages) {
        mmu::map_range(mmu::phys_to_virt(range.base), range.base, range.size, PteFlags::KernelRw)?;
    }
    mmu::mark_hhdm_ready();
    if mm_heap::init_frames(free.as_slice()) == 0 { return Err(HalError::OutOfMemory); }
    if let Some(fb) = fb {
        let span = memory::scanout(fb)?;
        let va = mmu::mmio_va(span.base);
        mmu::map_range(va, span.base, span.size.next_multiple_of(mmu::PAGE_SIZE), PteFlags::NormalNcDma)?;
        let replay = dtb.chosen_bootargs().unwrap_or("").split_ascii_whitespace().any(|arg| arg == "makepad.replay-log");
        // SAFETY: the framebuffer is reserved, excluded from the WB direct map
        // and borrowed only until ownership passes to the PAL.
        console::set_screen(fb, unsafe { core::slice::from_raw_parts_mut(va as *mut u8, span.size as usize) }, replay);
    }
    kprintln!("[rpi5] retained log at {:#x} ({} KiB)", ring.base, ring.size >> 10);
    for r in banks.as_slice() { kprintln!("[ram] {:#x} + {} MiB", r.base, r.size >> 20); }
    if initrd.size != 0 {
        let base = initrd.base & !(mmu::PAGE_SIZE - 1);
        let end = (initrd.base + initrd.size).next_multiple_of(mmu::PAGE_SIZE);
        mmu::map_range(mmu::phys_to_virt(base), base, end - base, PteFlags::KernelRo)?;
    }
    Ok((banks.total_bytes(), initrd))
}

/// The eMMC2 rate, and the ARM clock if it needs watching.
fn init_mailbox(dtb: &DtbView) -> Result<(u32, Option<ArmClock>), HalError> {
    let (pa, size) = dtb.find_node(|n| n.is_compatible("brcm,bcm2835-mbox") && n.is_enabled())
        .and_then(|n| n.reg_translated(0)).ok_or(HalError::NotFound)?;
    if size < 0x40 || pa != mailbox::BASE { return Err(HalError::InvalidArg); }
    let regs = registers(pa, 0x40)?;
    let buffer = mm_heap::alloc_frames_below(0, GIB).ok_or(HalError::OutOfMemory)?;
    // SAFETY: this dedicated page remains owned by the mailbox until reset.
    let mail = unsafe { Mailbox::new(regs, buffer, mmu::phys_to_virt(buffer)) }.ok_or(HalError::InvalidArg)?;
    *MAIL.lock() = Some(mail);
    kprintln!("[mailbox] PA {pa:#x} buffer {buffer:#x}");
    for query in [Tag::BoardRevision, Tag::FirmwareRevision, Tag::ArmMemory, Tag::MacAddress] {
        kprintln!("[mailbox] {:?} {:?}", query, property(query));
    }
    // First: raising the ARM clock may move the others.
    let arm = init_arm_clock();
    let clock = |id| property_value(Tag::ClockRate(id)).unwrap_or(0);
    let emmc = clock(12);
    kprintln!("[clocks] UART {} V3D {} eMMC2 {} Hz", clock(2), clock(5), emmc);
    Ok((emmc, arm))
}

/// The trigger cell of a GIC interrupt specifier.
const LEVEL_HIGH: u32 = 4;

fn mount_sd(dtb: &DtbView, hz: u32) -> Result<(), HalError> {
    let host = dtb.find_node(|n| n.is_compatible("brcm,bcm2712-sdhci") && n.is_enabled()
        && n.reg_translated(0).is_some_and(|(pa, size)| pa == sdhci::HOST && size >= 0x260))
        .ok_or(HalError::NotFound)?;
    let (pa, _) = host.reg_translated(0).ok_or(HalError::InvalidArg)?;
    let power = property(Tag::PowerState(0)).and_then(Reply::value);
    kprintln!("[sdhci] power {:?}", power);
    if power == Some(0) && property(Tag::SetPowerState { id: 0, on: true, wait: true }) != Some(Reply::Value(1)) {
        return Err(HalError::Io);
    }
    mmu::map_mmio(pa, 0x260)?;
    kprintln!("[sdhci] probing {pa:#x}, cfg {:?}", host.reg_translated(1));
    // SAFETY: the boot CPU owns the enabled controller. Its page is mapped Device.
    let sd = unsafe { sdhci::probe(hz)? };
    let line = dtb.interrupts(&host).next().filter(|irq| irq.gic_flags() == Some(LEVEL_HIGH)).and_then(|irq| irq.gic_intid());
    let line = line.filter(|&id| sdhci::attach_irq(id));
    kprintln!("[sdhci] Store LBA {} writable={} {} MHz, interrupt {:?}", sd.first_lba(), sd.is_writable(), sd.clock_mhz(), line);
    boot_store::mount(sd)
}

fn start(dtb_pa: u64, kernel_pa: u64) -> Result<(), HalError> {
    mmu::init_kernel_layout(kernel_pa);
    timer::init();
    let dtb = tree(dtb_pa)?;
    if !dtb.machine_is("brcm,bcm2712") { return Err(HalError::Unsupported); }
    psci::init(&dtb);
    psci::register_boot_core();
    // Use 2 MiB blocks for the SoC aperture and AXI interrupt/PCI hosts.
    for (pa, len) in [(0x10_7c00_0000, 64 << 20), (AXI, BLOCK_2M)] {
        mmu::map_range(mmu::mmio_va(pa), pa, len, PteFlags::DeviceMmio)?;
    }
    let pm = dtb.find_node(|n| n.is_compatible("brcm,bcm2712-pm") && n.is_enabled())
        .and_then(|n| n.reg_translated(0)).ok_or(HalError::NotFound)?;
    if pm.0 != pm_wdog::BASE || pm.1 < 0x28 { return Err(HalError::InvalidArg); }
    let watchdog = Watchdog::new(registers(pm.0, 0x28)?);
    let status = watchdog.status();
    watchdog.arm(WINDOW_MS);
    *PM.lock() = Some(watchdog);

    let debug = |n: &makepad_os_core::dtb::DtbNode<'_>| n.is_compatible("arm,pl011") && n.is_enabled()
        && n.reg_translated(0).is_some_and(|(pa, size)| pa == uart_pl011::BASE && size >= 0x200);
    let uart = dtb.chosen_stdout_path().and_then(|path| dtb.find_by_path(path)).filter(debug)
        .or_else(|| dtb.find_node(debug));
    if let Some(node) = uart {
        let pa = node.reg_translated(0).unwrap().0;
        let port = uart_pl011::Pl011::new(registers(pa, 0x200)?);
        if port.init(node.prop("clock-frequency").and_then(|v| v.as_u32()).unwrap_or(uart_pl011::CLOCK_HZ)) {
            console::set_uart(port);
        }
    }
    let (ram, initrd) = install_memory(&dtb, dtb_pa)?;
    let loader = |name| dtb.find_by_path("/chosen/bootloader").and_then(|n| n.prop(name)).and_then(|p| p.as_u32()).unwrap_or(0);
    let trial = loader("tryboot") == 1;
    let partition = loader("partition");
    let el: u64;
    // SAFETY: current exception level is readable at EL1.
    unsafe { asm!("mrs {}, CurrentEL", out(reg) el, options(nomem, nostack)) };
    kprintln!("[rpi5] EL{} MPIDR={:#x} PSCI {:?} timer {} Hz", el >> 2, irq::read_mpidr(), psci::version(), timer::freq_hz());
    kprintln!("[watchdog] PM {:#x} RSTS={status:#x} {WINDOW_MS} ms partition={partition} tryboot={trial}", pm.0);
    dtb.find_node(|n| {
        if matches!(n.parent_name(), "soc" | "axi")
            && matches!(n.name, "serial" | "gpu" | "pcie" | "interrupt-controller" | "mmc" | "mailbox") && n.is_enabled() {
            if let Some((pa, len)) = n.reg_translated(0) {
                kprintln!("[ranges] {}/{}@{} -> {pa:#x} + {len:#x}", n.parent_name(), n.name, n.unit_addr);
            }
        }
        false
    });
    let (hz, arm_clock) = init_mailbox(&dtb).unwrap_or_else(|e| { kprintln!("[mailbox] {:?}", e); (0, None) });
    // SAFETY: VBAR is installed, interrupts remain masked and the boot CPU owns setup.
    let lines = unsafe { irq::init_gic400(&dtb)? };
    kprintln!("[GIC-400] {} lines", lines);
    sched_arm64::init_bsp();
    sched_arm64::enable_big_cores_for_os(true);
    timer::arm_tick_ms(4);
    Arm64::enable_irqs();
    let mut cpus = [None; MAX_CPUS];
    psci::start_secondaries(&dtb, &mut cpus);
    for cpu in cpus.iter().flatten() {
        kprintln!("[smp] cpu {} MPIDR={:#x} {:?} online={}", cpu.slot, cpu.mpidr, cpu.result, cpu.online);
        if !cpu.online { return Err(HalError::Io); }
    }
    pal_arm64::init(ram, 1);
    pal_arm64::set_boot_identity(partition, if trial { BOOT_FLAG_TRIAL_BOOT } else { 0 });
    let args = dtb.chosen_bootargs().unwrap_or("");
    for arg in args.split_ascii_whitespace() {
        if arg == "makepad.safe-mode" { pal_arm64::or_boot_flags(BOOT_FLAG_SAFE_MODE); }
        if let Some(kib) = arg.strip_prefix("store_cluster_kib=").and_then(|v| v.parse().ok()) {
            store_mmap::set_cluster_kib(kib);
        }
        if arg == "store_scrub" { store_mmap::enable_scrub(); }
    }
    let resident = if initrd.size == 0 { None } else {
        // SAFETY: install_memory reserved and mapped this full range read-only.
        let bytes = unsafe { core::slice::from_raw_parts(mmu::phys_to_virt(initrd.base) as *const u8, initrd.size as usize) };
        // An inherited Linux initramfs must not shadow an SD resident.
        jit_image_load::parse_jit_elf(bytes).ok().map(|_| bytes)
    };
    let mounted = mount_sd(&dtb, hz);
    boot_prof::mark(boot_prof::Mark::SdProbeDone);
    if let Err(e) = mounted {
        kprintln!("[sdhci] {:?}", e);
        if resident.is_none() { return Err(e); }
        boot_store::mount_ram(ram)?;
    }
    boot_progress();
    let launch_source = match resident {
        Some(elf) => Launch::Initrd(elf),
        None => stored_launch(),
    };
    if let Err(e) = peripherals::init(&dtb) {
        jit_image_load::abort_preload();
        return Err(e);
    }
    // SAFETY: all CPUs have left their trampolines, and all FDT users are
    // finished. Remove only bootstrap blocks, before mapping any resident pages.
    unsafe {
        let tables = ptr::addr_of_mut!((*mmu::BOOT_TABLES.get()).l2_lo);
        for slot in (*tables).iter_mut().flatten() {
            if *slot & 3 == 1 { ptr::write_volatile(slot, 0); }
        }
    }
    mmu::tlbi_all_el1is();
    if let Some(clock) = arm_clock {
        let arg = alloc::boxed::Box::into_raw(mm_heap::try_box(clock).map_err(|_| HalError::OutOfMemory)?);
        if sched_arm64::spawn_kernel_thread(watch_arm_clock, arg.cast(), None).is_none() {
            // SAFETY: no thread took ownership.
            unsafe { drop(alloc::boxed::Box::from_raw(arg)); }
            return Err(HalError::OutOfMemory);
        }
    }
    let context = mm_heap::try_box(launch_source).map_err(|_| HalError::OutOfMemory)?;
    let arg = alloc::boxed::Box::into_raw(context);
    if sched_arm64::spawn_kernel_thread(launch, arg.cast(), sched_arm64::off_boot_core()).is_none() {
        // SAFETY: no thread took ownership.
        unsafe { drop(alloc::boxed::Box::from_raw(arg)); }
        return Err(HalError::OutOfMemory);
    }
    Ok(())
}

enum Launch {
    Initrd(&'static [u8]),
    /// The resident's key, and its image on the way in.
    Store(&'static [u8], Option<jit_image_load::Preload>),
}

fn stored_launch() -> Launch {
    let key = jit_image_load::stored_resident();
    Launch::Store(key, jit_image_load::spawn_preload(key))
}

extern "C" fn launch(arg: *mut u8) {
    // SAFETY: start transferred one boot descriptor to this thread.
    let source = unsafe { alloc::boxed::Box::from_raw(arg.cast::<Launch>()) };
    LAUNCHED.store(timer::monotonic_ns(), Ordering::Relaxed);
    RUNNING.store(true, Ordering::Release);
    let splash = jit_image_load::Splash::Boot;
    let result = match *source {
        Launch::Initrd(elf) => jit_image_load::start_jit_host_from_bytes(elf, [0; 32], "initrd", splash),
        Launch::Store(key, Some(loader)) => loader.finish()
            .and_then(|elf| jit_image_load::start_jit_host(&elf, core::str::from_utf8(key).unwrap_or("the store"), splash)),
        Launch::Store(key, None) => pal_arm64::start_jit_host_from_store(key, splash),
    };
    if let Err(e) = result { panic!("resident image: {}", e); }
    kprintln!("[rpi5] resident running, heap {} bytes, frames {}/{} free, waiting for first frame",
        mm_heap::heap_bytes(), mm_heap::free_frame_count(), mm_heap::total_frame_count());
}

pub fn boot(dtb_pa: u64, kernel_pa: u64) -> ! {
    if let Err(e) = start(dtb_pa, kernel_pa) {
        console::fatal(|out| { let _ = writeln!(out, "[rpi5] boot failed: {:?}", e); });
    }
    sched_arm64::idle_loop()
}

// No Rockchip MMIO can be accessed by this board. Only the shared
// preload cancellation path uses the legacy watchdog service.
pub struct PhysMmio;
// Keep the PAL's non-Apple RTC type checked without installing an RK808 bus.
const _: fn(makepad_os_rk3399_soc::i2c::I2c<PhysMmio>, Option<u64>) = pal_arm64::init_rtc;
pub fn soc_mmio() -> PhysMmio { PhysMmio }
impl makepad_os_rk3399_soc::mmio::MmioSpace for PhysMmio {
    fn read32(&self, _: u64) -> u32 { panic!("no Rockchip registers") }
    fn write32(&self, addr: u64, value: u32) {
        use makepad_os_rk3399_soc::tsadc_pwm_wdt::{WDT_BASE, WDT_CRR, WDT_KICK};
        assert_eq!((addr, value), (WDT_BASE + WDT_CRR, WDT_KICK));
        heartbeat();
    }
    fn now_us(&self) -> u64 { timer::monotonic_ns() / 1000 }
    fn delay_us(&self, us: u64) { timer::delay_us(us); }
}
pub(in crate::arch::arm64) use boot_store::with_store as with_store_kicking;
