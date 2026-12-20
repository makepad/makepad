//! `BOOTX64.EFI`: the MakepadOS loader for UEFI machines.
//!
//! It selects a signed MAKEPADOS image or a legacy internal ESP slot, loads the kernel with the
//! same ELF loader the kernel's own hot swap uses, builds the page tables the kernel starts on,
//! leaves boot services and jumps. Everything it hands over is described by `BootInfo`.
//!
//! Beside the kernel the boot volume may hold `\makepad-jit` (the resident JIT image, handed
//! over as `BootInfo::initrd_*`), `\store.img` (a makepad-store image the kernel mounts as
//! its RAM disk when there is no VirtIO disk, handed over as a `BootData` span of
//! `boot_reserved`) and `\makepados.net` (one line, `ip=a.b.c.d/prefix gw=a.b.c.d`: the
//! machine's network identity, which exists nowhere but on the operator's own boot volume).
//! One ESP image boots the same under QEMU+OVMF and on a real UEFI machine.
//!
//! Leaving boot services is the one step with no way back: the buffer for the final memory
//! map is sized once with room to spare, nothing allocates or prints after it, the exit is
//! tried a bounded number of times, and a failure ends in one line on the serial port and a
//! halt, never in a return to firmware that may already be half shut down.
//!
//! Stack frames stay small (the UEFI target probes the stack for frames of a page or more):
//! every large buffer comes from `AllocatePages`.

#![no_std]
#![no_main]

extern crate alloc;

mod handoff;
mod media;
mod paging;
mod picker;
mod uefi;

use core::cell::Cell;
use core::ffi::c_void;
use core::ptr::null_mut;
use makepad_os_core::abi::{
    unix_secs_from_utc, BootArch, BootInfo, BootSlotConfig, FramebufferInfo, NetBootCfg, PhysMemKind, PhysMemRegion, PhysSpan, PixelFormat, BOOT_FLAG_AB_CONFIG,
    BOOT_FLAG_NO_LOW_PAGES, BOOT_FLAG_ROLLED_BACK, BOOT_FLAG_TRIAL_BOOT, BOOT_INFO_MAGIC, BOOT_INFO_VERSION, BSP_STACK_SIZE, MAX_BOOT_RESERVED, MAX_MEM_REGIONS,
    PHYS_AP_TRAMPOLINE, PHYS_LOW_RESERVED_END, PSTORE_LEN, SLOT_A, SLOT_B, SLOT_FLAG_LAST_ROLLED_BACK, VA_BSP_STACK_TOP, VA_HHDM_BASE, VA_KERNEL_BASE,
};
use makepad_os_core::elf::{load_elf64, ParsedElf64, EM_X86_64};
use makepad_os_core::lz4_boot;
use makepad_os_core::ota::Sha256;
use makepad_os_core::uefi_map::{self, EfiDesc};
use uefi::{BootServices, File, Guid, Handle, MemoryDescriptor, Status, SystemTable};

const PAGE: u64 = paging::PAGE;
const HUGE: u64 = 2 << 20;
/// `GetMemoryMap` / `ExitBootServices` rounds before the loader gives up: the firmware may
/// change the map between the two calls (the specification allows it once; some do it more).
const EXIT_ROUNDS: usize = 8;
/// Memory descriptors the final map may grow by after its buffer was sized.
const EXIT_MAP_SPARE: usize = 64;

/// A NUL-terminated UCS-2 string from an ASCII literal; `N` is its length plus one.
const fn ucs2<const N: usize>(s: &str) -> [u16; N] {
    let bytes = s.as_bytes();
    assert!(bytes.len() + 1 == N);
    let mut out = [0u16; N];
    let mut i = 0;
    while i < bytes.len() {
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out
}

static CFG_NAME: [u16; 14] = ucs2("makepados.cfg");
static SLOT_A_LZ4_NAME: [u16; 20] = ucs2("makepados_a.elf.lz4");
static SLOT_B_LZ4_NAME: [u16; 20] = ucs2("makepados_b.elf.lz4");
static PLAIN_LZ4_NAME: [u16; 18] = ucs2("makepados.elf.lz4");
static SLOT_A_NAME: [u16; 16] = ucs2("makepados_a.elf");
static SLOT_B_NAME: [u16; 16] = ucs2("makepados_b.elf");
static PLAIN_NAME: [u16; 14] = ucs2("makepados.elf");
static JIT_LZ4_NAME: [u16; 16] = ucs2("makepad-jit.lz4");
static JIT_NAME: [u16; 12] = ucs2("makepad-jit");
static STORE_LZ4_NAME: [u16; 14] = ucs2("store.img.lz4");
static STORE_NAME: [u16; 10] = ucs2("store.img");
static NET_NAME: [u16; 14] = ucs2("makepados.net");
static TRACE_NAME: [u16; 14] = ucs2("makepados.log");
static DEFAULT_SUBDIR: [u16; 15] = ucs2("\\EFI\\makepados");
/// The most one `File::Read` is asked for: some FAT drivers fail a single very large read.
const READ_CHUNK: usize = 4 << 20;
const DIR_PREFIX_CAP: usize = 96;
const FULL_PATH_CAP: usize = 128;

/// Directory prefixes searched before the ESP root `\`:
/// 1. the directory `BOOTX64.EFI` itself was loaded from (e.g. `\EFI\makepados`),
/// 2. `\EFI\makepados`,
/// 3. `\` (volume root fallback).
struct BootDirs {
    loaded: [u16; DIR_PREFIX_CAP],
    loaded_len: usize,
}

impl BootDirs {
    const EMPTY: Self = Self { loaded: [0; DIR_PREFIX_CAP], loaded_len: 0 };

    fn loaded_slice(&self) -> &[u16] {
        &self.loaded[..self.loaded_len]
    }
}

/// Extracts the parent directory of `LoadedImage::file_path` (normalized with leading `\` and no
/// trailing `\`). Returns `BootDirs::EMPTY` when the image lives at `\` or has no Media FilePath.
unsafe fn extract_loaded_dir(dp: *const uefi::DevicePathHeader) -> BootDirs {
    let mut out = BootDirs::EMPTY;
    if dp.is_null() {
        return out;
    }
    let mut raw = [0u16; DIR_PREFIX_CAP];
    let mut len = 0usize;
    let mut cur = dp as *const u8;
    for _ in 0..32 {
        let hdr = (cur as *const uefi::DevicePathHeader).read_unaligned();
        let node_len = hdr.byte_len();
        if hdr.kind == uefi::DP_TYPE_END || node_len < 4 || node_len > 512 {
            break;
        }
        if hdr.kind == uefi::DP_TYPE_MEDIA && hdr.sub_type == uefi::DP_SUBTYPE_FILEPATH {
            let units = (node_len - 4) / 2;
            let chars = cur.add(4);
            let mut seg_start = true;
            for i in 0..units {
                let lo = *chars.add(i * 2);
                let hi = *chars.add(i * 2 + 1);
                let mut ch = u16::from_le_bytes([lo, hi]);
                if ch == 0 {
                    break;
                }
                if ch == b'/' as u16 {
                    ch = b'\\' as u16;
                }
                if seg_start && len > 0 && raw[len - 1] != b'\\' as u16 && ch != b'\\' as u16 {
                    if len >= DIR_PREFIX_CAP {
                        return BootDirs::EMPTY;
                    }
                    raw[len] = b'\\' as u16;
                    len += 1;
                }
                seg_start = false;
                if ch == b'\\' as u16 && len > 0 && raw[len - 1] == b'\\' as u16 {
                    continue;
                }
                if len >= DIR_PREFIX_CAP {
                    return BootDirs::EMPTY;
                }
                raw[len] = ch;
                len += 1;
            }
        }
        cur = cur.add(node_len);
    }
    while len > 0 && raw[len - 1] == b'\\' as u16 {
        len -= 1;
    }
    // Strip the loader's own filename (e.g. `\EFI\makepados\BOOTX64.EFI` -> `\EFI\makepados`).
    let last_sep = (0..len).rev().find(|&i| raw[i] == b'\\' as u16);
    let dir_len = match last_sep {
        Some(pos) if pos > 0 => pos,
        _ => return BootDirs::EMPTY,
    };
    if raw[0] != b'\\' as u16 {
        if dir_len + 1 > DIR_PREFIX_CAP {
            return BootDirs::EMPTY;
        }
        out.loaded[0] = b'\\' as u16;
        out.loaded[1..1 + dir_len].copy_from_slice(&raw[..dir_len]);
        out.loaded_len = dir_len + 1;
    } else {
        out.loaded[..dir_len].copy_from_slice(&raw[..dir_len]);
        out.loaded_len = dir_len;
    }
    out
}

fn ucs2_eq_ignore_ascii_case(a: &[u16], b: &[u16]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let lower = |c: u16| if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c };
    a.iter().zip(b.iter()).all(|(&x, &y)| lower(x) == lower(y))
}

