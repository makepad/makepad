//! PSCI (v0.2 / 1.0) through SMC or HVC, as the device tree's `/psci` node says, and the
//! RK3399's six-core bring-up: four Cortex-A53 (`MPIDR 0x000..0x003`) as OS/JIT cores, two
//! Cortex-A72 (`0x100`, `0x101`) as Hard-RT cores.

use super::{entry, irq, mmu, timer, MAX_CPUS};
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::arm64::{psci_result, psci_version, rk3399_role, PsciError, PSCI_CPU_ON_64, PSCI_SYSTEM_OFF, PSCI_SYSTEM_RESET, PSCI_VERSION, RK3399_CORES};
use makepad_os_core::dtb::DtbView;
use makepad_os_core::hal::CoreRole;

use makepad_os_core::arm64::{PSCI_AFFINITY_INFO_64, PSCI_CPU_OFF};

static KEXEC_PARK_REQUESTED: AtomicBool = AtomicBool::new(false);

/// AFFINITY_INFO reports OFF after firmware has finished CPU_OFF, including late arrivals
/// whose CPU_ON succeeded but whose online report timed out.
pub fn park_secondaries() -> bool {
    super::sched_arm64::quiesce_for_kexec()
}

pub(super) fn request_park() {
    KEXEC_PARK_REQUESTED.store(true, Ordering::Release);
}

pub(super) fn wait_for_offline() -> bool {
    let start = timer::monotonic_ns();
    loop {
        if CPUS[1..].iter().all(|c| {
            let mpidr = c.mpidr.load(Ordering::Acquire);
            mpidr == u64::MAX || call(PSCI_AFFINITY_INFO_64, mpidr, 0, 0) == 1
        }) {
            super::rk3399_boot::restore_boot_aliases();
            return true;
        }
        if timer::monotonic_ns().wrapping_sub(start) >= 100_000_000 {
            return false;
        }
        core::hint::spin_loop();
    }
}

const CONDUIT_SMC: u8 = 1;
const CONDUIT_HVC: u8 = 2;
static CONDUIT: AtomicU8 = AtomicU8::new(CONDUIT_SMC);

/// How long a started core has to report in.
const ONLINE_TIMEOUT_US: u64 = 200_000;

/// One core of the machine, by kernel slot.
pub struct CpuSlot {
    pub mpidr: AtomicU64,
    pub online: AtomicBool,
    pub role: AtomicU8,
}

pub static CPUS: [CpuSlot; MAX_CPUS] = [const { CpuSlot { mpidr: AtomicU64::new(u64::MAX), online: AtomicBool::new(false), role: AtomicU8::new(0) } }; MAX_CPUS];

/// Picks SMC or HVC from `/psci`'s `method` (SMC, the RK3399's, when absent).
pub fn init(dtb: &DtbView) {
    let method = dtb.find_node(|n| n.depth == 1 && n.name == "psci").and_then(|n| n.prop("method")).and_then(|p| p.as_str());
    CONDUIT.store(if method == Some("hvc") { CONDUIT_HVC } else { CONDUIT_SMC }, Ordering::Relaxed);
}

/// One SMC Calling Convention call; x4..x17 may be clobbered by older firmware.
pub fn call(fid: u32, a1: u64, a2: u64, a3: u64) -> i64 {
    let mut x0 = u64::from(fid);
    // SAFETY: a firmware call; it returns here with the result in x0.
    unsafe {
        if CONDUIT.load(Ordering::Relaxed) == CONDUIT_HVC {
            asm!("hvc #0", inout("x0") x0, inout("x1") a1 => _, inout("x2") a2 => _, inout("x3") a3 => _,
                out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _, out("x10") _, out("x11") _,
                out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _, out("x17") _, options(nostack));
        } else {
            asm!("smc #0", inout("x0") x0, inout("x1") a1 => _, inout("x2") a2 => _, inout("x3") a3 => _,
                out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _, out("x10") _, out("x11") _,
                out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _, out("x17") _, options(nostack));
        }
    }
    x0 as i64
}

pub fn version() -> (u16, u16) {
    psci_version(call(PSCI_VERSION, 0, 0, 0) as u64)
}

pub fn cpu_on(mpidr: u64, entry_pa: u64, context: u64) -> Result<(), PsciError> {
    psci_result(call(PSCI_CPU_ON_64, mpidr, entry_pa, context)).map(|_| ())
}

pub fn system_off() -> ! {
    call(PSCI_SYSTEM_OFF, 0, 0, 0);
    loop {
        // SAFETY: nothing left to do on this core.
        unsafe { asm!("wfi", options(nomem, nostack)) }
    }
}

