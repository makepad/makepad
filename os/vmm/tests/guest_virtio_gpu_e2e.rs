//! The guest driver (`makepad_os_core::virtio::gpu`) against the VMM's PCI function, in one
//! process: config space, BARs, guest RAM and the real virtqueues (`DriverQueue`).

use makepad_os_core::arm64::{ImageHeader, IMAGE_FLAGS_4K_ANYWHERE};
use makepad_os_core::dtb::DtbView;
use makepad_os_core::hv::{HvSharedFrame, VcpuExitReason, VcpuRunState, VCPU_ARM64_VIRQ};
use makepad_os_core::virtio::{gpu, DescBuf, DriverQueue, QUEUE_AVAIL_OFFSET, QUEUE_DESC_OFFSET, QUEUE_SIZE, QUEUE_USED_OFFSET};
use makepad_os_vmm::arm64::pci::{Stage2, Stage2Shm, ECAM_BASE, GPU_CONFIG, GRANULE, INTX, MMIO_BASE};
use makepad_os_vmm::boot_linux_arm64::{GpuMachine, GICD_BASE, RAM_BASE};
use makepad_os_vmm::guest_mem::{GuestMemory, RamBacking, RamLayout};
use makepad_os_vmm::machine::{LinuxDevices, LinuxMachineArm64, LinuxVmConfig, VcpuStep};
use makepad_os_vmm::pci::PCI_WINDOW;
use makepad_os_vmm::venus::VenusBackend;
use makepad_os_vmm::virtio_gpu::{PinnedFrames, SharedBlob, EmulatedShm, GpuError, ScanoutFrame, ScanoutSink, VirtioGpu};
use makepad_os_vmm::virtio_gpu_pci::VirtioGpuPci;
use makepad_os_vmm::{HvBackendKind, MockHypervisor};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const RAM_LEN: usize = 0x20_0000;
const DMA: u64 = 0x10_0000;
const PIXELS: u64 = 0x12_0000;

#[repr(C, align(4096))]
#[derive(Clone, Copy)]
struct Page([u8; 4096]);

/// Guest RAM that both halves reach: the device through `RamBacking`, the driver's queues
/// through the pointer, as they do in a machine.
struct Ram(*mut Page);

// SAFETY: the allocation is never freed, and every access is volatile.
unsafe impl Send for Ram {}
unsafe impl Sync for Ram {}

impl Ram {
    fn ptr(&self, offset: usize, len: usize) -> *mut u8 {
        assert!(offset.checked_add(len).is_some_and(|end| end <= RAM_LEN));
        // SAFETY: inside the allocation, as just checked.
        unsafe { self.0.cast::<u8>().add(offset) }
    }
    fn copy_out(&self, offset: usize, dst: &mut [u8]) {
        let from = self.ptr(offset, dst.len());
        for (i, byte) in dst.iter_mut().enumerate() {
            // SAFETY: `i` is below the checked length.
            *byte = unsafe { from.add(i).read_volatile() };
        }
    }
    fn copy_in(&self, offset: usize, src: &[u8]) {
        let to = self.ptr(offset, src.len());
        for (i, &byte) in src.iter().enumerate() {
            // SAFETY: as in `copy_out`.
            unsafe { to.add(i).write_volatile(byte) };
        }
    }
}

impl RamBacking for Ram {
    fn len(&self) -> usize { RAM_LEN }
    fn read(&self, offset: usize, dst: &mut [u8]) { self.copy_out(offset, dst) }
    fn write(&self, offset: usize, src: &[u8]) { self.copy_in(offset, src) }
    fn fill(&self, offset: usize, len: usize, byte: u8) { self.copy_in(offset, &vec![byte; len]) }
}

struct Machine {
    pci: VirtioGpuPci,
    ram: Ram,
    queues: [DriverQueue; 2],
    started: Instant,
}

