//! EL1 virtual machine board. The runner supplies an arm64 Image, an FDT in x0
//! and optionally a decompressed resident ELF in /chosen's initrd range.

use super::{rk3399::Board as FourK, Arm64Board, FramebufferInfo, HalError, PteFlags, VirtioInputEvent};
use super::super::{boot_store::{self, RamDisk, StoreDev}, irq, jit_image_load, mm_heap, mmu,
    pal_arm64, psci, sched_arm64, timer, uart8250, Arm64, MAX_CPUS};
use crate::drv::{self, dma, irq::DEVICES, power, recovery};
use alloc::{boxed::Box, vec, vec::Vec};
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::drv::dma::{DmaDirection, DmaLease};
use makepad_os_core::drv::irq::{Progress, RouteId};
use makepad_os_core::drv::lifecycle::{DriverLifecycle, DriverState, FailReason, InitToken, ResetScope};
use makepad_os_core::drv::power::PowerLease;
use makepad_os_core::drv::resources::{AccessWidth, DeviceDesc, DeviceId, Generation, IrqSpec, MmioRegion, ProgressContract, Sharing, Trigger};
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::{
    abi::{reboot_mode_check, PixelFormat, REBOOT_NORMAL, VA_MMIO_BASE,
        VIRTIO_ID_BLK, VIRTIO_ID_INPUT, VIRTIO_ID_NET, VIRTIO_MMIO_BLK_PHYS, VIRTIO_MMIO_SLOT_LEN},
    arm64::heap_ram_store_bytes, dtb::{DtbMemRegion, DtbView}, hal::{Arch, IrqController},
    jit_manifest::BOOT_APP_KEY, store::{workspace_len, Store, STORE_BLOCK_SIZE}, sync::IrqSpinLock,
    virtio::{self, reg, DescBuf, DriverQueue, MmioBus, INPUT_EVENT_LEN, INPUT_QUEUE_EVENT, INPUT_QUEUE_STATUS, QUEUE_SIZE},
};

const UART: u64 = 0x0900_0000;
const _: () = assert!(mm_heap::PAGE == 4096 && mmu::PAGE_SIZE == 4096);
static DISPLAY: IrqSpinLock<Option<(FramebufferInfo, u64)>, Arm64> = IrqSpinLock::new(None);
static INPUT: IrqSpinLock<Option<Input>, Arm64> = IrqSpinLock::new(None);

pub(in crate::arch::arm64) struct VirtBoard;

impl Arm64Board for VirtBoard {
    const LEAF: u64 = FourK::LEAF;

    fn translate(va: u64) -> Option<u64> { FourK::translate(va) }

    fn map_frame(va: u64, pa: u64, flags: PteFlags) -> Result<(), HalError> {
        FourK::map_frame(va, pa, flags)
    }

    fn release_mmap_pages(base: u64, len: u64) -> u64 { FourK::release_mmap_pages(base, len) }

    fn release_mmap_tables(base: u64, len: u64) { FourK::release_mmap_tables(base, len) }

    fn protect_mmap_pages(base: u64, len: u64, flags: Option<PteFlags>, retain: bool) -> Result<(), HalError> {
        FourK::protect_mmap_pages(base, len, flags, retain)
    }

    fn framebuffer() -> (FramebufferInfo, u64) { (*DISPLAY.lock()).unwrap_or_default() }

    fn poll_input_events(events: &mut [VirtioInputEvent], _timeout_ns: i64) -> i64 {
        let Some(mut slot) = INPUT.try_lock() else { return 0 };
        slot.as_mut().map_or(0, |input| input.poll(events) as i64)
    }

    fn reboot(mode: u32, boot_flags: u32) -> i32 {
        if let Err(e) = reboot_mode_check(mode, boot_flags) { return e; }
        uart8250::try_drain(usize::MAX);
        if mode == REBOOT_NORMAL { psci::system_reset(); }
        psci::system_off()
    }

    fn dma_alloc(len: usize, flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32 {
        FourK::dma_alloc(len, flags, out_va, out_dma)
    }

    fn release_dma_alias(va: u64, pa: u64, order: usize) { FourK::release_dma_alias(va, pa, order) }
}

#[derive(Clone, Copy)]
struct Bus(u64);

impl MmioBus for Bus {
    fn read32(&self, offset: u64) -> u32 {
        assert!(offset % 4 == 0 && offset < VIRTIO_MMIO_SLOT_LEN);
        // SAFETY: the register is aligned and inside the mapped slot.
        unsafe { ((self.0 + offset) as *const u32).read_volatile() }
    }

