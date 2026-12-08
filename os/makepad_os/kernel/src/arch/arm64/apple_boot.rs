//! Early console, 16 KiB translations and the bring-up loop for an arm64 Image handed off by
//! a chain loader or our stage-1. After the console: the direct map and the frame allocator and heap
//! (`mm_heap`) over the largest usable RAM range, the AIC and the tick, then the optional
//! hardware of `apple_hw` (dashboard, SMC telemetry, USB-C console) and the staged bring-up of
//! `apple_bringup` (secondary CPUs, PCIe Ethernet and xHCI, USB-C hosts, the ANS2 store), each
//! non-fatal.
use super::{apple_aic, apple_uart::AppleUart, mm_heap, timer, RacyCell};
use alloc::{format, string::String};
use apple_hid_display::simplefb::COLOR_BARS;
use apple_hid_display::{PixelFormat, Rect, SimpleFb};
use core::arch::{asm, global_asm};
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicUsize, Ordering};
use makepad_os_core::abi::VA_HHDM_BASE;
use makepad_os_core::apple_silicon::*;
use makepad_os_core::arm64::{PteFlags, MAIR_EL1_VALUE, SCTLR_EL1_MMU_ON};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::IrqController;

#[path = "../../dev/font8x16.rs"]
mod font;
#[path = "apple_hw.rs"]
mod apple_hw;
#[path = "apple_dma.rs"]
mod apple_dma;
#[path = "apple_usb_host.rs"]
mod apple_usb_host;
#[path = "apple_pcie_hw.rs"]
mod apple_pcie_hw;
#[path = "apple_nvme_hw.rs"]
mod apple_nvme_hw;
#[path = "apple_smp.rs"]
mod apple_smp;
#[path = "apple_bringup.rs"]
mod apple_bringup;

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
    /// 32 MiB blocks of the direct map (`VA_HHDM_BASE + pa`), one 64 GiB slot of RAM.
    direct: Table,
}
static TABLES: RacyCell<BootTables> = RacyCell::new(BootTables {
    identity: [0; 2048],
    switch: [0; 2048],
    high: [0; 2048],
    kernel_l2: [0; 2048],
    kernel_pages: [0; 2048],
    fdt_pages: [0; 2048],
    devices: [0; 2048],
    direct: [0; 2048],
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

/// Only the boot CPU maps devices. Each lease occupies fresh 32 MiB entries of the high device
/// window, Device-nGnRnE for registers (a framebuffer may ask for Normal non-cacheable), and
/// clients access only their DT range.
static DEVICE_NEXT: AtomicUsize = AtomicUsize::new(0);
fn map_device(r: DtbMemRegion, flags: PteFlags) -> Option<u64> {
    let first = r.base & !(BLOCK_SIZE_32M - 1);
    let end = r.base.checked_add(r.size)?;
    if r.size == 0 || end > 1 << 48 {
        return None;
    }
    let count = (end - first).div_ceil(BLOCK_SIZE_32M) as usize;
    let at = DEVICE_NEXT.load(Ordering::Relaxed);
    let next = at.checked_add(count).filter(|&n| n <= ENTRIES_PER_16K_TABLE)?;
    unsafe {
        let entries = core::ptr::addr_of_mut!((*TABLES.get()).devices).cast::<u64>();
        for i in 0..count {
            entries.add(at + i).write_volatile(l2_block_desc_16k(first + i as u64 * BLOCK_SIZE_32M, flags));
        }
        asm!("dsb ishst", "isb", options(nostack));
    }
    DEVICE_NEXT.store(next, Ordering::Relaxed);
    Some(DEVICES + (at as u64) * BLOCK_SIZE_32M + (r.base - first))
}

/// The physical address behind a mapped kernel address (`AT S1E1R`).
fn virt_to_phys(va: u64) -> Option<u64> {
    let par: u64;
    unsafe { asm!("at s1e1r, {va}", "isb", "mrs {par}, par_el1", va = in(reg) va, par = out(reg) par, options(nostack)) };
    (par & 1 == 0).then_some((par & 0xffff_ffff_f000) | (va & 0xfff))
}

extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

/// Maps the largest usable RAM range, cut to 32 MiB blocks inside one 64 GiB slot, into the
/// direct map and seeds the frame allocator and heap with it. Usable is the FDT's memory less
/// its reserved ranges (firmware carve-outs, stage-1, the ADT, the framebuffer), this kernel
/// and the FDT. Nothing else enters the direct map, so no speculative access reaches a
/// carve-out. Cost: one write per 32 MiB block; the allocator's state is one byte per 4 KiB
/// frame below the range's end.
fn init_heap(dtb: &DtbView, fdt: u64, fdt_size: usize, kernel_phys: u64) -> Result<DtbMemRegion, &'static str> {
    const SLOT: u64 = 1 << 36;
    let fdt_pa = virt_to_phys(fdt).ok_or("FDT not mapped")?;
    let kernel_len = core::ptr::addr_of!(__kernel_end) as u64 - core::ptr::addr_of!(__kernel_start) as u64;
    let page = PAGE_SIZE_16K as u64;
    let cuts = [
        DtbMemRegion { base: kernel_phys & !(page - 1), size: (kernel_len + (kernel_phys & (page - 1))).next_multiple_of(page) },
        DtbMemRegion { base: fdt_pa & !(page - 1), size: (fdt_size as u64 + (fdt_pa & (page - 1))).next_multiple_of(page) },
    ];
    let best = dtb
        .usable_memory(&cuts)
        .as_slice()
        .iter()
        .filter_map(|r| {
            let base = r.base.checked_next_multiple_of(BLOCK_SIZE_32M)?;
            let end = (r.base.checked_add(r.size)? & !(BLOCK_SIZE_32M - 1)).min((base | (SLOT - 1)).checked_add(1)?);
            (end > base && VA_HHDM_BASE.checked_add(end)? <= DEVICES).then_some(DtbMemRegion { base, size: end - base })
        })
        .max_by_key(|r| r.size)
        .ok_or("no 32 MiB-aligned usable RAM")?;
    let va = VA_HHDM_BASE + best.base;
    unsafe {
        let t = TABLES.get();
        let direct = core::ptr::addr_of_mut!((*t).direct).cast::<u64>();
        let slot = core::ptr::addr_of_mut!((*t).high).cast::<u64>().add(l1_index_16k(va));
        if slot.read_volatile() != 0 {
            return Err("direct-map slot already in use");
        }
        let table = virt_to_phys(direct as u64).ok_or("direct-map table not mapped")?;
        for (i, pa) in (best.base..best.base + best.size).step_by(BLOCK_SIZE_32M as usize).enumerate() {
            direct.add(l2_index_16k(va) + i).write_volatile(l2_block_desc_16k(pa, PteFlags::KernelRw));
        }
        asm!("dsb ishst", options(nostack));
        slot.write_volatile(table | 3);
        asm!("dsb ishst", "tlbi vmalle1", "dsb ish", "isb", options(nostack));
    }
    if mm_heap::init_frames(&[best]) == 0 {
        return Err("frame allocator refused the range");
    }
    Ok(best)
}

// Dashboard layout, in framebuffer pixels: colour bars, a grey ramp, then the status rows.
const DASH_ROWS: usize = 10;
const SCALE: u32 = 2;
const LINE: u32 = 20;
const BARS: u32 = 28;
const RAMP: u32 = 12;
const TOP: u32 = BARS + RAMP + 8;
const BG: u32 = 0x14_22_29;
const COLORS: [u32; DASH_ROWS] =
    [0x60ff60, 0xd3f3f4, 0xd3f3f4, 0xffd040, 0x80c0ff, 0x80ffc0, 0x80c0ff, 0xffb0ff, 0xd3f3f4, 0xffffff];

/// The bring-up dashboard: a `SimpleFb` over the top band of the boot framebuffer (8-bit or
/// Apple's 10-bit format) with calibration bars, a grey ramp and status rows the boot loop
/// fills. Cost: a row is redrawn and flushed only when its text changed.
struct Dashboard {
    fb: SimpleFb<'static>,
    shown: [String; DASH_ROWS],
}
impl Dashboard {
    /// Pixel rows the dashboard occupies at the top of the framebuffer.
    const HEIGHT: u32 = TOP + DASH_ROWS as u32 * LINE + 4;

    /// `va` maps the framebuffer (Normal non-cacheable). None for the byte-swapped, 16 and 64 bpp formats.
    fn new(va: u64, mode: &SimpleFramebuffer) -> Option<Self> {
        let format = match mode.format {
            FbFormat::X8R8G8B8 => PixelFormat::X8R8G8B8,
            FbFormat::A8R8G8B8 => PixelFormat::A8R8G8B8,
            FbFormat::X2R10G10B10 => PixelFormat::X2R10G10B10,
            FbFormat::X8B8G8R8 | FbFormat::A8B8G8R8 | FbFormat::R5G6B5 | FbFormat::Rgba16F => return None,
        };
        let h = Self::HEIGHT.min(mode.height);
        // SAFETY: the band is this dashboard's alone; the text console draws below it.
        let front = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, mode.stride as usize * h as usize) };
        let mut fb = SimpleFb::new(front, mode.width, h, mode.stride as usize, format).ok()?;
        fb.clear(BG);
        let (w, n) = (fb.width(), COLOR_BARS.len() as u32);
        for (i, &c) in COLOR_BARS.iter().enumerate() {
            let x = w * i as u32 / n;
            fb.fill_rect(Rect::new(x, 0, w * (i as u32 + 1) / n - x, BARS), c);
        }
        // 64 grey steps: banding shows a path that drops bits on the way to the panel.
        for i in 0..64 {
            let x = w * i / 64;
            let v = i * 255 / 63;
            fb.fill_rect(Rect::new(x, BARS + 2, w * (i + 1) / 64 - x, RAMP), v << 16 | v << 8 | v);
        }
        fb.flush();
        Some(Self { fb, shown: Default::default() })
    }

    /// Redraws `row` when its text changed.
    fn set(&mut self, row: usize, text: &str) {
        if row >= DASH_ROWS || self.shown[row] == text {
            return;
        }
        let y = TOP + row as u32 * LINE;
        let w = self.fb.width();
        self.fb.fill_rect(Rect::new(0, y, w, LINE), BG);
        self.fb.draw_text(8, y + 2, text, COLORS[row], BG, SCALE);
        self.fb.flush();
        self.shown[row] = String::from(text);
    }
}

