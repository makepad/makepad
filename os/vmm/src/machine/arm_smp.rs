//! EL2 vCPU ownership. The GIC serializes interrupt routing and PSCI, while
//! guest entry, PAL kicks and VirtIO queue processing run outside its lock.

use super::*;
use crate::{ArmMachineState, VcpuRegsArm64};
use makepad_os_core::hv::vcpu_mpidr;

// An optional PCI root follows the header, separate from the fixed MMIO slots.
const PCIE_HOST: u32 = 1 << VIRTIO_MMIO_SLOTS;

pub struct ArmDeviceBus {
    control: Mutex<ArmControl>,
    ports: VirtioPorts,
    pci: Option<ArmPci>,
    wake: Vec<Wake>,
    stopped: AtomicU8,
    notify: Arc<Notify>,
}

pub struct ArmLinuxVcpu {
    pub id: usize,
    handle: Box<dyn VcpuHandle>,
    bus: Arc<ArmDeviceBus>,
}

impl LinuxMachineArm64 {
    /// Transfer all vCPUs once, including CPUs waiting for PSCI CPU_ON.
    pub fn into_smp(self, backend: &mut dyn HypervisorBackend) -> Result<(Arc<ArmDeviceBus>, Vec<ArmLinuxVcpu>), VmmError> {
        let handles = (0..self.header.vcpus).map(|id| backend.take_vcpu(id)).collect::<Result<Vec<_>, _>>()?;
        let stopped = match self.stop {
            Some(VcpuStep::Reset) => DeviceBus::RESET,
            Some(_) => DeviceBus::SHUTDOWN,
            None => DeviceBus::RUNNING,
        };
        let mut mem = self.mem;
        let bus = Arc::new(ArmDeviceBus {
            control: Mutex::new(self.control),
            pci: self.pci,
            ports: VirtioPorts::new(VirtioDevices {
                vsock: self.vsock,
                console: self.console,
                blk_root: self.blk_root,
                blk_data: self.blk_data,
                blk_swap: self.blk_swap,
                fs: self.fs,
                lease_fs: self.lease_fs,
                net: self.net,
                balloon: self.balloon,
            }, &mut mem),
            wake: handles.iter().map(|h| Wake {
                state: AtomicU8::new(Wake::PENDING),
                thread: OnceLock::new(),
                kick: h.kicker(),
            }).collect(),
            stopped: AtomicU8::new(stopped),
            notify: self.notify,
        });
        let cpus = handles.into_iter().enumerate()
            .map(|(id, handle)| ArmLinuxVcpu { id, handle, bus: bus.clone() }).collect();
        Ok((bus, cpus))
    }
}

impl ArmControl {
    /// The low word holds VIRQ and pending CPU_ON, the high word timer masks.
    fn lines(&self) -> u64 {
        let mut lines = 0;
        for (v, cpu) in self.vcpus.iter().enumerate() {
            if cpu.power == Power::WaitForSipi {
                lines |= u64::from(cpu.start.is_some()) << v;
            } else {
                lines |= u64::from(self.gic.pending(v).is_some()) << v;
                lines |= u64::from(self.gic.timer_in_flight(v)) << (32 + v);
            }
        }
        lines
    }
}

impl ArmDeviceBus {
    pub fn notifier(&self) -> &Arc<Notify> {
        &self.notify
    }