    fn write32(&self, offset: u64, value: u32) {
        assert!(offset % 4 == 0 && offset < VIRTIO_MMIO_SLOT_LEN);
        // SAFETY: as for read32.
        unsafe { ((self.0 + offset) as *mut u32).write_volatile(value) }
    }

    fn read_config8(&self, offset: u64) -> u8 {
        assert!(offset < VIRTIO_MMIO_SLOT_LEN - reg::CONFIG);
        // SAFETY: the byte belongs to the mapped configuration space.
        unsafe { ((self.0 + reg::CONFIG + offset) as *const u8).read_volatile() }
    }
}

/// The input device in the driver contracts.
const INPUT_DEVICE: DeviceId = DeviceId(0x0001_0000 | VIRTIO_ID_INPUT);
/// Resets in a row before a misbehaving input device is given up.
const INPUT_RESETS: u32 = 3;
static INPUT_LIFECYCLE: DriverLifecycle = DriverLifecycle::new(INPUT_DEVICE, INPUT_RESETS);
/// The input device's registers, for its interrupt handler (0: none).
static INPUT_BASE: AtomicU64 = AtomicU64::new(0);
/// A function reset (STATUS back to zero) is all a VirtIO-MMIO device offers.
const LADDER: [ResetScope; 1] = [ResetScope::Function];
/// The device acknowledges a reset at once; this bounds a wedged one.
const RESET_TIMEOUT_NS: u64 = 100_000_000;

/// The interrupt acknowledges the device; the guest PAL polls the queue, so it consumes
/// completed descriptors directly and no second ring is needed. A short read leaves the
/// suffix queued.
struct Input {
    bus: Bus,
    events: DriverQueue,
    /// Event queue, status queue, then the event buffers: one page each.
    pages: u64,
    buffers: u64,
    route: RouteId,
    trigger: Trigger,
    /// The attachment's generation and its pages' leases, the device's for its whole life.
    generation: Generation,
    leases: [Option<DmaLease>; 3],
    power: Option<PowerLease>,
}

#[cfg_attr(relax, makepad::irq_context)]
fn input_irq(_: Generation) -> Progress {
    let base = INPUT_BASE.load(Ordering::Acquire);
    let status = if base != 0 { virtio::driver_ack_interrupt(&Bus(base)) } else { 0 };
    if status != 0 { Progress::Useful(1) } else { Progress::Empty }
}

/// STATUS returning to zero acknowledges that no queue is still live.
fn reset_acked(bus: &Bus) -> bool {
    virtio::driver_reset(bus);
    poll_bounded(timer::monotonic_ns, RESET_TIMEOUT_NS, 1_000_000,
        || Ok((bus.read32(reg::STATUS) == 0).then_some(())), core::hint::spin_loop).is_ok()
}

impl Input {
    fn start(bus: Bus, route: RouteId, trigger: Trigger) -> Result<Self, HalError> {
        let init = drv::probe(&INPUT_LIFECYCLE)?;
        let generation = init.generation();
        let power = match power::acquire(power::PLATFORM, INPUT_DEVICE, generation) {
            Ok(lease) => lease,
            Err(e) => {
                kprintln!("[virtio-input] no power lease: {:?}", e);
                recovery::abandon(&INPUT_LIFECYCLE, generation, FailReason::InitFailed, true);
                return Err(HalError::Io);
            }
        };
        // One page per queue and a third for all posted events.
        let Some(pages) = mm_heap::alloc_frames(2) else {
            recovery::abandon(&INPUT_LIFECYCLE, generation, FailReason::InitFailed, true);
            let _ = power::release(power);
            return Err(HalError::OutOfMemory);
        };
        const _: () = assert!(QUEUE_SIZE * INPUT_EVENT_LEN <= mm_heap::PAGE);
        // SAFETY: a fresh, page-aligned frame in the direct map; `attach` binds it again.
        let events = unsafe { DriverQueue::bind(mmu::phys_to_virt(pages) as *mut u8) };
        let mut input = Self {
            bus, events, pages, buffers: pages + 2 * mmu::PAGE_SIZE, route, trigger,
            generation, leases: [None, None, None], power: Some(power),
        };
        if let Err(e) = input.attach(init) {
            let stopped = reset_acked(&bus);
            if stopped {
                for lease in input.leases.into_iter().flatten() {
                    let _ = dma::reclaim(lease);
                }
            }
            if recovery::abandon(&INPUT_LIFECYCLE, generation, FailReason::InitFailed, stopped) {
                INPUT_BASE.store(0, Ordering::Release);
                mm_heap::free_frames(pages, 2);
                if let Some(lease) = input.power {
                    let _ = power::release(lease);
                }
            }
            return Err(e);
        }
        Ok(input)
    }

