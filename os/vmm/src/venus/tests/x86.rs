//! A private host-visible BAR on a restored x86 build guest.
use super::*;
use crate::boot_linux::{tests::bzimage, ACPI_DSDT_GPA};
use crate::machine::{LinuxDevices, LinuxMachine, LinuxVmConfig};
use crate::virtio_gpu::{CacheMode, PinnedFrames, ShmMapper, ShmSlot, VirtioGpu, X86Shm, SHM_SIZE};
use crate::{HvSharedFrame, MockHypervisor, SnapError, VmFrames, VmmError};
use makepad_os_core::hv::{HvBackendKind, HV_FEAT_SHARED_FRAME};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64};

const BAR: u64 = 8 << 30;

#[repr(align(4096))]
struct Page([AtomicU32; 1024]);

#[derive(Default)]
struct Frames {
    pins: Mutex<HashMap<u64, Arc<Page>>>,
    mapped: Mutex<BTreeMap<u64, Arc<Page>>>,
    used: Arc<AtomicU64>,
    refuse: AtomicU64,
    fail_revoke: AtomicBool,
    fault: AtomicI32,
}

struct Pins(Arc<Frames>, Vec<(HvSharedFrame, Arc<Page>)>);

impl PinnedFrames for Pins {
    fn count(&self) -> usize { self.1.len() }
    fn frame(&self, index: usize) -> (&HvSharedFrame, &[AtomicU32]) {
        let (pin, page) = &self.1[index];
        (pin, &page.0)
    }
}

impl Drop for Pins {
    fn drop(&mut self) {
        for (pin, _) in &self.1 {
            if self.0.free(pin).is_err() { assert!(self.0.faulted()); }
        }
    }
}

impl Frames {
    fn pins(self: &Arc<Self>, count: usize) -> Pins {
        Pins(self.clone(), (0..count).map(|_| {
            let pin = self.allocate().unwrap();
            let page = self.pins.lock().unwrap()[&pin.token].clone();
            (pin, page)
        }).collect())
    }
}

impl VmFrames for Frames {
    fn allocate(&self) -> std::result::Result<HvSharedFrame, VmmError> {
        let page = Arc::new(Page([const { AtomicU32::new(0) }; 1024]));
        let pa = page.0.as_ptr() as u64;
        let token = pa / PAGE;
        assert!(self.pins.lock().unwrap().insert(token, page).is_none());
        self.used.fetch_add(PAGE, Ordering::Relaxed);
        Ok(HvSharedFrame { token, host_va: pa, pa, ipa: 0, len: PAGE })
    }

    fn import(&self, gpa: u64, pin: &HvSharedFrame) -> std::result::Result<(), VmmError> {
        assert!((BAR..BAR + SHM_SIZE).contains(&gpa) && gpa % PAGE == 0);
        if self.refuse.load(Ordering::Acquire) == gpa { return Err(VmmError::Hv(-12)) }
        let page = self.pins.lock().unwrap().get(&pin.token).cloned().ok_or(VmmError::Hv(-22))?;
        assert_eq!(page.0.as_ptr() as u64, pin.host_va);
        let mut mapped = self.mapped.lock().unwrap();
        if mapped.contains_key(&gpa) { return Err(VmmError::Hv(-17)) }
        mapped.insert(gpa, page);
        Ok(())
    }

    fn revoke(&self, gpa: u64, len: u64) -> std::result::Result<(), VmmError> {
        if self.fail_revoke.load(Ordering::Acquire) { return Err(VmmError::Hv(-5)) }
        let mut mapped = self.mapped.lock().unwrap();
        for at in (gpa..gpa + len).step_by(PAGE as usize) {
            assert!(mapped.remove(&at).is_some());
        }
        Ok(())
    }