impl gpu::Bus for Machine {
    fn config_read32(&mut self, offset: u16) -> u32 { self.pci.config_dword(offset.into()) }
    fn config_write32(&mut self, offset: u16, value: u32) { self.pci.config_write(offset.into(), 4, value) }
    fn map_bar(&mut self, bar: u8) -> bool { matches!(bar, 0 | 2 | 4) }
    fn read(&mut self, bar: u8, offset: u64, width: u8) -> u32 {
        let base = self.bar(bar);
        self.pci.mmio_read(base + offset, width) as u32
    }
    fn write(&mut self, bar: u8, offset: u64, width: u8, value: u32) {
        let base = self.bar(bar);
        self.pci.mmio_write(base + offset, width, value.into())
    }
    fn dma_address(&self) -> u64 { DMA }
    fn dma_write(&mut self, offset: usize, data: &[u8]) { self.ram.copy_in(DMA as usize + offset, data) }
    fn dma_read(&mut self, offset: usize, out: &mut [u8]) { self.ram.copy_out(DMA as usize + offset, out) }
    fn queue_size(&self) -> u16 { QUEUE_SIZE as u16 }
    fn queue_areas(&self) -> [u64; 3] { [QUEUE_DESC_OFFSET as u64, QUEUE_AVAIL_OFFSET as u64, QUEUE_USED_OFFSET as u64] }
    fn add_chain(&mut self, queue: usize, request: (u64, u32), response: (u64, u32)) -> Option<u16> {
        self.queues[queue].add_chain(&[
            DescBuf { addr: request.0, len: request.1, device_writes: false },
            DescBuf { addr: response.0, len: response.1, device_writes: true },
        ])
    }
    fn pop_used(&mut self, queue: usize) -> Option<(u16, u32)> { self.queues[queue].pop_used() }
    fn now_ns(&self) -> u64 { self.started.elapsed().as_nanos() as u64 }
    fn relax(&mut self) {
        // The VMM's event loop: Venus decodes and retires on its own threads.
        std::thread::yield_now();
        self.pci.poll();
    }
}

impl Machine {
    fn bar(&self, bar: u8) -> u64 {
        let low = 0x10 + 4 * u32::from(bar);
        u64::from(self.pci.config_dword(low) & !15) | u64::from(self.pci.config_dword(low + 4)) << 32
    }
}

fn machine(backend: VenusBackend) -> Machine {
    let ram = Box::leak(vec![Page([0; 4096]); RAM_LEN / 4096].into_boxed_slice()).as_mut_ptr();
    let mut mem = GuestMemory::new();
    mem.add_slot(0, Box::new(Ram(ram)) as Box<dyn RamBacking>).unwrap();
    let device = VirtioGpu::new(Box::new(backend), Box::new(EmulatedShm));
    let layout = RamLayout { low_end: RAM_LEN as u64, high_len: 0 };
    let pci = VirtioGpuPci::new(device, &mut mem, layout, 48).unwrap();
    let ram = Ram(ram);
    // SAFETY: two zeroed, page-aligned pages of guest RAM that only these queues and the
    // device use.
    let queues = [0, 1].map(|q| unsafe { DriverQueue::bind(ram.ptr(DMA as usize + q * gpu::QUEUE_PAGE, gpu::QUEUE_PAGE)) });
    Machine { pci, ram, queues, started: Instant::now() }
}

#[derive(Default)]
struct Sink(Mutex<Vec<Vec<u8>>>);

impl ScanoutSink for Sink {
    fn present(&self, frame: ScanoutFrame) {
        let mut pixels = vec![0; (frame.height * frame.stride) as usize];
        frame.blob.read(frame.offset, &mut pixels).unwrap();
        self.0.lock().unwrap().push(pixels);
    }
    fn blank(&self) {}
}

fn start(machine: Machine) -> gpu::Driver<Machine> {
    gpu::Driver::start(machine).map_err(|(e, _)| e).unwrap()
}