struct Screen {
    mode: SimpleFramebuffer,
    base: u64,
    col: u32,
    row: u32,
    /// The first text row; the dashboard owns the rows above it.
    top: u32,
    fg: u32,
    bg: u32,
}
impl Screen {
    fn new(mode: SimpleFramebuffer, base: u64) -> Self {
        Self { mode, base, col: 0, row: 0, top: 0, fg: mode.format.pack(211, 243, 244), bg: mode.format.pack(20, 34, 41) }
    }

    fn rows(&self) -> u32 {
        self.mode.height / font::GLYPH_HEIGHT as u32
    }

    fn set_top(&mut self, top: u32) {
        (self.top, self.row, self.col) = (top, top, 0);
        self.clear_row();
    }

    fn clear_row(&mut self) {
        let h = font::GLYPH_HEIGHT as u64;
        for y in 0..h {
            let row = (self.base + (u64::from(self.row) * h + y) * u64::from(self.mode.stride)) as *mut u32;
            for x in 0..self.mode.width as usize {
                unsafe { row.add(x).write_volatile(self.bg) }
            }
        }
    }

    /// The next row, wrapping to the top once the screen is full.
    fn newline(&mut self) {
        self.col = 0;
        self.row = if self.row + 1 >= self.rows() { self.top } else { self.row + 1 };
        self.clear_row();
    }

