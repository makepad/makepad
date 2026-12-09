//! Starts up to `MAX_CPUS` Apple cores one at a time via the FDT's m1n1 spin table or native
//! RVBAR and PMGR registers. Cores without a wake method stay off. Online cores handle IPIs and park on request.
//!
//! The trampoline drops to EL1 if needed and installs the boot CPU's 16 KiB translation tables
//! and a private stack. An unconfirmed wake stops reuse of the shared launch block and blocks kexec.
use super::apple_hw::{dma_sync, install_guard, Regs};
use super::super::{apple_aic::{self, AppleAic, IpiTarget}, mm_heap, mmu::phys_to_virt, timer, RacyCell};
use super::super::{apple_kexec::{collect_secondary_cpus, SmpKexecHandoff}, apple_mmu};
use super::{map_device, virt_to_phys};
use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use makepad_os_core::apple_silicon::*;
use makepad_os_core::arm64::{PteFlags, SCTLR_EL1_MMU_OFF, SCTLR_EL1_MMU_ON};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hal::{HalError, IrqController};

pub const MAX_CPUS: usize = 64;
const STACK_ORDER: usize = mm_heap::order_for(64 * 1024, PAGE_SIZE_16K);
const PARK_MAGIC: u64 = 0x4d4b_5050_4152_4b31;
const PARK_MAGIC_OFF: usize = 0x0ff0;
const PARK_VER_OFF: usize = 0x0ff8;
const PARK_RELEASE_OFF: usize = 0x1000;
const PARK_ACK_OFF: usize = 0x1800;
const RVBAR_ADDR_MASK: u64 = 0x0000_ffff_ffff_f000;
static PARK_PAGE_PA: AtomicU64 = AtomicU64::new(0);
static STACK_BASES: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
const VECTOR_PING: u8 = 1;
const VECTOR_PARK: u8 = 2;
const OFF: u8 = 0;
const ONLINE: u8 = 1;
const PARKED: u8 = 2;

/// What the trampoline loads, in its order. Cleaned to the point of coherency before each wake:
/// the core reads it with its MMU and caches off.
#[repr(C)]
struct Launch {
    mair: u64,
    tcr: u64,
    ttbr0: u64,
    ttbr1: u64,
    sctlr: u64,
    entry: u64,
    stack: u64,
    slot: u64,
}
static LAUNCH: RacyCell<Launch> = RacyCell::new(Launch { mair: 0, tcr: 0, ttbr0: 0, ttbr1: 0, sctlr: 0, entry: 0, stack: 0, slot: 0 });
static STATE: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(OFF) }; MAX_CPUS];
static PONGS: AtomicU32 = AtomicU32::new(0);
static PARK: AtomicBool = AtomicBool::new(false);
static TARGETS: AtomicPtr<IpiTarget> = AtomicPtr::new(core::ptr::null_mut());
static TARGET_COUNT: AtomicUsize = AtomicUsize::new(0);