#[test]
fn scanout_reaches_the_host() {
    let mut m = machine(VenusBackend::soft(1 << 20));
    assert!(m.pci.set_display_mode(64, 64, 60));
    let sink = Arc::new(Sink::default());
    m.pci.set_scanout_sink(Some(sink.clone()));
    let image: Vec<u8> = (0..64 * 64 * 4).map(|i| (i % 251) as u8).collect();
    m.ram.copy_in(PIXELS as usize, &image);
    let mut driver = start(m);
    let info = driver.display_info().unwrap();
    assert_eq!((info.width, info.height, info.enabled), (64, 64, true));
    let rect = gpu::Rect { x: 0, y: 0, width: 64, height: 64 };
    driver.create_2d(1, gpu::FORMAT_B8G8R8X8, 64, 64).unwrap();
    // Two pieces that split a row, as a fragmented allocation would.
    driver.attach_backing(1, &[
        gpu::MemEntry { addr: PIXELS, len: 100 },
        gpu::MemEntry { addr: PIXELS + 100, len: 64 * 64 * 4 - 100 },
    ]).unwrap();
    driver.set_scanout(1, rect).unwrap();
    driver.transfer_to_host_2d(1, rect, 64).unwrap();
    driver.flush(1, rect).unwrap();
    assert_eq!(*sink.0.lock().unwrap(), [image]);
    driver.cursor(3, 4, None).unwrap();
    assert_eq!(driver.unref(9), Err(gpu::Error::Device(0x1203)));
    driver.set_scanout(0, rect).unwrap();
    driver.unref(1).unwrap();
    assert!(driver.reset());
    assert_eq!(driver.display_info(), Err(gpu::Error::Dead));
}

#[test]
fn venus_ring_answers_a_command_sent_through_submit_3d() {
    venus_ring(start(machine(VenusBackend::soft(1 << 20))), 4096);
}

fn venus_ring<B: gpu::Bus>(mut driver: gpu::Driver<B>, page: u64) {
    const CTX: u32 = 1;
    const RING: [u32; 2] = [7, 0];
    assert_ne!(driver.features() & gpu::F_RESOURCE_BLOB, 0);
    assert!(driver.venus().unwrap());
    driver.ctx_create(CTX, gpu::CAPSET_VENUS).unwrap();
    // An empty stream is a fence alone: what the JIT image's probe sends.
    driver.submit_3d(CTX, &[]).unwrap();
    // Resource 1 holds the ring, resource 2 the replies; both are host blobs in the aperture.
    for resource in [1, 2] {
        driver.create_blob(CTX, resource, gpu::BLOB_MEM_HOST3D, gpu::BLOB_FLAG_MAPPABLE, 0, page, &[]).unwrap();
        if page > 4096 && resource == 1 {
            assert_eq!(driver.map_blob(resource, 4096), Err(gpu::Error::Device(0x1205)));
            // A BAR outside the advertised PCI range cannot steer a Stage-2 map.
            let high = driver.bus().config_read32(0x24);
            driver.bus().config_write32(0x24, high + 1);
            assert_eq!(driver.map_blob(resource, 0), Err(gpu::Error::Device(0x1205)));
            driver.bus().config_write32(0x24, high);
        }
        assert_eq!(driver.map_blob(resource, u64::from(resource - 1) * page), Ok(1));
    }
    // Ring layout: head, tail and status words, then a 2 KiB buffer.
    let (head, tail, buffer) = (0, 64, 192u64);
    let words = |words: &[u32]| words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
    // vkCreateRingMESA: id, create info (no chain, no flags, resource 1), offset, size,
    // idle timeout, then head, tail, status, buffer, buffer size, extra, extra size.
    let mut create = words(&[188, 0, RING[0], RING[1], 1, 0, 1_000_384_000, 0, 0, 0, 1]);
    for n in [0, 4096, 0, head, tail, 128, buffer, 2048, 2240, 4] {
        create.extend_from_slice(&u64::to_le_bytes(n));
    }
    driver.submit_3d(CTX, &create).unwrap();
    // vkSetReplyCommandStreamMESA (resource 2), then vkEnumerateInstanceVersion.
    let commands = [178, 0, 1, 0, 2, 0, 0, 4096, 0, 137, 1, 1, 0];
    for (i, word) in commands.iter().enumerate() {
        driver.shm_write32(buffer + 4 * i as u64, *word).unwrap();
    }
    let end = 4 * commands.len() as u32;
    driver.shm_write32(tail, end).unwrap();
    // vkNotifyRingMESA, then vkWaitRingSeqnoMESA: the fence retires once the ring got there.
    let mut kick = words(&[190, 0, RING[0], RING[1], end, 0, 253, 0, RING[0], RING[1]]);
    kick.extend_from_slice(&u64::from(end).to_le_bytes());
    driver.submit_3d(CTX, &kick).unwrap();
    assert_eq!(driver.shm_read32(head), Ok(end));
    let reply: Vec<u32> = (0..5).map(|i| driver.shm_read32(page + 4 * i).unwrap()).collect();
    assert_eq!(reply, [137, 0, 1, 0, 0x0040_1000]);
    for resource in [1, 2] {
        driver.unmap_blob(resource).unwrap();
        assert_eq!(driver.shm_read32(u64::from(resource - 1) * page), Ok(u32::MAX));
        driver.unref(resource).unwrap();
    }
    driver.ctx_destroy(CTX).unwrap();
    assert_eq!(driver.submit_3d(CTX, &[]), Err(gpu::Error::Device(0x1204)));
}