    fn free(&self, pin: &HvSharedFrame) -> std::result::Result<(), VmmError> {
        let mut pins = self.pins.lock().unwrap();
        let page = &pins[&pin.token];
        if self.mapped.lock().unwrap().values().any(|p| Arc::ptr_eq(page, p)) {
            return Err(VmmError::Hv(-16))
        }
        pins.remove(&pin.token);
        self.used.fetch_sub(PAGE, Ordering::Relaxed);
        Ok(())
    }

    fn faulted(&self) -> bool { self.fault.load(Ordering::Acquire) != 0 }
    fn record_fault(&self, rc: i32) { self.fault.store(rc, Ordering::Release); }
}

#[test]
fn x86_bar_checks_frame_shape_ownership_and_failed_shootdown() {
    let vm = Arc::new(Frames::default());
    let mut mapper = X86Shm { vm: vm.clone(), base: BAR };
    let mut mixed = vm.pins(2);
    mixed.1[1].0.len = FRAME_SIZE;
    assert!(matches!(SharedBlob::pinned(mixed), Err(DeviceError::InvalidParameter)));
    let mut short = vm.pins(1);
    short.1[0].0.len = FRAME_SIZE;
    assert!(matches!(SharedBlob::pinned(short), Err(DeviceError::InvalidParameter)));
    assert!(matches!(SharedBlob::pinned(vm.pins(0)), Err(DeviceError::InvalidParameter)));
    assert_eq!(vm.used.load(Ordering::Relaxed), 0);

    let blob = SharedBlob::pinned(vm.pins(2)).unwrap();
    assert_eq!(blob.len(), 2 * PAGE);
    assert_ne!(blob.frame(0).unwrap().token, blob.frame(PAGE).unwrap().token);
    assert!(blob.frame(PAGE - 1).is_err() && blob.frame(2 * PAGE).is_err());
    blob.write(PAGE - 2, &[1, 2, 3, 4]).unwrap();
    assert_eq!(blob.word(PAGE - 4).unwrap().load(Ordering::Acquire), 0x0201_0000);
    assert_eq!(blob.word(PAGE).unwrap().load(Ordering::Acquire), 0x0403);
    let slot = ShmSlot { gpa: BAR, offset: 0, len: blob.len() };
    for bad in [
        ShmSlot { offset: 1, gpa: BAR + 1, ..slot },
        ShmSlot { gpa: BAR + SHM_SIZE, ..slot },
        ShmSlot { len: PAGE, ..slot },
        ShmSlot { gpa: BAR + SHM_SIZE - PAGE, offset: SHM_SIZE - PAGE, ..slot },
    ] {
        assert_eq!(mapper.map(bad, &blob), Err(DeviceError::InvalidParameter));
    }
    let foreign = Arc::new(Frames::default());
    let other = SharedBlob::pinned(foreign.pins(2)).unwrap();
    assert_eq!(mapper.map(slot, &other), Err(DeviceError::InvalidResource));
    assert_eq!(mapper.map(slot, &SharedBlob::new(slot.len).unwrap()), Err(DeviceError::InvalidResource));
    let mut invalid = vm.pins(2);
    invalid.1[1].0.host_va += PAGE;
    assert_eq!(mapper.map(slot, &SharedBlob::pinned(invalid).unwrap()), Err(DeviceError::InvalidResource));
    assert!(vm.mapped.lock().unwrap().is_empty() && !vm.faulted());
    let four = SharedBlob::pinned(foreign.pins(4)).unwrap();
    assert_eq!(ShmSlot { len: FRAME_SIZE, ..slot }.check(&four, FRAME_SIZE), Err(DeviceError::InvalidParameter));
    let mut other_mapper = X86Shm { vm: foreign.clone(), base: BAR };
    other_mapper.unmap(ShmSlot { gpa: BAR + SHM_SIZE, ..slot });
    assert_eq!(foreign.fault.load(Ordering::Acquire), -22);
    vm.refuse.store(BAR + PAGE, Ordering::Release);
    assert_eq!(mapper.map(slot, &blob), Err(DeviceError::OutOfMemory));
    assert!(vm.mapped.lock().unwrap().is_empty() && !vm.faulted());
    vm.refuse.store(0, Ordering::Release);
    assert_eq!(mapper.map(slot, &blob), Ok(CacheMode::Cached));
    assert_eq!(vm.mapped.lock().unwrap().len(), 2);
    mapper.unmap(slot);
    assert!(vm.mapped.lock().unwrap().is_empty());

    vm.refuse.store(BAR + PAGE, Ordering::Release);
    vm.fail_revoke.store(true, Ordering::Release);
    assert_eq!(mapper.map(slot, &blob), Err(DeviceError::ContextLost));
    assert_eq!(vm.fault.load(Ordering::Acquire), -5);
    vm.refuse.store(0, Ordering::Release);
    assert_eq!(mapper.map(slot, &blob), Err(DeviceError::ContextLost));
    drop(blob);
    assert_eq!(vm.used.load(Ordering::Relaxed), PAGE, "the unreclaimed leaf must remain pinned");
}

