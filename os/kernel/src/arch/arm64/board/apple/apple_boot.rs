//! Early console, 16 KiB translations and the bring-up loop for an arm64 Image handed off by
//! a chain loader or our stage-1. After the console: the direct map and the frame allocator and heap
//! (`mm_heap`) over all usable RAM spans, the AIC and the tick, then the optional
//! SMC telemetry, USB-C device console and the staged bring-up of
//! `apple_bringup` (secondary CPUs, PCIe Ethernet and xHCI, USB-C hosts, the ANS2 store), each
//! non-fatal.
use super::{apple_aic, apple_uart::AppleUart, mm_heap, timer, update, apple_mmu};
use alloc::{format, rc::Rc, string::String, vec::Vec};
use apple_hid_display::pcon::{self, PconBus, PconError, PconKey, PconReport};
use apple_rtkit::{rtkit, BufferProvider, Mailbox, MailboxKind, MboxMsg, Rtkit};
use apple_smc::{Smc, SmcKey, SmcLink};
use core::cell::RefCell;
use makepad_os_core::hal::HalError;
use apple_hid_display::{PixelFormat, Rect, SimpleFb};
use core::arch::{asm, global_asm};
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU64, Ordering};
pub(super) use super::apple_mmu::{BootTables, TABLES};
use super::apple_mmu::{DEVICES, FDT, KERNEL};
use makepad_os_core::abi::VA_HHDM_BASE;
use makepad_os_apple_core::apple_silicon::*;
use makepad_os_core::arm64::{PteFlags, MAIR_EL1_VALUE, SCTLR_EL1_MMU_ON};
use makepad_os_core::dtb::{DtbMemRegion, DtbRegionList, DtbView};
use makepad_os_core::hal::IrqController;
use makepad_os_core::{
    abi::{BootArch, FramebufferInfo, BOOT_FLAG_EXTERNAL_MEDIA, BOOT_FLAG_UNSIGNED_BOOT},
    boot_picker::{self, BootPicker, Failures, Image, Key, Keyboard, Policy, Selection, Startup, Target},
    ed25519::boot_message, kernel_verify, keymap::evdev_key, ota::Sha256,
    store::{BlockDevice, KvSnapshot, STORE_BLOCK_SIZE}, virtio::EV_KEY,
};
use super::boot_store::{self, volume};

#[path = "../../../../dev/font8x16.rs"]
mod font;
#[path = "apple_hw.rs"]
pub(super) mod apple_hw;
#[path = "apple_display.rs"]
mod apple_display;
#[path = "apple_wdt.rs"]
pub(super) mod apple_wdt;
#[path = "apple_m0_contract.rs"]
pub(super) mod apple_m0_contract;
#[path = "apple_trace.rs"]
pub(super) mod apple_trace;
#[path = "apple_usb_console.rs"]
mod apple_usb_console;
use apple_usb_console::UsbConsole;
pub(super) use apple_usb_console::KexecRx;
#[path = "apple_dma.rs"]
mod apple_dma;
#[path = "apple_usb_host.rs"]
mod apple_usb_host;
#[path = "apple_net_ota.rs"]
mod apple_net_ota;
#[path = "apple_pcie_hw.rs"]
mod apple_pcie_hw;
#[path = "apple_nvme_hw.rs"]
pub(super) mod apple_nvme_hw;
#[path = "apple_smp.rs"]
pub(super) mod apple_smp;
#[path = "apple_bringup.rs"]
mod apple_bringup;
#[path = "apple_gpu.rs"]
mod apple_gpu;
#[cfg(any(feature = "board-apple", feature = "video-selftest"))]
#[path = "apple_pmp.rs"]
mod apple_pmp;
#[cfg(any(feature = "board-apple", feature = "video-selftest"))]
#[path = "apple_video.rs"]
pub(super) mod apple_video;
#[cfg(any(feature = "board-apple", feature = "avd-selftest"))]
#[path = "apple_avd_hw.rs"]
pub(super) mod apple_avd_hw;
#[path = "apple_wm.rs"]
mod apple_wm;
#[path = "apple_jit.rs"]
pub(super) mod apple_jit;
#[path = "apple_boot_policy.rs"]
mod apple_boot_policy;
use apple_boot_policy::{boot_action, trial_restart, BootAction, Recovery, SlotHandoff};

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
    ic iallu
    dsb sy
    isb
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

fn map_device(r: DtbMemRegion, flags: PteFlags) -> Option<u64> {
    apple_mmu::map_mmio_16k(r.base, r.size, flags)
}

/// The GPU initialization paths clear the reserved bitmap before GPU power-on.
struct SaptMapping {
    table: apple_m0_contract::Sapt,
    va: u64,
}

impl SaptMapping {
    fn map(table: apple_m0_contract::Sapt) -> Result<Self, &'static str> {
        // This mapper also rejects every overlap with the direct-map allocator.
        let va = apple_mmu::map_mmio_16k(table.pa, table.mapped, PteFlags::KernelRw).ok_or("cannot map SAPT")?;
        Ok(Self { table, va })
    }

    fn clear(&mut self) {
        self.table.clear(|offset, value| {
            // SAFETY: the validated table bounds every byte of this boot-owned mapping.
            unsafe { (self.va as *mut u8).add(offset).write_volatile(value) };
        }, || {
            // Clean and invalidate to PoC before handing the table to the GPU.
            apple_hw::dma_sync(self.va, self.table.bytes());
        });
    }
}

/// The physical address behind a mapped kernel address (`AT S1E1R`).
fn virt_to_phys(va: u64) -> Option<u64> {
    let par: u64;
    unsafe { asm!("at s1e1r, {va}", "isb", "mrs {par}, par_el1", va = in(reg) va, par = out(reg) par, options(nostack)) };
    (par & 1 == 0).then_some((par & 0xffff_ffff_f000) | (va & 0xfff))
}

extern "C" {
    static __kernel_start: u8;
    static __text_end: u8;
    static __kernel_end: u8;
}

/// Returns `(text_len, sha256)` over the running kernel's immutable `KernelRx` `.text` segment
/// (byte-for-byte identical to the prefix of its flat ARM64 `Image`).
pub(super) fn running_text_len_and_sha256() -> (usize, [u8; 32]) {
    let start = core::ptr::addr_of!(__kernel_start) as usize;
    let end = core::ptr::addr_of!(__text_end) as usize;
    let len = end.saturating_sub(start);
    // SAFETY: `__kernel_start..__text_end` is mapped read-only executable (`KernelRx`) for boot lifetime.
    let slice = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
    (len, makepad_os_core::ota::Sha256::digest(slice))
}

// The EL2 boot entry writes these before BSS is cleared. File-backed sentinels
// also cover a direct EL1 entry or an unsupported CPU that skips the reads.
static BOOT_RO_RANGES: [AtomicU64; 4] = [const { AtomicU64::new(u64::MAX) }; 4];

/// Use exactly the same inward-rounded spans for the direct map and allocator.
fn init_heap(dtb: &DtbView, info: &ApplePlatformInfo) -> Result<(usize, usize), &'static str> {
    let fdt = apple_mmu::fdt_region();
    if fdt.base == 0 || info.reserved_memory.dropped != 0 || info.memory.dropped != 0 {
        return Err("incomplete boot memory map");
    }
    // Keep the entire firmware allocation out of both TTBR1 and the buddy.
    // The FDT from an installed Stage-1 can end at the BootArgs page.
    let mut boot_data = DtbMemRegion::default();
    let mut hw_ro = [None; 2];
    if dtb.machine_is("apple,t8132") {
        let reserved = info.reserved_memory.as_slice();
        let adt = apple_gpu::find_adt(reserved).ok_or("missing ADT for boot data")?;
        boot_data = apple_m0_contract::boot_data_region(&adt, reserved, |pa, bytes| {
            let regs = apple_hw::Regs::map_flags(pa, bytes.len() as u32, PteFlags::KernelRw)?;
            for (i, dst) in bytes.chunks_exact_mut(8).enumerate() {
                dst.copy_from_slice(&regs.read64((i * 8) as u32)?.to_le_bytes());
            }
            Ok(())
        })?;
        let dram = adt.dram_region().ok_or("missing DRAM")?;
        let [ctrr_lo, ctrr_hi, rorgn_lo, rorgn_hi] = BOOT_RO_RANGES.each_ref().map(|r| r.load(Ordering::Relaxed));
        hw_ro = apple_m0_contract::hw_ro_regions(ctrr_lo, ctrr_hi, rorgn_lo, rorgn_hi, dram);
    }
    let [ctrr, rorgn] = hw_ro.map(Option::unwrap_or_default);
    let cuts = [DtbMemRegion { base: apple_mmu::kernel_pa(), size: apple_mmu::kernel_image_len() }, fdt, boot_data, ctrr, rorgn,
        info.simplefb.map_or(DtbMemRegion::default(), |f| DtbMemRegion { base: f.phys_base, size: f.size })];
    let usable = dtb.usable_memory(&cuts);
    if usable.dropped != 0 { return Err("incomplete usable memory list"); }
    let mut mapped = DtbRegionList::default();
    let page = PAGE_SIZE_16K as u64;
    for r in usable.as_slice() {
        let lo = r.base.checked_next_multiple_of(page).ok_or("RAM base overflow")?;
        let hi = r.base.checked_add(r.size).ok_or("RAM end overflow")?.min(apple_mmu::APPLE_JIT_RX_BASE - VA_HHDM_BASE) & !(page - 1);
        if hi > lo { mapped.push(DtbMemRegion { base: lo, size: hi - lo }); }
    }
    let pages = apple_mmu::map_direct_regions(mapped.as_slice())?;
    if boot_data.size != 0 {
        let top = boot_data.base + boot_data.size;
        let _ = writeln!(apple_hw::LogWriter, "[mm] boot data {:#x}..{top:#x} last_page_walk={:x?}",
            boot_data.base, apple_mmu::translate(VA_HHDM_BASE + top - 1));
    }
    if mm_heap::init_frames(mapped.as_slice()) == 0 { return Err("frame allocator refused usable spans"); }
    apple_mmu::mark_heap_ready();
    Ok((pages, mapped.len()))
}

fn jit_self_test() -> Result<(), &'static str> {
    if !apple_mmu::verify_wx_rejected() { return Err("writable executable page accepted"); }
    let slab = apple_mmu::alloc_jit_rx_rw(1).map_err(|_| "no JIT alias pair")?;
    let result = (|| {
        let (pa, rx_desc) = apple_mmu::translate(slab.rx_va()).ok_or("missing RX alias")?;
        let (rw_pa, rw_desc) = apple_mmu::translate(slab.rw_va()).ok_or("missing RW alias")?;
        if pa != rw_pa || rx_desc != l3_page_desc_16k(pa, PteFlags::JitRx) || rw_desc != l3_page_desc_16k(pa, PteFlags::JitRw) {
            return Err("incorrect JIT alias permissions");
        }
        if apple_mmu::map_page(slab.rx_va(), pa, PteFlags::JitRw) != Err(makepad_os_core::hal::HalError::AlreadyMapped) {
            return Err("JIT RX mapping could be overwritten");
        }
        unsafe {
            let code = [0x5280_0540u32, 0xd65f_03c0];
            core::ptr::copy_nonoverlapping(code.as_ptr(), slab.rw_va() as *mut u32, code.len());
        }
        apple_mmu::sync_jit_icache(slab.rx_va(), slab.rw_va(), 8);
        let run: unsafe extern "C" fn() -> u32 = unsafe { core::mem::transmute(slab.rx_va() as usize) };
        if unsafe { run() } != 42 { return Err("JIT return value mismatch"); }
        apple_mmu::set_flags(slab.rw_va(), PteFlags::KernelRo).map_err(|_| "cannot seal test writer")?;
        Ok(())
    })();
    apple_mmu::free_jit_rx_rw(slab);
    result
}

