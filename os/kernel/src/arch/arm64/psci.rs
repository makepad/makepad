//! PSCI through SMC or HVC as selected by `/psci`, with board-specific CPU topology.

#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
#[path = "board/rpi5/affinity.rs"]
pub(super) mod affinity;

use super::{irq, timer, MAX_CPUS};
#[cfg(not(feature = "board-apple"))]
use super::{entry, mmu};
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::arm64::PSCI_SYSTEM_OFF;
#[cfg(not(feature = "board-apple"))]
use makepad_os_core::arm64::{psci_result, psci_version, PsciError, PSCI_CPU_ON_64, PSCI_SYSTEM_RESET, PSCI_VERSION};
#[cfg(not(feature = "board-apple"))]
use makepad_os_core::dtb::DtbView;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
use makepad_os_rk3399_soc::cpu::{rk3399_role, RK3399_CORES};
use makepad_os_core::hal::CoreRole;

use makepad_os_core::arm64::PSCI_CPU_OFF;
#[cfg(not(feature = "board-apple"))]
use makepad_os_core::arm64::PSCI_AFFINITY_INFO_64;

static KEXEC_PARK_REQUESTED: AtomicBool = AtomicBool::new(false);

/// AFFINITY_INFO reports OFF after firmware has finished CPU_OFF, including late arrivals
/// whose CPU_ON succeeded but whose online report timed out.
#[cfg(not(feature = "board-apple"))]
pub fn park_secondaries() -> bool {
    super::sched_arm64::quiesce_for_kexec()
}

#[cfg(not(feature = "board-apple"))]
pub(super) fn request_park() {
    KEXEC_PARK_REQUESTED.store(true, Ordering::Release);
}