/// Builds `<prefix>\<name>\0` in `buf`, where `name` is NUL-terminated without a leading `\`.
fn join_path(buf: &mut [u16; FULL_PATH_CAP], prefix: &[u16], name: &[u16]) -> Option<usize> {
    let name_len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let total = prefix.len() + 1 + name_len + 1;
    if total > buf.len() {
        return None;
    }
    buf[..prefix.len()].copy_from_slice(prefix);
    buf[prefix.len()] = b'\\' as u16;
    buf[prefix.len() + 1..prefix.len() + 1 + name_len].copy_from_slice(&name[..name_len]);
    buf[prefix.len() + 1 + name_len] = 0;
    Some(total)
}

/// Opens `name` (relative NUL-terminated UCS-2 filename) from the loaded image's own directory
/// first, then `\EFI\makepados\`, then the volume root `\`.
fn open_boot_file(root: *mut File, dirs: &BootDirs, name: &[u16], mode: u64) -> Option<*mut File> {
    let mut path = [0u16; FULL_PATH_CAP];
    let loaded = dirs.loaded_slice();
    let default_dir = &DEFAULT_SUBDIR[..DEFAULT_SUBDIR.len() - 1];
    if !loaded.is_empty() {
        if let Some(n) = join_path(&mut path, loaded, name) {
            if let Some(f) = open(root, &path[..n], mode) {
                return Some(f);
            }
        }
    }
    if !ucs2_eq_ignore_ascii_case(loaded, default_dir) {
        if let Some(n) = join_path(&mut path, default_dir, name) {
            if let Some(f) = open(root, &path[..n], mode) {
                return Some(f);
            }
        }
    }
    let n = join_path(&mut path, &[], name)?;
    open(root, &path[..n], mode)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    halt()
}

struct Loader {
    image: Handle,
    st: &'static SystemTable,
    bs: &'static BootServices,
    trace: Cell<Option<(*mut File, usize)>>,
}

/// A page-aligned block from `AllocatePages`.
#[derive(Clone, Copy)]
struct Block {
    base: u64,
    pages: usize,
}

impl Block {
    fn len(&self) -> u64 {
        self.pages as u64 * PAGE
    }
}

impl Loader {
    // A prepared log lets the next OS distinguish a firmware return from a
    // kernel reset. Never create or grow a file, or touch a different directory.
    fn start_trace(&self, root: *mut File, dirs: &BootDirs) {
        const MAGIC: &[u8] = b"MKPTRACE1\n";
        let mut path = [0; FULL_PATH_CAP];
        let Some(n) = join_path(&mut path, dirs.loaded_slice(), &TRACE_NAME) else { return };
        let Some(file) = open(root, &path[..n], uefi::FILE_MODE_READ | uefi::FILE_MODE_WRITE) else { return };
        let mut header = [0; MAGIC.len()];
        if file_len(file) == Some(4096) && read_exact(file, header.as_mut_ptr(), header.len()) && header == *MAGIC {
            self.trace.set(Some((file, 4096 - header.len())));
        } else {
            close(file);
        }
    }

    fn finish_trace(&self) {
        if let Some((file, _)) = self.trace.take() {
            close(file);
        }
    }

    fn print(&self, text: &str) {
        if let Some((file, remaining)) = self.trace.take() {
            let len = remaining.min(text.len());
            let mut written = len;
            // SAFETY: this open EFI file belongs solely to the loader before
            // ExitBootServices. Only the bounded UTF-8 bytes are exposed.
            let ok = unsafe {
                len != 0 && !uefi::is_error(((*file).write)(file, &mut written, text.as_ptr()))
                    && written == len && !uefi::is_error(((*file).flush)(file))
            };
            if ok {
                self.trace.set(Some((file, remaining - len)));
            } else {
                close(file);
            }
        }
        if self.st.con_out.is_null() {
            return;
        }
        let mut buf = [0u16; 65];
        let mut n = 0;
        let flush = |buf: &mut [u16; 65], n: &mut usize| {
            buf[*n] = 0;
            unsafe { ((*self.st.con_out).output_string)(self.st.con_out, buf.as_ptr()) };
            *n = 0;
        };
        for b in text.bytes() {
            if b == b'\n' {
                buf[n] = u16::from(b'\r');
                n += 1;
            }
            buf[n] = u16::from(b);
            n += 1;
            if n >= 62 {
                flush(&mut buf, &mut n);
            }
        }
        if n != 0 {
            flush(&mut buf, &mut n);
        }
    }

