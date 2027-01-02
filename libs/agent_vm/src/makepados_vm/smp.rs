//! The two hardware machines have different interrupt controllers, clocks and
//! snapshots. Their owner threads and the pre-mount agent protocol are shared.
use super::*;
use makepad_os_vmm::machine::Port;
use makepad_os_vmm::virtio_vsock::VirtioVsockDevice;
use makepad_os_vmm::vsock_bridge::Notify;

pub enum Clock {
    Elapsed { base_ns: u64, epoch: OnceLock<Instant> },
    #[cfg(target_arch = "aarch64")]
    Counter(u64),
}

impl Clock {
    pub fn now(&self) -> u64 {
        match self {
            Self::Elapsed { base_ns, epoch } => {
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(*epoch.get_or_init(|| now));
                base_ns.saturating_add(elapsed.as_nanos() as u64)
            }
            #[cfg(target_arch = "aarch64")]
            Self::Counter(hz) => {
                let ticks: u64;
                // SAFETY: sample the same read-only counter used by the guest's CNTV_CVAL.
                unsafe { std::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack, preserves_flags)); }
                (u128::from(ticks) * 1_000_000_000 / u128::from(*hz)) as u64
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
pub fn counter_hz() -> u64 {
    let hz: u64;
    // SAFETY: CNTFRQ_EL0 holds the generic timer's read-only frequency.
    unsafe { std::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz, options(nomem, nostack, preserves_flags)); }
    hz
}

#[cfg(all(test, unix, not(target_arch = "aarch64")))]
pub fn counter_hz() -> u64 { 24_000_000 }

pub trait SmpBus: Sized + Send + Sync + 'static {
    type Machine;
    type Cpu: Send + 'static;
    type State: Send + Sync;

    fn clock(machine: &Self::Machine) -> Clock;
    fn split(machine: Self::Machine, hv: &mut dyn HypervisorBackend) -> Result<(Arc<Self>, Vec<Self::Cpu>), VmmError>;
    fn restore(hv: &mut dyn HypervisorBackend, state: &Self::State, devices: LinuxDevices, notify: Arc<Notify>)
        -> Result<(Self::Machine, u64), VmmError>;
    fn adopt(machine: &Self::Machine, bridge: &VsockBridge) -> Result<(), SnapError>;
    fn vcpus(state: &Self::State) -> u32;
    fn save(&self, cpus: &mut [Self::Cpu], now: u64) -> Result<Self::State, VmmError>;

    fn stop(&self);
    fn stopped(&self) -> bool;
    fn quiesce(&self);
    fn quiesced(&self) -> bool;
    fn join_io(&self);
    fn tick(&self, now: u64) -> Option<u64>;
    fn poll_devices(&self) -> bool;
    fn take_console(&self) -> Vec<u8>;
    fn notifier(&self) -> &Arc<Notify>;
    fn vsock(&self) -> MutexGuard<'_, Port<VirtioVsockDevice>>;
    fn ram_stats(&self) -> Option<HvRamStats>;
    fn set_balloon(&self, bytes: u64) -> bool;

    fn id(cpu: &Self::Cpu) -> usize;
    fn run(cpu: &mut Self::Cpu, now: impl FnOnce() -> u64) -> Result<Option<VcpuStep>, VmmError>;
    fn wait(cpu: &Self::Cpu);
    fn report(cpu: &mut Self::Cpu, kind: VmExitKind, raw: Option<u64>) -> VmCrashReport;
}

