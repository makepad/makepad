//! Per-logical-CPU performance requests, idle entry and temperature sensors.
use super::{cpuid, inl, percpu, rdmsr, sti, sti_hlt, time, wrmsr, RankedKLock, RacyCell, X64};
use core::arch::asm;
use core::sync::atomic::{compiler_fence, AtomicU32, AtomicU8, Ordering};
use makepad_os_core::acpi_aml::CpcPackage;
use makepad_os_core::cpu_power_math::*;
use makepad_os_core::hal::{Arch, HalError};
use makepad_os_core::slab::MAX_CPUS;

#[derive(Clone, Copy)]
enum Performance {
    None,
    Amd(AmdCppcCaps),
    Intel(IntelHwpCaps),
}

#[derive(Clone, Copy)]
enum Sensor {
    None,
    Smn,
    Dts { package: bool },
}

struct Local {
    performance: Performance,
    sensor: Sensor,
    mwait: bool,
    hard_rt: bool,
    applied: Option<PowerProfile>,
}

static LOCALS: [RacyCell<Local>; MAX_CPUS] = [const {
    RacyCell::new(Local {
        performance: Performance::None,
        sensor: Sensor::None,
        mwait: false,
        hard_rt: false,
        applied: None,
    })
}; MAX_CPUS];
static GLOBAL_PROFILE: AtomicU8 = AtomicU8::new(PowerProfile::Balanced as u8);
static SMN_LOCK: RankedKLock<(), { makepad_os_core::lockdep::rank::IRQ_DEV }> = RankedKLock::new(());

/// All per-core accesses run here with local interrupts masked. No NMI path accesses LOCALS.
/// Keeping the IRQ guard through WRMSR also keeps the request on the CPU whose caps we read.
fn with_local<T>(f: impl FnOnce(&mut Local) -> T) -> T {
    let saved = X64::disable_irqs();
    compiler_fence(Ordering::SeqCst);
    let local = unsafe { &mut *LOCALS[percpu::core_id() as usize].get() };
    let value = f(local);
    compiler_fence(Ordering::SeqCst);
    X64::restore_irqs(saved);
    value
}

fn global_profile() -> PowerProfile {
    match GLOBAL_PROFILE.load(Ordering::Acquire) {
        1 => PowerProfile::Performance,
        2 => PowerProfile::PowerSaver,
        _ => PowerProfile::Balanced,
    }
}

fn apply(local: &mut Local) {
    let profile = if local.hard_rt { PowerProfile::HardRtLock } else { global_profile() };
    if local.applied == Some(profile) {
        return;
    }
    match local.performance {
        Performance::Amd(c) => {
            // Own only the CPPC min/max/desired/EPP bytes; preserve upper fields on newer CPUs.
            let keep = rdmsr(MSR_AMD_CPPC_REQ) & !0xFFFF_FFFF;
            unsafe {
                wrmsr(MSR_AMD_CPPC_REQ, keep | encode_amd_cppc_req(c, profile));
            }
        }
        Performance::Intel(c) => unsafe {
            // Per-logical-processor request, autonomous desired performance, no package override.
            wrmsr(MSR_IA32_HWP_REQUEST, encode_intel_hwp_req(c, profile));
        },
        Performance::None => return,
    }
    local.applied = Some(profile);
}