    /// Hands the pages to `init`'s generation and starts the device: at boot, and again after
    /// every reset, which retired the old generation's leases and route.
    fn attach(&mut self, init: InitToken) -> Result<(), HalError> {
        let generation = init.generation();
        self.generation = generation;
        for (i, lease) in self.leases.iter_mut().enumerate() {
            let pa = self.pages + i as u64 * mmu::PAGE_SIZE;
            *lease = Some(dma::grant(INPUT_DEVICE, generation, &dma::IDENTITY_WINDOW, pa, mmu::PAGE_SIZE, DmaDirection::Bidirectional)
                .map_err(|_| HalError::InvalidArg)?);
        }
        virtio::driver_negotiate(&self.bus, VIRTIO_ID_INPUT, 0)?;
        let status = self.pages + mmu::PAGE_SIZE;
        // SAFETY: the queue pages are ours and idle: fresh, or behind an acknowledged reset.
        self.events = unsafe { DriverQueue::bind(mmu::phys_to_virt(self.pages) as *mut u8) };
        // SAFETY: as above; the device owns the empty status queue until reset.
        unsafe { DriverQueue::bind(mmu::phys_to_virt(status) as *mut u8) };
        for i in 0..QUEUE_SIZE {
            let addr = self.buffers + (i * INPUT_EVENT_LEN) as u64;
            self.events.add_chain(&[DescBuf { addr, len: INPUT_EVENT_LEN as u32, device_writes: true }]).ok_or(HalError::Io)?;
        }
        virtio::driver_set_queue(&self.bus, INPUT_QUEUE_EVENT, self.pages)?;
        virtio::driver_set_queue(&self.bus, INPUT_QUEUE_STATUS, status)?;
        for lease in self.leases.iter().flatten() {
            dma::to_device(lease).map_err(|_| HalError::Io)?;
        }
        INPUT_BASE.store(self.bus.0, Ordering::Release);
        DEVICES.attach(self.route, INPUT_DEVICE, generation, self.trigger, input_irq).map_err(|_| HalError::AlreadyMapped)?;
        virtio::driver_start(&self.bus);
        self.bus.write32(reg::QUEUE_NOTIFY, INPUT_QUEUE_EVENT);
        drv::activate(&INPUT_LIFECYCLE, init)
    }

    /// The device returned a buffer it was never given: reset it and start a new generation,
    /// or leave it failed with its pages quarantined.
    fn recover(&mut self) {
        let bus = self.bus;
        let Some(init) = recovery::reset_device(&INPUT_LIFECYCLE, self.generation, FailReason::DeviceFault, &LADDER, |_| reset_acked(&bus)) else {
            return;
        };
        if let Err(e) = self.attach(init) {
            kprintln!("[virtio-input] restart after reset failed: {:?}", e);
            recovery::abandon(&INPUT_LIFECYCLE, self.generation, FailReason::ResetFailed, false);
        }
    }