// Dashboard layout, in framebuffer pixels: dark native-res header band, coral accent, then status rows.
const DASH_ROWS: usize = 10;
const SCALE: u32 = 2;
const LINE: u32 = 20;
const HEADER: u32 = 36;
const TOP: u32 = HEADER + 8;
const BG: u32 = 0x10_17_19;
const HEADER_BG: u32 = 0x18_22_27;
const ACCENT: u32 = 0xff_5a_36;
const DIVIDER: u32 = 0x2d_3b_42;
const COLORS: [u32; DASH_ROWS] =
    [0xff7a50, 0xd8e6ec, 0x98aeb8, 0xffd040, 0x80c0ff, 0x60e8a8, 0x80c0ff, 0xd8a8ff, 0x98aeb8, 0xd8e6ec];

/// The bring-up dashboard: a `SimpleFb` over the top band of the boot framebuffer (8-bit or
/// Apple's 10-bit format) with a dark MakepadOS header and status rows the boot loop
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
        let w = fb.width();
        let header_h = HEADER.min(h);
        fb.fill_rect(Rect::new(0, 0, w, header_h), HEADER_BG);
        if header_h >= 2 {
            fb.fill_rect(Rect::new(0, header_h - 2, w, 2), ACCENT);
        }
        if header_h >= 26 && w >= 160 {
            fb.fill_rect(Rect::new(10, 9, 6, 16), ACCENT);
            fb.draw_text(24, 10, "MakepadOS", 0xe8_f2_f6, HEADER_BG, 2);
        }
        if h > 1 {
            fb.fill_rect(Rect::new(0, h - 1, w, 1), DIVIDER);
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
        Self { mode, base, col: 0, row: 0, top: 0, fg: mode.format.pack(0x98, 0xAE, 0xB8), bg: mode.format.pack(0x10, 0x17, 0x19) }
    }

    fn rows(&self) -> u32 {
        self.mode.height / font::GLYPH_HEIGHT as u32
    }

    fn set_top(&mut self, top: u32) {
        (self.top, self.row, self.col) = (top, top, 0);
        let y0 = u64::from(top) * font::GLYPH_HEIGHT as u64;
        for y in y0..u64::from(self.mode.height) {
            let row = (self.base + y * u64::from(self.mode.stride)) as *mut u32;
            for x in 0..self.mode.width as usize {
                unsafe { row.add(x).write_volatile(self.bg) }
            }
        }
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

/// Draw only while the normal console is idle and before the compositor owns scanout.
/// The console band excludes the live dashboard's mutable framebuffer slice.
fn render_picker(menu: &BootPicker<'_>, display: &apple_display::DisplayBringup, console: &mut Console) -> bool {
    use makepad_os_core::abi::PixelFormat as Format;
    let (base, width, height, stride, mode, cached) = if let Some(h) = display.hdmi_scanout() {
        (super::mmu::phys_to_virt(h.phys_addr), h.width, h.height, h.stride, FbFormat::X8R8G8B8, true)
    } else if let Some(screen) = &mut console.screen {
        let m = screen.mode;
        let top = screen.top * font::GLYPH_HEIGHT as u32;
        (screen.base + u64::from(top) * u64::from(m.stride),
            m.width, m.height.saturating_sub(top), m.stride, m.format, false)
    } else {
        return false;
    };
    if mode.bytes_per_pixel() != 4 || stride % 4 != 0 || base == 0 || base % 4 != 0 { return false; }
    let format = match mode {
        FbFormat::X8B8G8R8 | FbFormat::A8B8G8R8 => Format::Rgbx8888,
        _ => Format::Bgrx8888,
    };
    let size = u64::from(stride) * u64::from(height);
    if size == 0 || size > isize::MAX as u64 || base.checked_add(size).is_none() { return false; }
    let info = FramebufferInfo { present: 1, format: format as u32, phys_base: 0, size,
        width, height, stride_pixels: stride / 4, bpp: 32 };
    // SAFETY: the display owns the DMA allocation until its next poll. The alternate
    // firmware mapping spans stride * height bytes and is exclusive below the dashboard.
    let pixels = unsafe { core::slice::from_raw_parts_mut(base as *mut u32, size as usize / 4) };
    if !menu.render(pixels, &info) { return false; }
    if mode == FbFormat::X2R10G10B10 {
        for row in pixels.chunks_exact_mut(info.stride_pixels as usize) {
            for px in &mut row[..width as usize] {
                let [b, g, r, _] = px.to_le_bytes();
                *px = mode.pack_opaque_u64(r, g, b) as u32;
            }
        }
    }
    if cached { apple_hw::dcache_clean_range(base, size as usize); }
    true
}

fn pick<'a>(
    mut menu: BootPicker<'a>, hw: &mut apple_bringup::Bringup,
    display: &mut apple_display::DisplayBringup, console: &mut Console,
) -> Result<Selection<'a>, HalError> {
    const KEY_UP: u16 = makepad_os_core::usb::hid_usage_to_key(0x52);
    const KEY_DOWN: u16 = makepad_os_core::usb::hid_usage_to_key(0x51);
    let (mut events, mut hids) = (Vec::new(), Vec::new());
    // Discard input queued while reading media, before the warnings were on screen.
    hw.boot_input(&mut events, &mut hids);
    let mut dirty = true;
    let mut held = false;
    let mut next_kick = 0;
    let display_deadline = timer::monotonic_ns() / 1_000_000 + u64::from(apple_m0_contract::WDT_RECOVERY_SECS) * 1000;
    let mut last_display = None;
    let mut connections = Vec::new();
    loop {
        let now = timer::monotonic_ns() / 1_000_000;
        if now >= next_kick {
            let _ = apple_wdt::arm_recovery(apple_m0_contract::WDT_RECOVERY_SECS);
            next_kick = now + 1000;
        }
        display.poll();
        hw.boot_input(&mut events, &mut hids);
        let scanout = display.hdmi_scanout();
        if scanout != last_display || hids != connections {
            connections.clone_from(&hids);
            last_display = scanout;
            held = false;
            let _ = menu.input(Keyboard::Wired(0), Key::Release, now);
            dirty = true;
            events.clear();
        }
        if dirty {
            dirty = !render_picker(&menu, display, console);
            if dirty {
                if scanout.is_some() || now >= display_deadline { return Err(HalError::NotMapped); }
                events.clear();
            }
        }
        if !dirty && !hids.is_empty() {
            // xHCI merges wired HID events. Any topology change above cancels a hold.
            let source = Keyboard::Wired(hids[0].dev_id);
            for e in events.iter().filter(|e| e.event_type == EV_KEY) {
                let key = match (e.code, e.value) {
                    (KEY_UP, 1) => Key::Up,
                    (KEY_DOWN, 1) => Key::Down,
                    (evdev_key::KEY_ENTER, 1) if !dirty => Key::Enter,
                    (evdev_key::KEY_ENTER, 0) => Key::Release,
                    _ => continue,
                };
                held = key == Key::Enter;
                if let Some(choice) = menu.input(source, key, now) { return Ok(choice); }
                dirty = true;
            }
            if held {
                if let Some(choice) = menu.input(source, Key::EnterHeld, now) { return Ok(choice); }
            }
        }
        timer::delay_us(makepad_os_usb_class::POLL_NS / 1000);
    }
}

/// An existing ANS installation can keep the unified disk as a single Store value.
/// Only boot-time reads are allowed, before the scheduler admits Store writers.
struct StoredImage(KvSnapshot);

impl StoredImage {
    fn open() -> Result<Option<(Self, volume::Layout)>, HalError> {
        let snap = match boot_store::with_store(|s| s.snapshot_kv(SYSTEM_IMAGE)) {
            Ok(snap) if snap.byte_len as usize % STORE_BLOCK_SIZE == 0 => snap,
            Ok(_) => return Err(HalError::Corrupt),
            Err(HalError::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut dev = Self(snap);
        let layout = volume::probe(&mut dev, BootArch::Aarch64)?.ok_or(HalError::Corrupt)?;
        Ok(Some((dev, layout)))
    }
}

impl BlockDevice for StoredImage {
    fn block_count(&self) -> u64 { u64::from(self.0.block_count) }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        boot_store::with_store(|s| s.read_snapshot_blocks(&self.0, start, buf))
    }
    fn write_blocks(&mut self, _: u64, _: &[u8]) -> Result<(), HalError> { Err(HalError::Unsupported) }
    fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
}

const SYSTEM_IMAGE: &[u8] = b"/boot/system.mkpos.img";
const PICKER_STATE: &[u8] = b"/boot/picker-state";
const BOOT_NEXT: &[u8] = b"/boot/boot_next";

#[derive(Default)]
struct PickerState {
    failures: Failures,
    consumed: [u8; 32],
}

impl PickerState {
    fn load(consume_request: bool) -> Result<(Self, bool), HalError> {
        boot_store::with_store(|s| {
            let mut state = Self::default();
            let mut bytes = [0; 34];
            if s.stat_kv(PICKER_STATE)?.is_some() {
                if s.get_kv(PICKER_STATE, &mut bytes)? != bytes.len() { return Err(HalError::Corrupt); }
                state.failures = Failures { slot_a: bytes[0], slot_b_failed: bytes[1] != 0 };
                state.consumed.copy_from_slice(&bytes[2..]);
            }
            let mut request = false;
            if consume_request && s.stat_kv(BOOT_NEXT)?.is_some() {
                let n = s.get_kv(BOOT_NEXT, &mut bytes)?;
                request = core::str::from_utf8(&bytes[..n]).is_ok_and(|s| s.trim() == "picker");
                if request {
                    s.delete_kv(BOOT_NEXT)?;
                    s.flush()?;
                }
            }
            Ok((state, request))
        })
    }

    fn save(&self) -> Result<(), HalError> {
        let mut bytes = [0; 34];
        bytes[0] = self.failures.slot_a;
        bytes[1] = self.failures.slot_b_failed as u8;
        bytes[2..].copy_from_slice(&self.consumed);
        boot_store::with_store(|s| {
            s.put_kv(PICKER_STATE, &bytes)?;
            s.flush()
        })
    }
}

/// Re-enumeration changes USB device IDs. Bind stage two to the selected partition
/// and exact boot bytes, never to the first USB disk that answers after kexec.
fn media_id(guid: &[u8; 16], image: Image<'_>, flags: u32) -> String {
    let mut sha = Sha256::new();
    sha.update(guid);
    sha.update(&flags.to_le_bytes());
    sha.update(&boot_message(image.kernel, image.config));
    if let Some(sig) = image.signature { sha.update(sig); }
    let mut id = String::with_capacity(64);
    for b in sha.finalize() { let _ = write!(id, "{b:02x}"); }
    id
}

struct Handoff<'a> {
    flags: u32,
    id: &'a str,
}