/// Guest accesses go through actual vCPU exits. Use the MockHypervisor's
/// non-contiguous RAM for queues, as on a machine with CoW guest memory.
struct ArmBus {
    vm: GpuMachine,
    hv: MockHypervisor,
    started: Instant,
    consumed: [u16; 2],
}

impl ArmBus {
    fn step(&mut self, exit: VcpuRunState) {
        self.hv.push_exit(0, exit);
        let now = self.started.elapsed().as_nanos() as u64;
        assert_eq!(self.vm.run_vcpu_once(&mut self.hv, 0, now), Ok(VcpuStep::Continue));
    }

    fn mmio(&mut self, at: u64, size: u8, write: Option<u64>) -> u64 {
        let reason = if write.is_some() { VcpuExitReason::MmioWrite } else { VcpuExitReason::MmioRead };
        self.step(VcpuRunState {
            exit_reason: reason as u32, gpa_or_port: at, access_size: size, data: write.unwrap_or(0), ..Default::default()
        });
        if write.is_some() { return 0 }
        self.step(VcpuRunState { exit_reason: VcpuExitReason::Interrupted as u32, ..Default::default() });
        let entry = self.hv.vcpus[0].entries.last().unwrap();
        assert_eq!(entry.complete_pending, 1);
        entry.data
    }

    fn bar(&mut self, bar: u8) -> u64 {
        use gpu::Bus;
        let low = 0x10 + 4 * u16::from(bar);
        let addr = u64::from(self.config_read32(low) & !15) | u64::from(self.config_read32(low + 4)) << 32;
        if bar == 4 { addr } else { MMIO_BASE + (addr - PCI_WINDOW.start) }
    }
}

