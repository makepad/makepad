//! Secondary CPUs of the Apple bring-up: up to `MAX_CPUS` cores, woken one at a time, each
//! answering fast-IPI pings and parking on request.
//!
//! A core is started by its FDT node's `WakeMethod`: m1n1's spin table (the entry's physical
//! address written to `cpu-release-addr`, then `sev`), or natively (RVBAR in the core's
//! implementation registers, then its bit in the PMGR `CPU_START` register). A core without
//! either stays off and is counted. The trampoline drops EL2 to EL1 when needed, loads the
//! boot CPU's translation registers (16 KiB granule) and runs `secondary_main` on a stack of
//! its own in the high half. The launch block is shared, so cores are woken one after the
//! other; a core that is not online within 100 ms stops the walk (it might still read the block).
//!
//! Cost: about 100 µs per core at boot; afterwards a secondary sleeps in `wfi` until an IPI.
use super::apple_hw::{dma_sync, install_guard, Regs};
use super::super::{apple_aic::{self, AppleAic, IpiTarget}, mm_heap, mmu::phys_to_virt, timer, RacyCell};
use super::{map_device, virt_to_phys, TABLES};
use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU8, AtomicUsize, Ordering};
use makepad_os_core::apple_silicon::*;
use makepad_os_core::arm64::{PteFlags, SCTLR_EL1_MMU_OFF, SCTLR_EL1_MMU_ON};
use makepad_os_core::drv::Mmio;
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hal::IrqController;

pub const MAX_CPUS: usize = 64;
const STACK_ORDER: usize = 4; // 64 KiB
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
    .balign 4096
    .global mkp_apple_secondary_start
mkp_apple_secondary_start:
    mrs x0, CurrentEL
    cmp x0, #(2 << 2)
    b.ne 2f
    mrs x0, hcr_el2
    and x0, x0, #(3 << 40)
    orr x0, x0, #(1 << 31)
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
"#,
    launch = sym LAUNCH,
    sctlr_off = const SCTLR_EL1_MMU_OFF,
);
extern "C" {
    static mkp_apple_secondary_start: u8;
    static mkp_apple_secondary_end: u8;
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
    install_guard();
    // The identity map was only for the switch.
    unsafe { asm!("mrs x9, tcr_el1", "orr x9, x9, #0x80", "msr tcr_el1, x9", "isb", "tlbi vmalle1", "dsb sy", "isb", out("x9") _, options(nostack)) };
    let slot = slot as usize;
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
    STATE[slot].store(PARKED, Ordering::Release);
    loop {
        unsafe { asm!("wfe", options(nomem, nostack)) }
    }
}

pub struct Smp {
    /// Slot 0 is the boot CPU; the AIC sends IPIs by this order.
    pub targets: &'static [IpiTarget],
    wakes: Vec<WakeMethod>,
    unwakeable: usize,
    error: Option<String>,
    pinged: u32,
}

impl Smp {
    /// The cores of the FDT, boot CPU first, and how each one is woken. Needs the heap.
    pub fn prepare(info: &ApplePlatformInfo, boot_mpidr: u64) -> Self {
        let mut list = Vec::from([IpiTarget::new(boot_mpidr)]);
        let mut wakes = Vec::new();
        info.visit_secondary_cpus(boot_mpidr, |mpidr, wake| {
            if list.len() < MAX_CPUS {
                list.push(IpiTarget::new(mpidr));
                wakes.push(wake);
            }
        });
        let targets: &'static [IpiTarget] = Box::leak(list.into_boxed_slice());
        TARGET_COUNT.store(targets.len(), Ordering::Release);
        TARGETS.store(targets.as_ptr().cast_mut(), Ordering::Release);
        STATE[0].store(ONLINE, Ordering::Release);
        Self { targets, wakes, unwakeable: 0, error: None, pinged: 0 }
    }

    pub fn online(&self) -> usize {
        STATE.iter().filter(|s| s.load(Ordering::Acquire) == ONLINE).count()
    }

