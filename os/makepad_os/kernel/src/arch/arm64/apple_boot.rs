//! Early console and 16 KiB translations for an arm64 Image handed off by m1n1.
use super::{apple_aic, apple_uart::AppleUart, timer, RacyCell};
use core::arch::{asm, global_asm};
use core::fmt::{self, Write};
use makepad_os_core::apple_silicon::*;
use makepad_os_core::arm64::{PteFlags, MAIR_EL1_VALUE, SCTLR_EL1_MMU_ON};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::IrqController;

#[path = "../../dev/font8x16.rs"]
mod font;

// These tables belong to the boot CPU. Low translations cover only the MMU switch. High
// translations have separate tables for the linked kernel, the FDT and the early devices.
type Table = [u64; ENTRIES_PER_16K_TABLE];
#[repr(C, align(16384))]
struct BootTables {
    identity: Table,
    switch: Table,
    high: Table,
    kernel_l2: Table,
    kernel_pages: Table,
    fdt_pages: Table,
    devices: Table,
}
static TABLES: RacyCell<BootTables> = RacyCell::new(BootTables {
    identity: [0; 2048],
    switch: [0; 2048],
    high: [0; 2048],
    kernel_l2: [0; 2048],
    kernel_pages: [0; 2048],
    fdt_pages: [0; 2048],
    devices: [0; 2048],
});
const KERNEL: u64 = 0xffff_ffff_8000_0000;
const FDT: u64 = KERNEL + BLOCK_SIZE_32M;
const DEVICES: u64 = 0xffff_ffc0_0000_0000;

