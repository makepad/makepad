//! Apple external interrupt delivery and the independent per-CPU FIQ sources.
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::apple_silicon::{fast_ipi_target, timer_fiq_pending, AicGen, AicLayout, AicNode};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hal::{HalError, IrqController};

/// Kernel slot order is the order of this slice. Each online CPU owns one inbox. Repeated
/// sends of the same vector coalesce while the hardware doorbell is pending.
pub struct IpiTarget {
    mpidr: u64,
    vectors: [AtomicU64; 4],
}
impl IpiTarget {
    pub fn new(mpidr: u64) -> Self {
        Self { mpidr, vectors: [const { AtomicU64::new(0) }; 4] }
    }

    pub fn take_vectors(&self, mut handle: impl FnMut(u8)) {
        for (i, bank) in self.vectors.iter().enumerate() {
            let mut pending = bank.swap(0, Ordering::Acquire);
            while pending != 0 {
                handle((64 * i + pending.trailing_zeros() as usize) as u8);
                pending &= pending - 1;
            }
        }
    }
}

pub struct AppleAic<'a> {
    base: u64,
    event: u64,
    gen: AicGen,
    pub layout: AicLayout,
    online: &'a [IpiTarget],
}

fn read(addr: u64) -> u32 {
    // All callers use aligned offsets in windows validated by probe.
    unsafe { (addr as *const u32).read_volatile() }
}
fn write(addr: u64, value: u32) {
    unsafe { (addr as *mut u32).write_volatile(value) }
}

impl<'a> AppleAic<'a> {
    /// The mapper must supply Device memory for each firmware register range. Slot zero is the boot CPU.
    pub unsafe fn probe(node: AicNode, online: &'a [IpiTarget], mut map: impl FnMut(DtbMemRegion) -> Option<u64>) -> Option<Self> {
        if online.is_empty() || node.registers.base & 3 != 0 || node.registers.size < 0x18 {
            return None;
        }
        let base = map(node.registers)?;
        let info3 = if node.gen == AicGen::V1 { 0 } else { read(base + 0x0c) };
        let layout = AicLayout::from_info(node.gen, read(base + 4), info3)?;
        let last = (layout.die_count - 1) << 16 | (layout.lines - 1);
        if layout.mask_word(last, false)?.0 + 4 > node.registers.size {
            return None;
        }
        let event = match node.gen {
            AicGen::V1 => base + 0x2004,
            _ => {
                let r = node.event?;
                if r.base & 3 != 0 || r.size < 4 {
                    return None;
                }
                map(r)?
            }
        };
        Some(Self { base, event, gen: node.gen, layout, online })
    }
    fn mask(&self, irq: u32, masked: bool) {
        if let Some((addr, bit)) = self.layout.mask_word(irq, masked) {
            write(self.base + addr, bit);
        }
    }
}

impl IrqController for AppleAic<'_> {
    unsafe fn init(&self) -> Result<(), HalError> {
        // The global mask and config banks are shared. A secondary must leave live IRQs enabled.
        if self.gen == AicGen::V1 {
            write(self.base + 0x2024, 0x8000_0001); // use fast IPIs instead of the legacy IRQ doorbells
        }
        if current_mpidr() != self.online[0].mpidr {
            return Ok(());
        }
        for die in 0..self.layout.die_count {
            for line in (0..self.layout.lines).step_by(32) {
                let (off, _) = self.layout.mask_word(die << 16 | line, true).ok_or(HalError::Corrupt)?;
                write(self.base + off, u32::MAX);
            }
        }
        let cfg = self.base + if self.gen == AicGen::V1 { 0x10 } else { 0x14 };
        write(cfg, read(cfg) | 1);
        asm!("dsb sy", options(nostack));
        Ok(())
    }
    fn ack(&self) -> Option<u32> {
        self.layout.decode_event(read(self.event))
    }
    fn eoi(&self, irq: u32) {
        // Reading the event masked the line. The caller has now cleared its source.
        unsafe { asm!("dsb sy", options(nostack)) }
        self.mask(irq, false)
    }
    fn enable(&self, irq: u32) {
        if self.gen == AicGen::V1 && irq < self.layout.lines {
            let cpu = read(self.base + 0x2000);
            if let Some(target) = 1u32.checked_shl(cpu) {
                write(self.base + 0x3000 + 4 * u64::from(irq), target);
            }
        }
        self.mask(irq, false)
    }
    fn disable(&self, irq: u32) {
        self.mask(irq, true)
    }
    fn send_ipi(&self, target_core: u32, vector: u8) {
        if let Some(target) = self.online.get(target_core as usize) {
            target.vectors[usize::from(vector / 64)].fetch_or(1 << (vector % 64), Ordering::Release);
            send_fast_ipi(target.mpidr);
        }
    }
}