    /// Exactly the pages at `base`, or `None` when the firmware will not give them.
    fn alloc_at(&self, base: u64, pages: usize) -> Option<Block> {
        let mut addr = base;
        let status = (self.bs.allocate_pages)(uefi::ALLOCATE_ADDRESS, uefi::MEMORY_LOADER_DATA, pages, &mut addr);
        (!uefi::is_error(status) && addr == base).then_some(Block { base, pages })
    }

    fn alloc(&self, pages: usize, below: Option<u64>) -> Result<Block, &'static str> {
        let (kind, mut addr) = match below {
            Some(max) => (uefi::ALLOCATE_MAX_ADDRESS, max),
            None => (uefi::ALLOCATE_ANY_PAGES, 0),
        };
        let status = (self.bs.allocate_pages)(kind, uefi::MEMORY_LOADER_DATA, pages.max(1), &mut addr);
        if uefi::is_error(status) {
            return Err("out of memory");
        }
        Ok(Block { base: addr, pages: pages.max(1) })
    }

    fn free(&self, block: Block) {
        (self.bs.free_pages)(block.base, block.pages);
    }

    fn protocol<T>(&self, handle: Handle, guid: &Guid) -> Option<*mut T> {
        let mut interface: *mut c_void = null_mut();
        let status = (self.bs.handle_protocol)(handle, guid, &mut interface);
        (!uefi::is_error(status) && !interface.is_null()).then_some(interface as *mut T)
    }

    /// The boot volume's root directory and the loader's own directory on that volume.
    fn open_root(&self) -> Result<(*mut File, BootDirs), &'static str> {
        let loaded: *mut uefi::LoadedImage = self.protocol(self.image, &uefi::LOADED_IMAGE_GUID).ok_or("no loaded-image protocol")?;
        let device = unsafe { (*loaded).device_handle };
        let dirs = unsafe { extract_loaded_dir((*loaded).file_path) };
        let fs: *mut uefi::SimpleFileSystem = self.protocol(device, &uefi::SIMPLE_FILE_SYSTEM_GUID).ok_or("the boot device has no file system")?;
        let mut root: *mut File = null_mut();
        let status = unsafe { ((*fs).open_volume)(fs, &mut root) };
        if uefi::is_error(status) || root.is_null() {
            return Err("cannot open the boot volume");
        }
        Ok((root, dirs))
    }

    /// The linear 32-bit framebuffer of the current graphics mode, if it has one.
    ///
    /// # Safety
    /// `gop` must be the firmware's graphics output protocol.
    unsafe fn current_mode(gop: *const uefi::GraphicsOutput) -> Option<FramebufferInfo> {
        let mode = (*gop).mode;
        if mode.is_null() || (*mode).info.is_null() || (*mode).frame_buffer_base == 0 {
            return None;
        }
        let info = &*(*mode).info;
        let format = match info.pixel_format {
            uefi::PIXEL_RGBX => PixelFormat::Rgbx8888,
            uefi::PIXEL_BGRX => PixelFormat::Bgrx8888,
            _ => return None,
        };
        Some(FramebufferInfo {
            present: 1,
            format: format as u32,
            phys_base: (*mode).frame_buffer_base,
            size: (*mode).frame_buffer_size as u64,
            width: info.horizontal_resolution,
            height: info.vertical_resolution,
            stride_pixels: info.pixels_per_scan_line,
            bpp: 32,
        })
    }

    /// The framebuffer the kernel draws on, or `present = 0`. Never an error: a headless
    /// machine boots without one.
    ///
    /// A mode whose pixels are described by bit masks is not one the kernel can draw on. The
    /// firmware usually offers the same size as plain 32-bit pixels too: the first such mode
    /// is switched to. When there is none, or the mode is blit-only, there is no framebuffer.
    fn framebuffer(&self) -> FramebufferInfo {
        let none = FramebufferInfo { present: 0, format: PixelFormat::Unknown as u32, phys_base: 0, size: 0, width: 0, height: 0, stride_pixels: 0, bpp: 0 };
        let mut interface: *mut c_void = null_mut();
        let status = (self.bs.locate_protocol)(&uefi::GOP_GUID, null_mut(), &mut interface);
        if uefi::is_error(status) || interface.is_null() {
            return none;
        }
        let gop = interface as *const uefi::GraphicsOutput;
        unsafe {
            if let Some(fb) = Self::current_mode(gop) {
                return fb;
            }
            let mode = (*gop).mode;
            if mode.is_null() || (*mode).info.is_null() || (*(*mode).info).pixel_format != uefi::PIXEL_BIT_MASK {
                return none;
            }
            let (width, height) = ((*(*mode).info).horizontal_resolution, (*(*mode).info).vertical_resolution);
            for number in 0..(*mode).max_mode {
                let mut size = 0usize;
                let mut info: *const uefi::GraphicsModeInfo = core::ptr::null();
                if uefi::is_error(((*gop).query_mode)(gop, number, &mut size, &mut info)) || info.is_null() {
                    continue;
                }
                let same_size_32bit = size >= core::mem::size_of::<uefi::GraphicsModeInfo>()
                    && matches!((*info).pixel_format, uefi::PIXEL_RGBX | uefi::PIXEL_BGRX)
                    && ((*info).horizontal_resolution, (*info).vertical_resolution) == (width, height);
                (self.bs.free_pool)(info as *mut c_void);
                if same_size_32bit && !uefi::is_error(((*gop).set_mode)(gop, number)) {
                    return Self::current_mode(gop).unwrap_or(none);
                }
            }
            none
        }
    }

    /// The firmware clock as seconds since 1970 UTC, 0 when it has none or it reads nonsense.
    /// A clock without a time zone is taken as UTC.
    fn wall_clock_secs(&self) -> u64 {
        if self.st.runtime_services.is_null() {
            return 0;
        }
        let mut t = uefi::Time::default();
        if uefi::is_error((unsafe { &*self.st.runtime_services }.get_time)(&mut t, null_mut())) {
            return 0;
        }
        let Some(local) = unix_secs_from_utc(t.year, t.month, t.day, t.hour, t.minute, t.second) else { return 0 };
        let zone_secs = if t.time_zone == uefi::TIME_ZONE_UNSPECIFIED || !(-1440..=1440).contains(&t.time_zone) { 0 } else { i64::from(t.time_zone) * 60 };
        local.saturating_add_signed(zone_secs)
    }

    fn config_table(&self, guid: &Guid) -> u64 {
        if self.st.configuration_table.is_null() {
            return 0;
        }
        let tables = unsafe { core::slice::from_raw_parts(self.st.configuration_table, self.st.number_of_table_entries) };
        tables.iter().find(|t| t.vendor_guid == *guid).map_or(0, |t| t.vendor_table as u64)
    }

    /// Reads the firmware's memory map into `scratch`. Returns (bytes, descriptor size, key).
    fn memory_map(&self, scratch: Block) -> Result<(usize, usize, usize), Status> {
        let mut size = scratch.len() as usize;
        let (mut key, mut desc_size, mut version) = (0usize, 0usize, 0u32);
        let status = (self.bs.get_memory_map)(&mut size, scratch.base as *mut u8, &mut key, &mut desc_size, &mut version);
        if uefi::is_error(status) || desc_size < core::mem::size_of::<MemoryDescriptor>() {
            return Err(if uefi::is_error(status) { status } else { uefi::LOAD_ERROR });
        }
        Ok((size, desc_size, key))
    }

    /// A buffer for the memory map: twice what it needs now plus `EXIT_MAP_SPARE` entries.
    /// The allocation itself splits entries, and so may whatever the firmware does between
    /// now and the exit; the buffer is sized once and never again.
    fn alloc_map_scratch(&self) -> Result<Block, &'static str> {
        let (mut size, mut key, mut desc_size, mut version) = (0usize, 0usize, 0usize, 0u32);
        let status = (self.bs.get_memory_map)(&mut size, null_mut(), &mut key, &mut desc_size, &mut version);
        if status != uefi::BUFFER_TOO_SMALL || desc_size == 0 {
            return Err("cannot size the memory map");
        }
        self.alloc((2 * size + EXIT_MAP_SPARE * desc_size).div_ceil(PAGE as usize), None)
    }
}