    /// Wakes every core with a wake method, one at a time; then pings them all.
    pub fn start(&mut self, aic: Option<&AppleAic>, log: &mut dyn core::fmt::Write) {
        if self.wakes.iter().all(|&w| w == WakeMethod::None) {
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
        let mut blocks: Vec<(u64, u64)> = Vec::new();
        for slot in 1..=self.wakes.len() {
            let wake = self.wakes[slot - 1];
            if wake == WakeMethod::None {
                self.unwakeable += 1;
                continue;
            }
            let Some(stack) = mm_heap::alloc_frames(STACK_ORDER) else {
                self.error = Some(String::from("no memory for stacks"));
                break;
            };
            // SAFETY: the boot CPU alone writes the launch block, between wakes.
            unsafe {
                let l = &mut *LAUNCH.get();
                l.stack = phys_to_virt(stack) + (mm_heap::PAGE << STACK_ORDER) as u64;
                l.slot = slot as u64;
            }
            dma_sync(LAUNCH.get() as u64, core::mem::size_of::<Launch>());
            if let Err(e) = release(wake, entry_pa, &mut blocks) {
                mm_heap::free_frames(stack, STACK_ORDER);
                let _ = writeln!(log, "[smp] CPU {slot}: {e}");
                self.error = Some(format!("CPU {slot}: {e}"));
                break;
            }
            let start = timer::counter();
            while STATE[slot].load(Ordering::Acquire) != ONLINE {
                if timer::counter().wrapping_sub(start) >= timer::freq_hz() / 10 {
                    break;
                }
                core::hint::spin_loop();
            }
            if STATE[slot].load(Ordering::Acquire) != ONLINE {
                // The core may still come and read the block: no further wakes.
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
        let _ = writeln!(log, "[smp] {}", self.status());
    }

    /// The launch block for every core: the boot CPU's translation registers, with the identity
    /// map of the trampoline's 32 MiB block in the low tables.
    fn set_up_launch(&self) -> Result<(), &'static str> {
        let start = core::ptr::addr_of!(mkp_apple_secondary_start) as u64;
        let end = core::ptr::addr_of!(mkp_apple_secondary_end) as u64;
        let pa = virt_to_phys(start).ok_or("trampoline not mapped")?;
        let (mair, tcr, ttbr0, ttbr1): (u64, u64, u64, u64);
        unsafe {
            asm!("mrs {}, mair_el1", "mrs {}, tcr_el1", "mrs {}, ttbr0_el1", "mrs {}, ttbr1_el1",
                 out(reg) mair, out(reg) tcr, out(reg) ttbr0, out(reg) ttbr1, options(nomem, nostack));
            let t = TABLES.get();
            let identity = core::ptr::addr_of_mut!((*t).identity).cast::<u64>();
            let switch = core::ptr::addr_of_mut!((*t).switch).cast::<u64>();
            let switch_pa = virt_to_phys(switch as u64).ok_or("boot tables not mapped")?;
            let l1 = identity.add(l1_index_16k(pa));
            if l1.read_volatile() & !0x3fff != switch_pa {
                return Err("trampoline outside the identity map's slot");
            }
            let l2 = switch.add(l2_index_16k(pa));
            if l2.read_volatile() == 0 {
                l2.write_volatile(l2_block_desc_16k(pa & !(BLOCK_SIZE_32M - 1), PteFlags::KernelRx));
            }
            dma_sync(identity as u64, 2 * ENTRIES_PER_16K_TABLE * 8);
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

/// Starts one core at `entry_pa`. Spin-table release words are mapped (Device, uncached, so
/// the core sees the write with its caches off) once per 32 MiB block.
fn release(wake: WakeMethod, entry_pa: u64, blocks: &mut Vec<(u64, u64)>) -> Result<(), &'static str> {
    match wake {
        WakeMethod::SpinTable { release_pa } => {
            if release_pa & 7 != 0 {
                return Err("unaligned cpu-release-addr");
            }
            let block = release_pa & !(BLOCK_SIZE_32M - 1);
            let va = match blocks.iter().find(|b| b.0 == block) {
                Some(&(_, va)) => va,
                None => {
                    let va = map_device(DtbMemRegion { base: block, size: BLOCK_SIZE_32M }, PteFlags::DeviceMmio).ok_or("device window full")?;
                    blocks.push((block, va));
                    va
                }
            };
            unsafe {
                ((va + (release_pa - block)) as *mut u64).write_volatile(entry_pa);
                asm!("dsb sy", "sev", options(nostack));
            }
            Ok(())
        }
        WakeMethod::ApplePmgr { impl_reg_pa, pmgr_start_pa, bit } => {
            let rvbar = Regs::map(impl_reg_pa, 8)?;
            rvbar.w64(0, entry_pa);
            if rvbar.r64(0) & !0xfff != entry_pa & !0xfff {
                return Err("RVBAR not taken");
            }
            let start = Regs::map(pmgr_start_pa, 4)?;
            start.update(0, 1 << bit, 1 << bit)
        }
        WakeMethod::None => Err("no wake method"),
    }
}