global_asm!(
    r#"
    .text
    .balign 16384
    .global mkp_apple_secondary_start
mkp_apple_secondary_start:
    mrs x0, CurrentEL
    cmp x0, #(2 << 2)
    b.ne 2f
    mov x0, #(1 << 31)
    orr x0, x0, #(3 << 40)
    msr hcr_el2, x0
    isb
    mrs x1, hcr_el2
    msr cntvoff_el2, xzr
    tbz x1, #34, 96f
    mov x0, #0xc03
    msr cnthctl_el2, x0
    mov x0, #(3 << 20)
    mrs x2, id_aa64pfr1_el1
    ubfx x2, x2, #24, #4
    cbz x2, 95f
    orr x0, x0, #(3 << 24)
95: msr cptr_el2, x0
    b 97f
96: mov x0, #3
    msr cnthctl_el2, x0
    mov x0, #0x33ff
    msr cptr_el2, x0
97: mrs x0, id_aa64pfr0_el1
    ubfx x2, x0, #4, #4
    cmp x2, #2
    b.ne 94f
    msr hstr_el2, xzr
94: msr vttbr_el2, xzr
    ldr x0, ={sctlr_off}
    tbz x1, #34, 93f
    msr S3_5_C1_C0_0, x0
    b 92f
93: msr sctlr_el1, x0
92: mov x0, #0x3c5
    msr spsr_el2, x0
    adr x0, 2f
    msr elr_el2, x0
    isb
    eret
2:  ldr x0, ={sctlr_off}
    msr sctlr_el1, x0
    mov x0, #(3 << 20)
    msr cpacr_el1, x0
    msr daifset, #0xf
    isb
    adrp x1, {launch}
    add x1, x1, :lo12:{launch}
    ldp x2, x3, [x1]
    msr mair_el1, x2
    msr tcr_el1, x3
    ldp x2, x3, [x1, #16]
    msr ttbr0_el1, x2
    msr ttbr1_el1, x3
    dsb sy
    isb
    tlbi vmalle1
    ic iallu
    dsb sy
    isb
    ldp x4, x5, [x1, #32]
    ldp x6, x0, [x1, #48]
    msr sctlr_el1, x4
    isb
    mov sp, x6
    br x5
    .ltorg
    .global mkp_apple_secondary_end
mkp_apple_secondary_end:

    .balign 16
    .global mkp_apple_park_trampoline
mkp_apple_park_trampoline:
    mrs x4, sctlr_el1
    bic x4, x4, #1
    bic x4, x4, #4
    bic x4, x4, #0x1000
    dsb sy
    msr sctlr_el1, x4
    isb
    tlbi vmalle1
    ic iallu
    dsb sy
    isb
    str xzr, [x0]
    dsb sy
    mov x4, #1
    str x4, [x1]
    dsb sy
    sev
1:  ldr x2, [x0]
    cbnz x2, 2f
    wfe
    b 1b
2:  str xzr, [x0]
    dsb sy
    ic iallu
    dsb sy
    isb
    mov x0, xzr
    mov x1, xzr
    mov x3, xzr
    br x2
    .global mkp_apple_park_trampoline_end
mkp_apple_park_trampoline_end:
"#,
    launch = sym LAUNCH,
    sctlr_off = const SCTLR_EL1_MMU_OFF,
);
extern "C" {
    static mkp_apple_secondary_start: u8;
    static mkp_apple_secondary_end: u8;
    static mkp_apple_park_trampoline: u8;
    static mkp_apple_park_trampoline_end: u8;
}

#[derive(Clone, Copy)]
struct ParkPage { pa: u64, va: u64, cached: bool }

impl ParkPage {
    fn prepare(wakes: &[(u64, WakeMethod)]) -> Result<Self, &'static str> {
        let mask = !(PAGE_SIZE_16K as u64 - 1);
        let mut wakeable = wakes.iter().map(|&(_, w)| w).filter(|w| *w != WakeMethod::None);
        let first = wakeable.next().ok_or("no wakeable CPUs")?;
        if let WakeMethod::SpinTable { release_pa } = first {
            let pa = release_pa & mask;
            if wakeable.all(|w| matches!(w, WakeMethod::SpinTable { release_pa } if release_pa & mask == pa)) {
                if let Some(va) = apple_mmu::map_mmio_16k(pa, PAGE_SIZE_16K as u64, PteFlags::NormalNcDma) {
                    let r = Regs::from_va(va, PAGE_SIZE_16K as u32);
                    if r.read64(PARK_MAGIC_OFF as u32) == Ok(PARK_MAGIC) {
                        if r.read64(PARK_VER_OFF as u32) != Ok(1) { return Err("unsupported park page version"); }
                        apple_mmu::ensure_ttbr0_exec_page(pa).map_err(|_| "cannot identity-map inherited park page")?;
                        return Ok(Self { pa, va, cached: false });
                    }
                }
            }
        }
        let code = core::ptr::addr_of!(mkp_apple_park_trampoline);
        let code_len = (core::ptr::addr_of!(mkp_apple_park_trampoline_end) as usize).checked_sub(code as usize)
            .filter(|&n| n != 0 && n <= PARK_MAGIC_OFF).ok_or("invalid park trampoline")?;
        let order = apple_mmu::PAGE_16K_ORDER;
        let mut skipped = Vec::new();
        let result = loop {
            let Some(pa) = mm_heap::alloc_frames(order) else { break Err("no frame for park page") };
            match apple_mmu::ensure_ttbr0_exec_page(pa) {
                Ok(()) => break Ok(pa),
                Err(HalError::AlreadyMapped) => {
                    if skipped.try_reserve(1).is_err() {
                        mm_heap::free_frames(pa, order);
                        break Err("no memory for park page search");
                    }
                    skipped.push(pa);
                }
                Err(_) => {
                    mm_heap::free_frames(pa, order);
                    break Err("cannot identity-map park page");
                }
            }
        };
        for frame in skipped { mm_heap::free_frames(frame, order); }
        let pa = result?;
        let va = phys_to_virt(pa);
        // This freshly allocated page is exclusively ours until PARK_PAGE_PA is published.
        unsafe {
            core::ptr::write_bytes(va as *mut u8, 0, PAGE_SIZE_16K);
            core::ptr::copy_nonoverlapping(code, va as *mut u8, code_len);
            ((va + PARK_MAGIC_OFF as u64) as *mut u64).write(PARK_MAGIC);
            ((va + PARK_VER_OFF as u64) as *mut u64).write(1);
        }
        dma_sync(va, PAGE_SIZE_16K);
        apple_mmu::sync_jit_icache(va, va, 0x1000);
        Ok(Self { pa, va, cached: true })
    }

    fn word(self, offset: usize, slot: usize) -> *mut u64 {
        (self.va + (offset + slot * 8) as u64) as *mut u64
    }

    fn clear(self, offset: usize, slot: usize) {
        let addr = self.word(offset, slot);
        unsafe { addr.write_volatile(0) };
        if self.cached { dma_sync(addr as u64, 8); }
    }

    fn acknowledgement(self, slot: usize) -> u64 {
        let addr = self.word(PARK_ACK_OFF, slot);
        if self.cached { dma_sync(addr as u64, 8); }
        unsafe { addr.read_volatile() }
    }
}

fn targets() -> &'static [IpiTarget] {
    let p = TARGETS.load(Ordering::Acquire);
    if p.is_null() {
        return &[];
    }
    // SAFETY: published once by `Smp::prepare` from a leaked slice, never freed.
    unsafe { core::slice::from_raw_parts(p, TARGET_COUNT.load(Ordering::Acquire)) }
}

/// A secondary's life: online, then pings answered until it is told to park.
extern "C" fn secondary_main(slot: u64) -> ! {
    unsafe { asm!("msr tpidr_el1, {}", "isb", in(reg) slot, options(nostack)) };
    install_guard();
    unsafe { asm!("msr cntp_ctl_el0, xzr", "msr cntv_ctl_el0, xzr", "mov x9, #1",
        "msr S3_5_C15_C1_1, x9", "isb", out("x9") _, options(nostack)) };
    // The identity map was only for the switch.
    unsafe { asm!("mrs x9, tcr_el1", "orr x9, x9, #0x80", "msr tcr_el1, x9", "isb", "tlbi vmalle1", "dsb sy", "isb", out("x9") _, options(nostack)) };
    let slot = slot as usize;
    targets()[slot].set_mpidr(apple_aic::current_mpidr());
    STATE[slot].store(ONLINE, Ordering::Release);
    unsafe { asm!("dsb sy", "sev", options(nostack)) };
    while !PARK.load(Ordering::Acquire) {
        if unsafe { apple_aic::mkp_apple_wait_event() } != 2 {
            continue;
        }
        if apple_aic::take_fiq(true).ipi {
            if let Some(t) = targets().get(slot) {
                t.take_vectors(|v| match v {
                    VECTOR_PING => {
                        PONGS.fetch_add(1, Ordering::AcqRel);
                    }
                    VECTOR_PARK => PARK.store(true, Ordering::Release),
                    _ => {}
                });
            }
        }
    }
    unsafe { asm!("msr daifset, #0xf", "isb", "msr cntp_ctl_el0, xzr", "msr cntv_ctl_el0, xzr",
        "mov x9, #1", "msr S3_5_C15_C1_1, x9", "isb", out("x9") _, options(nostack)) };
    let park = PARK_PAGE_PA.load(Ordering::Acquire);
    if park != 0 {
        let stack = STACK_BASES[slot].load(Ordering::Acquire);
        let target = &targets()[slot] as *const IpiTarget as u64;
        // Fixed register inputs survive cache maintenance. After cleaning the stack there
        // are no Rust calls, spills or returns before the MMU-off trampoline.
        unsafe { asm!(
            "mrs x5, ctr_el0", "ubfx x5, x5, #16, #4", "mov x6, #4", "lsl x6, x6, x5",
            "neg x7, x6", "add x5, x3, #64", "and x3, x3, x7",
            "2: dc civac, x3", "add x3, x3, x6", "cmp x3, x5", "b.lo 2b",
            "add x5, x4, #16, lsl #12", "and x4, x4, x7",
            "3: dc civac, x4", "add x4, x4, x6", "cmp x4, x5", "b.lo 3b", "dsb sy",
            "mrs x9, tcr_el1", "bic x9, x9, #0x80", "msr tcr_el1, x9", "isb",
            "tlbi vmalle1", "ic iallu", "dsb sy", "isb", "br x2",
            in("x0") park + (PARK_RELEASE_OFF + slot * 8) as u64,
            in("x1") park + (PARK_ACK_OFF + slot * 8) as u64,
            in("x2") park, in("x3") target, in("x4") stack, options(noreturn, nostack)
        ) };
    }
    STATE[slot].store(PARKED, Ordering::Release);
    loop {
        unsafe { asm!("wfe", options(nomem, nostack)) }
    }
}

pub struct Smp {
    /// Slot 0 is the boot CPU; the AIC sends IPIs by this order.
    pub targets: &'static [IpiTarget],
    wakes: Vec<(u64, WakeMethod)>,
    single_die: bool,
    park_page: Option<ParkPage>,
    unconfirmed_release: bool,
    unwakeable: usize,
    error: Option<String>,
    pinged: u32,
}

impl Smp {
    /// The cores of the FDT, boot CPU first, and how each one is woken. Needs the heap.
    pub fn prepare(info: &ApplePlatformInfo, boot_mpidr: u64) -> Self {
        let mut list = Vec::from([IpiTarget::new(boot_mpidr)]);
        let mut wakes = collect_secondary_cpus(info, boot_mpidr);
        wakes.truncate(MAX_CPUS - 1);
        list.extend(wakes.iter().map(|&(id, _)| IpiTarget::new(id)));
        let single_die = info.aic.map_or(1, |a| a.die_count) <= 1;
        let targets: &'static [IpiTarget] = Box::leak(list.into_boxed_slice());
        TARGET_COUNT.store(targets.len(), Ordering::Release);
        TARGETS.store(targets.as_ptr().cast_mut(), Ordering::Release);
        STATE[0].store(ONLINE, Ordering::Release);
        Self {
            targets, wakes, single_die, park_page: None,
            unconfirmed_release: false, unwakeable: 0, error: None, pinged: 0,
        }
    }

    pub fn online(&self) -> usize {
        STATE.iter().filter(|s| s.load(Ordering::Acquire) == ONLINE).count()
    }

    /// Wakes every core with a wake method, one at a time; then pings them all.
    pub fn start(&mut self, aic: Option<&AppleAic>, log: &mut dyn core::fmt::Write) {
        if self.wakes.iter().all(|&(_, w)| w == WakeMethod::None) {
            self.unwakeable = self.wakes.len();
            let _ = writeln!(log, "[smp] {}", self.status());
            return;
        }
        if let Err(e) = self.set_up_launch() {
            self.error = Some(String::from(e));
            let _ = writeln!(log, "[smp] {e}");
            return;
        }
        let entry_pa = virt_to_phys(core::ptr::addr_of!(mkp_apple_secondary_start) as u64);
        let Some(entry_pa) = entry_pa else {
            self.error = Some(String::from("trampoline not mapped"));
            return;
        };
        match ParkPage::prepare(&self.wakes) {
            Ok(park) => {
                PARK_PAGE_PA.store(park.pa, Ordering::Release);
                self.park_page = Some(park);
            }
            Err(e) => { let _ = writeln!(log, "[smp] {e}"); }
        }
        let mut blocks = Vec::new();
        let boot = self.targets[0].mpidr();
        let cluster_mask = if self.single_die { 0xff00 } else { !0xff };
        let same_cluster = |id: u64| id & cluster_mask == boot & cluster_mask;
        let order = (0..self.wakes.len()).filter(|&i| same_cluster(self.wakes[i].0))
            .chain((0..self.wakes.len()).filter(|&i| !same_cluster(self.wakes[i].0)));
        for i in order {
            let slot = i + 1;
            let (fdt_mpidr, wake) = self.wakes[i];
            if wake == WakeMethod::None {
                self.unwakeable += 1;
                continue;
            }
            let Some(stack) = mm_heap::alloc_frames(STACK_ORDER) else {
                self.error = Some(String::from("no memory for stacks"));
                break;
            };
            STACK_BASES[slot].store(phys_to_virt(stack), Ordering::Release);
            // SAFETY: the boot CPU alone writes the launch block, between wakes.
            unsafe {
                let l = &mut *LAUNCH.get();
                l.stack = phys_to_virt(stack) + (mm_heap::PAGE << STACK_ORDER) as u64;
                l.slot = slot as u64;
            }
            dma_sync(LAUNCH.get() as u64, core::mem::size_of::<Launch>());
            if let Err(e) = release(fdt_mpidr, wake, entry_pa, &mut blocks) {
                mm_heap::free_frames(stack, STACK_ORDER);
                let _ = writeln!(log, "[smp] CPU {slot}: {e}");
                self.error = Some(format!("CPU {slot}: {e}"));
                break;
            }
            if !wait_online(slot, timer::freq_hz() / 10) {
                // This core may still enter the old image after the timeout.
                self.unconfirmed_release = true;
                let _ = writeln!(log, "[smp] CPU {slot} did not come online; no further wakes");
                self.error = Some(format!("CPU {slot} silent"));
                break;
            }
        }
        if let Some(aic) = aic {
            for slot in 1..self.targets.len() {
                if STATE[slot].load(Ordering::Acquire) == ONLINE {
                    aic.send_ipi(slot as u32, VECTOR_PING);
                    self.pinged += 1;
                }
            }
        }
        let start = timer::counter();
        while PONGS.load(Ordering::Acquire) != self.pinged && timer::counter().wrapping_sub(start) < timer::freq_hz() / 20 {
            core::hint::spin_loop();
        }
        let _ = writeln!(log, "[smp] {}", self.status());
    }

    /// The launch block for every core: the boot CPU's translation registers, with the identity
    /// mapping of the trampoline in the low tables.
    fn set_up_launch(&self) -> Result<(), &'static str> {
        let start = core::ptr::addr_of!(mkp_apple_secondary_start) as u64;
        let end = core::ptr::addr_of!(mkp_apple_secondary_end) as u64;
        let pa = virt_to_phys(start).ok_or("trampoline not mapped")?;
        apple_mmu::ensure_ttbr0_exec_page(pa & !(PAGE_SIZE_16K as u64 - 1)).map_err(|_| "cannot map secondary trampoline")?;
        let (mair, tcr, ttbr0, ttbr1): (u64, u64, u64, u64);
        unsafe {
            asm!("mrs {}, mair_el1", "mrs {}, tcr_el1", "mrs {}, ttbr0_el1", "mrs {}, ttbr1_el1",
                 out(reg) mair, out(reg) tcr, out(reg) ttbr0, out(reg) ttbr1, options(nomem, nostack));
            let l = &mut *LAUNCH.get();
            *l = Launch { mair, tcr: tcr & !0x80, ttbr0, ttbr1, sctlr: SCTLR_EL1_MMU_ON, entry: secondary_main as *const () as u64, stack: 0, slot: 0 };
        }
        dma_sync(start, (end - start) as usize);
        Ok(())
    }

    /// Tells every online secondary to park (it stops answering and sleeps in `wfe`).
    pub fn park(&self, aic: Option<&AppleAic>) {
        PARK.store(true, Ordering::Release);
        if let Some(aic) = aic {
            for slot in 1..self.targets.len() {
                if STATE[slot].load(Ordering::Acquire) == ONLINE {
                    aic.send_ipi(slot as u32, VECTOR_PARK);
                }
            }
        }
    }

    pub fn kexec_safe(&self) -> bool {
        !self.unconfirmed_release && (self.online() <= 1 || self.park_page.is_some())
    }

    pub fn kexec_handoff(&self) -> Option<SmpKexecHandoff> {
        let park = self.park_page?;
        let releases: Vec<_> = self.wakes.iter().enumerate().filter_map(|(i, &(id, _))| {
            let slot = i + 1;
            (STATE[slot].load(Ordering::Acquire) == ONLINE).then_some((id, park.pa + (PARK_RELEASE_OFF + slot * 8) as u64))
        }).collect();
        if releases.is_empty() { return None; }
        Some(SmpKexecHandoff { park_page: DtbMemRegion { base: park.pa, size: PAGE_SIZE_16K as u64 },
            single_die: self.single_die, releases })
    }

    pub fn park_for_kexec(&self, aic: Option<&AppleAic>) -> Result<(), &'static str> {
        if self.unconfirmed_release { return Err("unconfirmed secondary CPU release; kexec blocked"); }
        let online = (1..self.targets.len()).filter(|&s| STATE[s].load(Ordering::Acquire) == ONLINE);
        if online.clone().next().is_none() { return Ok(()); }
        let park = self.park_page.ok_or("no SMP park page")?;
        for slot in online.clone() {
            park.clear(PARK_RELEASE_OFF, slot);
            park.clear(PARK_ACK_OFF, slot);
        }
        unsafe { asm!("dsb sy", options(nostack)) };
        PARK.store(true, Ordering::Release);
        let start = timer::counter();
        let limit = timer::freq_hz() / 10;
        let interval = timer::freq_hz() / 200;
        let mut next_ipi = 0;
        loop {
            let elapsed = timer::counter().wrapping_sub(start);
            let mut all_parked = true;
            for slot in online.clone() {
                match park.acknowledgement(slot) {
                    1 => continue,
                    0 => all_parked = false,
                    _ => return Err("invalid secondary park acknowledgement"),
                }
                if elapsed >= next_ipi {
                    if let Some(aic) = aic { aic.send_ipi(slot as u32, VECTOR_PARK); }
                }
            }
            if all_parked { break; }
            if elapsed >= limit { return Err("secondary failed to park for kexec"); }
            if elapsed >= next_ipi { next_ipi = elapsed + interval; }
            core::hint::spin_loop();
        }
        timer::delay_us(100);
        for slot in online { STATE[slot].store(PARKED, Ordering::Release); }
        Ok(())
    }

    pub fn status(&self) -> String {
        let mut text = format!("SMP {}/{} CPUs online", self.online(), self.targets.len());
        if self.pinged > 0 {
            text += &format!(", IPI ping {}/{}", PONGS.load(Ordering::Acquire), self.pinged);
        }
        let parked = STATE.iter().filter(|s| s.load(Ordering::Acquire) == PARKED).count();
        if parked > 0 {
            text += &format!(", {parked} parked");
        }
        if self.unwakeable > 0 {
            text += &format!(", {} without a wake method", self.unwakeable);
        }
        if let Some(e) = &self.error {
            text += &format!(" ({e})");
        }
        text
    }
}