pub fn current_mpidr() -> u64 {
    let mpidr: u64;
    unsafe {
        asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack));
    }
    mpidr & 0xff_00ff_ffff
}

// IPI_RR_LOCAL_EL1 and IPI_RR_GLOBAL_EL1. Publish the inbox before ringing the doorbell.
fn send_fast_ipi(dest: u64) {
    unsafe {
        let (local, operand) = fast_ipi_target(current_mpidr(), dest);
        if local {
            asm!("dsb sy", "msr S3_5_C15_C0_0, {}", "isb", in(reg) operand, options(nostack));
        } else {
            asm!("dsb sy", "msr S3_5_C15_C0_1, {}", "isb", in(reg) operand, options(nostack));
        }
    }
}

#[derive(Default)]
pub struct FiqSources {
    pub virtual_timer: bool,
    pub physical_timer: bool,
    pub ipi: bool,
}

/// Sample all FIQ sources: two timers and a fast IPI may coincide. Mask asserted timers
/// until their owner rearms the compare value. IPI status is write-one-to-clear.
pub fn take_fiq(fast_ipi: bool) -> FiqSources {
    let (v, p): (u64, u64);
    let mut ipi: u64 = 0;
    unsafe {
        asm!("mrs {}, cntv_ctl_el0", "mrs {}, cntp_ctl_el0", out(reg) v, out(reg) p, options(nomem, nostack));
        if fast_ipi {
            // IPI_SR_EL1
            asm!("mrs {}, S3_5_C15_C1_1", out(reg) ipi, options(nomem, nostack));
        }
        let sources = FiqSources { virtual_timer: timer_fiq_pending(v), physical_timer: timer_fiq_pending(p), ipi: ipi & 1 != 0 };
        if sources.virtual_timer {
            asm!("msr cntv_ctl_el0, {}", in(reg) (v | 2), options(nostack));
        }
        if sources.physical_timer {
            asm!("msr cntp_ctl_el0, {}", in(reg) (p | 2), options(nostack));
        }
        if sources.ipi {
            asm!("msr S3_5_C15_C1_1, {}", in(reg) 1u64, options(nostack));
        }
        asm!("isb", options(nostack));
        sources
    }
}

// During early boot Rust always runs with IRQ and FIQ masked. The only interruption
// point is this leaf wait function. An IRQ or FIQ returns to its caller with the vector
// kind in x0 and DAIF masked again. An interrupt that was already pending skips WFI.
// The veneer clobbers only caller-saved x0 and x1. Synchronous faults never resume.
core::arch::global_asm!(
    r#"
    .text
    .balign 2048
    .global mkp_apple_vectors
mkp_apple_vectors:
    .rept 4
        b .Lapple_fault
        .balign 128
        b .Lapple_irq
        .balign 128
        b .Lapple_fiq
        .balign 128
        b .Lapple_fault
        .balign 128
    .endr
.Lapple_fault:
    wfe
    b .Lapple_fault
.Lapple_irq:
    mov w0, #1
    b .Lapple_return
.Lapple_fiq:
    mov w0, #2
.Lapple_return:
    mrs x1, spsr_el1
    orr x1, x1, #0xc0
    msr spsr_el1, x1
    adr x1, .Lwait_return
    msr elr_el1, x1
    eret
    .global mkp_apple_wait_event
mkp_apple_wait_event:
    msr daifclr, #3
    isb
    wfi
    msr daifset, #3
    mov w0, #0
.Lwait_return:
    ret
"#
);

extern "C" {
    /// Called only from the boot CPU with the Apple early vectors installed and DAIF.I/F set.
    pub fn mkp_apple_wait_event() -> u32;
}