impl<'a> Handoff<'a> {
    fn parse(args: &'a str) -> Result<Option<Self>, HalError> {
        let mut tags = args.split_ascii_whitespace().filter_map(|s| s.strip_prefix("mkp_media="));
        let Some(tag) = tags.next() else { return Ok(None) };
        let (flags, id) = tag.split_once(':').ok_or(HalError::Corrupt)?;
        let flags = flags.parse().map_err(|_| HalError::Corrupt)?;
        if tags.next().is_some() || id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit())
            || !(flags == 0 || flags == BOOT_FLAG_EXTERNAL_MEDIA || flags == (BOOT_FLAG_EXTERNAL_MEDIA | BOOT_FLAG_UNSIGNED_BOOT))
        {
            return Err(HalError::Corrupt);
        }
        Ok(Some(Self { flags, id }))
    }

    fn mount(&self, disk: &mut impl BlockDevice, layout: &volume::Layout) -> Result<String, HalError> {
        let kernels = layout.kernels(disk)?;
        let image = kernels.slots().into_iter().flatten()
            .find(|img| media_id(&layout.disk_guid, *img, self.flags) == self.id).ok_or(HalError::NotFound)?;
        let (len, hash) = running_text_len_and_sha256();
        if image.kernel.get(..len).map(Sha256::digest) != Some(hash) { return Err(HalError::Corrupt); }
        if self.flags & BOOT_FLAG_UNSIGNED_BOOT == 0 {
            let sig = image.signature.and_then(|s| s.try_into().ok()).ok_or(HalError::Corrupt)?;
            if let Some(pk) = boot_picker::owner_key() {
                if !makepad_os_core::ed25519::verify_boot_signature(&pk, image.kernel, image.config, sig) {
                    return Err(HalError::Corrupt);
                }
            }
        } else if image.signature.is_some() {
            return Err(HalError::Corrupt);
        }
        drop(kernels);
        let cache = layout.cache_image(disk)?;
        let home = layout.home_image(disk)?;
        if self.flags == 0 {
            let (mut state, _) = PickerState::load(false)?;
            state.failures = Failures::default();
            state.save()?;
        }
        boot_store::mount_image(cache, home, self.flags)
    }
}

enum MediaBoot {
    Legacy,
    Chain(KexecRx),
    Mounted(String),
    Rescue,
}

/// Decides the boot before any DCP runs; only the wired picker calls `start_display` first.
fn media_boot(
    hw: &mut apple_bringup::Bringup, display: &mut apple_display::DisplayBringup,
    start_display: &dyn Fn(&mut Console) -> apple_display::DisplayBringup, console: &mut Console,
    fdt: &[u8], handoff: Option<Handoff<'_>>, legacy: bool,
) -> Result<MediaBoot, HalError> {
    let arch = BootArch::Aarch64;
    let mut events = Vec::new();
    let mut hids = Vec::new();
    let mut report = [0u8; 8];
    // Both boot-protocol and report-protocol HID map the two Option keys to evdev.
    // Allow a complete class poll after xHCI enumeration before sampling modifiers.
    for pass in 0..2 {
        if pass != 0 { timer::delay_us(makepad_os_usb_class::POLL_NS / 1000); }
        hw.boot_input(&mut events, &mut hids);
        for ev in events.iter().filter(|e| e.event_type == EV_KEY) {
            let mask = match ev.code {
                evdev_key::KEY_LEFTALT => 0x04,
                evdev_key::KEY_RIGHTALT => 0x40,
                _ => continue,
            };
            if ev.value == 1 { report[0] |= mask; } else { report[0] &= !mask; }
        }
    }
    if let Some(selected) = handoff.as_ref().filter(|h| h.flags != 0) {
        let mut mounted = Err(HalError::NotFound);
        hw.visit_boot_disks(|dev| {
            let Ok(Some(layout)) = volume::probe(dev, arch) else { return false };
            mounted = selected.mount(dev, &layout);
            !matches!(mounted, Err(HalError::NotFound))
        });
        return mounted.map(MediaBoot::Mounted);
    }
    let mut disk = StoredImage::open();
    if let Some(selected) = handoff {
        let (mut dev, layout) = disk?.ok_or(HalError::NotFound)?;
        return selected.mount(&mut dev, &layout).map(MediaBoot::Mounted);
    }
    // A bad internal volume must not preclude wired recovery, or fall through
    // to the legacy kernel as though the volume were absent.
    let mut invalid = false;
    let kernels = match disk.as_mut() {
        Ok(Some((dev, layout))) => layout.kernels(dev).map(Some),
        Ok(None) => Ok(None),
        Err(e) => Err(*e),
    }.unwrap_or_else(|e| {
        let _ = writeln!(console, "[boot] internal image unavailable: {e:?}");
        invalid = true;
        None
    });
    let (mut state, mut next) = if legacy { PickerState::load(true)? } else { (PickerState::default(), false) };
    let slots = kernels.as_ref().map_or([None; 2], volume::Kernels::slots);
    if let (Ok(Some((_, layout))), Some(kernels)) = (&disk, &kernels) {
        // Do not edit the signed TOML. Forget a consumed request when removed.
        let digest = if kernels.next_picker() {
            let mut hash = Sha256::new();
            hash.update(&layout.disk_guid);
            hash.update(kernels.config());
            hash.finalize()
        } else { [0; 32] };
        if state.consumed != digest {
            state.consumed = digest;
            state.save()?;
            next |= kernels.next_picker();
        }
    }
    let keyboard = hids.first().map(|d| (Keyboard::Wired(d.dev_id), &report));
    // The all-zero point is small-order and is always rejected by strict Ed25519.
    let policy = Policy { arch, owner_pk: boot_picker::owner_key().unwrap_or([0; 32]) };
    let mut usb = Vec::new();
    let choice = match BootPicker::start(policy, slots, state.failures, &mut next.then_some("picker"), keyboard) {
        Startup::Automatic(choice) => choice,
        Startup::Unavailable if kernels.is_none() && !invalid => return Ok(MediaBoot::Legacy),
        Startup::Unavailable => {
            state.failures.slot_a = state.failures.slot_a.saturating_add(1);
            state.save()?;
            return Err(HalError::Corrupt);
        }
        Startup::Picker(mut menu) => {
            hw.visit_boot_disks(|dev| {
                if let Ok(Some(layout)) = volume::probe(dev, arch) {
                    if let Ok(kernels) = layout.kernels(dev) {
                        if kernels.slots()[0].is_some() { usb.push((layout.disk_guid, kernels)); }
                    }
                }
                false
            });
            for (_, kernels) in &usb {
                if let Some(image) = kernels.slots()[0] { menu.add_usb("MAKEPADOS", image); }
            }
            // The menu needs the monitor, so a kernel picked here hands off from a live HDMI pipe.
            *display = start_display(console);
            pick(menu, hw, display, console)?
        }
    };
    let Selection::Boot { target, kernel, boot_flags, .. } = choice else {
        if let Ok(Some((dev, layout))) = disk.as_mut() {
            let _ = writeln!(console, "[rescue] checking home.mpfs (read-only)");
            let clean = volume::check_home(&mut layout.home_image(dev)?);
            let _ = writeln!(console, "[rescue] home.mpfs fsck: {}", if clean { "clean" } else { "errors found" });
        }
        return Ok(MediaBoot::Rescue);
    };
    let (guid, selected) = match target {
        Target::Usb(i) => (usb[i].0, usb[i].1.slots()[0]),
        Target::SlotA | Target::SlotB => {
            state.failures.record_attempt(choice);
            state.save()?;
            let (_, layout) = disk.as_ref().ok().and_then(Option::as_ref).ok_or(HalError::NotFound)?;
            (layout.disk_guid, slots[usize::from(target == Target::SlotB)])
        }
    };
    let verified = kernel_verify::verify_arm64_kernel_image_for_page_size(kernel, PAGE_SIZE_16K as u64)
        .map_err(|_| HalError::Corrupt)?;
    let id = media_id(&guid, selected.ok_or(HalError::NotFound)?, boot_flags);
    let dtb = makepad_os_core::dtb::patch_chosen_bootargs(fdt, true, |args| {
        // Never forward the internal OTA key to removable media.
        let args = if boot_flags == 0 { args } else { "" };
        Some(format!("{args} mkp_media={boot_flags}:{id}"))
    }).ok_or(HalError::Corrupt)?;
    let size = verified.image_size as usize;
    let mut staging = KexecRx::new(size + dtb.len()).ok_or(HalError::OutOfMemory)?;
    staging.bytes()[..kernel.len()].copy_from_slice(kernel);
    staging.bytes()[size..].copy_from_slice(&dtb);
    Ok(MediaBoot::Chain(staging))
}

/// How long a boot that cannot confirm a trial stays reachable before it restarts.
const TRIAL_RESTART_NS: u64 = apple_m0_contract::WDT_RECOVERY_SECS as u64 * 1_000_000_000;

/// What follows slot selection on a mounted store. A `Restart` comes back only once its
/// marker is on disk, so a refused handoff restarts the machine at most once.
fn resident_boot(handoff: SlotHandoff, trial: bool, console: &mut Console) -> BootAction {
    let resident = apple_jit::stored_resident(console);
    let retried = handoff == SlotHandoff::Refused && apple_jit::handoff_retried();
    let pending_self = apple_jit::on_trial();
    let mut action = boot_action(handoff, resident, trial, pending_self, retried);
    if action == BootAction::Restart && apple_jit::record_handoff_retry(true).is_err() {
        action = boot_action(handoff, resident, trial, pending_self, true);
    }
    if action == BootAction::Launch || handoff == SlotHandoff::Here {
        let _ = apple_jit::record_handoff_retry(false);
    }
    action
}

pub fn is_active() -> bool { apple_wdt::is_apple_active() }

pub fn fatal_panic(info: &core::panic::PanicInfo) -> ! { apple_wdt::fatal_panic(info) }

/// Saves what earlier boots' crashes left in the NVMe store's crash extent as `/var/crash/`
/// reports, arms this boot's crash slot and keeps the newest report for the OTA responders.
/// The boot id names this boot's report: the store generation it mounted in the upper 24 bits
/// and the counter here in the lower 40. Two boots share it only if neither committed in
/// between and both reached this point on the same 24 MHz tick. That generation is also the
/// report's epoch: the board keeps no boot counter of its own.
fn arm_crash_slot(log: &mut dyn Write) {
    let now = timer::counter();
    let armed = boot_store::with_store(|s| {
        let generation = s.superblock().generation;
        let boot_id = generation << 40 | now & ((1 << 40) - 1);
        let extent = crate::crash_harvest::harvest(s, None, boot_id, generation)?;
        let report = apple_net_ota::newest_crash_report(s);
        let boot_store::StoreDev::AnsNvme(cache) = s.device() else { return Err(HalError::Unsupported) };
        let lbas = cache.inner().publish_crash_extent(extent.start_block, extent.block_count)?;
        Ok((extent, lbas, report))
    });
    match armed {
        Ok((extent, (lba, lbas), report)) => {
            let _ = writeln!(log, "[crash-slot] armed: store blocks {}+{} = LBAs {lba}+{lbas}; newest report {} bytes",
                extent.start_block, extent.block_count, report.as_ref().map_or(0, |r| r.len()));
            apple_net_ota::keep_crash_report(report);
        }
        Err(e) => {
            let _ = writeln!(log, "[crash-slot] no crash capture this boot: {e:?}");
        }
    }
}

/// `Tp0A 41.2C` for the dashboard and the log.
fn temperature(key: apple_smc::SmcKey, milli: i64) -> String {
    let name: String = key.bytes().iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }).collect();
    format!("{name} {}.{}C", milli / 1000, (milli % 1000).abs() / 100)
}