    pub fn vsock(&self) -> std::sync::MutexGuard<'_, Port<VirtioVsockDevice>> {
        lock(&self.ports.vsock)
    }

    /// Asks the guest to do without `bytes` of its RAM. False without a balloon.
    pub fn set_balloon(&self, bytes: u64) -> bool {
        let set = self.ports.set_balloon(bytes);
        self.notify.notify();
        set
    }

    /// The RAM the VM holds of what it was given. `None` if all of it is there from the start.
    pub fn ram_stats(&self) -> Option<HvRamStats> {
        self.ports.ram_stats()
    }

    pub fn stop(&self) {
        self.request_stop(DeviceBus::SHUTDOWN);
    }

    pub fn quiesce(&self) {
        self.request_stop(DeviceBus::QUIESCED);
    }

    pub fn quiesced(&self) -> bool {
        self.stopped.load(Ordering::Acquire) == DeviceBus::QUIESCED
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire) != DeviceBus::RUNNING
    }

    fn request_stop(&self, reason: u8) {
        if self.stopped.compare_exchange(DeviceBus::RUNNING, reason, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            for wake in &self.wake {
                wake.signal();
            }
            self.notify.notify();
        }
    }

    /// The owner processing the exit will resample its own IRQ lines at entry.
    /// Signal other owners only on transitions, including a deasserted IRQ.
    fn route<R>(&self, source: Option<usize>, update: impl FnOnce(&mut ArmControl) -> R) -> R {
        let (result, targets) = self.update(update);
        self.signal(source, targets);
        result
    }

    fn update<R>(&self, update: impl FnOnce(&mut ArmControl) -> R) -> (R, u32) {
        let mut control = lock(&self.control);
        let before = control.lines();
        let result = update(&mut control);
        let changed = before ^ control.lines();
        (result, changed as u32 | (changed >> 32) as u32)
    }

    fn signal(&self, source: Option<usize>, mut targets: u32) {
        if let Some(v) = source {
            targets &= !(1 << v);
        }
        while targets != 0 {
            self.wake[targets.trailing_zeros() as usize].signal();
            targets &= targets - 1;
        }
    }

    /// GPU queue service, blob mappings and fence retirement can take time.
    /// Only publish changed INTx levels under the interrupt controller lock.
    fn pci<R>(&self, source: Option<usize>, work: impl FnOnce(&ArmPci, &mut dyn FnMut(u32)) -> Option<R>) -> Option<R> {
        let mut targets = 0;
        let result = work(self.pci.as_ref()?, &mut |levels| {
            targets = self.update(|control| control.gic.set_levels(levels)).1;
        });
        self.signal(source, targets);
        result
    }

    /// CNTVOFF_EL2 is zero. WFI deadlines stay on the same hardware clock
    /// across freeze and restore, with already elapsed deadlines due immediately.
    pub fn tick(&self, now_ns: u64) -> Option<u64> {
        self.route(None, |control| {
            (0..control.vcpus.len()).filter_map(|v| {
                if control.vcpus[v].power == Power::Halted {
                    control.fire_due(v, now_ns)
                } else {
                    None
                }
            }).min()
        })
    }

    /// Poll the optional PCI GPU and each independent VirtIO queue. Only a
    /// vsock completion needs another pass through the host bridge.
    pub fn poll_devices(&self) -> bool {
        self.pci(None, |pci, publish| pci.visit(Pcie::poll, publish));
        let mut vsock_work = false;
        for slot in DeviceSlot::ALL {
            if self.ports.device(slot, |d, mem| d.poll(mem)) == Some(true) {
                vsock_work |= slot == DeviceSlot::Vsock;
                self.route(None, |control| control.gic.pulse(virtio_intid(slot)));
            }
        }
        vsock_work
    }

    pub fn take_console(&self) -> Vec<u8> {
        let mut out = lock(&self.control).serial.take_tx();
        if let Some(console) = &self.ports.console {
            out.extend(lock(console).dev.device_mut().take_output());
        }
        out
    }

    pub fn join_io(&self) {
        self.ports.join_io();
    }

    fn io(&self, io: ArmIo) -> ArmReply {
        let notify = io.write.is_some() && io.offset == reg::QUEUE_NOTIFY && io.size == 4;
        if notify && matches!(io.slot, DeviceSlot::BlkRoot | DeviceSlot::BlkData | DeviceSlot::BlkSwap | DeviceSlot::Fs | DeviceSlot::LeaseFs | DeviceSlot::Balloon) {
            // The event thread owns potentially large file, block and discard requests.
            self.notify.notify();
            return ArmReply::default();
        }
        let reply = self.ports.device(io.slot, |d, mem| io.access(d, mem)).unwrap_or_default();
        if notify && matches!(io.slot, DeviceSlot::Vsock | DeviceSlot::Console) {
            self.notify.notify();
        }
        reply
    }
}

impl ArmLinuxVcpu {
    pub fn regs(&mut self) -> Result<VcpuRegsArm64, VmmError> {
        self.handle.get_regs_arm64()
    }

    /// One guest entry on the owning thread. The event thread services WFI
    /// deadlines and wakes the owner when its virtual IRQ becomes deliverable.
    pub fn run_once(&mut self, now_ns: impl FnOnce() -> u64) -> Result<VcpuStep, VmmError> {
        Ok(self.run_active(now_ns)?.unwrap_or_else(|| {
            if self.bus.stopped.load(Ordering::Acquire) == DeviceBus::RESET { VcpuStep::Reset } else { VcpuStep::Shutdown }
        }))
    }