/// One line on COM1 without the firmware: the only voice left after a failed exit from boot
/// services. Every wait is bounded, and a port that floats (no UART) is left alone.
fn serial_line(text: &str) {
    use core::arch::asm;
    let inb = |port: u16| -> u8 {
        let value: u8;
        unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags)) };
        value
    };
    if inb(0x3FD) == 0xFF {
        return;
    }
    for byte in text.bytes() {
        let mut reads = 0;
        while inb(0x3FD) & 0x20 == 0 {
            reads += 1;
            if reads == 20_000 {
                return;
            }
        }
        unsafe { asm!("out dx, al", in("dx") 0x3F8u16, in("al") byte, options(nomem, nostack, preserves_flags)) };
    }
}

fn halt() -> ! {
    loop {
        unsafe { core::arch::asm!("cli", "hlt", options(nomem, nostack)) }
    }
}

/// Bits of physical address this CPU has (CPUID 0x8000_0008), 36 when it does not say.
fn phys_addr_bits() -> u32 {
    use core::arch::x86_64::__cpuid;
    if __cpuid(0x8000_0000).eax >= 0x8000_0008 {
        __cpuid(0x8000_0008).eax & 0xFF
    } else {
        36
    }
}

/// The machine's network identity from `makepados.net`, when the volume has a valid one. A
/// file that is there and wrong is said so and ignored: the machine still boots, on the test
/// network's address.
fn read_net_cfg(l: &Loader, root: *mut File, dirs: &BootDirs) -> NetBootCfg {
    let Some(file) = open_boot_file(root, dirs, &NET_NAME, uefi::FILE_MODE_READ) else { return NetBootCfg::ABSENT };
    let mut text = [0u8; NetBootCfg::MAX_FILE_LEN];
    let len = file_len(file).filter(|&len| len <= text.len() && read_exact(file, text.as_mut_ptr(), len));
    close(file);
    match len.and_then(|len| NetBootCfg::parse(&text[..len])) {
        Some(cfg) => cfg,
        None => {
            l.print("MakepadOS loader: makepados.net is not `ip=a.b.c.d/prefix [gw=a.b.c.d] [watchdog_secs=N]`; ignored\n");
            NetBootCfg::ABSENT
        }
    }
}

fn open(dir: *mut File, name: &[u16], mode: u64) -> Option<*mut File> {
    let mut file: *mut File = null_mut();
    let status = unsafe { ((*dir).open)(dir, &mut file, name.as_ptr(), mode, 0) };
    (!uefi::is_error(status) && !file.is_null()).then_some(file)
}

fn close(file: *mut File) {
    unsafe { ((*file).close)(file) };
}

fn read_exact(file: *mut File, dst: *mut u8, len: usize) -> bool {
    let mut done = 0;
    while done < len {
        let mut n = (len - done).min(READ_CHUNK);
        let status = unsafe { ((*file).read)(file, &mut n, dst.add(done)) };
        if uefi::is_error(status) || n == 0 {
            return false;
        }
        done += n;
    }
    true
}

/// The length of an open file, from seeking to its end.
fn file_len(file: *mut File) -> Option<usize> {
    let mut len = 0u64;
    let sized = unsafe {
        !uefi::is_error(((*file).set_position)(file, u64::MAX))
            && !uefi::is_error(((*file).get_position)(file, &mut len))
            && !uefi::is_error(((*file).set_position)(file, 0))
    };
    sized.then_some(len as usize)
}

/// Reads a whole optional file into fresh pages: `None` when it is missing or empty. A file
/// that is there but cannot be read whole is an error, never a boot without it.
fn read_optional_file(l: &Loader, root: *mut File, dirs: &BootDirs, name: &[u16]) -> Result<Option<(Block, usize)>, &'static str> {
    let Some(file) = open_boot_file(root, dirs, name, uefi::FILE_MODE_READ) else {
        return Ok(None);
    };
    let read = || -> Result<Option<(Block, usize)>, &'static str> {
        let len = file_len(file).ok_or("cannot read boot file")?;
        if len == 0 {
            return Ok(None);
        }
        let block = l.alloc(len.div_ceil(PAGE as usize), None)?;
        if !read_exact(file, block.base as *mut u8, len) {
            l.free(block);
            return Err("cannot read boot file");
        }
        Ok(Some((block, len)))
    };
    let result = read();
    close(file);
    result
}