#[cfg(not(feature = "board-apple"))]
pub(super) fn wait_for_offline() -> bool {
    let start = timer::monotonic_ns();
    loop {
        if CPUS[1..].iter().all(|c| {
            let mpidr = c.mpidr.load(Ordering::Acquire);
            mpidr == u64::MAX || call(PSCI_AFFINITY_INFO_64, mpidr, 0, 0) == 1
        }) {
            #[cfg(feature = "board-rk3399")]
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
#[cfg(not(feature = "board-apple"))]
const ONLINE_TIMEOUT_US: u64 = 200_000;

/// One core of the machine, by kernel slot.
pub struct CpuSlot {
    pub mpidr: AtomicU64,
    pub role: AtomicU8,
    pub is_big: AtomicBool,
}

pub static CPUS: [CpuSlot; MAX_CPUS] = [const {
    CpuSlot {
        mpidr: AtomicU64::new(u64::MAX),
        role: AtomicU8::new(0),
        is_big: AtomicBool::new(false),
    }
}; MAX_CPUS];

/// Picks SMC or HVC from `/psci`'s `method` (SMC, the RK3399's, when absent).
#[cfg(not(feature = "board-apple"))]
pub fn init(dtb: &DtbView) {
    let method = dtb.find_node(|n| n.depth == 1 && n.name == "psci").and_then(|n| n.prop("method")).and_then(|p| p.as_str());
    CONDUIT.store(if method == Some("hvc") { CONDUIT_HVC } else { CONDUIT_SMC }, Ordering::Relaxed);
}

/// One SMC Calling Convention call; x4..x17 may be clobbered by older firmware.
#[inline]
fn invoke(fid: u32, x1: &mut u64, x2: &mut u64, x3: &mut u64) -> i64 {
    let mut x0 = u64::from(fid);
    // SAFETY: firmware returns here with results in x0..x3. Both conduits have the same clobbers.
    unsafe {
        if CONDUIT.load(Ordering::Relaxed) == CONDUIT_HVC {
            asm!("hvc #0", inout("x0") x0, inout("x1") *x1, inout("x2") *x2, inout("x3") *x3,
                out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _, out("x10") _, out("x11") _,
                out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _, out("x17") _, options(nostack));
        } else {
            asm!("smc #0", inout("x0") x0, inout("x1") *x1, inout("x2") *x2, inout("x3") *x3,
                out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _, out("x10") _, out("x11") _,
                out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _, out("x17") _, options(nostack));
        }
    }
    x0 as i64
}

pub fn call(fid: u32, mut a1: u64, mut a2: u64, mut a3: u64) -> i64 {
    invoke(fid, &mut a1, &mut a2, &mut a3)
}

#[cfg(not(feature = "board-apple"))]
fn call4(fid: u32, mut a1: u64, mut a2: u64, mut a3: u64) -> (i64, u64, u64, u64) {
    let status = invoke(fid, &mut a1, &mut a2, &mut a3);
    (status, a1, a2, a3)
}

#[cfg(not(feature = "board-apple"))]
const TRNG_RND64: u32 = 0xC400_0053;

/// ARM DEN0098. VERSION and FEATURES return signed 32-bit results in w0.
#[cfg(not(feature = "board-apple"))]
pub(super) fn smccc_trng_probe() -> bool {
    const TRNG_VERSION: u32 = 0x8400_0050;
    const TRNG_FEATURES: u32 = 0x8400_0051;
    static SUPPORT: AtomicU8 = AtomicU8::new(0);
    match SUPPORT.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let supported = call(TRNG_VERSION, 0, 0, 0) as i32 >= 0x0001_0000
                && call(TRNG_FEATURES, u64::from(TRNG_RND64), 0, 0) as i32 >= 0;
            SUPPORT.store(if supported { 1 } else { 2 }, Ordering::Relaxed);
            supported
        }
    }
}

#[cfg(not(feature = "board-apple"))]
pub(super) fn smccc_trng_word() -> Option<u64> {
    const NO_ENTROPY: i64 = -3;
    if !smccc_trng_probe() { return None; }
    for _ in 0..16 {
        match call4(TRNG_RND64, 64, 0, 0) {
            (0, _, _, word) => return Some(word),
            (NO_ENTROPY, ..) => core::hint::spin_loop(),
            _ => return None,
        }
    }
    None
}

#[cfg(not(feature = "board-apple"))]
pub fn version() -> (u16, u16) {
    psci_version(call(PSCI_VERSION, 0, 0, 0) as u64)
}

#[cfg(not(feature = "board-apple"))]
pub fn cpu_on(mpidr: u64, entry_pa: u64, context: u64) -> Result<(), PsciError> {
    psci_result(call(PSCI_CPU_ON_64, mpidr, entry_pa, context)).map(|_| ())
}

#[allow(dead_code)]
pub fn system_off() -> ! {
    call(PSCI_SYSTEM_OFF, 0, 0, 0);
    loop {
        // SAFETY: nothing left to do on this core.
        unsafe { asm!("wfi", options(nomem, nostack)) }
    }
}

#[cfg(not(feature = "board-apple"))]
pub fn system_reset() -> ! {
    call(PSCI_SYSTEM_RESET, 0, 0, 0);
    loop {
        // SAFETY: as above.
        unsafe { asm!("wfi", options(nomem, nostack)) }
    }
}

/// Type 0 requests an architectural warm reset. Vendor cookies are firmware-specific.
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
pub fn system_reset2(reset_type: u32, cookie: u64) -> Result<(), PsciError> {
    affinity::reset2(reset_type, cookie, call)
}

pub fn role(slot: usize) -> CoreRole {
    CoreRole::from_u8(CPUS.get(slot).map_or(0, |c| c.role.load(Ordering::Relaxed)))
}

pub fn is_big(slot: usize) -> bool {
    CPUS.get(slot).is_some_and(|c| c.is_big.load(Ordering::Relaxed))
}

// Publish the slot metadata with the bit. One acquire snapshots all
// online slots without probing the whole array with interrupts masked.
const _: () = assert!(MAX_CPUS <= u64::BITS as usize);
static ONLINE: AtomicU64 = AtomicU64::new(0);

fn set_online(slot: usize, online: bool) {
    if online {
        super::sched_arm64::prepare_core(slot);
        ONLINE.fetch_or(1 << slot, Ordering::Release);
    } else {
        ONLINE.fetch_and(!(1 << slot), Ordering::Release);
    }
}

pub fn is_online(slot: usize) -> bool {
    slot < MAX_CPUS && ONLINE.load(Ordering::Acquire) & (1 << slot) != 0
}

pub fn online_cpus() -> impl Iterator<Item = usize> {
    super::run_queue::cpu_indices(ONLINE.load(Ordering::Acquire))
}

pub fn online_count() -> usize {
    ONLINE.load(Ordering::Acquire).count_ones() as usize
}

/// The A76s, and the RK3566's A55s, are interchangeable OS cores. Only the RK3399 reserves its big
/// cluster for hard real-time work.
#[cfg(not(feature = "board-apple"))]
fn register_core(slot: usize, mpidr: u64) {
    #[cfg(any(feature = "board-rk3566", all(feature = "board-rpi5", not(feature = "board-rk3399"))))]
    let (role, big) = (CoreRole::OsJit, true);
    #[cfg(feature = "board-rk3399")]
    let (role, big) = {
        let role = rk3399_role(mpidr);
        (role, role == CoreRole::HardRt)
    };
    let core = &CPUS[slot];
    core.role.store(role as u8, Ordering::Relaxed);
    core.is_big.store(big, Ordering::Relaxed);
    core.mpidr.store(mpidr, Ordering::Release);
}

/// Registers the boot core as slot 0.
#[cfg(not(feature = "board-apple"))]
pub fn register_boot_core() {
    register_core(0, irq::read_mpidr());
    set_online(0, true);
}

/// Registers an Apple Silicon core slot directly (no PSCI firmware on Apple Silicon).
#[cfg(feature = "board-apple")]
pub fn register_apple_core(slot: usize, mpidr: u64, role: CoreRole, is_big: bool, online: bool) {
    if slot >= MAX_CPUS { return; }
    CPUS[slot].mpidr.store(mpidr, Ordering::Relaxed);
    CPUS[slot].role.store(role as u8, Ordering::Relaxed);
    CPUS[slot].is_big.store(is_big, Ordering::Relaxed);
    set_online(slot, online);
}

/// What happened to one secondary core.
#[derive(Clone, Copy, Debug)]
#[cfg(not(feature = "board-apple"))]
pub struct BringUp {
    pub slot: usize,
    pub mpidr: u64,
    pub result: Result<(), PsciError>,
    pub online: bool,
}

/// Starts every core the device tree lists (the board's defaults when it lists none) other than
/// the boot core, one at a time, each waited for. Returns what happened to each.
#[cfg(not(feature = "board-apple"))]
pub fn start_secondaries(dtb: &DtbView, out: &mut [Option<BringUp>; MAX_CPUS]) -> usize {
    let mut mpidrs = [0u64; MAX_CPUS];
    let mut n = dtb.collect_cpu_mpidrs(&mut mpidrs);
    #[cfg(any(feature = "board-rk3566", all(feature = "board-rpi5", not(feature = "board-rk3399"))))]
    {
        // A disabled CPU list is an explicit choice, unlike an absent list.
        if n == 0 && dtb.find_node(|node| node.parent_name() == "cpus" && node.name == "cpu").is_some() {
            return 0;
        }
        #[cfg(feature = "board-rk3566")]
        use super::board::rk3566::gic as affinity;
        n = affinity::cpu_list(&mut mpidrs, n);
    }
    #[cfg(feature = "board-rk3399")]
    if n == 0 {
        for (i, (m, _)) in RK3399_CORES.iter().enumerate() {
            mpidrs[i] = *m;
        }
        n = RK3399_CORES.len();
    }
    let boot = irq::read_mpidr();
    let entry_pa = mmu::kernel_virt_to_phys(entry::_secondary_start as *const () as u64);
    let mut slot = 1;
    for &mpidr in &mpidrs[..n] {
        let mpidr = mpidr & 0xFF_00FF_FFFF;
        if mpidr == boot || slot >= MAX_CPUS {
            continue;
        }
        register_core(slot, mpidr);
        let result = cpu_on(mpidr, entry_pa, slot as u64);
        let mut online = false;
        if result.is_ok() {
            let start = timer::monotonic_ns();
            while timer::monotonic_ns() - start < ONLINE_TIMEOUT_US * 1000 {
                if is_online(slot) {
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

/// A secondary core, in the higher half on its own stack: its private IRQs and GIC CPU
/// interface, then it reports in and idles with interrupts on (it takes SGIs).
pub extern "C" fn arm64_secondary_main(slot: u64) -> ! {
    let slot = slot as usize;
    #[cfg(feature = "gic-v3")]
    use makepad_os_core::hal::IrqController;
    let Some(gic) = irq::gic() else { park_offline(); };
    if unsafe { gic.init_cpu() }.is_err() { park_offline(); }
    let rt = role(slot) == CoreRole::HardRt;
    #[cfg(feature = "gic-v3")]
    gic.enable(irq::TIMER_PPI_INTID);
    timer::arm_tick_ms(4);
    set_online(slot, true);
    unsafe { asm!("msr daifclr, #2", options(nostack)) };
    if rt { super::sched_arm64::rt_worker_loop(slot) }
    super::sched_arm64::idle_loop()
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, unbounded_loop, reason = "powers this core off and never returns"))]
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
        set_online(c, false);
        super::sched_arm64::leave_timer(c);
        park_offline();
    }
}