    /// Like run_once, returning None when this CPU only observed a stop
    /// requested by a peer or the host. Only the exiting CPU reports a crash.
    pub fn run_active(&mut self, now_ns: impl FnOnce() -> u64) -> Result<Option<VcpuStep>, VmmError> {
        let bus = &self.bus;
        let v = self.id;
        let wake = &bus.wake[v];
        wake.thread.get_or_init(std::thread::current);
        wake.state.swap(Wake::RUNNING, Ordering::AcqRel);
        if self.bus.stopped() { return Ok(None); }
        let (entry, start) = {
            let mut control = lock(&bus.control);
            (control.prepare(v, None), control.vcpus[v].start)
        };
        let step = match entry {
            Err(step) => step,
            Ok(mut run) => {
                if let Some(ArmStart { pc, context }) = start {
                    // CPU_ON stays pending until the target installs fresh state.
                    self.handle.set_regs_arm64(&boot_regs(v as u32, pc, context))?;
                    let mut control = lock(&bus.control);
                    control.vcpus[v] = VcpuArm64::default();
                    run.request_irq_window = control.irq_lines(v);
                }
                self.handle.run(&mut run)?;
                let now = now_ns();
                let io = ArmIo::decode(&run).map(|io| bus.io(io))
                    .or_else(|| bus.pci(Some(v), |pci, publish| pci.mmio(&run, publish)));
                let step = bus.route(Some(v), |control| control.complete(v, run, now, io));
                if run.exit_reason == VcpuExitReason::MmioWrite as u32 &&
                    (UART_BASE..UART_BASE + UART_SIZE).contains(&run.gpa_or_port) {
                    bus.notify.notify();
                }
                step
            }
        };
        if matches!(step, VcpuStep::Shutdown | VcpuStep::Reset | VcpuStep::Failed { .. }) {
            let reason = if step == VcpuStep::Reset { DeviceBus::RESET } else { DeviceBus::SHUTDOWN };
            bus.request_stop(reason);
            // A real guest shutdown or failed entry racing quiesce invalidates the template.
            let _ = bus.stopped.compare_exchange(DeviceBus::QUIESCED, reason, Ordering::AcqRel, Ordering::Acquire);
        } else if matches!(step, VcpuStep::Halted { .. } | VcpuStep::WaitingForSipi) {
            if matches!(step, VcpuStep::Halted { wake_at_ns: Some(_) }) {
                bus.notify.notify();
            }
            // Preserve a concurrent CPU_ON, interrupt or shutdown.
            let _ = wake.state.compare_exchange(Wake::RUNNING, Wake::PARKED, Ordering::AcqRel, Ordering::Acquire);
        }
        Ok(Some(step))
    }

    pub fn wait(&self) {
        while self.bus.wake[self.id].state.load(Ordering::Acquire) == Wake::PARKED {
            std::thread::park();
        }
    }
}

state_fields!(ArmStart { pc, context });
state_fields!(ArmTimer { ctl, cval });
// All outstanding reads and calls have been completed in the PAL. No run
// buffer is replayed on the first entry of a clone.
state_fields!(VcpuArm64 { power, start, timer });

#[derive(Default)]
struct SavedArmVcpu {
    state: VcpuArm64,
    regs: Option<VcpuRegsArm64>,
}

state_fields!(SavedArmVcpu { state, regs });