#[inline]
fn rdtsc() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    }
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Best-effort TSC ticks per millisecond from CPUID without stalling boot.
fn tsc_ticks_per_ms() -> u64 {
    use core::arch::x86_64::__cpuid;
    let max_basic = __cpuid(0).eax;
    if max_basic >= 0x15 {
        let l15 = __cpuid(0x15);
        if l15.eax != 0 && l15.ebx != 0 && l15.ecx != 0 {
            let hz = u64::from(l15.ecx).saturating_mul(u64::from(l15.ebx)) / u64::from(l15.eax);
            if hz >= 1_000_000 {
                return hz / 1000;
            }
        }
    }
    if max_basic >= 0x16 {
        let base_mhz = __cpuid(0x16).eax & 0xFFFF;
        if base_mhz != 0 {
            return u64::from(base_mhz) * 1000;
        }
    }
    if __cpuid(1).ecx & (1 << 31) != 0 && __cpuid(0x4000_0000).eax >= 0x4000_0010 {
        let tsc_khz = __cpuid(0x4000_0010).eax;
        if tsc_khz != 0 {
            return u64::from(tsc_khz);
        }
    }
    2_500_000
}

fn push_bytes(buf: &mut [u8], pos: &mut usize, s: &[u8]) {
    let avail = buf.len().saturating_sub(*pos);
    let n = avail.min(s.len());
    buf[*pos..*pos + n].copy_from_slice(&s[..n]);
    *pos += n;
}

fn push_u64(buf: &mut [u8], pos: &mut usize, mut v: u64) {
    let mut digits = [0u8; 20];
    let mut n = 0usize;
    if v == 0 {
        digits[0] = b'0';
        n = 1;
    } else {
        while v != 0 {
            digits[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
    }
    while n > 0 {
        n -= 1;
        push_bytes(buf, pos, &digits[n..n + 1]);
    }
}

fn log_lz4_decompress(l: &Loader, label: &str, comp_bytes: usize, raw_bytes: usize, dt_ms: u64) {
    let mut line = [0u8; 128];
    let mut pos = 0usize;
    push_bytes(&mut line, &mut pos, b"[boot] ");
    push_bytes(&mut line, &mut pos, label.as_bytes());
    push_bytes(&mut line, &mut pos, b": ");
    push_u64(&mut line, &mut pos, (comp_bytes >> 10) as u64);
    push_bytes(&mut line, &mut pos, b" KiB -> ");
    push_u64(&mut line, &mut pos, (raw_bytes >> 10) as u64);
    push_bytes(&mut line, &mut pos, b" KiB in ");
    push_u64(&mut line, &mut pos, dt_ms);
    push_bytes(&mut line, &mut pos, b" ms\n");
    if let Ok(text) = core::str::from_utf8(&line[..pos]) {
        l.print(text);
    }
}

/// Transparently decompresses `blk` if it starts with `MKPLZ401`, otherwise checks any pinned
/// `expected_digest16` on the raw bytes.
///
/// Frees the compressed `blk` immediately after decompression (and on every error path) so
/// compressed UEFI pages are never kept across `ExitBootServices`.
fn maybe_decompress_block(
    l: &Loader,
    blk: Block,
    len: usize,
    label: &str,
    max_bytes: u64,
    verify_sha256: bool,
    expected_digest16: Option<[u8; 16]>,
) -> Result<(Block, usize), &'static str> {
    let expected = expected_digest16.filter(|d| *d != [0u8; 16]);
    let src = unsafe { core::slice::from_raw_parts(blk.base as *const u8, len) };
    if !lz4_boot::is_mkplz4(src) {
        if let Some(exp) = expected {
            let digest = Sha256::digest(src);
            if digest[..16] != exp {
                l.free(blk);
                return Err("kernel digest mismatch");
            }
        }
        return Ok((blk, len));
    }

    let t0 = rdtsc();
    let hdr = match lz4_boot::parse_header(src, max_bytes) {
        Ok(hdr) => hdr,
        Err(_) => {
            l.free(blk);
            return Err("invalid LZ4 boot image header");
        }
    };
    let raw_len = match usize::try_from(hdr.uncompressed_len) {
        Ok(n) if n > 0 => n,
        _ => {
            l.free(blk);
            return Err("invalid LZ4 boot image size");
        }
    };
    let out_blk = match l.alloc(raw_len.div_ceil(PAGE as usize), None) {
        Ok(b) => b,
        Err(e) => {
            l.free(blk);
            return Err(e);
        }
    };
    let need_sha = verify_sha256 || expected.is_some();
    let dst = unsafe { core::slice::from_raw_parts_mut(out_blk.base as *mut u8, raw_len) };
    let res = lz4_boot::decompress_image_with_options(src, dst, max_bytes, need_sha);
    l.free(blk);
    let (hdr, written) = match res {
        Ok(ok) if ok.1 == raw_len => ok,
        _ => {
            l.free(out_blk);
            return Err("corrupt LZ4 boot image");
        }
    };
    if let Some(exp) = expected {
        if hdr.payload_sha256[..16] != exp {
            l.free(out_blk);
            return Err("kernel digest mismatch");
        }
    }
    let dt_ms = rdtsc().saturating_sub(t0) / tsc_ticks_per_ms().max(1);
    log_lz4_decompress(l, label, len, written, dt_ms);
    Ok((out_blk, written))
}

/// Probes `lz4_name` first and falls back to `raw_name` when absent, transparently decompressing
/// `MKPLZ401` containers on either filename.
fn read_optional_file_prefer_lz4(
    l: &Loader,
    root: *mut File,
    dirs: &BootDirs,
    lz4_name: &[u16],
    raw_name: &[u16],
    label: &str,
    max_bytes: u64,
    verify_sha256: bool,
) -> Result<Option<(Block, usize)>, &'static str> {
    if let Some((blk, len)) = read_optional_file(l, root, dirs, lz4_name)? {
        return maybe_decompress_block(l, blk, len, label, max_bytes, verify_sha256, None).map(Some);
    }
    if let Some((blk, len)) = read_optional_file(l, root, dirs, raw_name)? {
        return maybe_decompress_block(l, blk, len, label, max_bytes, verify_sha256, None).map(Some);
    }
    Ok(None)
}

#[derive(Clone, Copy)]
struct SlotCandidate {
    lz4_name: &'static [u16],
    raw_name: &'static [u16],
    label: &'static str,
    slot: u8,
    expected_digest16: Option<[u8; 16]>,
}

/// What `makepados.cfg` decided.
struct SlotChoice {
    /// Kernel candidates to try, in order, with the slot and optional digest each counts as.
    order: [SlotCandidate; 3],
    count: usize,
    flags: u32,
    /// The slot a trial boot is for, so a fallback to another file does not count as the trial.
    trial_slot: Option<u8>,
}