    fn poll(&mut self, out: &mut [VirtioInputEvent]) -> usize {
        // A failed device's queue is nobody's to read.
        if INPUT_LIFECYCLE.state().0 != DriverState::Active {
            return 0;
        }
        let mut count = 0;
        while count < out.len() {
            let Some((head, len)) = self.events.pop_used() else { break };
            let addr = self.events.desc_addr(head);
            let off = addr.wrapping_sub(self.buffers);
            if len != INPUT_EVENT_LEN as u32 || off >= (QUEUE_SIZE * INPUT_EVENT_LEN) as u64 || off % INPUT_EVENT_LEN as u64 != 0 {
                self.recover();
                break;
            }
            // SAFETY: the returned buffer is inside the event page and owned by
            // this consumer until it is posted again below.
            let bytes = unsafe { (mmu::phys_to_virt(addr) as *const [u8; INPUT_EVENT_LEN]).read_volatile() };
            out[count] = VirtioInputEvent::from_le_bytes(bytes);
            count += 1;
            self.events.add_chain(&[DescBuf { addr, len, device_writes: true }]).unwrap();
        }
        if count != 0 {
            virtio::driver_ack_interrupt(&self.bus);
            self.bus.write32(reg::QUEUE_NOTIFY, INPUT_QUEUE_EVENT);
        }
        count
    }
}

fn probe_devices(dtb: &DtbView) -> Result<Option<u64>, HalError> {
    let mut disk = None;
    let mut slots = 0u8;
    let mut result = Ok(());
    dtb.find_node(|node| {
        if !node.is_enabled() || !node.is_compatible("virtio,mmio") { return false; }
        result = (|| {
            let (pa, size) = node.reg(0).ok_or(HalError::InvalidArg)?;
            let index = pa.wrapping_sub(VIRTIO_MMIO_BLK_PHYS) / VIRTIO_MMIO_SLOT_LEN;
            if index >= 7 || pa % VIRTIO_MMIO_SLOT_LEN != 0 || size < VIRTIO_MMIO_SLOT_LEN || slots & (1 << index) != 0 {
                return Err(HalError::InvalidArg);
            }
            slots |= 1 << index;
            let bus = Bus(mmu::map_mmio(pa, VIRTIO_MMIO_SLOT_LEN)?);
            let id = bus.read32(reg::DEVICE_ID);
            if id == 0 { return Ok(()); }
            if !virtio::driver_probe(&bus, id) { return Err(HalError::Unsupported); }
            let intid = dtb.interrupts(node).next().and_then(|spec| spec.gic_intid()).ok_or(HalError::InvalidArg)?;
            match id {
                VIRTIO_ID_BLK => {
                    if disk.replace(bus.0).is_some() { return Err(HalError::AlreadyMapped); }
                    let sectors = u64::from_le_bytes(core::array::from_fn(|i| bus.read_config8(i as u64)));
                    kprintln!("[virtio-blk] {} sectors, IRQ {}", sectors, intid);
                }
                VIRTIO_ID_NET => {
                    let mac: [u8; 6] = core::array::from_fn(|i| bus.read_config8(i as u64));
                    kprintln!("[virtio-net] MAC {:02x?}, IRQ {}", mac, intid);
                }
                VIRTIO_ID_INPUT => {
                    if INPUT.lock().is_some() { return Err(HalError::AlreadyMapped); }
                    let flags = dtb.interrupts(node).next().and_then(|spec| spec.gic_flags()).unwrap_or(4);
                    let trigger = if flags & 0b11 != 0 { Trigger::Edge } else { Trigger::Level };
                    let mmio = [MmioRegion { base: pa, len: VIRTIO_MMIO_SLOT_LEN, width: AccessWidth::Bits32, sharing: Sharing::Exclusive }];
                    let irqs = [IrqSpec { controller: 0, source: intid, trigger, sharing: Sharing::Exclusive }];
                    let desc = DeviceDesc {
                        id: INPUT_DEVICE, parent: None, mmio: &mmio, irqs: &irqs, dma: Some(dma::IDENTITY_WINDOW),
                        power: &[power::PLATFORM], progress: ProgressContract::Interrupt { irq: 0, max_service_ns: 1_000_000 },
                    };
                    drv::plan::<1>("virtio", &[desc]).ok_or(HalError::InvalidArg)?;
                    let route = RouteId(u16::try_from(intid).map_err(|_| HalError::InvalidArg)?);
                    let input = Input::start(bus, route, trigger)?;
                    *INPUT.lock() = Some(input);
                    kprintln!("[virtio-input] event queue ready, IRQ {} routed", intid);
                }
                _ => {}
            }
            Ok(())
        })();
        result.is_err()
    });
    result.map(|()| disk)
}

fn install_display(dtb: &DtbView) -> Result<(), HalError> {
    let Some(fb) = dtb.find_simple_framebuffer() else { return Ok(()) };
    let bytes = u64::from(fb.stride_bytes) * u64::from(fb.height);
    if fb.format == PixelFormat::Unknown || fb.width == 0 || fb.height == 0 || fb.stride_bytes % 4 != 0
        || fb.stride_bytes / 4 < fb.width || bytes > fb.size || fb.phys_base % mmu::PAGE_SIZE != 0
        || fb.phys_base.checked_add(bytes).is_none_or(|end| end > 1 << 32)
    {
        return Err(HalError::InvalidArg);
    }
    let va = mmu::mmio_va(fb.phys_base);
    // Shared RAM, not device registers. Permit ordinary pixel and SIMD stores.
    mmu::map_range(va, fb.phys_base, bytes.next_multiple_of(mmu::PAGE_SIZE), PteFlags::KernelRw)?;
    let info = FramebufferInfo { present: 1, format: fb.format as u32, phys_base: fb.phys_base, size: bytes,
        width: fb.width, height: fb.height, stride_pixels: fb.stride_bytes / 4, bpp: 32 };
    *DISPLAY.lock() = Some((info, va));
    Ok(())
}

fn install_memory(dtb: &DtbView, dtb_pa: u64) -> Result<u64, HalError> {
    let banks = dtb.memory_regions();
    let mut reserved = [
        DtbMemRegion { base: mmu::kernel_pa(), size: mmu::kernel_image_len() },
        DtbMemRegion { base: dtb_pa, size: dtb.total_size() as u64 },
        DtbMemRegion::default(),
    ];
    if let Some((s, e)) = dtb.chosen_initrd() {
        reserved[2] = DtbMemRegion { base: s, size: e - s };
    }
    if banks.dropped != 0 || dtb.reserved_regions().dropped != 0 { return Err(HalError::InvalidArg); }
    for bank in banks.as_slice() {
        if bank.base.checked_add(bank.size).is_none_or(|end| end > 1 << 32) { return Err(HalError::InvalidArg); }
        mmu::map_range(mmu::phys_to_virt(bank.base), bank.base, bank.size, PteFlags::KernelRw)?;
    }
    for (i, range) in reserved.iter().enumerate().filter(|(_, r)| r.size != 0) {
        let end = range.base.checked_add(range.size).ok_or(HalError::InvalidArg)?;
        if !banks.as_slice().iter().any(|b| b.base <= range.base && end <= b.base + b.size)
            || reserved[..i].iter().any(|r| r.base < end && range.base < r.base + r.size) {
            return Err(HalError::InvalidArg);
        }
    }
    let free = dtb.usable_memory(&reserved);
    mmu::mark_hhdm_ready();
    if free.dropped != 0 || mm_heap::init_frames(free.as_slice()) == 0 { return Err(HalError::OutOfMemory); }
    Ok(banks.total_bytes())
}

fn start_cpus(dtb: &DtbView) -> Result<(), HalError> {
    let node = dtb.find_by_compatible("arm,gic-v3").ok_or(HalError::NotFound)?;
    for (index, minimum) in [0x1_0000, 0x2_0000].into_iter().enumerate() {
        let (pa, len) = node.reg(index).ok_or(HalError::InvalidArg)?;
        if len < minimum || pa % mmu::PAGE_SIZE != 0 || pa.checked_add(len).is_none_or(|end| end > 1 << 32) {
            return Err(HalError::InvalidArg);
        }
        mmu::map_mmio(pa, len)?;
    }
    let Some(irq::PlatformIrq::GicV3(gic)) = irq::PlatformIrq::probe(dtb, VA_MMIO_BASE) else {
        return Err(HalError::NotFound);
    };
    psci::register_boot_core();
    irq::install_gic(&gic);
    // SAFETY: the BSP is alone, with DAIF masked and both regions mapped.
    unsafe { gic.init()?; }
    gic.enable(super::TIMER_PPI_INTID);
    sched_arm64::init_bsp();
    timer::arm_tick_ms(4);
    Arm64::enable_irqs();
    let mut online = [None; MAX_CPUS];
    if dtb.collect_cpu_mpidrs(&mut [0; MAX_CPUS]) == 0 { return Err(HalError::InvalidArg); }
    psci::start_secondaries(dtb, &mut online);
    for cpu in online.iter().flatten() {
        if cpu.result.is_err() || !cpu.online { return Err(HalError::Io); }
    }
    kprintln!("[smp] {} CPUs online", psci::online_count());
    Ok(())
}

/// x0 is 8-byte aligned. Entry mapped at most two consecutive 2 MiB blocks
/// for the DTB. Bound all reads by that window before trusting totalsize.
fn tree(pa: u64) -> Result<DtbView<'static>, HalError> {
    let end = ((pa & !0x1f_ffff) + (4 << 20)).min(1 << 32);
    if pa == 0 || pa % 8 != 0 || pa + 40 > end { return Err(HalError::InvalidArg); }
    // SAFETY: the caller supplies the identity-mapped FDT header.
    let len = u32::from_be(unsafe { ((pa + 4) as *const u32).read_volatile() }) as u64;
    if len < 40 || pa + len > end { return Err(HalError::InvalidArg); }
    // SAFETY: the FDT fits the identity window. The DTB is reserved from the allocator.
    DtbView::parse(unsafe { core::slice::from_raw_parts(pa as *const u8, len as usize) })
}