/// Restarts through an SMC proven for writes, else through the watchdog.
fn restart(console: &mut Console, chip: u16, smc: Option<&mut apple_hw::SmcTelemetry>) -> ! {
    let _ = writeln!(console, "[boot] hardware restart");
    if !AppleSupport::for_chip(chip).smc.allows_writes() { apple_wdt::reboot_now(1); }
    if let Some(smc) = smc {
        match smc.restart() {
            Ok(()) => timer::delay_us(2_000_000),
            Err(e) => {
                let _ = writeln!(console, "[smc] {e}");
            }
        }
    }
    apple_wdt::reboot_now(1)
}

// --- HDMI converter power (t8132, §10.2) ---------------------------------------------------------

/// The SMC endpoint and the ASC block's mailbox offset (as for the telemetry session).
const SMC_EP: u8 = rtkit::EP_APP_START;
const SMC_ASC_MAILBOX: u32 = 0x8000;

/// Pages the SMC asks for during a converter session. The SMC has no DART: they are physical
/// memory, freed once its RTKit is quiet again.
struct PconPages(Rc<RefCell<Vec<(u64, usize)>>>);
impl BufferProvider for PconPages {
    fn alloc_buffer(&mut self, _ep: u8, bytes: usize) -> core::result::Result<u64, HalError> {
        self.0.borrow_mut().try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
        let order = mm_heap::order_for(bytes, mm_heap::PAGE);
        let pa = mm_heap::alloc_frames(order).ok_or(HalError::OutOfMemory)?;
        apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_SMC);
        self.0.borrow_mut().push((pa, order));
        let va = super::mmu::phys_to_virt(pa);
        let len = mm_heap::PAGE << order;
        // SAFETY: the buddy allocation is ours alone and mapped through the kernel's direct map.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, len) };
        apple_hw::dma_sync(va, len);
        Ok(pa)
    }
}

struct PconLink { kit: Rtkit<apple_hw::Regs, PconPages, apple_hw::TimerClock>, ranges: Vec<DtbMemRegion>, shmem: Option<apple_hw::Regs> }
impl SmcLink for PconLink {
    fn send(&mut self, msg: u64) -> core::result::Result<(), HalError> {
        self.kit.send(SMC_EP, msg).map_err(|_| HalError::Io)
    }
    fn recv(&mut self) -> Option<u64> { self.kit.recv(SMC_EP).ok().flatten() }
    /// The shared buffer lies in one of the SMC's SRAM ranges.
    fn map_shmem(&mut self, addr: u64) -> core::result::Result<(), HalError> {
        let len = self.ranges.iter().find(|r| addr >= r.base && addr < r.base + r.size)
            .map_or(0x4000, |r| (r.base + r.size - addr).min(0x4000) as u32);
        self.shmem = Some(apple_hw::Regs::map(addr, len).map_err(|_| HalError::InvalidArg)?);
        Ok(())
    }
    /// The SRAM takes whole words only.
    fn shmem_read(&self, off: usize, dst: &mut [u8]) {
        for (i, b) in dst.iter_mut().enumerate() {
            let at = (off + i) as u32;
            *b = self.shmem.map_or(0, |s| (s.read(at & !3).unwrap_or(0) >> (8 * (at & 3))) as u8);
        }
    }
    fn shmem_write(&mut self, off: usize, src: &[u8]) {
        let Some(s) = self.shmem else { return };
        for (k, chunk) in src.chunks(4).enumerate() {
            let at = (off + 4 * k) as u32;
            let mut word = s.read(at).unwrap_or(0).to_le_bytes();
            word[..chunk.len()].copy_from_slice(chunk);
            let _ = s.write(at, u32::from_le_bytes(word));
        }
    }
}

/// Where the converter's and wireless module's SMC controls live: `smc-pmu` keys and optional HPD pin.
struct PconSite { ranges: Vec<DtbMemRegion>, kind: MailboxKind, hpd: Option<apple_hw::Regs>, has_hpd_node: bool }

/// Broadcom wireless module `REG_ON` SMC GPIO line from `apple,bt-reg-on` (e.g. `'gP13'`).
#[derive(Clone, Copy)]
struct BtRegOn {
    key: [u8; 4],
    base: [u8; 4],
    delay_ms: u32,
    written: bool,
}

fn read_bt_reg_on(dtb: &DtbView) -> Option<BtRegOn> {
    let pcie = dtb.find_by_compatible("apple,pcie").filter(|n| n.is_enabled())?;
    if let Some(val) = pcie.prop("apple,bt-reg-on").map(|p| p.value).filter(|v| v.len() >= 12) {
        let key: [u8; 4] = val[0..4].try_into().ok()?;
        let base: [u8; 4] = val[4..8].try_into().ok()?;
        let delay_ms = u32::from_be_bytes(val[8..12].try_into().ok()?).clamp(1, 5_000);
        return Some(BtRegOn { key, base, delay_ms, written: false });
    }
    // Stage-1 v16 compatibility for M4 Mac mini (`apple,j773g`, `docs/hw-specs/apple-m4-bcm4388-bt.md` §1.1).
    if dtb.find_by_compatible("apple,j773g").is_some() {
        return Some(BtRegOn { key: *b"gP13", base: [0, 0, 0x80, 0], delay_ms: 100, written: false });
    }
    None
}

impl PconSite {
    /// Present on a board whose device tree carries an SMC plus either the HDMI hot-plug pin
    /// or `apple,bt-reg-on` (`amfm` wireless power rail).
    fn find(dtb: &DtbView, need_bt: bool) -> Option<Self> {
        let hpd_node = dtb.find_node(|n| n.is_enabled() && n.is_compatible("makepad,apple-hdmi-hpd"));
        if hpd_node.is_none() && !need_bt {
            return None;
        }
        let node = dtb.find_by_compatible("apple,smc").filter(|n| n.is_enabled())?;
        let kind = node.prop("compatible").and_then(|p| p.strings().find_map(MailboxKind::from_compatible)).unwrap_or(MailboxKind::AscV6);
        let ranges = (0..4).map_while(|i| node.reg(i)).map(|(base, size)| DtbMemRegion { base, size }).collect();
        let hpd = hpd_node.and_then(|n| n.reg(0)).and_then(|(pa, _)| apple_hw::Regs::map(pa, 4).ok());
        Some(Self { ranges, kind, hpd, has_hpd_node: hpd_node.is_some() })
    }

    /// Boots the SMC's RTKit (or wakes it after an earlier session) and starts its endpoint.
    fn open(&self, log: &mut dyn Write) -> core::result::Result<PconSmc, String> {
        let asc_base = self.ranges.first().ok_or("SMC has no registers")?.base;
        let asc = apple_hw::Regs::map(asc_base, SMC_ASC_MAILBOX + 0x4000)?;
        let mbox = asc.sub(SMC_ASC_MAILBOX, 0x4000);
        let running = asc.read(apple_rtkit::mailbox::ASC_CPU_CONTROL)? & apple_rtkit::mailbox::ASC_CPU_CONTROL_RUN != 0;
        let mailbox = Mailbox::new(mbox, self.kind);
        if self.kind == MailboxKind::AscV6 { mailbox.enable_outbox(); }
        let mut hello = None;
        for _ in 0..64 {
            let Some(msg) = mailbox.recv() else { break };
            if msg.ep == rtkit::EP_MGMT && rtkit::mgmt_type(msg.data) == rtkit::MGMT_HELLO {
                hello = Some(msg.data);
                break;
            }
        }
        // A running IOP with no greeting queued was quiesced by an earlier session: wake it.
        let wake = running && hello.is_none();
        if wake && !mailbox.try_send(MboxMsg::new(rtkit::EP_MGMT, rtkit::pwr_state(rtkit::MGMT_IOP_PWR_STATE, rtkit::PWR_INIT))) {
            return Err("SMC mailbox full".into());
        }
        let hello = hello.filter(|_| running);
        let pages = Rc::new(RefCell::new(Vec::new()));
        let mut kit = Rtkit::new(mbox, self.kind, (!running).then(|| asc.sub(0, 0x4000)), PconPages(pages.clone()), apple_hw::TimerClock);
        if wake || (self.kind == MailboxKind::AscV6 && hello.is_some()) {
            kit.set_iop_wake_sent();
        }
        let ranges = self.ranges.clone();
        let mut session = PconSmc { smc: Smc::new(PconLink { kit, ranges, shmem: None }, apple_hw::TimerClock), pages, hpd: self.hpd };
        let up = (|| {
            let kit = &mut session.smc.link_mut().kit;
            let booted = match hello { Some(h) => kit.boot_with_hello(h), None => kit.boot() };
            booted.map_err(|e| format!("RTKit boot: {e:?}"))?;
            kit.start_endpoint(SMC_EP).map_err(|e| format!("start endpoint: {e:?}"))?;
            session.smc.init().map_err(|e| format!("SMC init: {e:?}"))
        })();
        match up {
            Ok(shmem) => {
                let _ = writeln!(log, "[pcon] SMC session up (shmem {shmem:#x})");
                Ok(session)
            }
            Err(e) => {
                if let Err(q) = session.close() {
                    let _ = writeln!(log, "[pcon] {q}");
                }
                Err(e)
            }
        }
    }
}

/// A short write-enabled SMC session for the converter's three keys. It runs alone: before
/// the telemetry session starts, and at kexec after that one is quiesced.
struct PconSmc { smc: Smc<PconLink, apple_hw::TimerClock>, pages: Rc<RefCell<Vec<(u64, usize)>>>, hpd: Option<apple_hw::Regs> }

impl PconSmc {
    /// Quiesces the SMC's RTKit and frees its pages. On failure any allocated pages stay pinned and
    /// `DMA_OWNER_SMC` is set, so kexec is refused.
    fn close(mut self) -> apple_hw::Result<()> {
        let should_quiesce = !self.pages.borrow().is_empty()
            || self.smc.link().kit.state() == apple_rtkit::BootState::Running;
        if !should_quiesce {
            return Ok(());
        }
        if self.smc.link_mut().kit.quiesce().is_err() {
            apple_hw::mark_dma_owner(apple_hw::DMA_OWNER_SMC);
            return Err("HDMI converter SMC session did not quiesce");
        }
        for (pa, order) in self.pages.borrow_mut().drain(..) {
            mm_heap::free_frames(pa, order);
        }
        apple_hw::clear_dma_owner(apple_hw::DMA_OWNER_SMC);
        Ok(())
    }
}

impl PconBus for PconSmc {
    fn read(&mut self, key: PconKey) -> core::result::Result<[u8; 4], PconError> {
        let mut value = [0; 4];
        self.smc.read_key(SmcKey::new(&key.name()), &mut value).map_err(|_| PconError::Read(key))?;
        Ok(value)
    }
    fn write(&mut self, key: PconKey, value: [u8; 4]) -> core::result::Result<(), PconError> {
        self.smc.write_key(SmcKey::new(&key.name()), &value).map_err(|_| PconError::Write(key))
    }
    fn hpd(&mut self) -> Option<bool> { self.hpd?.read(0).ok().map(|v| v & 1 != 0) }
    fn delay_ms(&mut self, ms: u32) { timer::delay_us(u64::from(ms) * 1000) }
}