#[test]
fn x86_clones_rescan_the_empty_pci_root_with_private_venus_rings() {
    const ENDPOINT: u64 = 1 << 15;
    for kind in [HvBackendKind::IntelVmx, HvBackendKind::AmdSvm] {
        let mut hv = MockHypervisor::new(2);
        hv.caps.backend = kind as u32;
        hv.caps.features |= HV_FEAT_SHARED_FRAME;
        hv.frames = Some(Arc::new(Frames::default()));
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, vcpu_count: 2, ..Default::default() };
        let machine = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        assert_eq!(machine.pci.ecam_read(ENDPOINT, 4), u64::from(u32::MAX));
        let mut dsdt = vec![0; machine.mem.read_u32(ACPI_DSDT_GPA + 4).unwrap() as usize];
        machine.mem.read_bytes(ACPI_DSDT_GPA, &mut dsdt).unwrap();
        assert_eq!(dsdt.iter().fold(0u8, |n, &b| n.wrapping_add(b)), 0);
        assert!(dsdt.windows(4).any(|s| s == b"PCI0"));
        let bar = dsdt.windows(46).find(|s| s[..6] == [0x8a, 43, 0, 0, 12, 7]).unwrap();
        assert_eq!(&bar[14..22], &BAR.to_le_bytes());
        assert_eq!(&bar[22..30], &(BAR + SHM_SIZE - 1).to_le_bytes());
        assert_eq!(&bar[38..46], &SHM_SIZE.to_le_bytes());
        let (bus, mut cpus) = machine.into_smp(&mut hv).unwrap();
        bus.quiesce();
        let state = bus.save_state(&mut cpus, 0).unwrap();
        drop(cpus);
        drop(bus);
        let template = hv.freeze_mock();
        let mut narrow = template.spawn_mock();
        narrow.caps.phys_addr_bits = 33;
        assert!(matches!(LinuxMachine::restore(&mut narrow, &state, LinuxDevices::default()),
            Err(VmmError::Snapshot(SnapError::Layout))));

        let mut cpu_hv = template.spawn_mock();
        assert!(cpu_hv.frames.is_none());
        let mut cpu = LinuxMachine::restore(&mut cpu_hv, &state, LinuxDevices::default()).unwrap();
        assert!(cpu.gpu_mapper(&mut cpu_hv).is_err());
        cpu.run_vcpu_once(&mut cpu_hv, 0, 0).unwrap();
        assert!(cpu.attach_gpu_device(&mut cpu_hv, VirtioGpu::default()).is_err());

        let mut hv = template.spawn_mock();
        let frames = Arc::new(Frames::default());
        hv.frames = Some(frames.clone());
        let mut machine = LinuxMachine::restore(&mut hv, &state, LinuxDevices::default()).unwrap();
        let mut other_hv = template.spawn_mock();
        other_hv.frames = Some(Arc::new(Frames::default()));
        let other = LinuxMachine::restore(&mut other_hv, &state, LinuxDevices::default()).unwrap();
        assert!(machine.gpu_mapper(&mut other_hv).is_err());
        let foreign = other.gpu_mapper(&mut other_hv).unwrap();
        assert!(machine.attach_gpu_device(&mut hv, VirtioGpu::new(Box::new(VenusBackend::soft(1 << 20)), foreign)).is_err());
        let mut stale = VirtioGpu::default();
        stale.set_shm_base(BAR);
        stale.reset();
        assert!(machine.attach_gpu_device(&mut hv, stale).is_err());

        let wake = Arc::new(crate::vsock_bridge::Notify::default());
        let signal = wake.clone();
        let pool = frames.clone();
        let venus = VenusBackend::new_shared_with_granule(PAGE, move |_, _| {
            let pool = pool.clone();
            Ok((soft::SoftContext::new(1 << 20), Arc::new(soft::MockIsaBackend), Arc::new(move |size| {
                assert_eq!(size, PAGE);
                SharedBlob::pinned(pool.pins(1))
            })))
        }).with_wake(Arc::new(move || signal.notify()));
        let mapper = machine.gpu_mapper(&mut hv).unwrap();
        let device = VirtioGpu::with_shared_budget(Box::new(venus), mapper, 2 * PAGE, frames.used.clone());
        machine.attach_gpu_device(&mut hv, device).unwrap();
        assert!(machine.attach_gpu_device(&mut hv, VirtioGpu::default()).is_err());
        assert_eq!(machine.pci.ecam_read(ENDPOINT, 4), 0x1050_1af4);
        assert_eq!(machine.pci.ecam_read(ENDPOINT + 0x24, 4), BAR >> 32);
        machine.pci.ecam_write(ENDPOINT + 0x20, 4, u64::from(u32::MAX));
        machine.pci.ecam_write(ENDPOINT + 0x24, 4, u64::from(u32::MAX));
        assert_eq!(machine.pci.ecam_read(ENDPOINT + 0x20, 4), 12, "64-bit prefetchable BAR4");
        assert_eq!(machine.pci.ecam_read(ENDPOINT + 0x24, 4), u64::from(u32::MAX));
        machine.pci.ecam_write(ENDPOINT + 0x20, 4, 0);
        machine.pci.ecam_write(ENDPOINT + 0x24, 4, BAR >> 32);
        let mut after = vec![0; dsdt.len()];
        machine.mem.read_bytes(ACPI_DSDT_GPA, &mut after).unwrap();
        assert_eq!(after, dsdt);
        let endpoint = *machine.pci.gpu.take().unwrap();
        let mut pci = Driver::from_pci(endpoint, machine.mem, wake);
        let mut guest = Guest::new(&mut pci, 1);
        assert_eq!(frames.used.load(Ordering::Relaxed), 2 * PAGE);
        let mut cs = guest.stream();
        cs.request(137, true);
        cs.u64(1);
        guest.submit(&mut pci, cs, 0);
        {
            let mapped = frames.mapped.lock().unwrap();
            assert_eq!(mapped.len(), 2);
            assert_eq!(mapped[&(BAR + guest.base)].0[0].load(Ordering::Acquire), guest.cursor);
            assert_eq!(mapped[&(BAR + guest.base + PAGE)].0[4].load(Ordering::Acquire), API);
        }
        assert_eq!(cpu.pci.ecam_read(ENDPOINT, 4), u64::from(u32::MAX));
        assert_eq!(other.pci.ecam_read(ENDPOINT, 4), u64::from(u32::MAX));
        assert_eq!(other.mem.read_u32(0x10000).unwrap(), 0, "queue DMA must remain clone-private");
        guest.finish(&mut pci, true);
        assert!(frames.mapped.lock().unwrap().is_empty());
        assert_eq!(frames.used.load(Ordering::Relaxed), 0);
    }
}