// Before translation, the bytes of a device tree can be unaligned and Rust constants can
// contain high-half pointers. This leaf reads only aligned words and individual bytes,
// comparing only the root compatible property. DtbView validates the complete tree later.
global_asm!(
    r#"
    .text
    .balign 4
    .global mkp_apple_root
mkp_apple_root:
    ldr w1, [x19]
    ldr w2, =0xedfe0dd0
    cmp w1, w2
    b.ne 9f
    ldr w1, [x19, #4]
    rev w1, w1                 // total size
    cmp w1, #40
    b.lo 9f
    cmp w1, #512, lsl #12       // bound all pre-MMU reads by the arm64 FDT handoff size
    b.hi 9f
    ldp w2, w3, [x19, #8]
    rev w2, w2                 // structure offset
    rev w3, w3                 // strings offset
    ldp w4, w5, [x19, #32]
    rev w4, w4                 // strings size
    rev w5, w5                 // structure size
    add x6, x5, x2
    cmp x6, x1
    b.hi 9f
    add x7, x4, x3
    cmp x7, x1
    b.hi 9f
    tst x2, #3
    b.ne 9f
    add x2, x19, x2            // structure cursor
    add x6, x19, x6            // structure end
    add x3, x19, x3            // string table
    add x7, x19, x7            // string table end
    mov w14, #0                // seen the root BEGIN_NODE?
1:  add x8, x2, #4
    cmp x8, x6
    b.hi 9f
    ldr w8, [x2], #4
    rev w8, w8
    cmp w8, #4                 // NOP
    b.eq 1b
    cbnz w14, 2f
    cmp w8, #1
    b.ne 9f
    add x8, x2, #4
    cmp x8, x6
    b.hi 9f
    ldrb w9, [x2]              // the FDT root name is empty
    cbnz w9, 9f
    mov x2, x8
    mov w14, #1
    b 1b
2:  cmp w8, #3                 // PROP; stop before the first child
    b.ne 9f
    add x8, x2, #8
    cmp x8, x6
    b.hi 9f
    ldp w9, w10, [x2], #8
    rev w9, w9                 // length
    rev w10, w10               // name offset
    mov x11, x2                // string-list cursor
    add x12, x2, x9            // end of property
    cmp x12, x6
    b.hi 9f
    add x2, x12, #3
    and x2, x2, #-4
    add x10, x3, x10
    add x8, x10, #11           // "compatible" with its terminator
    cmp x8, x7
    b.hi 1b
    adr x13, .Lcompat
3:  ldrb w8, [x10], #1
    ldrb w9, [x13], #1
    cmp w8, w9
    b.ne 1b
    cbnz w8, 3b
4:  mov x10, x11
    adr x13, .Lapple_t
5:  cmp x10, x12
    b.hs 9f
    ldrb w8, [x10], #1
    ldrb w9, [x13], #1
    cmp w8, w9
    b.ne 6f
    ldrb w9, [x13]
    cbnz w9, 5b
    b 8f                       // apple,t*
6:  mov x10, x11
    adr x13, .Lapple_arm
7:  cmp x10, x12
    b.hs 9f
    ldrb w8, [x10], #1
    ldrb w9, [x13], #1
    cmp w8, w9
    b.ne .Lnext_compatible
    cbnz w8, 7b
8:  mov w0, #1
    ret
.Lnext_compatible:
    cmp x11, x12
    b.hs 9f
    ldrb w8, [x11], #1
    cbnz w8, .Lnext_compatible
    b 4b
9:  mov w0, #0
    ret
.Lcompat: .asciz "compatible"
.Lapple_t: .asciz "apple,t"
.Lapple_arm: .asciz "apple,arm-platform"
    .ltorg
    .balign 4
"#
);

// x19 is the physical FDT, x20 the load address. BSS has already been cleared. The
// kernel linker aligns each protection boundary to 16 KiB and bounds the image to 16 MiB.
global_asm!(r#"
    .text
    .balign 4
    .global mkp_apple_tables
mkp_apple_tables:
    adrp x21, {tables}
    add x21, x21, :lo12:{tables}
    adr x1, .Lswitch
    ubfx x2, x1, #36, #11
    add x3, x21, #{switch}
    orr x4, x3, #3
    str x4, [x21, x2, lsl #3]
    ubfx x2, x1, #25, #11
    and x1, x1, #-0x2000000
    ldr x4, ={rx_block}
    orr x1, x1, x4
    str x1, [x3, x2, lsl #3]

    add x3, x21, #{high}
    add x4, x21, #{k_l2}
    orr x5, x4, #3
    str x5, [x3, #({kernel_l1} * 8)]
    add x5, x21, #{io}
    orr x5, x5, #3
    str x5, [x3, #({io_l1} * 8)]
    add x5, x21, #{k_pages}
    orr x6, x5, #3
    str x6, [x4, #({kernel_l2} * 8)]
    adrp x6, __text_end
    adrp x7, __rodata_end
    adrp x8, __kernel_end
    ldr x9, ={rx}
    ldr x10, ={ro}
    ldr x11, ={rw}
    mov x1, x20
1:  cmp x1, x7
    csel x12, x10, x11, lo
    cmp x1, x6
    csel x12, x9, x12, lo
    orr x12, x12, x1
    str x12, [x5], #8
    add x1, x1, #16384
    cmp x1, x8
    b.lo 1b

    ldr w8, [x19, #4]
    rev w8, w8
    cmp x8, #512, lsl #12       // ARM64 boot protocol FDT limit, 2 MiB
    b.hi .Lpark
    add x8, x19, x8
    add x5, x21, #{fdt_pages}
    orr x6, x5, #3
    str x6, [x4, #({fdt_l2} * 8)]
    and x1, x19, #-16384
2:  orr x12, x1, x10
    str x12, [x5], #8
    add x1, x1, #16384
    cmp x1, x8
    b.lo 2b
    and x19, x19, #16383
    ldr x1, ={fdt}
    add x19, x19, x1
    ret

    .global mkp_apple_mmu_on
mkp_apple_mmu_on:
    ldr x0, ={mair}
    msr mair_el1, x0
    ldr x0, ={tcr}
    mrs x1, id_aa64mmfr0_el1
    and x1, x1, #7
    mov x2, #5
    cmp x1, x2
    csel x1, x1, x2, lo
    bfi x0, x1, #32, #3
    msr tcr_el1, x0
    msr ttbr0_el1, x21
    add x1, x21, #{high}
    msr ttbr1_el1, x1
    dsb sy
    isb
    tlbi vmalle1
    dsb sy
    isb
    ldr x1, =mkp_boot_high
    ldr x0, ={sctlr}
    .balign 32
.Lswitch:
    msr sctlr_el1, x0
    isb
    br x1
.Lpark:
    wfe
    b .Lpark
    .ltorg
"#,
    tables = sym TABLES,
    switch = const core::mem::offset_of!(BootTables, switch),
    high = const core::mem::offset_of!(BootTables, high),
    k_l2 = const core::mem::offset_of!(BootTables, kernel_l2),
    k_pages = const core::mem::offset_of!(BootTables, kernel_pages),
    fdt_pages = const core::mem::offset_of!(BootTables, fdt_pages),
    io = const core::mem::offset_of!(BootTables, devices),
    kernel_l1 = const l1_index_16k(KERNEL), kernel_l2 = const l2_index_16k(KERNEL),
    io_l1 = const l1_index_16k(DEVICES), fdt_l2 = const l2_index_16k(FDT), fdt = const FDT,
    rx = const l3_page_desc_16k(0, PteFlags::KernelRx),
    ro = const l3_page_desc_16k(0, PteFlags::KernelRo),
    rw = const l3_page_desc_16k(0, PteFlags::KernelRw),
    rx_block = const l2_block_desc_16k(0, PteFlags::KernelRx),
    mair = const MAIR_EL1_VALUE, tcr = const TCR_16K, sctlr = const SCTLR_EL1_MMU_ON,
);

/// Only the boot CPU maps devices. Each lease occupies fresh entries in the high device
/// window. Block descriptors are Device-nGnRnE, and clients access only their DT range.
struct DeviceWindow {
    next: usize,
}
impl DeviceWindow {
    fn map(&mut self, r: DtbMemRegion) -> Option<u64> {
        let first = r.base & !(BLOCK_SIZE_32M - 1);
        let end = r.base.checked_add(r.size)?;
        if r.size == 0 || end > 1 << 48 {
            return None;
        }
        let count = (end - first).div_ceil(BLOCK_SIZE_32M) as usize;
        let next = self.next.checked_add(count)?;
        if next > ENTRIES_PER_16K_TABLE {
            return None;
        }
        let va = DEVICES + (self.next as u64) * BLOCK_SIZE_32M + (r.base - first);
        unsafe {
            let entries = core::ptr::addr_of_mut!((*TABLES.get()).devices).cast::<u64>();
            for i in 0..count {
                entries
                    .add(self.next + i)
                    .write_volatile(l2_block_desc_16k(first + i as u64 * BLOCK_SIZE_32M, PteFlags::DeviceMmio));
            }
            asm!("dsb ishst", "isb", options(nostack));
        }
        self.next = next;
        Some(va)
    }
}

struct Screen {
    mode: SimpleFramebuffer,
    base: u64,
    col: u32,
    row: u32,
    fg: u32,
    bg: u32,
}
impl Screen {
    fn new(mode: SimpleFramebuffer, map: &mut DeviceWindow) -> Option<Self> {
        let base = map.map(DtbMemRegion { base: mode.phys_base, size: u64::from(mode.stride) * u64::from(mode.height) })?;
        Some(Self { mode, base, col: 0, row: 0, fg: mode.format.pack(211, 243, 244), bg: mode.format.pack(20, 34, 41) })
    }

    fn put(&mut self, ch: u8) {
        let w = font::GLYPH_WIDTH as u32;
        let h = font::GLYPH_HEIGHT as u32;
        if ch == b'\n' {
            self.col = 0;
            self.row = self.row.saturating_add(1);
            return;
        }
        if self.col >= self.mode.width / w {
            self.col = 0;
            self.row = self.row.saturating_add(1);
        }
        if self.mode.width < w || self.row >= self.mode.height / h {
            return;
        }
        let origin = self.base + u64::from(self.row * h) * u64::from(self.mode.stride) + u64::from(self.col * w) * 4;
        for (dy, bits) in font::glyph(ch).iter().enumerate() {
            let row = (origin + dy as u64 * u64::from(self.mode.stride)) as *mut u32;
            for x in 0..font::GLYPH_WIDTH {
                unsafe { row.add(x).write_volatile(if bits & (0x80 >> x) != 0 { self.fg } else { self.bg }) }
            }
        }
        self.col += 1;
    }
}

struct Console {
    screen: Option<Screen>,
    uart: Option<AppleUart>,
}
impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if let Some(screen) = &mut self.screen {
            s.bytes().for_each(|ch| screen.put(ch));
        }
        if let Some(uart) = &mut self.uart {
            uart.write_str(s)?;
        }
        Ok(())
    }
}

fn park() -> ! {
    loop {
        unsafe { asm!("wfe", options(nomem, nostack)) }
    }
}

/// The temporary identity map is no longer needed. x0 points at the read-only, high FDT
/// mapping. Entry checked the size against the arm64 boot protocol before mapping it.
pub extern "C" fn boot(fdt: u64, _kernel_phys: u64) -> ! {
    unsafe {
        asm!("mrs x9, tcr_el1", "orr x9, x9, #0x80", "msr tcr_el1, x9", "isb",
             "tlbi vmalle1", "ic iallu", "dsb sy", "isb", out("x9") _, options(nostack));
    }
    let size = u32::from_be(unsafe { ((fdt + 4) as *const u32).read_volatile() }) as usize;
    let bytes = unsafe { core::slice::from_raw_parts(fdt as *const u8, size) };
    let Some(info) = DtbView::parse(bytes).ok().and_then(|d| ApplePlatformInfo::from_dtb(&d)) else { park() };
    let mut window = DeviceWindow { next: 0 };
    let mut console = Console {
        screen: info.simplefb.and_then(|m| Screen::new(m, &mut window)),
        uart: info.uart.and_then(|r| unsafe { AppleUart::new(r, |r| window.map(r)) }),
    };
    let _ = writeln!(console, "MakepadOS  /  Apple Silicon");
    if let Some(s) = info.soc {
        let _ = writeln!(console, "{:?} {:?}  ({})", s.gen, s.tier, s.compatible);
    }
    let _ = writeln!(console, "{} P cores  {} E cores  {} unclassified", info.p_cores, info.e_cores, info.other_cores);
    let bytes: u128 = info.memory.as_slice().iter().map(|r| u128::from(r.size)).sum();
    let _ = writeln!(
        console,
        "{} MiB RAM  /  {} reserved ranges  /  16 KiB pages",
        bytes >> 20,
        info.reserved_memory.len() + info.reserved_memory.dropped
    );
    if let Some(fb) = info.simplefb {
        let _ = writeln!(console, "{} x {}  {:?}", fb.width, fb.height, fb.format);
    }
    let online = [apple_aic::IpiTarget::new(apple_aic::current_mpidr())];
    let aic = info.aic.and_then(|node| unsafe {
        let aic = apple_aic::AppleAic::probe(node, &online, |r| window.map(r))?;
        aic.init().ok()?;
        let _ =
            writeln!(console, "AIC {:?}  /  {} dies  /  {} IRQ lines per die", node.gen, aic.layout.die_count, aic.layout.lines);
        Some(aic)
    });
    if aic.is_none() {
        let _ = writeln!(console, "AIC unavailable");
    }

    // Poll the early UART on the normal kernel tick. With no UART the first timer event
    // verifies the FIQ path and the CPU can subsequently idle without periodic wakeups.
    timer::init();
    timer::arm_tick_ms(10);
    let mut announced_timer = false;
    loop {
        match unsafe { apple_aic::mkp_apple_wait_event() } {
            1 => {
                if let Some(irq) = aic.as_ref().and_then(IrqController::ack) {
                    // ACK auto-masks the line. Leave it masked until its driver claims it.
                    let _ = writeln!(console, "Unclaimed interrupt {irq:#x}");
                }
            }
            2 => {
                let sources = apple_aic::take_fiq(aic.is_some());
                if sources.ipi {
                    online[0].take_vectors(|v| {
                        let _ = writeln!(console, "IPI {v}");
                    });
                }
                if sources.virtual_timer || sources.physical_timer {
                    if !announced_timer {
                        let _ = writeln!(console, "Boot CPU timer online");
                        announced_timer = true;
                    }
                    if let Some(uart) = &console.uart {
                        while let Some(b) = uart.try_read() {
                            uart.write_byte(b);
                        }
                        if sources.physical_timer {
                            timer::on_tick();
                        }
                    } else if sources.physical_timer {
                        timer::stop();
                    }
                }
            }
            _ => {}
        }
    }
}