/// Powers the HDMI converter and Broadcom wireless `REG_ON` rail (e.g. `'gP13'`) in one
/// write-enabled SMC session before the telemetry session and PCIe probe start.
fn power_hdmi_converter(dtb: &DtbView, console: &mut Console) -> (Option<(PconSite, Option<PconReport>, Option<BtRegOn>)>, bool) {
    let mut bt_reg = read_bt_reg_on(dtb);
    let Some(site) = PconSite::find(dtb, bt_reg.is_some()) else { return (None, true) };
    let mut session = match site.open(console) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(console, "[pcon] SMC session failed: {e}");
            return (None, !apple_hw::smc_has_unquiesced_buffers());
        }
    };
    let report = if site.has_hpd_node {
        for k in PconKey::ALL {
            let info = session.smc.key_info(SmcKey::new(&k.name()));
            let mut pre = [0u8; 4];
            let pre_r = session.smc.read_key(SmcKey::new(&k.name()), &mut pre);
            let _ = writeln!(console, "[pcon] pre key={:?} info={info:?} read={pre_r:?} val={pre:02x?}", core::str::from_utf8(&k.name()));
        }
        let r = pcon::power_up(&mut session);
        if let Ok(dpfu) = apple_hw::Regs::map(0x390824090, 4) {
            let _ = writeln!(console, "[pcon] aop-gpio 0x390824090 (force-dpfu)={:#010x}", dpfu.read(0).unwrap_or(u32::MAX));
        }
        let _ = writeln!(console, "[pcon] power up {r:x?}");
        r.ok()
    } else {
        None
    };
    if let Some(reg) = bt_reg.as_mut() {
        let key = SmcKey::new(&reg.key);
        let mut pre = [0u8; 4];
        let pre_r = session.smc.read_key(key, &mut pre);
        let assert_val = [reg.base[0] | 1, reg.base[1], reg.base[2], reg.base[3]];
        let wr = session.smc.write_key(key, &assert_val);
        let _ = writeln!(
            console,
            "[bt] SMC reg_on key={:?} pre={pre_r:?}({pre:02x?}) write({assert_val:02x?})={wr:?}",
            core::str::from_utf8(&reg.key)
        );
        if wr.is_ok() {
            reg.written = true;
            timer::delay_us(u64::from(reg.delay_ms) * 1000);
        }
    }
    let closed = session.close();
    let _ = writeln!(console, "[pcon] SMC session closed {closed:?}");
    let kept = (report.is_some() || bt_reg.is_some_and(|b| b.written)).then_some((site, report, bt_reg));
    (kept, closed.is_ok())
}

/// Puts the converter's keys and wireless `REG_ON` rail back to their clean off/boot state through
/// a fresh session after PCIe and SMC telemetry have quiesced (`docs/hw-specs/apple-m4-bcm4388-bt.md` §1.4).
fn restore_hdmi_converter(site: &PconSite, report: Option<&PconReport>, bt_reg: Option<BtRegOn>, console: &mut Console) {
    let need_pcon = report.is_some_and(|r| r.writes > 0);
    let need_bt = bt_reg.is_some_and(|b| b.written);
    if !need_pcon && !need_bt {
        return;
    }
    match site.open(console) {
        Ok(mut session) => {
            if let Some(r) = report.filter(|r| r.writes > 0) {
                let restored = pcon::restore(&mut session, &r.boot);
                let _ = writeln!(console, "[kexec] HDMI converter restored: writes={restored:?}");
            }
            if let Some(b) = bt_reg.filter(|b| b.written) {
                let off_val = [b.base[0] & !1, b.base[1], b.base[2], b.base[3]];
                let wr = session.smc.write_key(SmcKey::new(&b.key), &off_val);
                let _ = writeln!(console, "[kexec] BT SMC reg_on deasserted ({off_val:02x?}): {wr:?}");
            }
            let closed = session.close();
            let _ = writeln!(console, "[kexec] SMC restore session closed {closed:?}");
        }
        Err(e) => {
            let _ = writeln!(console, "[kexec] SMC lines not restored: {e}");
        }
    }
}

/// The shared entry stack has 16-byte alignment. Reserve the lowest full translation
/// granule inside it so adjacent kernel objects remain mapped.
fn boot_stack_guard() -> u64 {
    (super::entry::BOOT_STACK.get() as u64).next_multiple_of(PAGE_SIZE_16K as u64)
}

fn host_mode() -> apple_m0_contract::HostMode {
    let (current_el, sctlr): (u64, u64);
    // SAFETY: these names are readable at both host levels. Under VHE the
    // EL1 access reads the EL2 translation control used by the running kernel.
    unsafe {
        asm!("mrs {}, CurrentEL", "mrs {}, sctlr_el1", out(reg) current_el, out(reg) sctlr,
             options(nomem, nostack, preserves_flags));
    }
    apple_m0_contract::HostMode::sample(current_el, sctlr, || {
        let hcr: u64;
        // SAFETY: sample only calls this reader when CurrentEL reports EL2.
        unsafe { asm!("mrs {}, hcr_el2", out(reg) hcr, options(nomem, nostack, preserves_flags)) };
        hcr
    })
}

fn stage2_ping(chip: u16, kexec: bool) -> u32 {
    host_mode().ping(chip, kexec, apple_wdt::ap_wdt_ok())
}