fn init_core(cpc: Option<&CpcPackage>, boot: bool) {
    let (max_leaf, b, c, d) = cpuid(0, 0);
    if max_leaf < 1 {
        return;
    }
    let vendor = detect_vendor(b, c, d);
    let (signature, _, features, edx) = cpuid(1, 0);
    let hypervisor = features & (1 << 31) != 0;
    let leaf5 = if max_leaf >= 5 { cpuid(5, 0) } else { (0, 0, 0, 0) };
    let power = if max_leaf >= 6 { cpuid(6, 0).0 } else { 0 };
    let mwait = mwait_c1e_safe(decode_mwait_caps(features, leaf5, power), hypervisor, time::tsc_invariant());
    let mut performance = Performance::None;
    let mut sensor = Sensor::None;
    if !hypervisor && edx & (1 << 5) != 0 {
        match vendor {
            CpuVendor::Amd => {
                let base = (signature >> 8) & 15;
                let family = if base == 15 { base + ((signature >> 20) & 255) } else { base };
                if matches!(family, 0x17 | 0x19 | 0x1A) {
                    sensor = Sensor::Smn;
                }
                if cpuid(0x8000_0000, 0).0 >= 0x8000_0008 && cpuid(0x8000_0008, 0).1 & (1 << 27) != 0 {
                    if let Some(caps) = decode_amd_cppc_caps(rdmsr(MSR_AMD_CPPC_CAP1)) {
                        unsafe {
                            wrmsr(MSR_AMD_CPPC_ENABLE, 1);
                        }
                        performance = Performance::Amd(caps);
                    }
                }
            }
            CpuVendor::Intel if power & (1 << 7) != 0 => {
                if power & 1 != 0 {
                    sensor = Sensor::Dts { package: power & (1 << 6) != 0 };
                }
                // Intel SDM vol. 3, 16.4.2: HWP_CAPABILITIES is accessible only after
                // HWP_ENABLE. For cold enable, check independent firmware bounds first.
                let enabled = rdmsr(MSR_IA32_PM_ENABLE) & 1 != 0;
                if !enabled && cpc.is_some_and(CpcPackage::has_valid_literal_range) {
                    unsafe {
                        wrmsr(MSR_IA32_PM_ENABLE, 1);
                    }
                }
                if enabled || rdmsr(MSR_IA32_PM_ENABLE) & 1 != 0 {
                    if let Some(caps) = decode_intel_hwp_caps(rdmsr(MSR_IA32_HWP_CAPABILITIES), power & (1 << 10) != 0)
                    {
                        performance = Performance::Intel(caps);
                    }
                }
            }
            _ => {}
        }
    }
    with_local(|local| {
        local.performance = performance;
        local.sensor = sensor;
        local.mwait = mwait;
        local.applied = None;
        apply(local);
    });
    if boot {
        match performance {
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
            Performance::None => {}
        }
        if mwait {
            kprintln!("[cpu-power] MWAIT C1E idle active");
        }
    }
}

#[allow(dead_code)] // Boot and scheduler entry points are wired by Slice 3B.
pub fn init_bsp() {
    init_core(None, true);
}

#[allow(dead_code)]
pub fn init_ap() {
    init_core(None, false);
}

/// Boot alternative when the processor's own literal _CPC is available. Called on that CPU,
/// before scheduling starts, exactly as for init_bsp/init_ap.
#[allow(dead_code)]
pub fn init_with_cpc(cpc: &CpcPackage) {
    init_core(Some(cpc), percpu::core_id() == 0);
}

/// Publishes system policy. Each peer consumes it at its next scheduler tick or idle entry.
/// Leaving a Hard-RT reservation also consumes the most recently published policy.
#[allow(dead_code)]
pub fn set_global_profile(profile: PowerProfile) -> Result<(), HalError> {
    if profile == PowerProfile::HardRtLock {
        return Err(HalError::InvalidArg);
    }
    with_local(|local| {
        if matches!(local.performance, Performance::None) {
            return Err(HalError::Unsupported);
        }
        GLOBAL_PROFILE.store(profile as u8, Ordering::Release);
        apply(local);
        Ok(())
    })
}

#[allow(dead_code)]
pub fn set_core_rt_override(rt_active: bool) {
    with_local(|local| {
        local.hard_rt = rt_active;
        apply(local);
    });
}

#[allow(dead_code)]
pub fn sync_profile() {
    with_local(apply);
}

/// Entry with IF clear, return with IF set. The caller supplies the cache line it pokes when
/// queueing work. The queue check follows MONITOR so an intervening store cannot be lost.
#[allow(dead_code)]
pub fn idle_wait(poke: &AtomicU32, has_work: impl FnOnce() -> bool) {
    let mwait = with_local(|local| {
        apply(local);
        local.mwait
    });
    if mwait {
        unsafe {
            asm!("monitor", in("rax") poke.as_ptr(), in("ecx") 0u32, in("edx") 0u32, options(nostack, preserves_flags));
        }
    }
    if has_work() {
        sti();
    } else if mwait {
        unsafe {
            asm!("mwait", in("eax") 0u32, in("ecx") 1u32, options(nostack, preserves_flags));
        }
        sti();
    } else {
        sti_hlt();
    }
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

#[allow(dead_code)]
pub fn read_cpu_temp_mc() -> Option<i32> {
    with_local(|local| match local.sensor {
        Sensor::Smn => read_smn_temp(),
        Sensor::Dts { package } => {
            let tj_max = (rdmsr(MSR_TEMPERATURE_TARGET) >> 16) as u8;
            let core = decode_intel_dts_temp_mc(rdmsr(MSR_IA32_THERM_STATUS), tj_max);
            core.or_else(|| {
                if package {
                    decode_intel_dts_temp_mc(rdmsr(MSR_IA32_PACKAGE_THERM_STATUS), tj_max)
                } else {
                    None
                }
            })
        }
        Sensor::None => None,
    })
}