pub fn system_reset() -> ! {
    call(PSCI_SYSTEM_RESET, 0, 0, 0);
    loop {
        // SAFETY: as above.
        unsafe { asm!("wfi", options(nomem, nostack)) }
    }
}

fn current_mpidr() -> u64 {
    let mpidr: u64;
    // SAFETY: reading the core's affinity.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)) };
    mpidr & 0xFF_00FF_FFFF
}

pub fn role(slot: usize) -> CoreRole {
    CoreRole::from_u8(CPUS.get(slot).map_or(0, |c| c.role.load(Ordering::Relaxed)))
}

pub fn online_count() -> usize {
    CPUS.iter().filter(|c| c.online.load(Ordering::Acquire)).count()
}

/// Registers the boot core as slot 0.
pub fn register_boot_core() {
    let mpidr = current_mpidr();
    CPUS[0].mpidr.store(mpidr, Ordering::Relaxed);
    CPUS[0].role.store(rk3399_role(mpidr) as u8, Ordering::Relaxed);
    CPUS[0].online.store(true, Ordering::Release);
    irq::set_core_mpidr(0, mpidr);
}

/// What happened to one secondary core.
#[derive(Clone, Copy, Debug)]
pub struct BringUp {
    pub slot: usize,
    pub mpidr: u64,
    pub result: Result<(), PsciError>,
    pub online: bool,
}

/// Starts every core the device tree lists (the RK3399's six when it lists none) other than
/// the boot core, one at a time, each waited for. Returns what happened to each.
pub fn start_secondaries(dtb: &DtbView, out: &mut [Option<BringUp>; MAX_CPUS]) -> usize {
    let mut mpidrs = [0u64; MAX_CPUS];
    let mut n = dtb.collect_cpu_mpidrs(&mut mpidrs);
    if n == 0 {
        for (i, (m, _)) in RK3399_CORES.iter().enumerate() {
            mpidrs[i] = *m;
        }
        n = RK3399_CORES.len();
    }
    let boot = current_mpidr();
    let entry_pa = mmu::kernel_virt_to_phys(entry::_secondary_start as *const () as u64);
    let mut slot = 1;
    for &mpidr in &mpidrs[..n] {
        let mpidr = mpidr & 0xFF_00FF_FFFF;
        if mpidr == boot || slot >= MAX_CPUS {
            continue;
        }
        let c = &CPUS[slot];
        c.mpidr.store(mpidr, Ordering::Relaxed);
        c.role.store(rk3399_role(mpidr) as u8, Ordering::Relaxed);
        irq::set_core_mpidr(slot, mpidr);
        let result = cpu_on(mpidr, entry_pa, slot as u64);
        let mut online = false;
        if result.is_ok() {
            let start = timer::monotonic_ns();
            while timer::monotonic_ns() - start < ONLINE_TIMEOUT_US * 1000 {
                if c.online.load(Ordering::Acquire) {
                    online = true;
                    break;
                }
                core::hint::spin_loop();
            }
        }
        out[slot] = Some(BringUp { slot, mpidr, result, online });
        slot += 1;
    }
    slot - 1
}

/// A secondary core, in the higher half on its own stack: its GIC redistributor and CPU
/// interface, then it reports in and idles with interrupts on (it takes SGIs).
pub extern "C" fn arm64_secondary_main(slot: u64) -> ! {
    let slot = slot as usize;
    use makepad_os_core::{arm64::TIMER_PPI_INTID, hal::IrqController};
    let Some(gic) = irq::gic() else { park_offline(); };
    if unsafe { gic.init_cpu() }.is_err() { park_offline(); }
    let rt = role(slot) == CoreRole::HardRt;
    if !rt {
        gic.enable(TIMER_PPI_INTID);
        timer::arm_tick_ms(4);
    }
    CPUS[slot].online.store(true, Ordering::Release);
    unsafe { asm!("msr daifclr, #2", options(nostack)) };
    if rt { super::sched_arm64::rt_worker_loop(slot) }
    super::sched_arm64::idle_loop()
}

fn park_offline() -> ! {
    unsafe { asm!("msr daifset, #0xf", "isb", options(nostack)) };
    timer::stop();
    call(PSCI_CPU_OFF, 0, 0, 0);
    loop { unsafe { asm!("wfe", options(nostack)) }; }
}

pub fn kexec_park_requested() -> bool { KEXEC_PARK_REQUESTED.load(Ordering::Acquire) }

pub fn park_if_requested() {
    let c = super::core_index();
    if c != 0 && kexec_park_requested() {
        CPUS[c].online.store(false, Ordering::Release);
        park_offline();
    }
}