/// The temporary identity map is no longer needed. x0 points at the read-only, high FDT
/// mapping. Entry checked the size against the arm64 boot protocol before mapping it.
pub extern "C" fn boot(fdt: u64, kernel_phys: u64, entry_el: u64) -> ! {
    unsafe { asm!("msr tpidr_el1, xzr", "isb", options(nostack)) };
    apple_wdt::mark_apple_active();
    apple_hw::install_guard();
    timer::init();
    let size = u32::from_be(unsafe { ((fdt + 4) as *const u32).read_volatile() }) as usize;
    let fdt_pa = virt_to_phys(fdt).unwrap_or(0);
    let kernel_len = core::ptr::addr_of!(__kernel_end) as u64 - core::ptr::addr_of!(__kernel_start) as u64;
    apple_mmu::init(kernel_phys, kernel_len, fdt_pa, size as u64);
    if !(40..=makepad_os_apple_core::apple_adt::MAX_FDT_SIZE).contains(&size) { apple_wdt::reboot_now(1); }
    let bytes = unsafe { core::slice::from_raw_parts(fdt as *const u8, size) };
    let Ok(dtb) = DtbView::parse(bytes) else { apple_wdt::reboot_now(1) };
    let watchdog = apple_wdt::init_from_dtb(&dtb);
    let Ok(handoff) = Handoff::parse(dtb.chosen_bootargs().unwrap_or("")) else { apple_wdt::reboot_now(1) };
    let external = handoff.as_ref().is_some_and(|h| h.flags != 0);
    let developer_boot = handoff.is_none() && option_env!("MAKEPAD_OWNER_PK").is_none();
    // Stage-1 marks a kernel uploaded over USB-C: it boots in place of the A/B slot kernel.
    let usb_hotload = dtb.top_level("chosen").is_some_and(|c| c.prop("makepad,usb-hotload").is_some());
    if apple_mmu::unmap_page(boot_stack_guard()).is_err() { apple_wdt::reboot_now(1); }
    unsafe {
        asm!("mrs x9, tcr_el1", "orr x9, x9, #0x80", "msr tcr_el1, x9", "isb",
             "tlbi vmalle1", "ic iallu", "dsb sy", "isb", out("x9") _, options(nostack));
    }
    let Some(info) = ApplePlatformInfo::from_dtb(&dtb) else { apple_wdt::reboot_now(1) };
    let fb = info.simplefb.and_then(|m| {
        let size = u64::from(m.stride) * u64::from(m.height);
        Some((m, apple_mmu::map_mmio_16k(m.phys_base, size, PteFlags::NormalNcDma)?))
    });
    let mut console = Console {
        screen: fb.map(|(m, va)| Screen::new(m, va)),
        uart: info.uart.and_then(AppleUart::new),
    };
    let heap = init_heap(&dtb, &info).and_then(|stats| {
        jit_self_test()?;
        let _ = writeln!(console, "[mmu] 16K JIT RX/RW self-test PASS (ret=42, W^X enforced)");
        Ok(stats)
    });
    let mut dash = fb.filter(|_| heap.is_ok()).and_then(|(m, va)| Dashboard::new(va, &m));
    if let (Some(_), Some(screen)) = (&dash, &mut console.screen) {
        screen.set_top(Dashboard::HEIGHT.div_ceil(font::GLYPH_HEIGHT as u32));
    }
    let _ = writeln!(console, "MakepadOS  /  Apple Silicon");
    let host = host_mode();
    let el = host.el;
    let mmu = if host.mmu { "on" } else { "off" };
    let vhe = host.vhe;
    let port = super::apple_el2::AppleEl2Port::probe().is_some();
    let _ = writeln!(console, "[boot] entry=EL{entry_el} EL={el} MMU={mmu} VHE={vhe} AppleEl2Port={port}");
    super::reclaim::configure(dtb.chosen_bootargs().unwrap_or(""));
    let (mpidr, midr, pfr1, mmfr1): (u64, u64, u64, u64);
    unsafe {
        asm!("mrs {}, mpidr_el1", "mrs {}, midr_el1", "mrs {}, id_aa64pfr1_el1", "mrs {}, id_aa64mmfr1_el1",
             out(reg) mpidr, out(reg) midr, out(reg) pfr1, out(reg) mmfr1, options(nomem, nostack));
    }
    if let Err(e) = watchdog {
        let _ = writeln!(console, "[wdt] hardware reset unavailable: {e}");
    }
    let _ = writeln!(console, "CNTFRQ={} MHz  MPIDR_EL1={mpidr:#x}  MIDR_EL1={midr:#x}  ID_AA64PFR1_EL1={pfr1:#x}", timer::freq_hz() / 1_000_000);
    // HAFDBS: 0 none, 1 hardware sets the accessed flag, 2 the dirty state too. Reclaim uses faults.
    let _ = writeln!(console, "ID_AA64MMFR1_EL1={mmfr1:#x}  HAFDBS={}", mmfr1 & 0xf);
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
        Ok((pages, spans)) => {
            let _ = writeln!(
                console,
                "[mm] {} MiB across {} usable spans in 16K direct map, {} of {} frames free (buddy metadata {} KiB)",
                pages * PAGE_SIZE_16K >> 20,
                spans,
                mm_heap::free_frame_count(),
                mm_heap::total_frame_count(), mm_heap::metadata_bytes() >> 10
            );
        }
        Err(e) => {
            let _ = writeln!(console, "[mm] no heap: {e}; SMC and USB-C need it");
        }
    }
    // The AIC sends IPIs by slot: every CPU of the FDT when the heap can hold the list.
    let chip = info.soc.map_or(0, |s| s.chip);
    let support = AppleSupport::for_chip(chip);
    if support.watchdog.allows_writes() {
        let _ = apple_wdt::arm_recovery(apple_m0_contract::WDT_RECOVERY_SECS);
    }
    let policy = apple_bringup::BringupPolicy::for_chip(chip);
    let mut smp = (heap.is_ok() && policy.smp).then(|| apple_smp::Smp::prepare(&dtb, &info, apple_aic::current_mpidr()));
    if let Some(s) = &smp {
        apple_aic::register_live_ipi_targets(s.targets);
    }
    let boot_only = [apple_aic::IpiTarget::new(apple_aic::current_mpidr())];
    let online: &[apple_aic::IpiTarget] = smp.as_ref().map_or(&boot_only, |s| s.targets);
    let aic = info.aic.and_then(|node| unsafe {
        let aic = apple_aic::AppleAic::probe(node, online)?;
        aic.init().ok()?;
        if support.aic.allows_writes() && heap.is_ok() {
            aic.publish_controller();
        }
        let _ =
            writeln!(console, "AIC {:?}  /  {} dies  /  {} IRQ lines per die", node.gen, aic.layout.die_count, aic.layout.lines);
        Some(aic)
    });
    if aic.is_none() {
        let _ = writeln!(console, "AIC unavailable");
    }
    let (mut smc, mut usb, mut usb_state, mut smc_state) = (None, None, String::new(), String::new());
    let mut kexec_allowed = false;
    let mut pcon = None;
    let mut bringup = apple_bringup::Bringup::default();
    let mut display = apple_display::DisplayBringup::offline();
    #[cfg(feature = "video-selftest")]
    let mut video_test = if heap.is_ok() {
        Some(apple_video::VideoSelftest::new(chip, dtb.reserved_regions().as_slice()))
    } else {
        None
    };
    #[cfg(feature = "avd-selftest")]
    let mut avd_test = if heap.is_ok() {
        Some(apple_avd_hw::AvdSelftest::new(chip, dtb.reserved_regions().as_slice()))
    } else {
        None
    };
    if heap.is_ok() {
        let _ = apple_wdt::arm_recovery(apple_m0_contract::WDT_RECOVERY_SECS);
        if external {
            let _ = writeln!(console, "[boot] external media: internal SSD and Vault unavailable");
        } else {
            bringup.probe_ans(&dtb, chip, policy, dtb.reserved_regions().as_slice(), &mut console);
        }
    }
    // Hardware self-tests own the media engines until reboot.
    let media_test = cfg!(any(feature = "video-selftest", feature = "avd-selftest"));
    let legacy = match (!media_test).then(|| bringup.mount_nvme_store()).flatten() {
        Some(Ok(msg)) => {
            let _ = writeln!(console, "[ans] mounted persistent MakepadOS-Store: {msg}");
            arm_crash_slot(&mut console);
            true
        }
        Some(Err(e)) => {
            let _ = writeln!(console, "[ans] mount_nvme_store failed: {e:?}");
            false
        }
        None => false,
    };
    // A live display returns its DCP DMA in `kexec_handoff`, which re-checks the owner bits.
    let kexec_ready_now = |bringup: &apple_bringup::Bringup, display: &apple_display::DisplayBringup| {
        bringup.smp_kexec_safe()
            && (apple_hw::dma_owners_outstanding()
                & !(apple_hw::DMA_OWNER_PCIE
                    | display.dma_released_at_kexec()
                    | bringup.ans_dma_released_at_kexec())
                == 0)
    };
    let chainload_slot = |rx, bringup: &mut apple_bringup::Bringup, display: &mut apple_display::DisplayBringup,
                          smc: &mut Option<apple_hw::SmcTelemetry>, pcon: Option<&(PconSite, Option<PconReport>, Option<BtRegOn>)>,
                          console: &mut Console| {
        if !kexec_ready_now(bringup, display) {
            let _ = writeln!(console, "[boot] skipping kexec: not ready");
            return;
        }
        let fb_reg = info.simplefb.map(|f| DtbMemRegion { base: f.phys_base, size: f.size });
        match super::apple_kexec::Prepared::new(
            rx, chip, dtb.memory_regions().as_slice(), dtb.reserved_regions().as_slice(), fb_reg, bringup.smp_kexec_handoff().as_ref(),
        ) {
            Ok(plan) => {
                let _ = writeln!(console, "[boot] chainloading selected kernel ...");
                kexec_handoff(plan, display, bringup, &mut None, smc, pcon, aic.as_ref(), console);
            }
            Err(e) => {
                let _ = writeln!(console, "[boot] kexec prepare failed: {e}");
            }
        }
    };
    // Only a legacy developer store can select an unsigned kernel before
    // starting CPUs and display DMA. Defer any picker state or media to the
    // wired picker. The selected kernel still samples Option on startup.
    if usb_hotload && legacy {
        let _ = writeln!(console, "[boot-ab] USB-hotloaded kernel: A/B slot selection skipped");
    }
    let cold_slot = developer_boot && legacy && !usb_hotload && boot_store::with_store(|s| {
        Ok(s.stat_kv(SYSTEM_IMAGE)?.is_none() && s.stat_kv(BOOT_NEXT)?.is_none() && s.stat_kv(PICKER_STATE)?.is_none())
    }).unwrap_or(false);
    // `chainload_slot` returns only when it refused the handoff.
    let mut slot = SlotHandoff::Here;
    if cold_slot {
        if let Some(rx) = apple_jit::check_ab_boot_slot(&mut console) {
            chainload_slot(rx, &mut bringup, &mut display, &mut smc, pcon.as_ref(), &mut console);
            slot = SlotHandoff::Refused;
        }
    }
    // Release cold cores at firmware clocks before the governor boosts the boot cluster.
    if let Some(s) = &mut smp { s.start(aic.as_ref(), &mut console); }
    let expected = info.p_cores + info.e_cores + info.m_cores + info.other_cores;
    let active_cores = smp.as_ref().map_or(1, apple_smp::Smp::online);
    let smp_ready = !policy.smp || smp.as_ref().is_some_and(|s| s.ready(expected));
    if !smp_ready {
        if let Some(s) = &smp { s.report_failure(&mut console); }
        let _ = writeln!(console, "[smp] CPU startup incomplete, expected {expected}. Desktop boot suspended.");
    }
    let _ = super::apple_cpu_dvfs::init(&dtb, chip, apple_aic::current_mpidr(), &mut console);
    // Nothing below may allocate unless the heap is up: status text starts empty.
    if heap.is_ok() {
        let _ = apple_wdt::arm_recovery(apple_m0_contract::WDT_RECOVERY_SECS);
        smc_state = String::from("offline");
        let mut smc_free = true;
        if policy.smc && support.hdmi_power.allows_writes() {
            (pcon, smc_free) = power_hdmi_converter(&dtb, &mut console);
        }
        if policy.smc && !smc_free {
            smc_state = String::from("offline: HDMI converter session did not quiesce");
        } else if policy.smc {
            match apple_hw::SmcTelemetry::probe(&dtb, chip, &mut console) {
                Ok(t) => {
                    for &(k, v) in &t.temps {
                        let _ = writeln!(console, "[smc] {}", temperature(k, v));
                    }
                    if let Some(rpm) = t.fan_rpm { let _ = writeln!(console, "[smc] fan 0: {rpm} rpm"); }
                    smc = Some(t);
                }
                Err(e) => {
                    let _ = writeln!(console, "[smc] offline: {e}");
                    smc_state = format!("offline: {e}");
                }
            }
        } else { smc_state = String::from("disabled (safe mode)"); }
        kexec_allowed = developer_boot && apple_mmu::is_ready() && !policy.smp && !apple_hw::smc_has_unquiesced_buffers();
    }
    if heap.is_ok() {
        let ota_ctx = apple_net_ota::NetOtaContext::new(chip, &info, kexec_allowed, dtb.chosen_bootargs());
        bringup.probe_peripherals(
            &dtb,
            chip,
            policy,
            ota_ctx,
            smp,
            dtb.reserved_regions().as_slice(),
            &mut console,
        );
    }
    // The DCPs start only after the boot decision: once the HDMI link trains, the DCP no longer
    // acknowledges the RTKit quiesce a chainload needs (hw spec §10.4), so the kexec is refused.
    let start_display = |console: &mut Console| {
        apple_display::DisplayBringup::probe_and_discover(&dtb, chip, info.simplefb.map(|f| f.phys_base), pcon.as_ref().and_then(|(_, r, _)| r.as_ref()), console)
    };
    if heap.is_ok() {
        let _ = apple_wdt::arm_recovery(apple_m0_contract::WDT_RECOVERY_SECS);
        // Arm the HID endpoints before sampling the wired Option keys.
        bringup.tick(false, &mut apple_hw::LogWriter);
    }
    let media = if heap.is_ok() && !media_test {
        media_boot(&mut bringup, &mut display, &start_display, &mut console, bytes, handoff, legacy)
    } else { Ok(MediaBoot::Rescue) };
    // An unauthenticated console upload must not circumvent the owner signature
    // or a physical confirmation. Retain the existing legacy development path.
    let allow_uploads = developer_boot && matches!(media, Ok(MediaBoot::Legacy));
    bringup.allow_store_upload = allow_uploads;
    // A recovery the boot chose keeps the console up; see `console_held`.
    let mut hold = false;
    // An unresolved trial restarts, screen or not, unless a host turns up to repair it.
    let mut trial_restart_at: Option<u64> = None;
    // A mounted store to start the resident from, and whether a trial there is unresolved.
    let mounted = match media {
        Ok(MediaBoot::Chain(rx)) => {
            chainload_slot(rx, &mut bringup, &mut display, &mut smc, pcon.as_ref(), &mut console);
            None
        }
        Ok(MediaBoot::Mounted(msg)) => {
            let _ = writeln!(console, "[boot] mounted MAKEPADOS: {msg}");
            Some(false)
        }
        Ok(MediaBoot::Legacy) => {
            // Account for an A/B attempt exactly once, including a refused handoff.
            if allow_uploads && legacy && !cold_slot && !usb_hotload {
                if let Some(rx) = apple_jit::check_ab_boot_slot(&mut console) {
                    chainload_slot(rx, &mut bringup, &mut display, &mut smc, pcon.as_ref(), &mut console);
                    slot = SlotHandoff::Refused;
                }
            }
            legacy.then(|| !apple_jit::trial_ready())
        }
        Ok(MediaBoot::Rescue) => {
            let _ = writeln!(console, "[boot] rescue console, automatic boot disabled");
            hold = true;
            None
        }
        Err(e) => {
            let _ = writeln!(console, "[boot] MAKEPADOS refused: {e:?}, automatic boot disabled");
            None
        }
    };
    // The key of the store serves recovery too, before one Stage-1 passed.
    if let Some(text) = update::stored_ota_key(update::UpdateCaller::Background, false) {
        bringup.set_net_ota_key(update::derived_ota_key(&text));
    }
    let nvme_boot_ready = match mounted.map(|trial| resident_boot(slot, trial, &mut console)) {
        None => false,
        Some(BootAction::Launch) => match apple_jit::resident_verdict(&mut console) {
            apple_jit::house_policy::BootVerdict::Launch { count } => {
                if count > 1 { let _ = writeln!(console, "[boot] resident start {count} in a row without a stable run"); }
                true
            }
            apple_jit::house_policy::BootVerdict::Hold => {
                let _ = writeln!(console, "[boot] holding recovery (USB-C, Ethernet): asked for, or the resident kept resetting. The next boot starts it again");
                hold = true;
                false
            }
        },
        Some(BootAction::Restart) => {
            let _ = writeln!(console, "[boot-ab] slot handoff refused; retrying it once from a hardware restart");
            reboot_handoff(chip, &mut bringup, &mut usb, &mut smc, aic.as_ref(), &mut console);
        }
        Some(BootAction::Recover(recovery)) => {
            // A hotloaded kernel leaves the trial's count to the boot after it.
            let progress = usb_hotload || apple_jit::trial_recorded();
            // An operator's hold comes before a trial's restart.
            hold = recovery.holds(progress) || apple_jit::resident_verdict(&mut console) == apple_jit::house_policy::BootVerdict::Hold;
            let _ = match recovery {
                Recovery::Trial if !progress => writeln!(console, "[boot-ab] this boot could not record its try of the pending trial, so a restart would not end it: holding recovery (USB-C, Ethernet)"),
                Recovery::Trial if hold => writeln!(console, "[boot-ab] this boot cannot confirm the pending trial: holding recovery as asked"),
                Recovery::Trial => {
                    trial_restart_at = Some(TRIAL_RESTART_NS);
                    writeln!(console, "[boot-ab] this boot cannot confirm the pending trial: restarting in {} s to spend a try, unless a host connects over USB-C or sends a signed request over Ethernet", TRIAL_RESTART_NS / 1_000_000_000)
                }
                Recovery::NoResident => writeln!(console, "[apple-jit] no stored resident: staying in recovery (USB-C, Ethernet)"),
                Recovery::Pal(pal) => writeln!(
                    console,
                    "[apple-jit] the stored resident needs PAL v{pal}, this kernel provides v{}: not starting it, staying in recovery (USB-C, Ethernet)",
                    makepad_os_core::abi::KERNEL_PAL_VERSION
                ),
            };
            false
        }
    };
    if heap.is_ok() && !display.probed() {
        let _ = apple_wdt::arm_recovery(apple_m0_contract::WDT_RECOVERY_SECS);
        display = start_display(&mut console);
    }
    if heap.is_ok() {
        // Starting the polled gadget announces it to the host. Finish blocking
        // peripheral and display discovery before EP0 needs service.
        usb_state = String::from("starting");
        match UsbConsole::probe(&dtb, chip, &info, allow_uploads && kexec_allowed) {
            Ok(d) => {
                let _ = writeln!(console, "[usb] MAKEPAD1 listening on USB-C");
                let _ = writeln!(console, "[smp] summary: {}", bringup.rows()[3]);
                super::apple_cpu_dvfs::log_live_status(&mut console);
                usb = Some(d);
            }
            Err(e) => {
                let _ = writeln!(console, "[usb] offline: {e}");
                usb_state = format!("offline: {e}");
            }
        }
    }
    let mut kexec_safe = kexec_ready_now(&bringup, &display);
    if !kexec_safe {
        let _ = writeln!(
            apple_hw::LogWriter,
            "[kexec] initially disabled: smp={} owners={:#x} disp_rel={:#x}",
            bringup.smp_kexec_safe(),
            apple_hw::dma_owners_outstanding(),
            display.dma_released_at_kexec()
        );
    }
    // Network OTA rejects uploads whenever DMA_OWNER_DCP is outstanding before teardown.
    let net_kexec_safe = allow_uploads && bringup.smp_kexec_safe()
        && (apple_hw::dma_owners_outstanding()
            & !(apple_hw::DMA_OWNER_PCIE | bringup.ans_dma_released_at_kexec())
            == 0);
    let smp_handoff = bringup.smp_kexec_handoff();
    if let Some(dev) = usb.as_mut() {
        dev.configure_smp_kexec(allow_uploads && kexec_safe, smp_handoff.clone());
    }
    bringup.configure_net_kexec(net_kexec_safe, if net_kexec_safe { smp_handoff.clone() } else { None });
    let mut nvme_auto_boot_at = nvme_boot_ready.then(|| {
        let wait_ns = if allow_uploads && usb.is_some() { 2_000_000_000 } else { 0 };
        if smp_ready {
            let _ = writeln!(console, "[apple-jit] persistent resident ready (auto-boot in {}s unless USB override)", wait_ns / 1_000_000_000);
        }
        timer::monotonic_ns().saturating_add(wait_ns)
    });
    let headless = console.screen.is_none();
    if usb.is_none() && !bringup.has_net_control() && headless {
        let _ = writeln!(console, "[boot] headless with no USB/auth-net console; rebooting to Stage-1");
        bringup.park_cpus(false, aic.as_ref());
        bringup.quiesce_io();
        let _ = bringup.shutdown_store(&mut console);
        apple_wdt::reboot_now(1);
    }
    // WD1 sends a headless rescue loop back to Stage-1 unless this boot means to stay: a screen,
    // a recovery it chose, or a host command. Enumeration or an open serial port is no command.
    let mut console_held = !headless || hold;
    // The time a host has starts now that it can reach this kernel.
    trial_restart_at = trial_restart_at.map(|wait| timer::monotonic_ns().saturating_add(wait));
    let mut next_kick = 0;
    if let Some(d) = dash.as_mut() {
        let soc = info.soc.map_or(String::from("unknown SoC"), |s| format!("{} {:?} {:?}", s.compatible, s.gen, s.tier));
        d.set(0, &format!("MakepadOS Apple Silicon  {soc}"));
        let aic_text = info.aic.map_or(String::from("AIC absent"), |a| format!("AIC {:?} {} die(s)", a.gen, a.die_count));
        let dvfs_text = match super::apple_cpu_dvfs::snapshots() {
            Some([e, p]) => {
                let e_mhz = super::apple_cpu_dvfs::pstate_mhz(e.cluster, e.cur_ps);
                let p_mhz = super::apple_cpu_dvfs::pstate_mhz(p.cluster, p.cur_ps);
                match (e_mhz, p_mhz) {
                    (Some(em), Some(pm)) => format!("  DVFS E:{em} P:{pm} MHz"),
                    _ => format!("  DVFS E:P{} P:P{}", e.cur_ps, p.cur_ps),
                }
            }
            None => String::new(),
        };
        d.set(1, &format!("CPU {}P {}E {}M{dvfs_text}  RAM {} MiB  16K pages  {aic_text}", info.p_cores, info.e_cores, info.m_cores, ram >> 20));
    }

    // Poll USB and Ethernet from CNTVCT_EL0. Without either device the
    // host timer FIQ wakes WFE (CNTHP under VHE, CNTP at EL1).
    let busy_poll = aic.is_none() || usb.is_some() || bringup.has_net();
    timer::arm_tick_ms(if busy_poll { 1 } else { 10 });
    // Start the standalone grace period when the USB console can actually receive uploads.
    let mut gpu = if heap.is_ok() { apple_gpu::GpuBringup::new(chip, dtb.reserved_regions().as_slice()) } else { apple_gpu::GpuBringup::new(0, &[]) };
    let (mut ticks, mut shown, mut last_ms) = (0u64, u64::MAX, u64::MAX);
    let mut announced_timer = false;
    let mut scanout_shown = false;
    let mut usb_ota_hold_until: Option<u64> = None;
    let mut host_attach_held = false;
    let mut net_repair = false;
    loop {
        apple_smp::stop_if_requested(0);
        let mut tick_now = false;
        if aic.is_none() || usb.is_some() || bringup.has_net() {
            let ms = timer::monotonic_ns() / 1_000_000;
            if !announced_timer {
                let _ = writeln!(console, "Boot CPU timer online");
                announced_timer = true;
            }
            if ms != last_ms {
                last_ms = ms;
                ticks += 1;
                tick_now = true;
            }
        } else {
            match unsafe { apple_aic::mkp_apple_wait_event(aic.is_some()) } {
                1 => {
                    if let Some(irq) = aic.as_ref().and_then(IrqController::ack) {
                        // ACK auto-masks the line. Leave it masked until its driver claims it.
                        let _ = writeln!(console, "Unclaimed interrupt {irq:#x}");
                    }
                    continue;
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
                    if sources.physical_timer {
                        timer::on_tick();
                        ticks += 1;
                    }
                    tick_now = true;
                }
                _ => continue,
            }
        }
        if let Some(uart) = &console.uart {
            while let Some(b) = uart.try_read() {
                uart.write_byte(b);
            }
        }
        let mut pending_kexec = None;
        let mut pending_ram_store = None;
        let mut pending_reboot = false;
        if let Some(dev) = usb.as_mut() {
            dev.set_ram_boot_available(allow_uploads && smp_ready && gpu.is_cold());
            if let Err(e) = dev.poll() {
                let fault = dev.fault.map(|f| format!(" ({f:?})")).unwrap_or_default();
                usb_state = format!("offline: {e}{fault}");
                let _ = writeln!(console, "[usb] {usb_state}");
                let reboot = !bringup.has_net_control() && headless;
                if reboot { bringup.park_cpus(false, aic.as_ref()); }
                if let Err(e) = usb.take().unwrap().quiesce() {
                    let _ = writeln!(console, "[usb] {e}");
                }
                if reboot {
                    let _ = writeln!(console, "[boot] headless USB console lost; rebooting to Stage-1");
                    bringup.quiesce_io();
                    let _ = bringup.shutdown_store(&mut console);
                    apple_wdt::reboot_now(1);
                }
            } else if let Some(blob) = dev.refresh_system.take() {
                if allow_uploads && smp_ready && gpu.is_cold() {
                    nvme_auto_boot_at = None;
                    if apple_jit::refresh_system(blob, dev, &mut console) {
                        reboot_handoff(chip, &mut bringup, &mut usb, &mut smc, aic.as_ref(), &mut console);
                    }
                } else {
                    dev.finish_flash(makepad_os_core::ota::OtaStatus::UnsupportedKind, 0);
                }
            } else if let Some(blob) = dev.store_put.take() {
                let (status, detail) = apple_jit::store_put(blob, &mut console);
                dev.finish_put(status, detail);
            } else if let Some(blob) = dev.flash_store.take() {
                if allow_uploads { nvme_auto_boot_at = None; }
                if apple_jit::flash_boot_store(blob, &mut bringup, &mut usb, &mut console) {
                    reboot_handoff(chip, &mut bringup, &mut usb, &mut smc, aic.as_ref(), &mut console);
                }
            } else if let Some(blob) = dev.ram_store.take() {
                pending_ram_store = Some(blob);
            } else if let Some(plan) = dev.kexec.take() {
                pending_kexec = Some(plan);
            } else if dev.reboot {
                dev.reboot = false;
                pending_reboot = true;
            }
        }
        // A host that enumerates the console (15 s) or sends `Ping` (30 s each) may
        // follow with a cold-GPU upload (`refresh-system`, `ram-store`). Hold NVMe
        // auto-boot, standalone GPU bring-up and DCP mode-setting until it has had time.
        let host_contact = usb.as_mut().is_some_and(UsbConsole::take_host_ota_contact);
        if allow_uploads && gpu.is_cold() {
            let host_attached = !host_attach_held && usb.as_ref().is_some_and(UsbConsole::configured);
            if host_contact || host_attached {
                host_attach_held |= host_attached;
                let grace_ns = if host_contact { 30_000_000_000 } else { 15_000_000_000 };
                let until = timer::monotonic_ns().saturating_add(grace_ns);
                usb_ota_hold_until = Some(usb_ota_hold_until.map_or(until, |cur| cur.max(until)));
                if let Some(cur) = nvme_auto_boot_at {
                    nvme_auto_boot_at = Some(cur.max(until));
                }
            }
        }
        if let Some(blob) = pending_ram_store {
            if allow_uploads && smp_ready && gpu.is_cold() {
                let _ = writeln!(console, "[apple-jit] received RAM store over USB-C; entering resident JIT mode");
                apple_jit::launch_from_blob(
                    blob,
                    chip,
                    ram as u64,
                    dtb.reserved_regions().as_slice(),
                    display,
                    bringup,
                    usb,
                    smc,
                );
            } else {
                let _ = writeln!(console, "[apple-jit] RAM boot requires ready CPUs and a cold GPU");
            }
        }
        if pending_kexec.is_none() && !pending_reboot {
            if bringup.has_net() {
                bringup.poll_net(&mut console);
            }
            if let Some(plan) = bringup.take_net_kexec() {
                pending_kexec = Some(plan);
            } else if bringup.take_net_reboot() {
                pending_reboot = true;
            }
        }
        let hw_telem = apple_wm::LiveHwTelemetry {
            cpu_cores: active_cores as u32,
            ram_free_mib: (mm_heap::free_frame_count() * mm_heap::PAGE as u64 >> 20) as u32,
            ram_total_mib: (mm_heap::total_frame_count() * mm_heap::PAGE as u64 >> 20) as u32,
            temp_milli_c: smc.as_ref().and_then(|t| t.temps.first().map(|&(_, v)| v)),
            fan_rpm: smc.as_ref().and_then(|t| t.fan_rpm),
            usb_hid_ports: bringup.usb_hid_ready_count(),
        };
        let usb_receiving = usb.as_ref().is_some_and(UsbConsole::receiving_blob);
        let net_contact = bringup.take_net_host_contact();
        console_held |= host_contact || usb_receiving || net_contact;
        // A started GPU owns DMA, and that ends the kernel upload the trial's repair may need.
        net_repair |= net_contact && trial_restart_at.is_some();
        trial_restart_at = trial_restart(trial_restart_at, host_contact || usb_receiving, net_contact);
        if trial_restart_at.is_some_and(|at| timer::monotonic_ns() >= at) { pending_reboot = true; }
        let usb_ota_held = usb_ota_hold_until.is_some_and(|t| timer::monotonic_ns() < t);
        // Decide auto-boot before `display.poll()`: a multi-second DCP mode-set must not
        // let the deadline pass without a fresh USB poll.
        if nvme_auto_boot_at.is_some_and(|t| timer::monotonic_ns() >= t)
            && pending_kexec.is_none()
            && !pending_reboot
            && !usb_receiving
            && !usb_ota_held
            && gpu.is_cold()
        {
            if !smp_ready {
                nvme_auto_boot_at = None;
                if apple_smp::record_startup(false, &mut console) {
                    let _ = writeln!(console, "[smp] retrying CPU startup with a hardware restart");
                    reboot_handoff(chip, &mut bringup, &mut usb, &mut smc, aic.as_ref(), &mut console);
                }
                let _ = writeln!(console, "[smp] staying in recovery. USB console and reboot remain available.");
                console_held = true;
                continue;
            }
            let _ = writeln!(console, "[apple-jit] auto-booting persistent MakepadOS-Store");
            apple_jit::launch_from_mounted_store(
                chip,
                ram as u64,
                dtb.reserved_regions().as_slice(),
                display,
                bringup,
                usb,
                smc,
            );
        }
        if !usb_receiving && !usb_ota_held {
            display.poll();
        }
        if !scanout_shown {
            if let Some(h) = display.hdmi_scanout() {
                let _ = writeln!(console, "[disp] HDMI scanout {}x{} stride={} {:?} pa={:#x} disp_iova={:#x} dcp_iova={:#x}",
                    h.width, h.height, h.stride, h.format, h.phys_addr, h.disp_iova, h.dcp_iova);
                scanout_shown = true;
            }
        }
        #[cfg(feature = "video-selftest")]
        let run_gpu = !video_test.as_mut().is_some_and(|vt| {
            let open = usb.as_ref().is_some_and(UsbConsole::terminal_open);
            vt.poll(open, &mut || {
                if let Some(dev) = usb.as_mut() {
                    let _ = dev.poll();
                }
            })
        });
        #[cfg(all(feature = "avd-selftest", not(feature = "video-selftest")))]
        let run_gpu = !avd_test
            .as_mut()
            .is_some_and(|at| at.poll(usb.as_ref().is_some_and(UsbConsole::terminal_open)));
        #[cfg(not(any(feature = "video-selftest", feature = "avd-selftest")))]
        let run_gpu = true;
        let pause_gpu = usb_receiving || usb_ota_held || nvme_auto_boot_at.is_some() || trial_restart_at.is_some() || net_repair;
        if smp_ready && run_gpu && gpu.poll(&mut display, &mut bringup, hw_telem, pause_gpu) {
            pending_reboot = true;
        }
        if kexec_safe && !kexec_ready_now(&bringup, &display) {
            let _ = writeln!(
                apple_hw::LogWriter,
                "[kexec] readiness revoked: smp={} owners={:#x} disp_rel={:#x} disp={}",
                bringup.smp_kexec_safe(),
                apple_hw::dma_owners_outstanding(),
                display.dma_released_at_kexec(),
                display.status()
            );
            kexec_safe = false;
            if let Some(dev) = usb.as_mut() {
                dev.configure_smp_kexec(false, None);
            }
            bringup.configure_net_kexec(false, None);
        }
        if (!allow_uploads || !kexec_safe) && pending_kexec.take().is_some() {
            let _ = writeln!(console, "[kexec] refused: readiness revoked");
        }
        if let Some(plan) = pending_kexec {
            kexec_handoff(plan, &mut display, &mut bringup, &mut usb, &mut smc, pcon.as_ref(), aic.as_ref(), &mut console);
        }
        if pending_reboot {
            reboot_handoff(chip, &mut bringup, &mut usb, &mut smc, aic.as_ref(), &mut console);
        }
        let secs = timer::monotonic_ns() / 1_000_000_000;
        if tick_now || secs != shown {
            bringup.tick(secs != shown, &mut console);
        }
        if secs == shown {
            continue;
        }
        shown = secs;
        if (console_held || scanout_shown || nvme_auto_boot_at.is_some()) && secs >= next_kick {
            next_kick = secs.saturating_add(5);
            let _ = apple_wdt::arm_recovery(apple_m0_contract::WDT_RECOVERY_SECS);
        }
        if secs % 2 == 0 {
            if let Some(t) = smc.as_mut() {
                if let Err(e) = t.refresh() {
                    let _ = writeln!(console, "[smc] {e}");
                    smc_state = format!("lost: {e}");
                    if let Err(qe) = t.quiesce() {
                        let _ = writeln!(console, "[smc] quiesce after error failed: {qe}");
                    }
                    smc = None;
                }
            }
        }
        if usb.as_ref().is_some_and(UsbConsole::terminal_open) {
            if let Some([(ec, et), (pc, pt)]) = super::apple_cpu_dvfs::read_live_status() {
                let em = super::apple_cpu_dvfs::pstate_mhz(super::apple_cpu_dvfs::Cluster::Ecpu0, ec).unwrap_or(0);
                let pm = super::apple_cpu_dvfs::pstate_mhz(super::apple_cpu_dvfs::Cluster::Pcpu0, pc).unwrap_or(0);
                let _ = writeln!(
                    apple_hw::LogWriter,
                    "MAKEPAD1 T{chip:04X} EL={el} MMU={mmu} VHE={vhe} t={secs} s ticks={ticks} DVFS E:P{ec}/{et}({em}MHz) P:P{pc}/{pt}({pm}MHz) MMIO faults {}",
                    apple_hw::seam_faults()
                );
            } else {
                let _ = writeln!(
                    apple_hw::LogWriter, "MAKEPAD1 T{chip:04X} EL={el} MMU={mmu} VHE={vhe} t={secs} s ticks={ticks} MMIO faults {}",
                    apple_hw::seam_faults()
                );
            }
        }
        let Some(d) = dash.as_mut() else { continue };
        if !smp_ready { d.set(0, "MakepadOS recovery - CPU startup incomplete. Check USB-C diagnostics."); }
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
}