const fn slot_name(slot: u8) -> &'static [u16] {
    if slot == SLOT_B {
        &SLOT_B_NAME
    } else {
        &SLOT_A_NAME
    }
}

const fn slot_lz4_name(slot: u8) -> &'static [u16] {
    if slot == SLOT_B {
        &SLOT_B_LZ4_NAME
    } else {
        &SLOT_A_LZ4_NAME
    }
}

const fn slot_lz4_label(slot: u8) -> &'static str {
    if slot == SLOT_B {
        "makepados_b.elf.lz4"
    } else {
        "makepados_a.elf.lz4"
    }
}

fn slot_digest(cfg: &BootSlotConfig, slot: u8) -> Option<[u8; 16]> {
    let d = if slot == SLOT_B { cfg.slot_b_digest } else { cfg.slot_a_digest };
    (d != [0u8; 16]).then_some(d)
}

/// Runs the A/B state machine. A changed record is written and flushed here, before any kernel
/// is loaded, so a kernel that dies at its first instruction has still used up a trial and the
/// slot rolls back by itself. Without a valid record the plain `makepados.elf(.lz4)` boots.
fn choose_slot(root: *mut File, dirs: &BootDirs) -> SlotChoice {
    let plain_cand = SlotCandidate {
        lz4_name: &PLAIN_LZ4_NAME,
        raw_name: &PLAIN_NAME,
        label: "makepados.elf.lz4",
        slot: SLOT_A,
        expected_digest16: None,
    };
    let plain = SlotChoice { order: [plain_cand; 3], count: 1, flags: 0, trial_slot: None };
    let (file, writable) = match open_boot_file(root, dirs, &CFG_NAME, uefi::FILE_MODE_READ | uefi::FILE_MODE_WRITE) {
        Some(f) => (f, true),
        None => match open_boot_file(root, dirs, &CFG_NAME, uefi::FILE_MODE_READ) {
            Some(f) => (f, false),
            None => return plain,
        },
    };
    let mut bytes = [0u8; BootSlotConfig::SIZE];
    let valid = read_exact(file, bytes.as_mut_ptr(), bytes.len());
    let mut cfg = BootSlotConfig::from_bytes(&bytes);
    if !valid || cfg.validate().is_err() {
        close(file);
        return plain;
    }
    let before = cfg;
    let (mut slot, needs_flush) = cfg.select_boot_slot();
    let mut trial = before.pending_tries > 0;
    if needs_flush {
        let out = cfg.to_bytes();
        let mut n = out.len();
        let stored = writable
            && unsafe {
                !uefi::is_error(((*file).set_position)(file, 0))
                    && !uefi::is_error(((*file).write)(file, &mut n, out.as_ptr()))
                    && n == out.len()
                    && !uefi::is_error(((*file).flush)(file))
            };
        if !stored && trial {
            // A trial that cannot be recorded would be retried forever: boot the confirmed
            // slot instead and leave the record as it was.
            cfg = before;
            slot = before.active_slot;
            trial = false;
        }
    }
    close(file);
    let other = if slot == SLOT_A { SLOT_B } else { SLOT_A };
    let mut flags = BOOT_FLAG_AB_CONFIG;
    if cfg.flags & SLOT_FLAG_LAST_ROLLED_BACK != 0 {
        flags |= BOOT_FLAG_ROLLED_BACK;
    }
    SlotChoice {
        order: [
            SlotCandidate {
                lz4_name: slot_lz4_name(slot),
                raw_name: slot_name(slot),
                label: slot_lz4_label(slot),
                slot,
                expected_digest16: slot_digest(&cfg, slot),
            },
            SlotCandidate {
                lz4_name: slot_lz4_name(other),
                raw_name: slot_name(other),
                label: slot_lz4_label(other),
                slot: other,
                expected_digest16: slot_digest(&cfg, other),
            },
            plain_cand,
        ],
        count: 3,
        flags,
        trial_slot: trial.then_some(slot),
    }
}

/// The first kernel file of the choice that exists, passes CRC/SHA-256/digest verification
/// (decompressing `.lz4` transparently), and is a loadable x86_64 ELF.
fn load_kernel_file(l: &Loader, root: *mut File, dirs: &BootDirs, choice: &SlotChoice) -> Option<(Block, usize, u8)> {
    for cand in &choice.order[..choice.count] {
        let file_res = match read_optional_file(l, root, dirs, cand.lz4_name) {
            Ok(Some(pair)) => Some(pair),
            Ok(None) => match read_optional_file(l, root, dirs, cand.raw_name) {
                Ok(pair) => pair,
                Err(_) => None,
            },
            Err(_) => None,
        };
        let Some((block, len)) = file_res else { continue };
        let Ok((elf_blk, elf_len)) =
            maybe_decompress_block(l, block, len, cand.label, lz4_boot::EFI_MAX_KERNEL_BYTES, true, cand.expected_digest16)
        else {
            l.print("[boot] kernel candidate failed integrity check; trying fallback\n");
            continue;
        };
        let bytes = unsafe { core::slice::from_raw_parts(elf_blk.base as *const u8, elf_len) };
        if ParsedElf64::parse(bytes, EM_X86_64).is_ok_and(|p| p.entry_va >= VA_KERNEL_BASE) {
            return Some((elf_blk, elf_len, cand.slot));
        }
        l.free(elf_blk);
    }
    None
}

fn descriptors(scratch: Block, size: usize, desc_size: usize) -> impl Iterator<Item = EfiDesc> {
    (0..size / desc_size).map(move |i| {
        let d = unsafe { ((scratch.base as usize + i * desc_size) as *const MemoryDescriptor).read_unaligned() };
        EfiDesc { memory_type: d.memory_type, physical_start: d.physical_start, number_of_pages: d.number_of_pages }
    })
}

type Payload = (Block, usize);

struct BootFiles<'l> {
    loader: &'l Loader,
    elf: Payload,
    slot: u8,
    flags: u32,
    jit: Option<Payload>,
    // boot_reserved[2..] carries Store, Home, std, git, commercial and app.
    data: [Option<Payload>; MAX_BOOT_RESERVED - 2],
    net: NetBootCfg,
}

impl Drop for BootFiles<'_> {
    fn drop(&mut self) {
        // Only reached on an error before leaving boot services.
        self.loader.free(self.elf.0);
        for &(block, _) in self.jit.iter().chain(self.data.iter().flatten()) {
            self.loader.free(block);
        }
    }
}