fn wait_online(slot: usize, ticks: u64) -> bool {
    let start = timer::counter();
    while STATE[slot].load(Ordering::Acquire) != ONLINE {
        if timer::counter().wrapping_sub(start) >= ticks { return false; }
        core::hint::spin_loop();
    }
    true
}

/// Releases one secondary via its spin table or unlocked native RVBAR + PMGR registers.
fn release(fdt_mpidr: u64, wake: WakeMethod, entry_pa: u64, pages: &mut Vec<(u64, u64)>) -> Result<(), &'static str> {
    match wake {
        WakeMethod::SpinTable { release_pa } => {
            if release_pa & 7 != 0 { return Err("unaligned cpu-release-addr"); }
            let page = release_pa & !(PAGE_SIZE_16K as u64 - 1);
            let va = match pages.iter().find(|p| p.0 == page) {
                Some(&(_, va)) => va,
                None => {
                    let va = map_device(DtbMemRegion { base: page, size: PAGE_SIZE_16K as u64 },
                        PteFlags::NormalNcDma).ok_or("cannot map spin table")?;
                    pages.push((page, va));
                    va
                }
            };
            unsafe {
                ((va + (release_pa - page)) as *mut u64).write_volatile(entry_pa);
                asm!("dsb sy", "sev", options(nostack));
            }
            Ok(())
        }
        WakeMethod::ApplePmgr { impl_reg_pa, pmgr_start_pa, bit } => {
            if bit >= 32 { return Err("invalid PMGR core bit"); }
            if entry_pa & !RVBAR_ADDR_MASK != 0 { return Err("unrepresentable RVBAR address"); }
            let off = (pmgr_start_pa & 0xfff) as u32;
            let core = (fdt_mpidr & 0xff) as u32;
            let per_cluster = matches!(off, 0x8 | 0xc | 0x10 | 0x14);
            if per_cluster && core >= 32 { return Err("invalid cluster core bit"); }
            let rvbar = Regs::map(impl_reg_pa, 8)?;
            let orig = rvbar.read64(0)?;
            if orig & 1 != 0 { return Err("RVBAR locked by firmware"); }
            let preserved = (orig & 0xffff_0000_0000_0000) | entry_pa;
            let mut rb = orig;
            for value in [preserved, entry_pa] {
                rvbar.write64(0, value)?;
                unsafe { asm!("dsb sy", options(nostack)) };
                rb = rvbar.read64(0)?;
                if rb & RVBAR_ADDR_MASK == entry_pa { break; }
            }
            if rb & RVBAR_ADDR_MASK != entry_pa { return Err("RVBAR write did not take"); }
            if !per_cluster { return Regs::map(pmgr_start_pa, 4)?.update(0, 1 << bit, 1 << bit); }
            let misc = Regs::map(pmgr_start_pa & !0xfff, 0x20)?;
            misc.write(0x4, 1 << bit)?;
            unsafe { asm!("dsb sy", options(nostack)) };
            if matches!(off, 0x8 | 0xc) {
                misc.write(0x8, if off == 0x8 { 1 << core } else { 0 })?;
                misc.write(0xc, if off == 0xc { 1 << core } else { 0 })?;
            } else {
                misc.write(off, 1 << core)?;
            }
            unsafe { asm!("dsb sy", "sev", options(nostack)) };
            Ok(())
        }
        WakeMethod::None => Err("no wake method"),
    }
}