fn boot(dtb_pa: u64, kernel_pa: u64) -> Result<(), HalError> {
    mmu::init_kernel_layout(kernel_pa);
    mmu::map_mmio(UART, mmu::PAGE_SIZE)?;
    uart8250::init(UART);
    timer::init();
    let dtb = tree(dtb_pa)?;
    if !dtb.machine_is("makepad,virt")
        || dtb.top_level("psci").and_then(|n| n.prop("method")).and_then(|p| p.as_str()) != Some("hvc") {
        return Err(HalError::Unsupported);
    }
    psci::init(&dtb);
    let ram = install_memory(&dtb, dtb_pa)?;
    install_display(&dtb)?;
    let disk = probe_devices(&dtb)?;
    start_cpus(&dtb)?;
    pal_arm64::init(ram, 1);
    let Some((start, end)) = dtb.chosen_initrd() else {
        // Idle CPUs also drain the console. Give the BSP sole ownership
        // before writing the last line and powering off the whole VM.
        if psci::online_count() > 1 && !psci::park_secondaries() { return Err(HalError::Io); }
        kprintln!("[virt] kernel boot complete, no JIT initrd");
        return Ok(());
    };

    if let Some(base) = disk {
        boot_store::mount_virt(base)?;
    } else {
        // A direct ELF boot without a disk still needs a writable Store.
        let size = heap_ram_store_bytes(ram) as usize;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| HalError::OutOfMemory)?;
        bytes.resize(size, 0);
        let blocks = (size / STORE_BLOCK_SIZE) as u64;
        let disk = RamDisk { va: bytes.as_mut_ptr() as u64, blocks, _backing: Some(bytes) };
        let store = Store::format(StoreDev::Ram(disk), Box::leak(vec![0; workspace_len(blocks)].into_boxed_slice()))?;
        boot_store::install_store(&mut boot_store::STORE.lock(), store);
    }
    if let Some(name) = dtb.chosen_bootargs().unwrap_or("").split_ascii_whitespace().find_map(|s| s.strip_prefix("app=")) {
        boot_store::with_store(|s| s.put_kv(BOOT_APP_KEY.as_bytes(), name.as_bytes()))?;
    }

    // Every CPU has left its identity trampoline. Clear those low 2 MiB blocks
    // before installing the resident ELF at 1 GiB. Keep the table pages in place.
    // SAFETY: the BSP alone owns these bootstrap maps. No low address or DTB
    // reference is used past this point, and no user thread has been started.
    unsafe {
        let tables = ptr::addr_of_mut!((*mmu::BOOT_TABLES.get()).l2_lo);
        for slot in (*tables).iter_mut().flatten() {
            if *slot & 3 == 1 { ptr::write_volatile(slot, 0); }
        }
    }
    mmu::tlbi_all_el1is();
    // SAFETY: install_memory reserved and mapped this full range, disjoint
    // from the kernel and allocator. The ELF is immutable during the load.
    let elf = unsafe { core::slice::from_raw_parts(mmu::phys_to_virt(start) as *const u8, (end - start) as usize) };
    if let Err(why) = jit_image_load::start_jit_host_from_bytes(elf, [0; 32], "initrd", jit_image_load::Splash::Off) {
        kprintln!("[virt] {why}");
        return Err(HalError::Corrupt);
    }
    sched_arm64::idle_loop()
}

/// High-half entry from the common arm64 Image trampoline, after VBAR and SP are valid.
#[no_mangle]
pub extern "C" fn arm64_virt_boot(dtb_pa: u64, kernel_pa: u64) -> ! {
    if let Err(e) = boot(dtb_pa, kernel_pa) { kprintln!("[virt] cannot start: {:?}", e); }
    uart8250::try_drain(usize::MAX);
    psci::system_off()
}