    fn put(&mut self, ch: u8) {
        let w = font::GLYPH_WIDTH as u32;
        if self.mode.width < w || self.top >= self.rows() {
            return;
        }
        if ch == b'\n' {
            return self.newline();
        }
        if self.col >= self.mode.width / w {
            self.newline();
        }
        let origin = self.base
            + u64::from(self.row * font::GLYPH_HEIGHT as u32) * u64::from(self.mode.stride)
            + u64::from(self.col * w) * 4;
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
        apple_hw::log(s.as_bytes());
        Ok(())
    }
}

fn park() -> ! {
    loop {
        unsafe { asm!("wfe", options(nomem, nostack)) }
    }
}

/// `Tp0A 41.2C` for the dashboard and the log.
fn temperature(key: apple_smc::SmcKey, milli: i64) -> String {
    let name: String = key.bytes().iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }).collect();
    format!("{name} {}.{}C", milli / 1000, (milli % 1000).abs() / 100)
}

/// Restarts through the SMC, else the watchdog. Returns if both fail.
fn restart(console: &mut Console, smc: Option<&mut apple_hw::SmcTelemetry>, dtb: &DtbView) {
    let _ = writeln!(console, "[boot] restart requested over USB-C");
    if let Some(smc) = smc {
        match smc.restart() {
            Ok(()) => timer::delay_us(2_000_000),
            Err(e) => {
                let _ = writeln!(console, "[smc] {e}");
            }
        }
    }
    match apple_hw::watchdog_restart(dtb) {
        Ok(()) => timer::delay_us(2_000_000),
        Err(e) => {
            let _ = writeln!(console, "[wdt] {e}");
        }
    }
    let _ = writeln!(console, "[boot] restart did not happen; still up");
}