fn kexec_handoff(
    plan: super::apple_kexec::Prepared,
    display: &mut apple_display::DisplayBringup,
    bringup: &mut apple_bringup::Bringup,
    usb: &mut Option<UsbConsole>,
    smc: &mut Option<apple_hw::SmcTelemetry>,
    pcon: Option<&(PconSite, Option<PconReport>, Option<BtRegOn>)>,
    aic: Option<&apple_aic::AppleAic>,
    console: &mut Console,
) -> ! {
    // The parked CPUs can only rejoin through the next kernel's release table.
    // A failure after that point must reset instead of resuming the old boot loop.
    let armed = apple_wdt::arm_recovery(apple_m0_contract::WDT_RECOVERY_SECS);
    bringup.park_cpus(true, aic);
    if let Err(e) = display.quiesce_for_kexec(console) {
        let _ = writeln!(console, "[kexec] resetting after display quiesce failed: {e}");
        apple_wdt::reboot_now(1);
    }
    if apple_hw::dma_owners_outstanding() & (apple_hw::DMA_OWNER_DCP | apple_hw::DMA_OWNER_SERROR) != 0 {
        let _ = writeln!(console, "[kexec] resetting with outstanding display DMA or pending SError");
        apple_wdt::reboot_now(1);
    }
    let _ = writeln!(console, "[kexec] starting Stage-2 handoff (recovery_wdt={armed}) ...");
    timer::delay_us(5_000);
    bringup.quiesce_io();
    if let Some(dev) = usb.take() {
        if let Err(e) = dev.quiesce() {
            let _ = writeln!(console, "[kexec] USB quiesce failed: {e}");
            let _ = bringup.shutdown_store(console);
            apple_wdt::reboot_now(1);
        }
    }
    let mut smc_quiet = true;
    if let Some(mut t) = smc.take() {
        if let Err(e) = t.quiesce() {
            let _ = writeln!(console, "[kexec] SMC quiesce failed: {e}");
            smc_quiet = false;
        }
    }
    // The display is torn down and the telemetry session quiet: the converter's lines go back
    // to their boot state through a session of their own (§10.1).
    if let Some((site, report, bt_reg)) = pcon.filter(|_| smc_quiet) {
        restore_hdmi_converter(site, report.as_ref(), *bt_reg, console);
    }
    if let Err(e) = bringup.shutdown_store(console) {
        let _ = writeln!(console, "[kexec] aborting: {e}");
        drop(plan);
        apple_wdt::reboot_now(1);
    }
    let owners = apple_hw::dma_owners_outstanding();
    if owners != 0 {
        let _ = writeln!(console, "[kexec] aborting: outstanding DMA owner flags {owners:#x}");
        drop(plan);
        apple_wdt::reboot_now(1);
    }
    if let Err(e) = display.final_handoff_check(console) {
        let _ = writeln!(console, "[kexec] aborting: {e}");
        drop(plan);
        apple_wdt::reboot_now(1);
    }
    super::apple_cpu_dvfs::teardown_for_kexec(console);
    super::apple_kexec::exec_arm64_image(plan);
}

fn reboot_handoff(
    chip: u16,
    bringup: &mut apple_bringup::Bringup,
    usb: &mut Option<UsbConsole>,
    smc: &mut Option<apple_hw::SmcTelemetry>,
    aic: Option<&apple_aic::AppleAic>,
    console: &mut Console,
) -> ! {
    // Arm a bounded 5 s hardware AP watchdog BEFORE quiescing USB/NVMe/SMC so a hung bus or
    // pending SError during teardown still hardware-reboots cleanly back to Stage-1.
    let _ = apple_wdt::arm_recovery(5);
    bringup.park_cpus(false, aic);
    timer::delay_us(5_000);
    bringup.quiesce_io();
    if let Some(dev) = usb.take() {
        if let Err(e) = dev.quiesce() {
            let _ = writeln!(console, "[usb] {e}");
        }
    }
    let _ = bringup.shutdown_store(console);
    super::apple_cpu_dvfs::teardown_for_kexec(console);
    restart(console, chip, smc.as_mut());
}
