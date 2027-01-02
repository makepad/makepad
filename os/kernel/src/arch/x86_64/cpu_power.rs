//! Per-logical-CPU performance requests, idle entry, temperature sensors and clock measurement.
//!
//! What a core has is decided from its own CPUID through `Registers`, so the tests run every
//! decision against a CPU that faults on a register it does not advertise. `machine` holds the
//! instructions and the per-core state.
use makepad_os_core::cpu_power_math::*;

/// The shortest window a clock measurement covers.
const CLOCK_PERIOD_NS: u64 = 100_000_000;
/// Unhalted reference cycles a measurement needs; a core that slept through its window waits.
const CLOCK_MIN_MPERF: u64 = 100_000;

trait Registers {
    fn cpuid(&self, leaf: u32, subleaf: u32) -> (u32, u32, u32, u32);
    fn rdmsr(&self, msr: u32) -> u64;
    fn wrmsr(&mut self, msr: u32, value: u64);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Performance {
    None,
    Amd(AmdCppcCaps),
    Intel(IntelHwpCaps),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sensor {
    None,
    Smn,
    Dts { package: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Features {
    performance: Performance,
    sensor: Sensor,
    mwait: bool,
    /// APERF and MPERF exist.
    clock: bool,
}

impl Features {
    const NONE: Self = Self { performance: Performance::None, sensor: Sensor::None, mwait: false, clock: false };
}

/// Finds what the calling CPU has and enables its hardware-controlled performance states. A
/// hypervisor may advertise a feature without backing its registers, so a guest uses none.
fn detect(regs: &mut impl Registers, tsc_invariant: bool) -> Features {
    let (max_leaf, b, c, d) = regs.cpuid(0, 0);
    if max_leaf < 1 {
        return Features::NONE;
    }
    let vendor = detect_vendor(b, c, d);
    let (signature, _, features, edx) = regs.cpuid(1, 0);
    let hypervisor = features & (1 << 31) != 0;
    let has_msrs = edx & (1 << 5) != 0;
    if hypervisor || !has_msrs {
        return Features::NONE;
    }
    let leaf5 = if max_leaf >= 5 { regs.cpuid(5, 0) } else { (0, 0, 0, 0) };
    let (power, _, power_ecx, _) = if max_leaf >= 6 { regs.cpuid(6, 0) } else { (0, 0, 0, 0) };
    let mut found = Features {
        mwait: mwait_c1e_safe(decode_mwait_caps(features, leaf5, power), hypervisor, tsc_invariant),
        clock: power_ecx & 1 != 0,
        ..Features::NONE
    };
    match vendor {
        CpuVendor::Amd => {
            let base = (signature >> 8) & 15;
            let family = if base == 15 { base + ((signature >> 20) & 255) } else { base };
            if matches!(family, 0x17 | 0x19 | 0x1A) {
                found.sensor = Sensor::Smn;
            }
            if regs.cpuid(0x8000_0000, 0).0 >= 0x8000_0008 && regs.cpuid(0x8000_0008, 0).1 & (1 << 27) != 0 {
                if let Some(caps) = decode_amd_cppc_caps(regs.rdmsr(MSR_AMD_CPPC_CAP1)) {
                    regs.wrmsr(MSR_AMD_CPPC_ENABLE, 1);
                    found.performance = Performance::Amd(caps);
                }
            }
        }
        CpuVendor::Intel => {
            let (dts, package, hwp) = (power & 1 != 0, power & (1 << 6) != 0, power & (1 << 7) != 0);
            // MSR_TEMPERATURE_TARGET has no CPUID bit. Every CPU with package thermal
            // management or HWP has it; the first ones with a core sensor do not.
            if package || (dts && hwp) {
                found.sensor = Sensor::Dts { package };
            }
            if hwp {
                // Intel SDM vol. 3, "Enabling HWP": the capabilities are readable only after
                // the enable, which is package-wide and holds until reset. If they make no
                // sense the CPU keeps its own default request.
                if regs.rdmsr(MSR_IA32_PM_ENABLE) & 1 == 0 {
                    regs.wrmsr(MSR_IA32_PM_ENABLE, 1);
                }
                if let Some(caps) = decode_intel_hwp_caps(regs.rdmsr(MSR_IA32_HWP_CAPABILITIES), power & (1 << 10) != 0) {
                    found.performance = Performance::Intel(caps);
                }
            }
        }
        CpuVendor::Other => {}
    }
    found
}

/// Asks for the range this core may run in. A core a Hard-RT thread holds is pinned to its
/// guaranteed level: neither an energy preference nor a boost that comes and goes moves it.
fn request(regs: &mut impl Registers, performance: Performance, hard_rt: bool) {
    let profile = if hard_rt { PowerProfile::HardRtLock } else { PowerProfile::Balanced };
    match performance {
        Performance::Amd(c) => {
            // Own only the CPPC min/max/desired/EPP bytes; preserve upper fields on newer CPUs.
            let keep = regs.rdmsr(MSR_AMD_CPPC_REQ) & !0xFFFF_FFFF;
            regs.wrmsr(MSR_AMD_CPPC_REQ, keep | encode_amd_cppc_req(c, profile));
        }
        // Per-logical-processor request, autonomous desired performance, no package override.
        Performance::Intel(c) => regs.wrmsr(MSR_IA32_HWP_REQUEST, encode_intel_hwp_req(c, profile)),
        Performance::None => {}
    }
}

/// The package's own reading, else this core's.
fn dts_temp_mc(regs: &impl Registers, package: bool) -> Option<i32> {
    let tj_max = (regs.rdmsr(MSR_TEMPERATURE_TARGET) >> 16) as u8;
    // The package register has no valid bit (bit 31 is reserved): zero throughout is no reading,
    // since a package at its limit also sets the status bits below the readout.
    let status = if package { regs.rdmsr(MSR_IA32_PACKAGE_THERM_STATUS) } else { 0 };
    let reading = if status != 0 { decode_intel_dts_temp_mc(status | 1 << 31, tj_max) } else { None };
    reading.or_else(|| decode_intel_dts_temp_mc(regs.rdmsr(MSR_IA32_THERM_STATUS), tj_max))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Idle {
    /// Stay in C0.
    Spin,
    Halt,
    /// C1 by MWAIT: also ends when the watched line is written.
    Mwait,
}

/// HLT and MWAIT may both be promoted to C1E, which lowers the clock and the voltage, so a core
/// a Hard-RT thread holds does not halt at all.
fn idle_state(mwait: bool, hard_rt: bool) -> Idle {
    match (hard_rt, mwait) {
        (true, _) => Idle::Spin,
        (false, true) => Idle::Mwait,
        (false, false) => Idle::Halt,
    }
}

/// The mean clock over a window: MPERF counts at the TSC's rate and APERF at the core's own,
/// both only while the core is not halted.
fn effective_mhz(tsc_khz: u64, aperf: u64, mperf: u64) -> Option<u32> {
    let khz = (u128::from(tsc_khz) * u128::from(aperf)).checked_div(u128::from(mperf))?;
    u32::try_from(khz / 1000).ok().filter(|&mhz| mhz != 0)
}

/// Where a core's current measurement window began.
struct ClockWindow {
    start: Option<(u64, u64)>,
    checked_ns: u64,
}

impl ClockWindow {
    const NEW: Self = Self { start: None, checked_ns: 0 };

    /// Ends the window when it is long enough; `read` returns (APERF, MPERF).
    fn sample(&mut self, now: u64, tsc_khz: u64, read: impl FnOnce() -> (u64, u64)) -> Option<u32> {
        if self.start.is_some() && now.saturating_sub(self.checked_ns) < CLOCK_PERIOD_NS {
            return None;
        }
        self.checked_ns = now;
        let (aperf, mperf) = read();
        let Some((aperf0, mperf0)) = self.start else {
            self.start = Some((aperf, mperf));
            return None;
        };
        let ran = mperf.wrapping_sub(mperf0);
        if ran < CLOCK_MIN_MPERF {
            return None;
        }
        self.start = Some((aperf, mperf));
        effective_mhz(tsc_khz, aperf.wrapping_sub(aperf0), ran)
    }
}

/// CPUID leaf 0x16: the rated base and boost clock, in MHz. Intel only.
fn rated_mhz(regs: &impl Registers) -> Option<(u32, u32)> {
    if regs.cpuid(0, 0).0 < 0x16 {
        return None;
    }
    let (base, boost, ..) = regs.cpuid(0x16, 0);
    let (base, boost) = (base & 0xFFFF, boost & 0xFFFF);
    (base != 0 && boost != 0).then_some((base, boost))
}

#[cfg(not(test))]
pub use machine::*;

#[cfg(not(test))]
mod machine {
    use super::super::{cpuid, inl, percpu, rdmsr, sti, sti_hlt, time, wrmsr, RacyCell, RankedKLock, X64};
    use super::*;
    use core::arch::asm;
    use core::sync::atomic::{compiler_fence, AtomicU32, AtomicU64, Ordering};
    use makepad_os_core::hal::Arch;
    use makepad_os_core::slab::MAX_CPUS;

    const MSR_IA32_MPERF: u32 = 0xE7;
    const MSR_IA32_APERF: u32 = 0xE8;
    /// A core that ran too little to be measured for this long has no current clock.
    const CLOCK_STALE_NS: u64 = 1_000_000_000;

    /// The calling CPU. Interrupts are off, or the caller is pinned, wherever it is used.
    struct ThisCpu;

    impl Registers for ThisCpu {
        fn cpuid(&self, leaf: u32, subleaf: u32) -> (u32, u32, u32, u32) {
            cpuid(leaf, subleaf)
        }
        fn rdmsr(&self, msr: u32) -> u64 {
            rdmsr(msr)
        }
        fn wrmsr(&mut self, msr: u32, value: u64) {
            // SAFETY: only `detect` and `request` write, and only performance registers this
            // CPU advertises, with values inside the range it reports.
            unsafe { wrmsr(msr, value) }
        }
    }

    struct Local {
        features: Features,
        hard_rt: bool,
        window: ClockWindow,
    }

    /// The last measurement of one core, written by that core.
    struct Clock {
        mhz: AtomicU32,
        at_ns: AtomicU64,
        /// The cycles `mhz` was measured over.
        aperf: AtomicU64,
        mperf: AtomicU64,
    }

    impl Clock {
        const NONE: Self = Self { mhz: AtomicU32::new(0), at_ns: AtomicU64::new(0), aperf: AtomicU64::new(0), mperf: AtomicU64::new(0) };
    }

    /// One clock measurement, for the flight recorder.
    pub struct ClockSample {
        pub mhz: u32,
        pub aperf: u64,
        pub mperf: u64,
    }

    static LOCALS: [RacyCell<Local>; MAX_CPUS] =
        [const { RacyCell::new(Local { features: Features::NONE, hard_rt: false, window: ClockWindow::NEW }) }; MAX_CPUS];
    static CLOCKS: [Clock; MAX_CPUS] = [const { Clock::NONE }; MAX_CPUS];
    static SMN_LOCK: RankedKLock<(), { makepad_os_core::lockdep::rank::IRQ_DEV }> = RankedKLock::new(());

    /// All per-core accesses run here with local interrupts masked. No NMI path accesses LOCALS.
    /// Keeping the IRQ guard through WRMSR also keeps the request on the CPU whose caps we read.
    fn with_local<T>(f: impl FnOnce(&mut Local) -> T) -> T {
        let saved = X64::disable_irqs();
        compiler_fence(Ordering::SeqCst);
        // SAFETY: only this core reaches its entry, and nothing interrupts it meanwhile.
        let local = unsafe { &mut *LOCALS[percpu::core_id() as usize].get() };
        let value = f(local);
        compiler_fence(Ordering::SeqCst);
        X64::restore_irqs(saved);
        value
    }

    fn init_core() -> Features {
        with_local(|local| {
            local.features = detect(&mut ThisCpu, time::tsc_invariant());
            request(&mut ThisCpu, local.features.performance, local.hard_rt);
            local.features
        })
    }

    /// Called on the boot core after the clock is calibrated, before scheduling starts.
    pub fn init_bsp() {
        let found = init_core();
        match found.performance {
            Performance::Amd(c) => kprintln!(
                "[cpu-power] AMD CPPC enabled (highest={} nominal={} lowest={})",
                c.highest,
                c.nominal,
                c.lowest
            ),
            Performance::Intel(c) => kprintln!(
                "[cpu-power] Intel HWP enabled (highest={} guaranteed={} lowest={})",
                c.highest,
                c.guaranteed,
                c.lowest
            ),
            Performance::None => kprintln!("[cpu-power] no hardware performance control: the clock stays as the firmware set it"),
        }
        if found.mwait {
            kprintln!("[cpu-power] MWAIT C1 idle active");
        }
        if let Some((base, boost)) = rated_mhz(&ThisCpu) {
            kprintln!("[cpu-power] rated {} MHz base, {} MHz boost", base, boost);
        }
    }

    /// Same for an application processor, called on that processor: the cores of a hybrid CPU
    /// differ in what they have and in their range.
    pub fn init_ap() {
        init_core();
    }

    /// Called on a core as a Hard-RT thread takes it (before it counts as Hard-RT, so the thread
    /// never waits for the change) and when the core goes back to the OS.
    pub fn set_hard_rt(hard_rt: bool) {
        with_local(|local| {
            local.hard_rt = hard_rt;
            request(&mut ThisCpu, local.features.performance, hard_rt);
            // A Hard-RT core takes no tick, so nothing would keep its measurement current.
            local.window = ClockWindow::NEW;
            CLOCKS[percpu::core_id() as usize].mhz.store(0, Ordering::Relaxed);
        })
    }

    fn sample(local: &mut Local, now: u64) {
        if !local.features.clock {
            return;
        }
        let began = local.window.start;
        if let Some(mhz) = local.window.sample(now, time::tsc_khz(), || (rdmsr(MSR_IA32_APERF), rdmsr(MSR_IA32_MPERF))) {
            let clock = &CLOCKS[percpu::core_id() as usize];
            clock.mhz.store(mhz, Ordering::Relaxed);
            clock.at_ns.store(now, Ordering::Relaxed);
            if let (Some((aperf0, mperf0)), Some((aperf, mperf))) = (began, local.window.start) {
                clock.aperf.store(aperf.wrapping_sub(aperf0), Ordering::Relaxed);
                clock.mperf.store(mperf.wrapping_sub(mperf0), Ordering::Relaxed);
            }
        }
    }

    /// Called from the tick, which is what measures a core that never goes idle.
    pub fn sample_clock(now: u64) {
        with_local(|local| sample(local, now));
    }

    /// The clock `core` really ran at while it last worked, in MHz. 0 when the CPU cannot say,
    /// the core has been idle for a while or a Hard-RT thread holds it. Any core may ask.
    pub fn core_mhz(core: u32, now: u64) -> u32 {
        let clock = &CLOCKS[core as usize];
        if now.saturating_sub(clock.at_ns.load(Ordering::Relaxed)) > CLOCK_STALE_NS {
            return 0;
        }
        clock.mhz.load(Ordering::Relaxed)
    }

    /// The last measurement of `core`, however old. Only atomics: a fatal path or an NMI may ask,
    /// and one that interrupts the measurement may see parts of two.
    pub fn last_clock(core: usize) -> Option<ClockSample> {
        let clock = CLOCKS.get(core)?;
        let mhz = clock.mhz.load(Ordering::Relaxed);
        (mhz != 0).then(|| ClockSample { mhz, aperf: clock.aperf.load(Ordering::Relaxed), mperf: clock.mperf.load(Ordering::Relaxed) })
    }

    /// Sleeps until an interrupt. Entered with interrupts off after `watched` was seen to hold
    /// `seen`, returns with them on; a change of `watched` since then, or during an MWAIT, also
    /// ends it. A waker still sends its interrupt: HLT watches nothing.
    pub fn idle_wait(watched: &AtomicU64, seen: u64) {
        let idle = with_local(|local| {
            sample(local, time::monotonic_ns());
            idle_state(local.features.mwait, local.hard_rt)
        });
        if idle == Idle::Mwait {
            // SAFETY: CPUID advertises MONITOR, and the address is a live static.
            unsafe {
                asm!("monitor", in("rax") watched.as_ptr(), in("ecx") 0u32, in("edx") 0u32, options(nostack, preserves_flags));
            }
        }
        // Read after MONITOR, so a store in between cannot be missed.
        if watched.load(Ordering::SeqCst) == seen {
            match idle {
                Idle::Halt => return sti_hlt(),
                // SAFETY: hint 0 is C1; CPUID advertises ECX bit 0, which lets a masked
                // interrupt end the wait.
                Idle::Mwait => unsafe {
                    asm!("mwait", in("eax") 0u32, in("ecx") 1u32, options(nostack, preserves_flags));
                },
                Idle::Spin => {}
            }
        }
        sti();
        // STI takes effect after the next instruction: the caller may mask again at once.
        core::hint::spin_loop();
    }

    fn outl(port: u16, value: u32) {
        unsafe {
            asm!("out dx, eax", in("dx") port, in("eax") value, options(nostack, preserves_flags));
        }
    }

    /// PCI configuration mechanism 1 to 0000:00:00.0. All index/data transactions, including
    /// the SMN selector and its restore, are one IRQ-safe critical section.
    fn read_smn_temp() -> Option<i32> {
        const ADDRESS: u16 = 0xCF8;
        const DATA: u16 = 0xCFC;
        const HOST: u32 = 0x8000_0000;
        let _guard = SMN_LOCK.lock();
        let saved = inl(ADDRESS);
        outl(ADDRESS, HOST);
        let amd = inl(DATA) as u16 == 0x1022;
        outl(ADDRESS, HOST | 8);
        let bridge = inl(DATA) >> 16 == 0x0600;
        let temp = if amd && bridge {
            outl(ADDRESS, HOST | 0x60);
            let index = inl(DATA);
            outl(DATA, MSR_AMD_SMN_THM_CUR_TMP);
            outl(ADDRESS, HOST | 0x64);
            let raw = inl(DATA);
            outl(ADDRESS, HOST | 0x60);
            outl(DATA, index);
            decode_amd_smn_temp_mc(raw)
        } else {
            None
        };
        outl(ADDRESS, saved);
        temp
    }

    pub fn read_cpu_temp_mc() -> Option<i32> {
        with_local(|local| match local.features.sensor {
            Sensor::Smn => read_smn_temp(),
            Sensor::Dts { package } => dts_temp_mc(&ThisCpu, package),
            Sensor::None => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const HWP_CAPS: u64 = 0x0A10_2437;
    const CPPC_CAPS: u64 = 0xC498_4810;
    const FEATURES_1C: u32 = 1 << 3;
    const HYPERVISOR: u32 = 1 << 31;
    const DTS: u32 = 1;
    const PTM: u32 = 1 << 6;
    const HWP: u32 = 1 << 7;
    const EPP: u32 = 1 << 10;

    /// A CPU on which any register not listed raises #GP, as on real hardware.
    struct Fake {
        leaves: BTreeMap<u32, (u32, u32, u32, u32)>,
        msrs: BTreeMap<u32, u64>,
        writes: Vec<(u32, u64)>,
    }

    impl Fake {
        fn new(vendor: &[u8; 12], signature: u32, ecx1: u32, power: u32, msrs: &[(u32, u64)]) -> Self {
            let word = |at: usize| u32::from_le_bytes(vendor[at..at + 4].try_into().unwrap());
            let leaves = [
                (0, (0x16, word(0), word(8), word(4))),
                (1, (signature, 0, ecx1, 1 << 5)),
                (5, (64, 64, 3, 0x20)),
                (6, (power, 0, 1, 0)),
                (0x16, (3600, 5500, 100, 0)),
                (0x8000_0000, (0x8000_0008, 0, 0, 0)),
                (0x8000_0008, (0, 0, 0, 0)),
            ];
            Self { leaves: leaves.into(), msrs: msrs.iter().copied().collect(), writes: Vec::new() }
        }

        fn intel(power: u32, msrs: &[(u32, u64)]) -> Self {
            Self::new(b"GenuineIntel", 0xB_0671, FEATURES_1C, power, msrs)
        }

        fn amd(cppc: bool, msrs: &[(u32, u64)]) -> Self {
            let mut cpu = Self::new(b"AuthenticAMD", 0xB4_0F40, FEATURES_1C, 0, msrs);
            cpu.leaves.insert(0x8000_0008, (0, u32::from(cppc) << 27, 0, 0));
            cpu
        }
    }

    impl Registers for Fake {
        fn cpuid(&self, leaf: u32, _: u32) -> (u32, u32, u32, u32) {
            self.leaves[&leaf]
        }
        fn rdmsr(&self, msr: u32) -> u64 {
            let hwp_off = self.msrs.get(&MSR_IA32_PM_ENABLE).is_some_and(|v| v & 1 == 0);
            assert!(!(hwp_off && matches!(msr, MSR_IA32_HWP_CAPABILITIES | MSR_IA32_HWP_REQUEST)), "#GP: HWP is off");
            *self.msrs.get(&msr).unwrap_or_else(|| panic!("#GP: rdmsr {msr:#x}"))
        }
        fn wrmsr(&mut self, msr: u32, value: u64) {
            assert!(self.msrs.contains_key(&msr), "#GP: wrmsr {msr:#x}");
            self.msrs.insert(msr, value);
            self.writes.push((msr, value));
        }
    }

    fn hwp_msrs(enabled: u64, caps: u64) -> [(u32, u64); 3] {
        [(MSR_IA32_PM_ENABLE, enabled), (MSR_IA32_HWP_CAPABILITIES, caps), (MSR_IA32_HWP_REQUEST, 0)]
    }

    #[test]
    fn intel_hwp_needs_only_cpuid() {
        // Off after a reset, or already on (firmware that also has _CPC, or the kernel before a kexec).
        for (enabled, writes) in [(0, vec![(MSR_IA32_PM_ENABLE, 1)]), (1, vec![])] {
            let mut cpu = Fake::intel(HWP | EPP, &hwp_msrs(enabled, HWP_CAPS));
            let found = detect(&mut cpu, true);
            assert_eq!(cpu.writes, writes);
            let caps = decode_intel_hwp_caps(HWP_CAPS, true).unwrap();
            assert_eq!(found, Features { performance: Performance::Intel(caps), sensor: Sensor::None, mwait: true, clock: true });
            request(&mut cpu, found.performance, false);
            assert_eq!(cpu.msrs[&MSR_IA32_HWP_REQUEST], 0x8000_3710);
            request(&mut cpu, found.performance, true);
            assert_eq!(cpu.msrs[&MSR_IA32_HWP_REQUEST], 0x2424, "Hard-RT: guaranteed, fixed");
        }
        // Capabilities that make no sense: the CPU keeps its default request.
        let mut cpu = Fake::intel(HWP, &hwp_msrs(0, 0));
        let found = detect(&mut cpu, true);
        request(&mut cpu, found.performance, false);
        assert_eq!((found.performance, cpu.writes), (Performance::None, vec![(MSR_IA32_PM_ENABLE, 1)]));
    }

    #[test]
    fn every_core_is_judged_by_its_own_cpuid() {
        // No register is listed: touching any would panic.
        let mut plain = Fake::intel(DTS, &[]);
        assert_eq!(detect(&mut plain, false), Features { clock: true, ..Features::NONE });
        plain.leaves.insert(6, (0, 0, 0, 0));
        assert_eq!(detect(&mut plain, false), Features::NONE);
        plain.leaves.insert(0, (1, plain.leaves[&0].1, plain.leaves[&0].2, plain.leaves[&0].3));
        assert_eq!(detect(&mut plain, true), Features::NONE);
        assert_eq!(rated_mhz(&plain), None);
        // Guests, even ones that are told of every feature.
        for vendor in [b"GenuineIntel", b"AuthenticAMD", b"TCGTCGTCGTCG"] {
            let mut guest = Fake::new(vendor, 0xB4_0F40, FEATURES_1C | HYPERVISOR, DTS | PTM | HWP | EPP, &[]);
            guest.leaves.insert(0x8000_0008, (0, 1 << 27, 0, 0));
            let found = detect(&mut guest, true);
            assert_eq!(found, Features::NONE);
            request(&mut guest, found.performance, true);
            assert!(guest.writes.is_empty());
        }
    }

    #[test]
    fn amd_cppc_is_enabled_only_where_advertised() {
        let mut cpu = Fake::amd(false, &[]);
        assert_eq!(detect(&mut cpu, true).performance, Performance::None);
        let upper = 0xAB << 32;
        let mut cpu = Fake::amd(true, &[(MSR_AMD_CPPC_CAP1, CPPC_CAPS), (MSR_AMD_CPPC_ENABLE, 0), (MSR_AMD_CPPC_REQ, upper | 0xFF)]);
        let found = detect(&mut cpu, true);
        assert_eq!((found.sensor, found.clock), (Sensor::Smn, true));
        request(&mut cpu, found.performance, false);
        request(&mut cpu, found.performance, true);
        assert_eq!(cpu.writes, [(MSR_AMD_CPPC_ENABLE, 1), (MSR_AMD_CPPC_REQ, upper | 0x8000_48C4), (MSR_AMD_CPPC_REQ, upper | 0x9898)]);
        // Unusable capabilities: never switched on.
        let mut cpu = Fake::amd(true, &[(MSR_AMD_CPPC_CAP1, 0)]);
        assert_eq!(detect(&mut cpu, true).performance, Performance::None);
    }

    #[test]
    fn package_temperature_has_no_valid_bit() {
        let target = (MSR_TEMPERATURE_TARGET, 100 << 16);
        let core = (MSR_IA32_THERM_STATUS, 1 << 31 | 50 << 16);
        // Without HWP too: the sensor does not depend on it.
        let mut cpu = Fake::intel(DTS | PTM, &[target, (MSR_IA32_PACKAGE_THERM_STATUS, 35 << 16)]);
        assert_eq!(detect(&mut cpu, true).sensor, Sensor::Dts { package: true });
        assert_eq!(dts_temp_mc(&cpu, true), Some(65_000));
        let cpu = Fake::intel(0, &[target, (MSR_IA32_PACKAGE_THERM_STATUS, 1)]);
        assert_eq!(dts_temp_mc(&cpu, true), Some(100_000), "at the limit");
        for none in [0, u64::MAX] {
            let cpu = Fake::intel(0, &[target, core, (MSR_IA32_PACKAGE_THERM_STATUS, none)]);
            assert_eq!(dts_temp_mc(&cpu, true), Some(50_000), "the core's own instead");
        }
        let mut cpu = Fake::intel(DTS | HWP, &[&hwp_msrs(1, HWP_CAPS)[..], &[target, core]].concat());
        assert_eq!(detect(&mut cpu, true).sensor, Sensor::Dts { package: false });
        assert_eq!(dts_temp_mc(&cpu, false), Some(50_000));
        let cpu = Fake::intel(0, &[(MSR_TEMPERATURE_TARGET, 0), core]);
        assert_eq!(dts_temp_mc(&cpu, false), None);
    }

    #[test]
    fn effective_clock_counts_only_unhalted_cycles() {
        assert_eq!(effective_mhz(3_600_000, 5_500, 3_600), Some(5_500));
        assert_eq!(effective_mhz(3_600_000, 800, 3_600), Some(800));
        assert_eq!(effective_mhz(3_600_000, u64::MAX, u64::MAX), Some(3_600));
        assert_eq!(effective_mhz(3_600_000, 1, 0), None);
        assert_eq!(effective_mhz(3_600_000, u64::MAX, 1), None);
        assert_eq!(rated_mhz(&Fake::intel(0, &[])), Some((3600, 5500)));

        let mut window = ClockWindow::NEW;
        let start = u64::MAX - 10; // the counters may wrap
        let at = |n: u64| (start.wrapping_add(2 * n), start.wrapping_add(n));
        assert_eq!(window.sample(5, 3_000_000, || at(0)), None);
        assert_eq!(window.sample(5 + CLOCK_PERIOD_NS - 1, 3_000_000, || panic!("too early")), None);
        assert_eq!(window.sample(5 + CLOCK_PERIOD_NS, 3_000_000, || at(10)), None, "asleep nearly throughout");
        assert_eq!(window.sample(6 + CLOCK_PERIOD_NS, 3_000_000, || panic!("just looked")), None);
        assert_eq!(window.sample(5 + 2 * CLOCK_PERIOD_NS, 3_000_000, || at(CLOCK_MIN_MPERF)), Some(6_000));
    }

    #[test]
    fn a_hard_rt_core_never_halts() {
        assert_eq!([idle_state(false, true), idle_state(true, true)], [Idle::Spin; 2]);
        assert_eq!([idle_state(false, false), idle_state(true, false)], [Idle::Halt, Idle::Mwait]);
    }
}