/// The temporary identity map is no longer needed. x0 points at the read-only, high FDT
/// mapping. Entry checked the size against the arm64 boot protocol before mapping it.
pub extern "C" fn boot(fdt: u64, kernel_phys: u64) -> ! {
    unsafe {
        asm!("mrs x9, tcr_el1", "orr x9, x9, #0x80", "msr tcr_el1, x9", "isb",
             "tlbi vmalle1", "ic iallu", "dsb sy", "isb", out("x9") _, options(nostack));
    }
    apple_hw::install_guard();
    timer::init();
    let size = u32::from_be(unsafe { ((fdt + 4) as *const u32).read_volatile() }) as usize;
    let bytes = unsafe { core::slice::from_raw_parts(fdt as *const u8, size) };
    let Some(dtb) = DtbView::parse(bytes).ok() else { park() };
    let Some(info) = ApplePlatformInfo::from_dtb(&dtb) else { park() };
    let fb = info.simplefb.and_then(|m| {
        let size = u64::from(m.stride) * u64::from(m.height);
        Some((m, map_device(DtbMemRegion { base: m.phys_base, size }, PteFlags::NormalNcDma)?))
    });
    let mut console = Console {
        screen: fb.map(|(m, va)| Screen::new(m, va)),
        uart: info.uart.and_then(|r| unsafe { AppleUart::new(r, |r| map_device(r, PteFlags::DeviceMmio)) }),
    };
    let heap = init_heap(&dtb, fdt, size, kernel_phys);
    let mut dash = fb.filter(|_| heap.is_ok()).and_then(|(m, va)| Dashboard::new(va, &m));
    if let (Some(_), Some(screen)) = (&dash, &mut console.screen) {
        screen.set_top(Dashboard::HEIGHT.div_ceil(font::GLYPH_HEIGHT as u32));
    }
    let _ = writeln!(console, "MakepadOS  /  Apple Silicon");
    if let Some(s) = info.soc {
        let _ = writeln!(console, "{:?} {:?}  ({})", s.gen, s.tier, s.compatible);
    }
    let _ = writeln!(console, "{} P cores  {} E cores  {} unclassified", info.p_cores, info.e_cores, info.other_cores);
    let ram: u128 = info.memory.as_slice().iter().map(|r| u128::from(r.size)).sum();
    let _ = writeln!(
        console,
        "{} MiB RAM  /  {} reserved ranges  /  16 KiB pages",
        ram >> 20,
        info.reserved_memory.len() + info.reserved_memory.dropped
    );
    if let Some(fb) = info.simplefb {
        let _ = writeln!(console, "{} x {}  {:?}", fb.width, fb.height, fb.format);
    }
    match heap {
        Ok(r) => {
            let _ = writeln!(
                console,
                "[mm] {} MiB at {:#x} in the direct map, {} of {} frames free",
                r.size >> 20,
                r.base,
                mm_heap::free_frame_count(),
                mm_heap::total_frame_count()
            );
        }
        Err(e) => {
            let _ = writeln!(console, "[mm] no heap: {e}; SMC and USB-C need it");
        }
    }
    // The AIC sends IPIs by slot: every CPU of the FDT when the heap can hold the list.
    let smp = heap.is_ok().then(|| apple_smp::Smp::prepare(&info, apple_aic::current_mpidr()));
    let boot_only = [apple_aic::IpiTarget::new(apple_aic::current_mpidr())];
    let online: &[apple_aic::IpiTarget] = smp.as_ref().map_or(&boot_only, |s| s.targets);
    let aic = info.aic.and_then(|node| unsafe {
        let aic = apple_aic::AppleAic::probe(node, online, |r| map_device(r, PteFlags::DeviceMmio))?;
        aic.init().ok()?;
        let _ =
            writeln!(console, "AIC {:?}  /  {} dies  /  {} IRQ lines per die", node.gen, aic.layout.die_count, aic.layout.lines);
        Some(aic)
    });
    if aic.is_none() {
        let _ = writeln!(console, "AIC unavailable");
    }
    let chip = info.soc.and_then(|s| u16::from_str_radix(s.compatible.strip_prefix("apple,t")?, 16).ok()).unwrap_or(0);
    // Nothing below may allocate unless the heap is up: status text starts empty.
    let (mut smc, mut usb, mut usb_state, mut smc_state) = (None, None, String::new(), String::new());
    if heap.is_ok() {
        (usb_state, smc_state) = (String::from("starting"), String::from("offline"));
        match apple_hw::SmcTelemetry::probe(&dtb, &mut console) {
            Ok(t) => {
                for &(k, v) in &t.temps {
                    let _ = writeln!(console, "[smc] {}", temperature(k, v));
                }
                smc = Some(t);
            }
            Err(e) => {
                let _ = writeln!(console, "[smc] offline: {e}");
                smc_state = format!("offline: {e}");
            }
        }
        match apple_hw::UsbConsole::probe(&dtb, chip) {
            Ok(d) => {
                let _ = writeln!(console, "[usb] MAKEPAD1 listening on USB-C");
                usb = Some(d);
            }
            Err(e) => {
                let _ = writeln!(console, "[usb] offline: {e}");
                usb_state = format!("offline: {e}");
            }
        }
    }
    let mut bringup = match smp {
        Some(smp) => apple_bringup::Bringup::probe(&dtb, chip, aic.as_ref(), Some(smp), &mut console),
        None => apple_bringup::Bringup::default(),
    };
    if let Some(d) = dash.as_mut() {
        let soc = info.soc.map_or(String::from("unknown SoC"), |s| format!("{} {:?} {:?}", s.compatible, s.gen, s.tier));
        d.set(0, &format!("MakepadOS Apple Silicon bring-up  {soc}"));
        let aic_text = info.aic.map_or(String::from("AIC absent"), |a| format!("AIC {:?} {} die(s)", a.gen, a.die_count));
        d.set(1, &format!("CPU {}P {}E {}M  RAM {} MiB  16K pages  {aic_text}", info.p_cores, info.e_cores, info.m_cores, ram >> 20));
    }

    // Tick at 1 ms while the USB console is up (it is polled), else at 10 ms. The tick also
    // drives the dashboard's clock and the UART echo.
    timer::arm_tick_ms(if usb.is_some() { 1 } else { 10 });
    let (mut ticks, mut shown) = (0u64, u64::MAX);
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
                if !(sources.virtual_timer || sources.physical_timer) {
                    continue;
                }
                if !announced_timer {
                    let _ = writeln!(console, "Boot CPU timer online");
                    announced_timer = true;
                }
                if let Some(uart) = &console.uart {
                    while let Some(b) = uart.try_read() {
                        uart.write_byte(b);
                    }
                }
                if sources.physical_timer {
                    timer::on_tick();
                    ticks += 1;
                }
                if let Some(dev) = usb.as_mut() {
                    if let Err(e) = dev.poll() {
                        dev.quiesce();
                        let fault = dev.fault.map(|f| format!(" ({f:?})")).unwrap_or_default();
                        usb_state = format!("offline: {e}{fault}");
                        let _ = writeln!(console, "[usb] {usb_state}");
                        usb = None;
                    } else if dev.reboot {
                        bringup.quiesce_io();
                        dev.quiesce();
                        usb = None;
                        usb_state = String::from("stopped for restart");
                        bringup.quiesce_store(aic.as_ref(), &mut console);
                        restart(&mut console, smc.as_mut(), &dtb);
                    }
                }
                let secs = timer::monotonic_ns() / 1_000_000_000;
                bringup.tick(secs != shown, &mut console);
                if secs == shown {
                    continue;
                }
                shown = secs;
                if secs % 2 == 0 {
                    if let Some(Err(e)) = smc.as_mut().map(|t| t.refresh()) {
                        let _ = writeln!(console, "[smc] {e}");
                        smc_state = format!("lost: {e}");
                        smc = None;
                    }
                }
                let Some(d) = dash.as_mut() else { continue };
                let frames = (mm_heap::free_frame_count(), mm_heap::total_frame_count());
                d.set(
                    2,
                    &format!(
                        "Heap {} of {} MiB free, {} KiB in use",
                        frames.0 * mm_heap::PAGE as u64 >> 20,
                        frames.1 * mm_heap::PAGE as u64 >> 20,
                        mm_heap::heap_bytes() >> 10
                    ),
                );
                let smc_text = match &smc {
                    Some(t) => {
                        let mut text = String::from("SMC");
                        for &(k, v) in &t.temps {
                            text += &format!("  {}", temperature(k, v));
                        }
                        match t.fan_rpm {
                            Some(rpm) => text + &format!("  fan {rpm} rpm"),
                            None => text + &format!("  {} fan(s)", t.fans),
                        }
                    }
                    None => format!("SMC {smc_state}"),
                };
                d.set(3, &smc_text);
                let usb_text = match &usb {
                    Some(dev) if dev.terminal_open() => format!("connected {}, terminal open", if dev.high_speed() { "HS" } else { "FS" }),
                    Some(dev) if dev.configured() => format!("connected {}", if dev.high_speed() { "HS" } else { "FS" }),
                    Some(_) => String::from("listening"),
                    None => usb_state.clone(),
                };
                d.set(4, &format!("USB-C MAKEPAD1: {usb_text}"));
                for (i, row) in bringup.rows().iter().enumerate() {
                    d.set(5 + i, row);
                }
                d.set(9, &format!("Uptime {secs} s  ticks {ticks}  MMIO faults {}", apple_hw::seam_faults()));
            }
            _ => {}
        }
    }
}