fn legacy_files(l: &Loader) -> Result<BootFiles<'_>, &'static str> {
    let (root, dirs) = l.open_root()?;
    l.start_trace(root, &dirs);
    l.print("MakepadOS loader: opened boot volume\n");
    let choice = choose_slot(root, &dirs);
    let files = (|| {
        let (elf, elf_len, slot) =
            load_kernel_file(l, root, &dirs, &choice).ok_or("no loadable kernel (makepados_a.elf, makepados_b.elf, makepados.elf)")?;
        let mut files = BootFiles {
            loader: l, elf: (elf, elf_len), slot,
            flags: choice.flags | if choice.trial_slot == Some(slot) { BOOT_FLAG_TRIAL_BOOT } else { 0 },
            jit: None, data: [None; MAX_BOOT_RESERVED - 2], net: read_net_cfg(l, root, &dirs),
        };
        // As it is on the volume: the kernel unpacks it, which measures it for its seals.
        files.jit = match read_optional_file(l, root, &dirs, &JIT_LZ4_NAME)? {
            None => read_optional_file(l, root, &dirs, &JIT_NAME)?,
            packed => packed,
        };
        files.data[0] = read_optional_file_prefer_lz4(
            l,
            root,
            &dirs,
            &STORE_LZ4_NAME,
            &STORE_NAME,
            "store.img.lz4",
            lz4_boot::EFI_MAX_STORE_BYTES,
            false,
        )?;
        Ok(files)
    })();
    // The optional trace holds its own file handle until the final map.
    close(root);
    files
}