macro_rules! smp_bus {
    () => {
        fn split(machine: Self::Machine, hv: &mut dyn HypervisorBackend) -> Result<(Arc<Self>, Vec<Self::Cpu>), VmmError> {
            machine.into_smp(hv)
        }
        fn adopt(machine: &Self::Machine, bridge: &VsockBridge) -> Result<(), SnapError> {
            bridge.adopt_agent(machine.vsock.device())
        }
        fn vcpus(state: &Self::State) -> u32 { state.vcpus }
        fn save(&self, cpus: &mut [Self::Cpu], now: u64) -> Result<Self::State, VmmError> { self.save_state(cpus, now) }
        fn stop(&self) { self.stop() }
        fn stopped(&self) -> bool { self.stopped() }
        fn quiesce(&self) { self.quiesce() }
        fn quiesced(&self) -> bool { self.quiesced() }
        fn join_io(&self) { self.join_io() }
        fn tick(&self, now: u64) -> Option<u64> { self.tick(now) }
        fn poll_devices(&self) -> bool { self.poll_devices() }
        fn take_console(&self) -> Vec<u8> { self.take_console() }
        fn notifier(&self) -> &Arc<Notify> { self.notifier() }
        fn vsock(&self) -> MutexGuard<'_, Port<VirtioVsockDevice>> { self.vsock() }
        fn ram_stats(&self) -> Option<HvRamStats> { self.ram_stats() }
        fn set_balloon(&self, bytes: u64) -> bool { self.set_balloon(bytes) }
        fn id(cpu: &Self::Cpu) -> usize { cpu.id }
        fn run(cpu: &mut Self::Cpu, now: impl FnOnce() -> u64) -> Result<Option<VcpuStep>, VmmError> { cpu.run_active(now) }
        fn wait(cpu: &Self::Cpu) { cpu.wait() }
    };
}

impl SmpBus for DeviceBus {
    type Machine = LinuxMachine;
    type Cpu = LinuxVcpu;
    type State = MachineState;
    smp_bus!();

    fn clock(machine: &LinuxMachine) -> Clock {
        Clock::Elapsed { base_ns: machine.now_ns(), epoch: OnceLock::new() }
    }
    fn restore(hv: &mut dyn HypervisorBackend, state: &MachineState, devices: LinuxDevices, notify: Arc<Notify>)
        -> Result<(LinuxMachine, u64), VmmError> {
        Ok((LinuxMachine::restore_with_notify(hv, state, devices, notify)?, state.layout.total()))
    }
    fn report(cpu: &mut LinuxVcpu, kind: VmExitKind, raw: Option<u64>) -> VmCrashReport {
        VmCrashReport::of(cpu, kind, raw)
    }
}

#[cfg(any(all(test, unix), target_arch = "aarch64"))]
impl SmpBus for ArmDeviceBus {
    type Machine = LinuxMachineArm64;
    type Cpu = makepad_os_vmm::machine::ArmLinuxVcpu;
    type State = makepad_os_vmm::ArmMachineState;
    smp_bus!();

    fn clock(_: &LinuxMachineArm64) -> Clock {
        #[cfg(target_arch = "aarch64")]
        { Clock::Counter(counter_hz()) }
        #[cfg(not(target_arch = "aarch64"))]
        { Clock::Elapsed { base_ns: 0, epoch: OnceLock::new() } }
    }
    fn restore(hv: &mut dyn HypervisorBackend, state: &Self::State, devices: LinuxDevices, notify: Arc<Notify>)
        -> Result<(LinuxMachineArm64, u64), VmmError> {
        Ok((LinuxMachineArm64::restore_with_notify(hv, state, devices, counter_hz(), notify)?, state.ram_bytes))
    }
    fn report(cpu: &mut Self::Cpu, exit_kind: VmExitKind, raw_exit_code: Option<u64>) -> VmCrashReport {
        use std::fmt::Write;
        let mut report = VmCrashReport { arch: GuestArch::Arm64, vcpu: cpu.id, exit_kind, raw_exit_code,
            rip_or_pc: None, regs_dump: String::new() };
        if let Ok(r) = cpu.regs() {
            report.rip_or_pc = Some(r.pc);
            report.regs_dump = format!(
                "pc={:#018x} pstate={:#018x} sp_el0={:#018x} sp_el1={:#018x}\n\
                 elr_el1={:#018x} spsr_el1={:#018x} esr_el1={:#018x} far_el1={:#018x}",
                r.pc, r.pstate, r.sp_el0, r.sp_el1, r.elr_el1, r.spsr_el1, r.esr_el1, r.far_el1,
            );
            for (i, x) in r.x.iter().enumerate() {
                let separator = if i % 4 == 0 { '\n' } else { ' ' };
                let _ = write!(report.regs_dump, "{separator}x{i}={x:#018x}");
            }
        }
        report
    }
}