impl gpu::Bus for ArmBus {
    fn config_read32(&mut self, offset: u16) -> u32 {
        self.mmio(GPU_CONFIG + u64::from(offset), 4, None) as u32
    }
    fn config_write32(&mut self, offset: u16, value: u32) {
        self.mmio(GPU_CONFIG + u64::from(offset), 4, Some(value.into()));
    }
    fn map_bar(&mut self, bar: u8) -> bool { matches!(bar, 0 | 2 | 4) }
    fn read(&mut self, bar: u8, offset: u64, width: u8) -> u32 {
        let base = self.bar(bar);
        self.mmio(base + offset, width, None) as u32
    }
    fn write(&mut self, bar: u8, offset: u64, width: u8, value: u32) {
        let base = self.bar(bar);
        self.mmio(base + offset, width, Some(value.into()));
    }
    fn dma_address(&self) -> u64 { RAM_BASE + DMA }
    fn dma_write(&mut self, offset: usize, data: &[u8]) {
        self.vm.machine.mem.write_bytes(RAM_BASE + DMA + offset as u64, data).unwrap();
    }
    fn dma_read(&mut self, offset: usize, out: &mut [u8]) {
        self.vm.machine.mem.read_bytes(RAM_BASE + DMA + offset as u64, out).unwrap();
    }
    // The guest driver has just one request in flight per queue.
    fn queue_size(&self) -> u16 { 2 }
    fn queue_areas(&self) -> [u64; 3] { [0, QUEUE_AVAIL_OFFSET as u64, QUEUE_USED_OFFSET as u64] }
    fn add_chain(&mut self, queue: usize, request: (u64, u32), response: (u64, u32)) -> Option<u16> {
        let desc = self.dma_address() + (queue * gpu::QUEUE_PAGE) as u64;
        let avail = desc + QUEUE_AVAIL_OFFSET as u64;
        let mem = &mut self.vm.machine.mem;
        for (addr, (buf, len), flags, next) in [(desc, request, 1, 1), (desc + 16, response, 2, 0)] {
            mem.write_u64(addr, buf).unwrap();
            mem.write_u32(addr + 8, len).unwrap();
            mem.write_u16(addr + 12, flags).unwrap();
            mem.write_u16(addr + 14, next).unwrap();
        }
        let index = self.consumed[queue];
        mem.write_u16(avail + 4 + 2 * u64::from(index % 2), 0).unwrap();
        mem.write_u16(avail + 2, index.wrapping_add(1)).unwrap();
        Some(0)
    }
    fn pop_used(&mut self, queue: usize) -> Option<(u16, u32)> {
        let used = self.dma_address() + (queue * gpu::QUEUE_PAGE + QUEUE_USED_OFFSET) as u64;
        let index = self.consumed[queue];
        let mem = &self.vm.machine.mem;
        if mem.read_u16(used + 2).unwrap() == index { return None }
        let entry = used + 4 + 8 * u64::from(index % 2);
        let result = (mem.read_u32(entry).unwrap() as u16, mem.read_u32(entry + 4).unwrap());
        self.consumed[queue] = index.wrapping_add(1);
        if index == 0 {
            self.config_write32(4, 0x406);
            assert_eq!(self.vm.machine.gic.pending(0), None);
            self.config_write32(4, 6);
        }
        assert_eq!(self.vm.machine.gic.pending(0), Some(INTX));
        assert_eq!(self.mmio(MMIO_BASE + 0x1000, 1, None), 1);
        let entries = &self.hv.vcpus[0].entries;
        assert_ne!(entries[entries.len() - 2].request_irq_window & VCPU_ARM64_VIRQ, 0);
        assert_eq!(self.vm.machine.gic.pending(0), None);
        Some(result)
    }
    fn now_ns(&self) -> u64 { self.started.elapsed().as_nanos() as u64 }
    fn relax(&mut self) {
        std::thread::yield_now();
        self.step(VcpuRunState { exit_reason: VcpuExitReason::Interrupted as u32, ..Default::default() });
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Mapping {
    Map(u64),
    Remove(u64, u64),
    Flush,
}

#[derive(Clone, Default)]
struct TestStage2 {
    events: Arc<Mutex<Vec<Mapping>>>,
    used: Arc<AtomicU64>,
    frames: Arc<Mutex<Vec<std::sync::Weak<Frame>>>>,
}

#[repr(align(16384))]
struct Frame([AtomicU32; 4096]);

struct Pin(HvSharedFrame, Arc<Frame>, TestStage2);

impl PinnedFrames for Pin {
    fn count(&self) -> usize { 1 }
    fn frame(&self, index: usize) -> (&HvSharedFrame, &[AtomicU32]) {
        assert_eq!(index, 0);
        (&self.0, &self.1.0)
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        let events = self.2.events.lock().unwrap();
        assert_eq!(events.last(), Some(&Mapping::Flush));
        // A ring head or a reply was written directly to this frame.
        assert_ne!(self.1.0[0].load(Ordering::Acquire), 0);
        self.2.used.fetch_sub(GRANULE, Ordering::AcqRel);
    }
}

impl Stage2 for TestStage2 {
    fn map_wb_rw_xn(&mut self, ipa: u64, frame: &HvSharedFrame) -> Result<(), GpuError> {
        assert_eq!(frame.pa % GRANULE, 0);
        assert_eq!(frame.host_va, frame.pa);
        assert_eq!(frame.len, GRANULE);
        let words = self.frames.lock().unwrap().iter().filter_map(|f| f.upgrade())
            .find(|f| f.0.as_ptr() as u64 == frame.pa).unwrap();
        for page in words.0.chunks_exact(1024) {
            assert_eq!(std::mem::size_of_val(page), 4096);
            assert!(page.iter().all(|word| word.load(Ordering::Relaxed) == 0));
        }
        self.events.lock().unwrap().push(Mapping::Map(ipa));
        Ok(())
    }
    fn unmap(&mut self, ipa: u64, len: u64) { self.events.lock().unwrap().push(Mapping::Remove(ipa, len)); }
    fn shootdown(&mut self) { self.events.lock().unwrap().push(Mapping::Flush); }
}

#[test]
fn arm64_linux_ecam_intx_and_venus_with_16k_blob_mappings() {
    arm64_venus(false);
}

#[test]
fn arm64_venus_after_empty_pci_template_restore() {
    arm64_venus(true);
}

fn arm64_venus(delayed: bool) {
    use gpu::Bus;
    use Mapping::*;
    let mut hv = MockHypervisor::new(1);
    hv.caps.backend = HvBackendKind::Arm64El2 as u32;
    hv.caps.phys_addr_bits = 36;
    let mappings = TestStage2::default();
    let pins = mappings.clone();
    let venus = VenusBackend::new_shared(move |_, _| {
        use makepad_os_gpu_exec::soft::{MockIsaBackend, SoftContext};
        let pins = pins.clone();
        Ok((SoftContext::new(1 << 20), Arc::new(MockIsaBackend), Arc::new(move |len| {
            let frame = Arc::new(Frame([const { AtomicU32::new(0) }; 4096]));
            pins.frames.lock().unwrap().push(Arc::downgrade(&frame));
            pins.used.fetch_add(len, Ordering::AcqRel);
            let pa = frame.0.as_ptr() as u64;
            SharedBlob::pinned(Pin(HvSharedFrame { token: pa, host_va: pa, pa, ipa: 0, len }, frame, pins.clone()))
        })))
    });
    let gpu = VirtioGpu::with_shared_budget(Box::new(venus), Box::new(Stage2Shm::new(mappings.clone())),
        2 * GRANULE, mappings.used.clone());
    let kernel = ImageHeader { code0: 0, text_offset: 0, image_size: 3 << 20, flags: IMAGE_FLAGS_4K_ANYWHERE }.encode();
    let cfg = LinuxVmConfig { ram_bytes: if delayed { 256 << 20 } else { 6 << 30 }, ..Default::default() };
    let vm = if delayed {
        let machine = LinuxMachineArm64::new_with_pcie(&mut hv, &cfg, &kernel, Some(b"initrd"), LinuxDevices::default(),
            24_000_000, Arc::default()).unwrap();
        let mut empty = ArmBus { vm: GpuMachine { machine }, hv, started: Instant::now(), consumed: [0; 2] };
        assert_eq!(empty.config_read32(0), u32::MAX);
        let dtb = empty.hv.vcpus[0].regs_arm64.x[0];
        let mut before = vec![0; 16384];
        empty.vm.machine.mem.read_bytes(dtb, &mut before).unwrap();
        let (bus, mut cpus) = empty.vm.machine.into_smp(&mut empty.hv).unwrap();
        bus.quiesce();
        let state = bus.save_state(&mut cpus, 0).unwrap();
        drop(cpus);
        drop(bus);
        hv = empty.hv.freeze_mock().spawn_mock();
        let mut machine = LinuxMachineArm64::restore(&mut hv, &state, LinuxDevices::default(), 24_000_000).unwrap();
        machine.attach_gpu(&mut hv, gpu).unwrap();
        let mut after = vec![0; before.len()];
        machine.mem.read_bytes(dtb, &mut after).unwrap();
        assert_eq!(before, after, "late attachment must leave the running kernel's DTB untouched");
        GpuMachine { machine }
    } else {
        GpuMachine::new(&mut hv, &cfg, &kernel, Some(b"initrd"), LinuxDevices::default(),
            24_000_000, Arc::default(), gpu).unwrap()
    };
    let mut bus = ArmBus { vm, hv, started: Instant::now(), consumed: [0; 2] };
    let dtb = bus.hv.vcpus[0].regs_arm64.x[0];
    let mut bytes = vec![0; 16384];
    bus.vm.machine.mem.read_bytes(dtb, &mut bytes).unwrap();
    let tree = DtbView::parse(&bytes).unwrap();
    assert_eq!(tree.memory_regions().total_bytes(), cfg.ram_bytes);
    assert_eq!(tree.chosen_initrd(), Some((dtb + (2 << 20), dtb + (2 << 20) + 6)));
    let pci = tree.find_by_compatible("pci-host-ecam-generic").unwrap();
    assert_eq!(pci.reg(0), Some((ECAM_BASE, 1 << 20)));
    assert!(pci.prop("dma-coherent").is_some());
    let cells = |name| pci.prop(name).unwrap().value.chunks_exact(4)
        .map(|w| u32::from_be_bytes(w.try_into().unwrap())).collect::<Vec<_>>();
    assert_eq!(cells("bus-range"), [0, 0]);
    assert_eq!(cells("ranges"), [
        0x0200_0000, 0, 0xc000_0000, 0, 0x1000_0000, 0, 0x1000_0000,
        0x4300_0000, 2, 0, 2, 0, 1, 0,
    ]);
    assert_eq!(cells("interrupt-map-mask"), [0xf800, 0, 0, 7]);
    assert_eq!(cells("interrupt-map"), [1 << 11, 0, 0, 1, 1, 0, INTX - 32, 4]);

    assert_eq!(bus.mmio(ECAM_BASE, 4, None), u64::from(u32::MAX));
    assert_eq!(bus.mmio(GPU_CONFIG + 0x1000, 2, None), u64::from(u16::MAX));
    assert_eq!(bus.mmio(GPU_CONFIG, 2, None), 0x1af4);
    assert_eq!(bus.mmio(GPU_CONFIG + 2, 2, None), 0x1050);
    assert_eq!(bus.mmio(GPU_CONFIG + 0x3d, 1, None), 1);
    assert_eq!(bus.config_read32(0x34), 0x4c);
    bus.config_write32(0x40, u32::MAX);
    assert_eq!(bus.config_read32(0x40), 0);
    assert_eq!(bus.bar(0), MMIO_BASE);
    let shm = bus.bar(4);
    assert_eq!(shm, 8 << 30);
    assert!(!bus.vm.machine.mem.contains(shm, 4));
    for (bar, mask) in [(0x10, 0xffff_c004), (0x18, 0xffff_e004), (0x20, 12)] {
        let orig = bus.config_read32(bar);
        bus.config_write32(bar, u32::MAX);
        assert_eq!(bus.config_read32(bar), mask);
        bus.config_write32(bar, orig);
    }
    // Check negotiated alignment, then let the guest driver reset and re-negotiate.
    bus.config_write32(4, 6);
    bus.write(0, 12, 4, (1 << 5) | gpu::F_RESOURCE_BLOB as u32);
    assert_eq!(bus.read(0, 0x2010, 4), GRANULE as u32);
    assert_eq!(bus.read(0, 0x2011, 1), GRANULE as u32 >> 8);
    bus.config_write32(0x94, 0);
    bus.config_write32(0x98, 0x2011);
    bus.config_write32(0x9c, 1);
    assert_eq!(bus.config_read32(0xa0), GRANULE as u32 >> 8);

    let gic = &mut bus.vm.machine.gic;
    gic.mmio(GICD_BASE, 4, Some(0x12));
    gic.mmio(GICD_BASE + 0x84, 4, Some(1 << (INTX - 32)));
    gic.mmio(GICD_BASE + 0x104, 4, Some(1 << (INTX - 32)));
    let icc = |n: u64, m: u64, op: u64| (3 << 20) | (op << 17) | (n << 10) | (m << 1);
    gic.sysreg(0, icc(4, 6, 0), 0xf0);
    gic.sysreg(0, icc(12, 12, 7), 1);
    venus_ring(gpu::Driver::start(bus).map_err(|(err, _)| err).unwrap(), GRANULE);
    assert_eq!(mappings.used.load(Ordering::Acquire), 0);
    assert!(mappings.frames.lock().unwrap().iter().all(|f| f.upgrade().is_none()));
    assert_eq!(*mappings.events.lock().unwrap(), [
        Map(shm), Map(shm + GRANULE), Remove(shm, GRANULE), Flush, Remove(shm + GRANULE, GRANULE), Flush,
    ]);
}