fn boot(l: &Loader) -> Result<(), &'static str> {
    // First of all, before anything else can land there: the two low pages the kernel's AP and
    // kexec trampolines run from. A firmware that keeps them is not an error (see below).
    let low_pages = l.alloc_at(PHYS_AP_TRAMPOLINE, ((PHYS_LOW_RESERVED_END - PHYS_AP_TRAMPOLINE) / PAGE) as usize);
    let fb = l.framebuffer();
    let acpi_rsdp = l.config_table(&uefi::ACPI_20_TABLE_GUID);
    let dtb = l.config_table(&uefi::DTB_TABLE_GUID);

    let mut attempt = picker::Attempt::new(l);
    let files = match picker::select(l, &fb, &mut attempt) {
        Ok(Some(files)) => files,
        result => {
            if let Some(block) = low_pages { l.free(block); }
            return result.map(|_| ()); // Rescue finished or no kernel to start.
        }
    };
    let (elf, elf_len) = files.elf;
    let elf_bytes = unsafe { core::slice::from_raw_parts(elf.base as *const u8, elf_len) };
    let parsed = ParsedElf64::parse(elf_bytes, EM_X86_64).map_err(|_| "kernel ELF")?;

    // How far RAM reaches decides how much the identity map and the direct map cover.
    let early = l.alloc_map_scratch()?;
    let (size, desc_size, _) = l.memory_map(early).map_err(|_| "cannot read the memory map")?;
    let ram_end = descriptors(early, size, desc_size).filter(|d| uefi_map::is_ram(d.memory_type)).map(|d| d.end()).max().unwrap_or(0);
    l.free(early);
    // Never past what the CPU addresses: a map entry up there is firmware noise, and tables
    // for it would be wasted (or, past the direct map's slot, wrong).
    let map_end = uefi_map::direct_map_end(ram_end, phys_addr_bits()).next_multiple_of(HUGE);

    // Everything the kernel is handed, each in one block.
    let image = l.alloc(parsed.total_pages_4k, None)?;
    let stack = l.alloc((BSP_STACK_SIZE / PAGE) as usize, None)?;
    let map_pages = (MAX_MEM_REGIONS * core::mem::size_of::<PhysMemRegion>()).div_ceil(PAGE as usize);
    let pstore_pages = (PSTORE_LEN as usize).div_ceil(PAGE as usize);
    // BootInfo page, the memory map, the crash log: one block that no kernel ever reuses.
    let boot_data = l.alloc(1 + map_pages + pstore_pages, None)?;
    let boot_info_phys = boot_data.base;
    let mem_map_phys = boot_data.base + PAGE;
    let pstore_phys = mem_map_phys + map_pages as u64 * PAGE;
    // Below 4 GiB: the kernel's AP trampoline loads the root with a 32-bit move.
    let pt_frames = paging::frames_needed(map_end, parsed.total_pages_4k, fb.size);
    let pt_block = l.alloc(pt_frames, Some(0xFFFF_F000))?;

    unsafe { core::ptr::write_bytes(stack.base as *mut u8, 0, stack.len() as usize) };
    // The first two parts of the boot data start out zeroed; the crash log is left as found,
    // so a log that survived a warm reset in the same place can still be read.
    unsafe { core::ptr::write_bytes(boot_data.base as *mut u8, 0, (1 + map_pages) * PAGE as usize) };

    let mut pool = unsafe { paging::PtPool::new(pt_block.base, pt_block.pages) };
    let mut pt = paging::build(&mut pool, map_end, stack.base, &fb).map_err(|_| "cannot build the page tables")?;
    let loaded = {
        let mut target = paging::KernelLoader { pt: &mut pt, pool: &mut pool, image_base: image.base, image_pages: image.pages, used_pages: 0 };
        load_elf64(elf_bytes, EM_X86_64, &mut target).map_err(|_| "cannot load the kernel ELF")?
    };

    let mut bi = BootInfo::zeroed();
    bi.magic = BOOT_INFO_MAGIC;
    bi.version = BOOT_INFO_VERSION;
    bi.arch = BootArch::X86_64 as u32;
    bi.page_size = PAGE as u32;
    bi.hhdm_offset = VA_HHDM_BASE;
    bi.pml4_phys = pt.pml4_phys().0;
    bi.mem_map_phys = mem_map_phys;
    bi.acpi_rsdp_phys = acpi_rsdp;
    bi.dtb_phys = dtb;
    bi.fb = fb;
    bi.kernel_elf_phys = elf.base;
    bi.kernel_elf_len = elf_len as u64;
    bi.kernel_phys_base = loaded.phys_base;
    bi.kernel_phys_end = loaded.phys_end;
    bi.kernel_virt_base = VA_KERNEL_BASE;
    // A cold boot is epoch 0 and each kexec adds one. The slot record's own counter
    // (`BootSlotConfig::boot_epoch`) only orders the slots on disk.
    bi.boot_epoch = 0;
    bi.boot_flags = files.flags;
    bi.boot_slot = u32::from(files.slot);
    bi.boot_info_phys = boot_info_phys;
    if let Some((jit_blk, jit_len)) = files.jit {
        bi.initrd_phys = jit_blk.base;
        bi.initrd_len = jit_len as u64;
    }
    let mut reserved = [PhysSpan::EMPTY; MAX_BOOT_RESERVED];
    reserved[0] = PhysSpan::new(pt_block.base, pt_block.len());
    reserved[1] = PhysSpan::new(stack.base, stack.len());
    for (span, data) in reserved[2..].iter_mut().zip(files.data) {
        if let Some((block, len)) = data {
            *span = PhysSpan::new(block.base, len as u64);
        }
    }
    bi.boot_reserved = reserved;
    bi.pstore_phys = pstore_phys;
    bi.pstore_len = PSTORE_LEN;
    bi.net = files.net;

    if l.trace.get().is_some() {
        if bi.fb.present != 0 {
            let mut line = [0; 80];
            let mut pos = 0;
            push_bytes(&mut line, &mut pos, b"GOP ");
            push_u64(&mut line, &mut pos, u64::from(bi.fb.width));
            push_bytes(&mut line, &mut pos, b"x");
            push_u64(&mut line, &mut pos, u64::from(bi.fb.height));
            push_bytes(&mut line, &mut pos, b" stride ");
            push_u64(&mut line, &mut pos, u64::from(bi.fb.stride_pixels));
            push_bytes(&mut line, &mut pos, b"\n");
            if let Ok(text) = core::str::from_utf8(&line[..pos]) {
                l.print(text);
            }
        } else {
            l.print("No usable GOP\n");
        }
        l.print(if bi.net.watchdog_secs() != 0 { "Watchdog requested\n" } else { "No watchdog requested\n" });
    }
    attempt.loaded();
    l.print("MakepadOS loader: starting the kernel\n");
    l.finish_trace();

    // Last allocation: the buffer for the final map, sized once. From here to the jump nothing
    // allocates and nothing prints, so the map key stays valid; when the firmware changes the
    // map anyway, it is read again, a bounded number of times.
    let scratch = l.alloc_map_scratch()?;
    bi.boot_wall_secs = l.wall_clock_secs();
    let mut exited = None;
    for _ in 0..EXIT_ROUNDS {
        let Ok((size, desc_size, key)) = l.memory_map(scratch) else { continue };
        if !uefi::is_error((l.bs.exit_boot_services)(l.image, key)) {
            exited = Some((size, desc_size));
            break;
        }
    }
    let Some((size, desc_size)) = exited else {
        // The firmware may be half shut down: its console and its allocator are not to be
        // trusted any more, and returning to it is not an option.
        serial_line("MakepadOS loader: the firmware refused ExitBootServices; halted\r\n");
        halt()
    };

    // Boot services are gone: no firmware call below this line.
    // The JIT image is RAM the kernel may reuse once it no longer runs from it (it keeps
    // `initrd_*` off the frame allocator meanwhile); the RAM disk is boot data that outlives
    // every kernel, like `BootInfo`.
    let block = |b: Block, kind: PhysMemKind| (b.base, b.len(), kind);
    let mut own = [block(image, PhysMemKind::Usable); 4 + MAX_BOOT_RESERVED];
    own[1] = block(elf, PhysMemKind::Usable);
    own[2] = block(pt_block, PhysMemKind::Usable);
    own[3] = block(stack, PhysMemKind::Usable);
    own[4] = block(boot_data, PhysMemKind::BootData);
    let mut own_len = 5;
    if let Some((jit_blk, _)) = files.jit {
        own[own_len] = block(jit_blk, PhysMemKind::Usable);
        own_len += 1;
    }
    for (data, _) in files.data.into_iter().flatten() {
        own[own_len] = block(data, PhysMemKind::BootData);
        own_len += 1;
    }
    // The boot data block was zeroed above and is the loader's alone.
    let regions = unsafe { core::slice::from_raw_parts_mut(mem_map_phys as *mut PhysMemRegion, MAX_MEM_REGIONS) };
    let count = uefi_map::translate(descriptors(scratch, size, desc_size), &own[..own_len], regions);
    bi.mem_map_len = count as u32;
    // The low pages are the kernel's when the firmware gave them to the loader, or when it
    // held them only for its boot services (free RAM now) and nothing of the loader's own
    // landed there. Otherwise the kernel is told: it then starts no other core and refuses
    // kexec, instead of writing a trampoline into memory the firmware still uses.
    let low = (PHYS_AP_TRAMPOLINE, PHYS_LOW_RESERVED_END);
    let own_in_low = own[..own_len].iter().any(|&(base, len, _)| base < low.1 && base + len > low.0);
    if low_pages.is_none() && (own_in_low || !uefi_map::range_is_kernel_ram(&regions[..count], low.0, low.1)) {
        bi.boot_flags |= BOOT_FLAG_NO_LOW_PAGES;
    }
    // SAFETY: CR3 still points to the firmware's tables. Only the final
    // ExitBootServices map tells us which direct-map leaves can be omitted.
    if unsafe { pt.remove_direct_map_holes(&mut pool, &bi, &regions[..count], map_end) }.is_err() {
        serial_line("MakepadOS loader: invalid direct map; halted\r\n");
        halt()
    }
    unsafe {
        (boot_info_phys as *mut BootInfo).write(bi);
        handoff::jump_to_kernel(bi.pml4_phys, VA_BSP_STACK_TOP, VA_HHDM_BASE + boot_info_phys, loaded.entry_va)
    }
}

/// The firmware's entry point.
///
/// # Safety (of the caller's contract)
/// `st` is the system table the firmware passes to every image.
#[unsafe(no_mangle)]
pub extern "efiapi" fn efi_main(image: Handle, st: *const SystemTable) -> Status {
    let st = unsafe { &*st };
    let l = Loader { image, st, bs: unsafe { &*st.boot_services }, trace: Cell::new(None) };
    media::init_allocator(l.bs);
    l.print("MakepadOS loader\n");
    match boot(&l) {
        Ok(()) => {
            l.finish_trace();
            0
        }
        Err(reason) => {
            l.print("MakepadOS loader: ");
            l.print(reason);
            l.print("\n");
            l.finish_trace();
            match reason {
                "out of memory" => uefi::OUT_OF_RESOURCES,
                r if r.starts_with("no loadable kernel") => uefi::NOT_FOUND,
                _ => uefi::LOAD_ERROR,
            }
        }
    }
}