impl SavedArmVcpu {
    fn validate(&self, id: usize, control: &ArmControl) -> Result<(), SnapError> {
        let off = self.state.power == Power::WaitForSipi;
        if self.regs.is_some() == off || self.regs.is_some_and(|r| r.mpidr_el1 != vcpu_mpidr(id as u32))
            || self.state.start.is_some_and(|start| !off || !control.valid_entry(start.pc))
            || self.state.timer.ctl & !7 != 0 {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

impl ArmDeviceBus {
    /// Call after quiesce and joining all owners. Drop the bus and owners
    /// before freezing the backend so no handle retains access to guest RAM.
    pub fn save_state(&self, cpus: &mut [ArmLinuxVcpu], now_ns: u64) -> Result<ArmMachineState, VmmError> {
        if !self.quiesced() {
            return Err(SnapError::Busy.into());
        }
        if cpus.len() != self.wake.len() || cpus.iter().enumerate().any(|(id, cpu)| {
            cpu.id != id || !std::ptr::eq(self, &*cpu.bus)
        }) {
            return Err(SnapError::Layout.into());
        }
        let mut header = {
            let control = lock(&self.control);
            if control.stop.is_some() {
                return Err(SnapError::Busy.into());
            }
            control.header
        };
        if self.ports.net.is_some() || header.slots & (1 << DeviceSlot::Net as u32) != 0 {
            return Err(SnapError::Invalid.into());
        }
        if let Some(pci) = &self.pci {
            if matches!(pci.endpoint, ArmEndpoint::Gpu(_)) {
                return Err(SnapError::Busy.into());
            }
            header.slots |= PCIE_HOST;
        }
        header.now_ns = now_ns;
        let mut out = header.begin()?;
        if let Some(pci) = &self.pci {
            pci.root.save(&mut out)?;
        }
        for cpu in cpus {
            let mut state = lock(&self.control).vcpus[cpu.id];
            if state.run.complete_pending != 0 {
                // No arm64 instruction takes two exits.
                if drain_completion(&mut state.run, &mut *cpu.handle)? {
                    return Err(SnapError::Busy.into());
                }
                lock(&self.control).vcpus[cpu.id].run = state.run;
            }
            // An off CPU starts at CPU_ON's fresh register set, never at the
            // instruction following CPU_OFF (or an uninitialized power-on PC).
            let regs = if state.power == Power::WaitForSipi { None } else { Some(cpu.regs()?) };
            let saved = SavedArmVcpu { state, regs };
            saved.validate(cpu.id, &lock(&self.control))?;
            saved.save(&mut out)?;
        }
        {
            let control = lock(&self.control);
            control.gic.save(&mut out)?;
            control.uart_irq.save(&mut out)?;
            control.unhandled_sysregs.save(&mut out)?;
            control.serial.save(&mut out)?;
        }
        self.ports.save(&mut out)?;
        Ok(header.finish(out)?)
    }
}

impl LinuxMachineArm64 {
    /// Restore transport state into freshly supplied host devices without
    /// reloading the Linux image or touching the frozen RAM contents.
    pub fn restore(backend: &mut dyn HypervisorBackend, state: &ArmMachineState, devices: LinuxDevices, counter_hz: u64) -> Result<Self, VmmError> {
        Self::restore_with_notify(backend, state, devices, counter_hz, Arc::default())
    }

    pub fn restore_with_notify(backend: &mut dyn HypervisorBackend, state: &ArmMachineState, devices: LinuxDevices, counter_hz: u64, notify: Arc<Notify>) -> Result<Self, VmmError> {
        let (header, mut r) = state.reader()?;
        let caps = backend.caps()?;
        if caps.abi_version != HV_ABI_VERSION {
            return Err(SnapError::Version.into());
        }
        let cfg = LinuxVmConfig {
            ram_bytes: header.ram_bytes,
            vcpu_count: header.vcpus,
            enable_console: header.slots & (1 << DeviceSlot::Console as u32) != 0,
            ..LinuxVmConfig::default()
        };
        let ram_control = backend.ram_control();
        if caps.backend != HvBackendKind::Arm64El2 as u32 || caps.max_vcpus < header.vcpus
            || counter_hz != header.counter_hz || slot_bitmap(&cfg.all_slots(&devices, &ram_control)) != header.slots & !PCIE_HOST {
            return Err(SnapError::Layout.into());
        }
        let pci = if header.slots & PCIE_HOST != 0 {
            let root: PcieRoot = r.read()?;
            if PcieRoot::new(header.ram_bytes, caps.phys_addr_bits).ok() != Some(root) {
                return Err(SnapError::Layout.into());
            }
            Some(ArmPci { root, endpoint: ArmEndpoint::Restored })
        } else {
            None
        };
        let mut machine = Self::with_devices(header, &cfg, devices, ram_control, notify)?;
        machine.pci = pci;
        let mut regs = Vec::with_capacity(header.vcpus as usize);
        for id in 0..header.vcpus as usize {
            let saved: SavedArmVcpu = r.read()?;
            saved.validate(id, &machine.control)?;
            machine.control.vcpus[id] = saved.state;
            regs.push(saved.regs);
        }
        machine.gic.load(&mut r)?;
        machine.uart_irq.load(&mut r)?;
        machine.unhandled_sysregs.load(&mut r)?;
        machine.serial.load(&mut r)?;
        restore_virtio(&mut r, &mut machine.vsock, &mut machine.console,
            [&mut machine.blk_root, &mut machine.blk_data, &mut machine.blk_swap], [&mut machine.fs, &mut machine.lease_fs], &mut machine.balloon)?;
        r.finish()?;

        // All device identities, CPU affinities and lengths have been checked.
        let ram = backend.attach_ram(RAM_BASE, header.ram_bytes)?;
        if ram.len() as u64 != header.ram_bytes {
            return Err(SnapError::Layout.into());
        }
        machine.mem.add_slot(RAM_BASE, ram)?;
        for (id, regs) in regs.into_iter().enumerate() {
            backend.create_vcpu(id as u32)?;
            if let Some(regs) = regs {
                backend.set_regs_arm64(id as u32, &regs)?;
            }
        }
        Ok(machine)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MockHypervisor, MockVcpu};
    use makepad_os_core::arm64::{icc_sgi1r, ImageHeader, IMAGE_FLAGS_4K_ANYWHERE, PSCI_CPU_OFF, PSCI_CPU_ON_64};

    struct EntryProbe {
        bus: Arc<ArmDeviceBus>,
        handle: Box<dyn VcpuHandle>,
        entries: Arc<Mutex<Vec<VcpuRunState>>>,
    }

    impl VcpuHandle for EntryProbe {
        fn run(&mut self, run: &mut VcpuRunState) -> Result<(), VmmError> {
            assert!(self.bus.control.try_lock().is_ok());
            assert!(self.bus.ports.vsock.try_lock().is_ok());
            lock(&self.entries).push(*run);
            self.handle.run(run)
        }

        fn get_regs_arm64(&mut self) -> Result<VcpuRegsArm64, VmmError> {
            self.handle.get_regs_arm64()
        }

        fn set_regs_arm64(&mut self, regs: &VcpuRegsArm64) -> Result<(), VmmError> {
            assert!(self.bus.control.try_lock().is_ok());
            self.handle.set_regs_arm64(regs)
        }

        fn kicker(&self) -> Box<dyn Fn() + Send + Sync> {
            self.handle.kicker()
        }
    }

    const HZ: u64 = 24_000_000;

    #[test]
    fn demand_ram_puts_a_balloon_in_the_device_tree_and_the_snapshot() {
        use crate::MockRamControl;
        let control = Arc::new(MockRamControl::new(16 << 10));
        let mut hv = MockHypervisor::new(1);
        hv.caps.backend = HvBackendKind::Arm64El2 as u32;
        hv.ram_control = Some(control.clone());
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, ..LinuxVmConfig::default() };
        let image = ImageHeader { code0: 0, text_offset: 0, image_size: 3 << 20, flags: IMAGE_FLAGS_4K_ANYWHERE }.encode();
        let m = LinuxMachineArm64::new(&mut hv, &cfg, &image, None, LinuxDevices::default(), HZ).unwrap();
        assert_eq!(hv.mapped, [(RAM_BASE, 256 << 20, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC | VM_MEM_DEMAND)]);
        assert_ne!(m.header.slots & 1 << DeviceSlot::Balloon as u32, 0);
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        assert!(bus.set_balloon(1 << 20) && bus.ram_stats().is_some());
        // The guest hears of the new target only once its driver runs.
        assert_eq!(bus.ports.device(DeviceSlot::Balloon, |d, mem| (d.poll(mem), d.mmio_read(reg::CONFIG, 4))), Some((false, 256)));
        bus.quiesce();
        let saved = bus.save_state(&mut cpus, 0).unwrap();
        drop(cpus);
        drop(bus);
        let mut clone = hv.freeze_mock().spawn_mock();
        assert!(matches!(LinuxMachineArm64::restore(&mut clone, &saved, LinuxDevices::default(), HZ), Err(VmmError::Snapshot(SnapError::Layout))));
        clone.ram_control = Some(control);
        let (bus, mut cpus) = LinuxMachineArm64::restore(&mut clone, &saved, LinuxDevices::default(), HZ).unwrap().into_smp(&mut clone).unwrap();
        bus.quiesce();
        assert_eq!(bus.save_state(&mut cpus, 0).unwrap(), saved);
    }

    fn machine() -> (LinuxMachineArm64, MockHypervisor) {
        machine_with(Version::V3)
    }

    fn machine_with(gic: Version) -> (LinuxMachineArm64, MockHypervisor) {
        let mut hv = MockHypervisor::new(2);
        hv.gic = Some(gic);
        hv.caps.backend = HvBackendKind::Arm64El2 as u32;
        let cfg = LinuxVmConfig { vcpu_count: 2, ram_bytes: 256 << 20, ..LinuxVmConfig::default() };
        let image = ImageHeader { code0: 0, text_offset: 0, image_size: 3 << 20, flags: IMAGE_FLAGS_4K_ANYWHERE }.encode();
        let m = LinuxMachineArm64::new(&mut hv, &cfg, &image, None, LinuxDevices::default(), HZ).unwrap();
        (m, hv)
    }

    fn call(function: u32) -> VcpuRunState {
        VcpuRunState { exit_reason: VcpuExitReason::Hvc as u32,
            raw_exit_code: 0x16 << 26, gpa_or_port: u64::from(function), ..VcpuRunState::default() }
    }

    fn on(pc: u64, context: u64) -> VcpuRunState {
        VcpuRunState { data: 1, data_hi: pc, raw_exit_info1: context, ..call(PSCI_CPU_ON_64) }
    }

    #[test]
    fn restored_gpu_publishes_intx_after_work_outside_the_gic_lock() {
        use crate::arm64::pci::{GPU_CONFIG, INTX, MMIO_BASE};
        use crate::venus::VenusBackend;
        use crate::virtio_gpu::EmulatedShm;
        let mut hv = MockHypervisor::new(2);
        hv.caps.backend = HvBackendKind::Arm64El2 as u32;
        let cfg = LinuxVmConfig { vcpu_count: 2, ram_bytes: 256 << 20, ..LinuxVmConfig::default() };
        let image = ImageHeader { code0: 0, text_offset: 0, image_size: 3 << 20, flags: IMAGE_FLAGS_4K_ANYWHERE }.encode();
        let mut m = LinuxMachineArm64::new_with_pcie(&mut hv, &cfg, &image, None, LinuxDevices::default(), HZ, Arc::default()).unwrap();
        m.gic.mmio(GICD_BASE, 4, Some(0x13));
        m.gic.mmio(GICD_BASE + 0x84, 4, Some(1 << (INTX - 32)));
        m.gic.mmio(GICD_BASE + 0x104, 4, Some(1 << (INTX - 32)));
        let icc = |n: u64, m: u64, op: u64| (3 << 20) | (op << 17) | (n << 10) | (m << 1);
        m.gic.sysreg(0, icc(4, 6, 0), 0xf0);
        m.gic.sysreg(0, icc(12, 12, 7), 1);
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        bus.quiesce();
        let state = bus.save_state(&mut cpus, 0).unwrap();
        drop(cpus);
        drop(bus);
        let mut clone = hv.freeze_mock().spawn_mock();
        let at = state.reader().unwrap().0.begin().unwrap().len();
        for field in [at, at + 8] {
            let mut bad = state.clone();
            bad.bytes[field] ^= 1;
            crate::snapshot::seal(&mut bad.bytes).unwrap();
            assert!(matches!(LinuxMachineArm64::restore(&mut clone, &bad, LinuxDevices::default(), HZ),
                Err(VmmError::Snapshot(SnapError::Layout))));
            assert!(clone.vcpus.is_empty());
        }
        let mut m = LinuxMachineArm64::restore(&mut clone, &state, LinuxDevices::default(), HZ).unwrap();
        m.attach_gpu(&mut clone, VirtioGpu::new(Box::new(VenusBackend::soft(1 << 20)), Box::new(EmulatedShm))).unwrap();
        clone.push_exit(0, VcpuRunState { exit_reason: VcpuExitReason::Hlt as u32, ..VcpuRunState::default() });
        clone.push_exit(0, VcpuRunState { exit_reason: VcpuExitReason::MmioRead as u32, gpa_or_port: MMIO_BASE + 0x1000,
            access_size: 1, ..VcpuRunState::default() });
        let (bus, mut cpus) = m.into_smp(&mut clone).unwrap();
        assert_eq!(cpus[0].run_once(|| 0).unwrap(), VcpuStep::Halted { wake_at_ns: None });
        assert_eq!(bus.wake[0].state.load(Ordering::Acquire), Wake::PARKED);
        bus.pci(None, |pci, publish| pci.visit(|gpu| {
            assert!(bus.control.try_lock().is_ok());
            assert_eq!(gpu.mmio(GPU_CONFIG, 4, None), 0x1050_1af4);
            gpu.mmio(GPU_CONFIG + 4, 2, Some(6));
            // An invalid queue size raises the configuration interrupt.
            gpu.mmio(MMIO_BASE + 0x18, 2, Some(3));
            assert!(bus.control.try_lock().is_ok());
            gpu.poll();
        }, publish)).unwrap();
        assert_eq!(bus.wake[0].state.load(Ordering::Acquire), Wake::PENDING);
        assert_eq!(lock(&bus.control).gic.pending(0), Some(INTX));
        assert_eq!(cpus[0].run_once(|| 0).unwrap(), VcpuStep::Continue);
        let control = lock(&bus.control);
        assert_eq!(control.vcpus[0].run.data, 2);
        assert_eq!(control.gic.pending(0), None);
    }

    #[test]
    fn secondary_thread_wakes_on_cpu_on_and_observes_host_stop() {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        use std::time::Duration;
        let (m, mut hv) = machine();
        hv.push_exit(0, on(RAM_BASE + 4, 17));
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        let mut secondary = cpus.pop().unwrap();
        let (tx, rx) = channel();
        let owner = std::thread::spawn(move || {
            for _ in 0..2 {
                if tx.send(secondary.run_active(|| 0)).is_err() {
                    return secondary;
                }
                secondary.wait();
            }
            let _ = tx.send(secondary.run_active(|| 0));
            secondary
        });
        // Synchronize on the actual parked transitions, including a signal
        // arriving between publication of PARKED and the thread's park call.
        let observe = || rx.recv_timeout(Duration::from_millis(300));
        let result = (|| -> Result<_, RecvTimeoutError> {
            let off = observe()?;
            let on = cpus[0].run_active(|| 0);
            let wfi = observe()?;
            bus.stop();
            Ok((off, on, wfi, observe()?))
        })();
        let (off, started, wfi, stopped) = result.unwrap_or_else(|err| {
            // Even a lost wake cannot strand a worker or block the test suite.
            bus.stop();
            bus.wake[1].state.store(Wake::PENDING, Ordering::Release);
            owner.thread().unpark();
            panic!("secondary owner failed to report its transition: {err}")
        });
        let mut secondary = owner.join().unwrap();
        assert_eq!(off.unwrap(), Some(VcpuStep::WaitingForSipi));
        assert_eq!(started.unwrap(), Some(VcpuStep::Continue));
        assert_eq!(wfi.unwrap(), Some(VcpuStep::Halted { wake_at_ns: None }));
        assert_eq!(stopped.unwrap(), None);
        assert_eq!(secondary.regs().unwrap(), boot_regs(1, RAM_BASE + 4, 17));
    }

    #[test]
    fn gicv2_sgi_wakes_its_target_and_survives_a_snapshot() {
        let (m, mut hv) = machine_with(Version::V2);
        let store = |gpa, value| VcpuRunState { exit_reason: VcpuExitReason::MmioWrite as u32, gpa_or_port: gpa,
            access_size: 4, data: value, ..VcpuRunState::default() };
        let load = |gpa| VcpuRunState { exit_reason: VcpuExitReason::MmioRead as u32, ..store(gpa, 0) };
        hv.push_exit(0, store(GICD_BASE, 1));
        hv.push_exit(0, on(RAM_BASE, 7));
        hv.push_exit(0, store(GICD_BASE + 0xf00, 2 << 16 | 5));
        for (offset, value) in [(0, 1), (4, 0xf0)] {
            hv.push_exit(1, store(GICC_BASE + offset, value));
        }
        hv.push_exit(1, store(GICD_BASE + 0x100, 0xffff));
        hv.push_exit(1, VcpuRunState { exit_reason: VcpuExitReason::Hlt as u32, ..VcpuRunState::default() });
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        for _ in 0..2 { cpus[0].run_once(|| 0).unwrap(); }
        for _ in 0..3 { assert_eq!(cpus[1].run_once(|| 0).unwrap(), VcpuStep::Continue); }
        assert_eq!(cpus[1].run_once(|| 0).unwrap(), VcpuStep::Halted { wake_at_ns: None });
        assert_eq!(bus.wake[1].state.load(Ordering::Acquire), Wake::PARKED);
        cpus[0].run_once(|| 0).unwrap();
        assert_eq!(bus.wake[1].state.load(Ordering::Acquire), Wake::PENDING);
        assert_eq!(lock(&bus.control).gic.pending(1), Some(5));

        bus.quiesce();
        let state = bus.save_state(&mut cpus, 0).unwrap();
        drop(cpus);
        drop(bus);
        let mut clone = hv.freeze_mock().spawn_mock();
        let mut m = LinuxMachineArm64::restore(&mut clone, &state, LinuxDevices::default(), HZ).unwrap();
        assert_eq!((m.gic.version(), m.gic.pending(1)), (Version::V2, Some(5)));
        clone.push_exit(1, load(GICC_BASE + 0xc));
        m.run_vcpu_once(&mut clone, 1, 0).unwrap();
        assert_eq!(clone.vcpus[1].entries[0].request_irq_window, VCPU_ARM64_VIRQ);
        assert_eq!(m.vcpus[1].run.data, 5);
        assert_eq!(m.gic.pending(1), None);
    }

    #[test]
    fn the_guests_id_register_picks_the_gic() {
        use crate::arm64::gic::discover;
        let ram = RAM_BASE..RAM_BASE + (1 << 20);
        let ask = |exits: &[VcpuRunState]| {
            let mut hv = MockHypervisor::new(1);
            let mut mem = GuestMemory::new();
            mem.add_slot(RAM_BASE, hv.map_ram(RAM_BASE, 1 << 20, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC).unwrap()).unwrap();
            hv.create_vcpu(0).unwrap();
            for exit in exits { hv.push_exit(0, *exit); }
            let found = discover(&mut hv, &mut mem, ram.clone());
            let mut code = [0; 12];
            mem.read_bytes(ram.end - 4096, &mut code).unwrap();
            assert_eq!((hv.vcpus[0].regs_arm64.pc, code == [0; 12]), (ram.end - 4096, found.is_ok()));
            found
        };
        let interrupted = VcpuRunState { exit_reason: VcpuExitReason::Interrupted as u32, ..VcpuRunState::default() };
        let pfr0 = |value| VcpuRunState { data: value, ..call(0) };
        assert_eq!(ask(&[interrupted, pfr0(0x0100_0011)]).unwrap(), Version::V3);
        assert_eq!(ask(&[pfr0(0xff0f_0000_00ff_0011)]).unwrap(), Version::V2);
        assert!(ask(&[]).is_err());
    }

    #[test]
    fn psci_and_sgi_wake_parked_owners_and_drain_cpu_off() {
        let (mut m, mut hv) = machine();
        let frame = GICR_BASE + crate::arm64::gic::GICR_STRIDE + 0x1_0000;
        m.gic.mmio(GICD_BASE, 4, Some(0x13));
        m.gic.mmio(frame + 0x80, 4, Some(1 << 3));
        m.gic.mmio(frame + 0x100, 4, Some(1 << 3));
        let msr = |n: u64, m: u64, op: u64, data| VcpuRunState {
            exit_reason: VcpuExitReason::SysRegTrap as u32,
            raw_exit_code: (3 << 20) | (op << 17) | (n << 10) | (m << 1),
            data, ..VcpuRunState::default()
        };
        hv.push_exit(0, on(RAM_BASE, 7));
        hv.push_exit(0, msr(12, 11, 5, icc_sgi1r(1, 3).unwrap()));
        hv.push_exit(0, on(RAM_BASE + 4, 9));
        hv.push_exit(1, msr(4, 6, 0, 0xf0));
        hv.push_exit(1, msr(12, 12, 7, 1));
        hv.push_exit(1, VcpuRunState { exit_reason: VcpuExitReason::Hlt as u32, ..VcpuRunState::default() });
        hv.push_exit(1, call(PSCI_CPU_OFF));
        hv.push_exit(1, call(PSCI_CPU_OFF));
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        let entries = Arc::new(Mutex::new(Vec::new()));
        let handle = std::mem::replace(&mut cpus[1].handle, Box::new(MockVcpu::default()));
        cpus[1].handle = Box::new(EntryProbe { bus: bus.clone(), handle, entries: entries.clone() });
        let wake = || bus.wake[1].state.load(Ordering::Acquire);
        assert_eq!(cpus[1].run_once(|| 0).unwrap(), VcpuStep::WaitingForSipi);
        assert_eq!(wake(), Wake::PARKED);
        assert_eq!(cpus[0].run_once(|| 0).unwrap(), VcpuStep::Continue);
        assert_eq!(wake(), Wake::PENDING);
        cpus[1].wait();
        assert_eq!(cpus[1].run_once(|| 0).unwrap(), VcpuStep::Continue);
        assert_eq!(cpus[1].regs().unwrap(), boot_regs(1, RAM_BASE, 7));
        assert_eq!(cpus[1].run_once(|| 0).unwrap(), VcpuStep::Continue);
        assert_eq!(cpus[1].run_once(|| 0).unwrap(), VcpuStep::Halted { wake_at_ns: None });
        assert_eq!(wake(), Wake::PARKED);
        assert_eq!(cpus[0].run_once(|| 0).unwrap(), VcpuStep::Continue);
        assert_eq!(wake(), Wake::PENDING);
        assert_eq!(cpus[1].run_once(|| 0).unwrap(), VcpuStep::WaitingForSipi);
        assert_eq!(lock(&entries)[3].request_irq_window, VCPU_ARM64_VIRQ);
        assert_eq!(cpus[0].run_once(|| 0).unwrap(), VcpuStep::Continue);
        assert_eq!(cpus[1].run_once(|| 0).unwrap(), VcpuStep::WaitingForSipi);
        assert_eq!(cpus[1].regs().unwrap(), boot_regs(1, RAM_BASE + 4, 9));
        assert_eq!(lock(&entries)[4], VcpuRunState::default());
        bus.quiesce();
        assert_eq!(wake(), Wake::PENDING);
        assert_eq!(cpus[1].run_active(|| 0).unwrap(), None);
        let state = bus.save_state(&mut cpus, 0).unwrap();
        assert_eq!(lock(&entries)[5].complete_pending, 1);
        assert_eq!(bus.save_state(&mut cpus, 0).unwrap(), state);
        assert_eq!(lock(&entries).len(), 6);
        drop(cpus);
        drop(bus);
        let template = Box::new(hv).freeze().unwrap();
        let mut clone = template.spawn().unwrap();
        let m = LinuxMachineArm64::restore(&mut *clone, &state, LinuxDevices::default(), HZ).unwrap();
        assert_eq!(m.vcpus[1].psci_power(), psci::Power::Off);
        assert_eq!(m.gic.pending(1), None);
    }
}
