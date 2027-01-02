//! Store-backed resident ELF loading. Stream the hot prefix and fault in
//! independently authenticated cold blocks. Legacy containers decode eagerly.
use super::board::{self, Arm64Board, Board};
use super::{boot_prof, mm_heap, mmu, pal_arm64, sched_arm64, store_mmap::ImagePin, timer, Arm64};
use makepad_os_core::sync::IrqSpinLock;
use super::pal_arm64::{anon_flags, lock_regions, release_pages, staging, Kind, PageOwner, Region, EXT_IO_CHUNK, IMAGE_TLS};
use super::boot_store::with_store;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{ops::Range, ptr, slice, sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering::{AcqRel, Acquire, Release}}};
use makepad_os_core::{
    boot_splash::milestone,
    abi::{BOOT_NOTIFY_APP_FIRST_FRAME, CORE_PREF_PREFER_BIG, JIT_STACK_MAX, PAL_PROT_EXEC, PAL_PROT_READ, PAL_PROT_WRITE, SCHED_CLASS_NORMAL, VA_JIT_HOST_BASE, VA_JIT_HOST_END},
    elf::{ElfSegment, ParsedElf64, EM_AARCH64, PF_W, PF_X}, hal::HalError,
    crc32::Crc32, lz4_boot::{self, BlockEntry, ElfHotPrefix, Lz4BootHeader, ELF_MERKLE_BLOCK_SIZE as BLOCK, MKPLZ4_FLAG_BLOCK_SHA256},
    ota::{store_key, Sha256, MAX_JIT_IMAGE_BYTES}, self_update::KernelInterfaces, store::STORE_BLOCK_SIZE,
};

// Different CPUs can publish disjoint runs concurrently. Reserve consecutive
// slots for each run and stop touching the counter once the trace is full.
const _: () = assert!(MAX_JIT_IMAGE_BYTES / (BLOCK as u64) < u16::MAX as u64);
static FAULT_BLOCKS: [AtomicU16; 32] = [const { AtomicU16::new(u16::MAX) }; 32];
static FAULT_COUNT: AtomicUsize = AtomicUsize::new(0);
static FAULT_DUMPED: AtomicBool = AtomicBool::new(false);

fn record_blocks(run: Range<usize>) {
    if FAULT_COUNT.load(Acquire) >= FAULT_BLOCKS.len() || !boot_prof::collecting() { return; }
    let first = FAULT_COUNT.fetch_add(run.len(), AcqRel);
    for (slot, index) in FAULT_BLOCKS.iter().skip(first).zip(run) {
        slot.store(index as u16, Release);
    }
}

// The caller can still be on a faultable JIT stack. Use the same stack-switching
// PAL veneers as pal_arm64::build for both the boot summary and console output.
extern "C" fn image_boot_notify(event: u32) -> i32 {
    extern "C" {
        fn arm64_pal_boot_notify();
        fn arm64_pal_console_write();
    }
    // SAFETY: the two veneers preserve the corresponding KernelPalTable ABIs.
    let notify: extern "C" fn(u32) -> i32 = unsafe { core::mem::transmute(arm64_pal_boot_notify as unsafe extern "C" fn()) };
    let result = notify(event);
    if result == 0 && event == BOOT_NOTIFY_APP_FIRST_FRAME && !FAULT_DUMPED.swap(true, AcqRel) {
        let ids: [u16; 32] = FAULT_BLOCKS.each_ref().map(|slot| slot.load(Acquire));
        let count = ids.iter().position(|&id| id == u16::MAX).unwrap_or(ids.len());
        let mut line = [0; 256];
        let len = makepad_os_core::arm64::format_snapshot(&mut line, |w| {
            writeln!(w, "[boot-prof] elf-demand-blocks: {:?}", &ids[..count])
        });
        // SAFETY: the console veneer takes a readable buffer for the duration of the call.
        let write: extern "C" fn(*const u8, usize) = unsafe { core::mem::transmute(arm64_pal_console_write as unsafe extern "C" fn()) };
        write(line.as_ptr(), len);
    }
    result
}

pub(super) fn parse_jit_elf(elf: &[u8]) -> Result<ParsedElf64, &'static str> {
    let parsed = ParsedElf64::parse_in_range(elf, EM_AARCH64, VA_JIT_HOST_BASE, VA_JIT_HOST_END)
        .map_err(|_| "invalid static AArch64 JIT image")?;
    if parsed.entry_va & 3 != 0 { return Err("unaligned AArch64 entry"); }
    Ok(parsed)
}

fn parse_jit_prefix(head: &[u8], len: usize) -> Result<ParsedElf64, &'static str> {
    // The parser bounds segment file extents by the slice length. All ELF
    // metadata it consumes must be inside the verified first block.
    if head.len() < 64 { return Err("short JIT ELF header"); }
    let off = u64::from_le_bytes(head[32..40].try_into().unwrap());
    let count = u16::from_le_bytes(head[56..58].try_into().unwrap());
    if off.checked_add(u64::from(count) * 56).is_none_or(|end| end > head.len() as u64) {
        return Err("program headers outside first JIT block");
    }
    let mut bounds = staging(len).map_err(|_| "no memory for ELF bounds")?;
    bounds[..head.len()].copy_from_slice(head);
    let parsed = parse_jit_elf(&bounds)?;
    if !parsed.segments().iter().any(|s| s.flags & PF_X != 0 &&
        parsed.entry_va >= s.vaddr && parsed.entry_va + 4 <= s.vaddr + s.filesz) {
        return Err("entry outside file-backed JIT code");
    }
    Ok(parsed)
}

pub(super) enum JitElf {
    Eager(Vec<u8>),
    // Transfer the owned pin to the sole launch attempt, even when called by
    // the board's borrowed preload interface.
    Paged { head: Vec<u8>, image: IrqSpinLock<Option<Box<DemandImage>>, Arm64> },
}
type Image = Result<JitElf, &'static str>;
pub(super) const LOADING_JIT: &str = "Loading JIT runtime...";

/// The boot bar while the image is read: from 100 (nothing read) to `READ` (all of it),
/// `UNPACKED` once decoded, and the resident's `milestone::RUNTIME` once mapped.
const READ: u16 = milestone::RUNTIME - 20;
const UNPACKED: u16 = milestone::RUNTIME - 10;

/// Whether a load draws its progress on the boot splash: the boot's own load does.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Splash {
    Boot,
    Off,
}

impl Splash {
    fn check_cancelled(self) -> Result<(), &'static str> {
        #[cfg(not(feature = "board-apple"))]
        if self == Splash::Boot && ABORT_PRELOAD.load(Acquire) { return Err(CANCELLED); }
        Ok(())
    }

    fn draw(self, permille: u16, status: &str) {
        if self != Splash::Boot { return; }
        #[cfg(not(feature = "board-apple"))]
        super::dho900_display::update_boot_splash(permille, status, false);
        #[cfg(feature = "board-apple")]
        draw_linear_splash(permille, status);
    }
}

/// The bar on the board's linear boot framebuffer (`Board::framebuffer`, the one the resident
/// draws on next): it never moves back, and only the bar's and label's rows are written and
/// cleaned to the point of coherency for the display's DMA. One drawer at a time.
#[cfg(feature = "board-apple")]
fn draw_linear_splash(permille: u16, status: &str) {
    use makepad_os_core::boot_splash::{update_bar, SplashLayout};
    static SHOWN: IrqSpinLock<u16, Arm64> = IrqSpinLock::new(0);
    let mut shown = SHOWN.lock();
    let (info, va) = Board::framebuffer();
    let Some(layout) = SplashLayout::compute(info.width, info.height) else { return };
    let Some(pixels) = (info.stride_pixels as usize).checked_mul(info.height as usize) else { return };
    if info.present == 0 || info.bpp != 32 || va == 0 || va & 3 != 0 || info.stride_pixels < info.width
        || (info.size != 0 && pixels as u64 * 4 > info.size) || layout.text_y + layout.text_h > info.height {
        return;
    }
    let permille = permille.max(*shown);
    // SAFETY: the board maps these checked, aligned pixels for the kernel, and the resident that
    // draws on them next is not running yet; `SHOWN` excludes this function's other callers.
    let fb = unsafe { slice::from_raw_parts_mut(va as *mut u32, pixels) };
    update_bar(fb, &info, permille, status, false);
    let row = u64::from(info.stride_pixels) * 4;
    let rows = u64::from(layout.text_y + layout.text_h - layout.bar_y);
    mmu::dcache_clean_range(va + u64::from(layout.bar_y) * row, (rows * row) as usize);
    *shown = permille;
}

#[cfg(not(feature = "board-apple"))]
static ABORT_PRELOAD: AtomicBool = AtomicBool::new(false);
#[cfg(not(feature = "board-apple"))]
static PRELOAD_RUNNING: AtomicBool = AtomicBool::new(false);
const CANCELLED: &str = "JIT preload cancelled";

fn prefer_big() {
    sched_arm64::thread_set_sched(SCHED_CLASS_NORMAL, CORE_PREF_PREFER_BIG);
    if sched_arm64::thread_current_cpu() >> 16 == 0 { sched_arm64::yield_now(); }
}

fn signal(wake: &AtomicU32) {
    wake.fetch_add(1, Release);
    sched_arm64::futex_wake(wake.as_ptr(), u32::MAX);
}

fn wait_until(wake: &AtomicU32, ready: impl Fn() -> bool) {
    loop {
        let seq = wake.load(Acquire);
        if ready() { return; }
        sched_arm64::futex_wait(wake.as_ptr(), seq, -1);
    }
}

// The entry consumes this one Arc reference. Reclaim it here if no thread was created.
fn spawn<T: Send + Sync + 'static>(state: &Arc<T>, entry: extern "C" fn(*mut u8)) -> bool {
    let arg = Arc::into_raw(state.clone());
    if sched_arm64::spawn_kernel_thread(entry, arg.cast_mut().cast(), None).is_some() { return true; }
    // SAFETY: the failed spawn did not consume the reference from into_raw.
    unsafe { drop(Arc::from_raw(arg)) };
    false
}

struct Pipeline {
    comp_ptr: *const u8, comp_len: usize, elf_ptr: *mut u8, elf_len: usize,
    hdr: Lz4BootHeader, table_end: usize, hot: Option<ElfHotPrefix>,
    read_bytes: AtomicUsize, read_wake: AtomicU32,
    decoded_bytes: AtomicUsize, decode_wake: AtomicU32,
    cancel: &'static AtomicBool,
    abort: AtomicBool, decode_err: AtomicBool, hash_err: AtomicBool,
    decode_done: AtomicBool, hash_done: AtomicBool, done_wake: AtomicU32,
}

// SAFETY: the reader writes only unpublished compressed bytes. Eager decode
// has a single writer and a streaming hasher. Hot decode partitions complete
// blocks between two writers, each verifying its own leaves. Acquire/Release
// watermarks protect reads. run() joins both workers before either allocation
// can move, be reused by synchronous decode, or be freed.
unsafe impl Send for Pipeline {}
unsafe impl Sync for Pipeline {}

impl Pipeline {
    fn stopping(&self) -> bool { self.abort.load(Acquire) || self.cancel.load(Acquire) }

    fn abort(&self) {
        self.abort.store(true, Release);
        signal(&self.read_wake);
        signal(&self.decode_wake);
    }

    fn join(&self) {
        wait_until(&self.done_wake, || self.decode_done.load(Acquire) && self.hash_done.load(Acquire));
    }

    /// Returns false to request synchronous decode when worker creation failed.
    fn run(self: &Arc<Self>, reader: &mut Reader) -> Result<bool, LoadError> {
        let decoder = spawn(self, decode);
        let hasher = decoder && spawn(self, hash);
        if !hasher {
            self.abort();
            if !decoder { self.decode_done.store(true, Release); }
            self.hash_done.store(true, Release);
            self.join();
            return Ok(false);
        }
        let read = reader.until(self.comp_len, |pos| {
            self.read_bytes.store(pos, Release);
            signal(&self.read_wake);
        });
        if read.is_err() { self.abort(); } else { boot_prof::mark("elf_read_done"); }
        self.join();
        read?;
        if self.decode_err.load(Acquire) || self.hash_err.load(Acquire) || self.abort.load(Acquire) {
            return Err(LoadError::corrupt(self.hot));
        }
        Ok(true)
    }
}

extern "C" fn decode(arg: *mut u8) {
    // SAFETY: spawn transferred exactly one Pipeline reference to this worker.
    let p = unsafe { Arc::from_raw(arg.cast::<Pipeline>()) };
    prefer_big();
    decode_blocks(&p, 0);
    if p.hot.is_none() { boot_prof::mark("decode_done"); }
    p.decode_done.store(true, Release);
    signal(&p.done_wake);
}

fn decode_blocks(p: &Pipeline, lane: usize) {
    // SAFETY: the complete validated table was published before spawn.
    let table = unsafe { slice::from_raw_parts(p.comp_ptr, p.table_end) };
    let stride = if p.hot.is_some() { 2 } else { 1 };
    for e in lz4_boot::preload_blocks(table, &p.hdr, p.hot).skip(lane).step_by(stride) {
        let end = e.comp_off + e.comp_len;
        if end > p.comp_len || e.raw_off + e.raw_len > p.elf_len {
            p.decode_err.store(true, Release);
            p.abort();
            break;
        }
        wait_until(&p.read_wake, || p.read_bytes.load(Acquire) >= end || p.stopping());
        if p.stopping() { p.abort(); break; } // Wake a hasher waiting for this block.
        // SAFETY: the reader published this prefix. Whole validated blocks
        // partition elf and belong to exactly one lane. Only the eager hasher
        // reads them before join, after acquiring the decoded watermark.
        let src = unsafe { slice::from_raw_parts(p.comp_ptr, end) };
        let dst = unsafe { slice::from_raw_parts_mut(p.elf_ptr.add(e.raw_off), e.raw_len) };
        if lz4_boot::decode_block(&e, src, dst).is_err() {
            p.decode_err.store(true, Release);
            p.abort();
            break;
        }
        if p.hot.is_none() {
            p.decoded_bytes.store(e.raw_off + e.raw_len, Release);
            signal(&p.decode_wake);
        }
    }
}

extern "C" fn hash(arg: *mut u8) {
    // SAFETY: spawn transferred exactly one Pipeline reference to this worker.
    let p = unsafe { Arc::from_raw(arg.cast::<Pipeline>()) };
    prefer_big();
    if p.hot.is_some() {
        // Each stored block has an independent digest of its restored bytes.
        decode_blocks(&p, 1);
    } else {
        hash_payload(&p);
        boot_prof::mark("sha_done");
    }
    p.hash_done.store(true, Release);
    signal(&p.done_wake);
}

fn hash_payload(p: &Pipeline) {
    let mut sha = Sha256::new();
    let mut hashed = 0;
    while hashed < p.elf_len {
        wait_until(&p.decode_wake, || p.decoded_bytes.load(Acquire) > hashed || p.stopping());
        if p.stopping() { break; }
        let end = p.decoded_bytes.load(Acquire).min(hashed + p.hdr.block_size as usize);
        // SAFETY: the decoder has relinquished every byte below end.
        sha.update(unsafe { slice::from_raw_parts(p.elf_ptr.add(hashed), end - hashed) });
        hashed = end;
    }
    if hashed != p.elf_len || sha.finalize() != p.hdr.payload_sha256 {
        p.hash_err.store(true, Release);
        p.abort();
    }
}

enum LoadError { Store(HalError), Image(&'static str) }
impl From<HalError> for LoadError { fn from(e: HalError) -> Self { Self::Store(e) } }
impl LoadError {
    // Paged reads can encounter a transient SD error before the whole KV
    // checksum is available. Retry on the baseline bus just as for leaf zero.
    fn corrupt(hot: Option<ElfHotPrefix>) -> Self {
        if hot.is_some() { Self::Store(HalError::Corrupt) } else { Self::Image("corrupt compressed JIT image") }
    }
}

struct Reader {
    pin: ImagePin, comp: Vec<u8>, pos: usize, crc: Crc32, cancel: &'static AtomicBool, splash: Splash,
}

impl Reader {
    fn new(key: &[u8], cancel: &'static AtomicBool, splash: Splash) -> Result<Self, HalError> {
        let pin = ImagePin::open(key)?;
        Ok(Self { pin, comp: Vec::new(), pos: 0, crc: Crc32::new(), cancel, splash })
    }

    // Growth is confined to the prefix probe and eager setup, before any worker
    // receives a pointer into comp. Paged images need only the compressed prefix here.
    fn reserve(&mut self, len: usize) -> Result<(), HalError> {
        let cap = len.next_multiple_of(STORE_BLOCK_SIZE);
        self.comp.try_reserve_exact(cap - self.comp.len()).map_err(|_| HalError::OutOfMemory)?;
        self.comp.resize(cap, 0);
        Ok(())
    }

    fn until(&mut self, end: usize, publish: impl Fn(usize)) -> Result<(), LoadError> {
        let total = self.pin.len();
        while self.pos < end {
            if self.cancel.load(Acquire) { return Err(LoadError::Image(CANCELLED)); }
            let before = self.pos;
            let len = EXT_IO_CHUNK.min(self.comp.len() - before);
            // SAFETY: this is the unpublished suffix, disjoint from all decoder
            // reads. The allocated buffer covers the final disk block's padding.
            let dst = unsafe { slice::from_raw_parts_mut(self.comp.as_mut_ptr().add(before), len) };
            self.pin.read_blocks(before / STORE_BLOCK_SIZE, dst)?;
            self.pos = (before + len).min(total);
            self.crc.update(&dst[..self.pos - before]);
            if self.pos == total && self.crc.finish() != self.pin.crc { return Err(HalError::Corrupt.into()); }
            publish(self.pos);
            if before >> 20 != self.pos >> 20 || self.pos == total {
                self.splash.draw(100 + (self.pos.min(end) * usize::from(READ - 100) / end) as u16, LOADING_JIT);
            }
        }
        Ok(())
    }

    fn decode(&mut self, hdr: Lz4BootHeader, table_end: usize, elf: &mut [u8], hot: Option<ElfHotPrefix>, parallel: bool)
        -> Result<(), LoadError> {
        let comp_len = hot.map_or(self.pin.len(), |p| p.stored_len);
        if parallel && Arc::new(Pipeline {
            comp_ptr: self.comp.as_mut_ptr(), comp_len, elf_len: elf.len(), elf_ptr: elf.as_mut_ptr(), hdr, table_end, hot,
            read_bytes: self.pos.into(), read_wake: 0.into(), decoded_bytes: 0.into(), decode_wake: 0.into(),
            cancel: self.cancel, abort: false.into(), decode_err: false.into(), hash_err: false.into(),
            decode_done: false.into(), hash_done: false.into(), done_wake: 0.into(),
        }).run(self)? {
            return Ok(());
        }
        self.until(comp_len, |_| {})?;
        boot_prof::mark("elf_read_done");
        let src = &self.comp[..comp_len];
        let mut sha = hot.is_none().then(Sha256::new);
        for e in lz4_boot::preload_blocks(src, &hdr, hot) {
            if self.cancel.load(Acquire) { return Err(LoadError::Image(CANCELLED)); }
            let dst = &mut elf[e.raw_off..e.raw_off + e.raw_len];
            lz4_boot::decode_block(&e, src, dst).map_err(|_| LoadError::corrupt(hot))?;
            if let Some(sha) = &mut sha { sha.update(dst); }
        }
        if let Some(sha) = sha {
            if sha.finalize() != hdr.payload_sha256 { return Err(LoadError::Image("corrupt compressed JIT image")); }
            boot_prof::mark("decode_done");
            boot_prof::mark("sha_done");
        }
        Ok(())
    }
}

fn unpack(mut r: Reader, name: &str, parallel: bool) -> Result<JitElf, LoadError> {
    let total = r.pin.len();
    let first = total.min(STORE_BLOCK_SIZE);
    r.reserve(first)?;
    r.until(first, |_| {})?;
    if !lz4_boot::is_mkplz4(&r.comp[..first]) {
        r.reserve(total)?;
        r.until(total, |_| {})?;
        boot_prof::mark("elf_read_done");
        r.comp.truncate(total);
        return Ok(JitElf::Eager(r.comp));
    }

    let table_end = lz4_boot::prefix_len(&r.comp[..first], MAX_JIT_IMAGE_BYTES)
        .map_err(|_| HalError::Corrupt)?;
    if table_end > total { return Err(HalError::Corrupt.into()); }
    r.reserve(table_end)?;
    r.until(table_end, |_| {})?;
    let prefix = &r.comp[..table_end];
    let hdr = lz4_boot::parse_header_prefix(prefix, total, MAX_JIT_IMAGE_BYTES)
        .map_err(|_| HalError::Corrupt)?;
    let elf_len = hdr.uncompressed_len as usize;
    if hdr.flags & MKPLZ4_FLAG_BLOCK_SHA256 != 0 && hdr.block_size as usize == BLOCK {
        return DemandImage::open(r, table_end, hdr, parallel);
    }
    r.reserve(total)?;
    if elf_len == 0 { return Err(LoadError::Image("empty compressed JIT image")); }
    let mut elf = staging(elf_len).map_err(|_| LoadError::Image("no memory for decompressed JIT"))?;
    r.decode(hdr, table_end, &mut elf, None, parallel)?;
    kprintln!("[jit] decompressed {} ({} KiB -> {} KiB)", name, total >> 10, elf_len >> 10);
    Ok(JitElf::Eager(elf))
}

fn load_elf_from_store(key: &[u8], cancel: &'static AtomicBool, splash: Splash) -> Image {
    boot_prof::mark("jit_load_begin");
    prefer_big();
    let name = store_key(key).ok_or("invalid JIT store key")?;
    let mut recovered = false;
    loop {
        if cancel.load(Acquire) { return Err(CANCELLED); }
        let image = Reader::new(key, cancel, if recovered { Splash::Off } else { splash }).map_err(LoadError::Store)
            .and_then(|r| unpack(r, name, !recovered));
        if cancel.load(Acquire) { return Err(CANCELLED); }
        match image {
            Ok(elf) => {
                splash.draw(UNPACKED, LOADING_JIT);
                return Ok(elf);
            }
            Err(LoadError::Store(HalError::Corrupt | HalError::Io)) if !recovered &&
                with_store(super::boot_store::recover_store_corrupt).map_err(|_| "cannot recover JIT store")? => {
                recovered = true;
            }
            Err(LoadError::Store(HalError::NotFound)) => return Err("JIT image absent"),
            Err(LoadError::Store(HalError::OutOfMemory)) => return Err("no memory for JIT image"),
            Err(LoadError::Store(_)) => return Err("cannot read JIT image"),
            Err(LoadError::Image(msg)) => return Err(msg),
        }
    }
}

#[cfg(not(feature = "board-apple"))]
struct PreloadState { key: &'static [u8], result: IrqSpinLock<Option<Image>, Arm64>, done: AtomicU32 }
#[cfg(not(feature = "board-apple"))]
pub(super) struct Preload(Arc<PreloadState>);

#[cfg(not(feature = "board-apple"))]
extern "C" fn preload_entry(arg: *mut u8) {
    // SAFETY: spawn transferred exactly one PreloadState reference to this worker.
    let state = unsafe { Arc::from_raw(arg.cast::<PreloadState>()) };
    let result = load_elf_from_store(state.key, &ABORT_PRELOAD, Splash::Boot);
    *state.result.lock() = Some(result);
    signal(&state.done);
    PRELOAD_RUNNING.store(false, Release);
}

/// The stored resident of a board whose slots name none of their own.
#[cfg(any(feature = "board-rpi5", feature = "board-rk3566"))]
pub(super) fn stored_resident() -> &'static [u8] {
    use makepad_os_core::self_update::{shared_resident_key, RESIDENT_KEY};
    with_store(shared_resident_key).ok().flatten().unwrap_or(RESIDENT_KEY)
}

#[cfg(not(feature = "board-apple"))]
pub(super) fn spawn_preload(key: &'static [u8]) -> Option<Preload> {
    // The boot responder owns spawn and cancellation. Publish before the worker can finish.
    ABORT_PRELOAD.store(false, Release);
    let state = Arc::new(PreloadState { key, result: IrqSpinLock::new(None), done: 0.into() });
    PRELOAD_RUNNING.store(true, Release);
    if spawn(&state, preload_entry) { return Some(Preload(state)); }
    PRELOAD_RUNNING.store(false, Release);
    None
}

#[cfg(not(feature = "board-apple"))]
pub(super) fn abort_preload() {
    ABORT_PRELOAD.store(true, Release);
    // A reader finishes its current transfer, wakes both stages and joins them. For the
    // crash-recovery path, kexec itself drains STORE, parks the cores and quiesces DMA.
    let watchdog = makepad_os_rk3399_soc::tsadc_pwm_wdt::Watchdog::new(super::rk3399_boot::soc_mmio());
    let deadline = super::timer::monotonic_ns().saturating_add(3_000_000_000);
    while (PRELOAD_RUNNING.load(Acquire) || HOST_TID_STATE.load(Acquire) == HOST_TID_STARTING)
        && !super::pstore_console::faulted() && super::timer::monotonic_ns() < deadline {
        watchdog.kick();
        sched_arm64::yield_now();
    }
}

#[cfg(not(feature = "board-apple"))]
impl Preload {
    pub(super) fn finish(self) -> Image {
        wait_until(&self.0.done, || self.0.done.load(Acquire) != 0);
        if ABORT_PRELOAD.load(Acquire) { return Err(CANCELLED); }
        self.0.result.lock().take().unwrap()
    }
}

/// Whether a resident on trial is, whole, the image its slot's record names. Later boots rely on
/// that check and on the store's and the container's own checksums.
#[cfg(any(feature = "board-rk3399", feature = "board-apple"))]
pub(super) fn verify_resident(resident: &super::update::BootResident) -> Result<(), &'static str> {
    let Some(pair) = resident.pair.filter(|_| resident.trial) else { return Ok(()) };
    let snap = with_store(|s| s.snapshot_kv(resident.key)).map_err(|_| "cannot read JIT image")?;
    let len = snap.byte_len as usize;
    let mut chunk = staging(EXT_IO_CHUNK.min(len)).map_err(|_| "no memory for JIT image")?;
    let mut sha = Sha256::new();
    for off in (0..len).step_by(EXT_IO_CHUNK) {
        let n = (len - off).min(EXT_IO_CHUNK);
        let part = &mut chunk[..n];
        if with_store(|s| s.read_snapshot(&snap, off as u64, part)) != Ok(n) { return Err("cannot read JIT image"); }
        sha.update(part);
    }
    if len as u64 == pair.size && sha.finalize() == pair.sha256 { Ok(()) } else { Err("the slot's JIT image is not the one staged") }
}

pub fn start_jit_host_from_store(key: &[u8], splash: Splash) -> Result<u64, &'static str> {
    static NEVER_CANCEL: AtomicBool = AtomicBool::new(false);
    let name = store_key(key).ok_or("invalid JIT store key")?;
    start_jit_host(&load_elf_from_store(key, &NEVER_CANCEL, splash)?, name, splash)
}

pub(super) fn start_jit_host(elf: &JitElf, source: &str, splash: Splash) -> Result<u64, &'static str> {
    match elf {
        JitElf::Eager(bytes) => start_jit_host_from_bytes(bytes, [0; 32], source, splash),
        JitElf::Paged { head, image } => {
            let image = image.lock().take().ok_or("JIT preload already consumed")?;
            launch(head, Some(image), source, splash)
        }
    }
}

/// The resident JIT host: `HOST_TID_NONE`, `HOST_TID_STARTING` while one launch owns the slot,
/// then its first thread's id. Lockless, so no lock is held across the launch's waits.
const HOST_TID_NONE: u64 = 0;
const HOST_TID_STARTING: u64 = u64::MAX;
static HOST_TID_STATE: AtomicU64 = AtomicU64::new(HOST_TID_NONE);

// Set exactly once, in the infallible publication callback. Before publication
// the launch owns the pin and every partial reservation; afterwards both live
// until kexec. No guest can observe a retiring or recycled image.
static RESIDENT: IrqSpinLock<Option<&'static DemandImage>, Arm64> = IrqSpinLock::new(None);

struct ImageBlock {
    entry: BlockEntry,
    busy: AtomicU32,
}

// Each block owns its wait word. A straddling page claims in ascending file
// order, so there is no cycle and no shared directory capacity to exhaust.
struct BlockClaim<'a>(&'a [ImageBlock]);
impl<'a> BlockClaim<'a> {
    fn acquire(blocks: &'a [ImageBlock]) -> Self {
        for b in blocks {
            // 0 free, 1 uncontended owner, 2 owner with possible sleepers.
            if b.busy.compare_exchange(0, 1, Acquire, Acquire).is_err() {
                while b.busy.swap(2, AcqRel) != 0 {
                    sched_arm64::futex_wait(b.busy.as_ptr(), 2, -1);
                }
            }
        }
        Self(blocks)
    }
}
impl Drop for BlockClaim<'_> {
    fn drop(&mut self) {
        for b in self.0 {
            if b.busy.swap(0, Release) == 2 {
                sched_arm64::futex_wake(b.busy.as_ptr(), u32::MAX);
            }
        }
    }
}

pub(super) struct DemandImage {
    pin: ImagePin,
    blocks: Vec<ImageBlock>,
    parsed: ParsedElf64,
    root: [u8; 32],
}

impl DemandImage {
    fn open(mut r: Reader, table_end: usize, hdr: Lz4BootHeader, parallel: bool) -> Result<JitElf, LoadError> {
        let prefix = &r.comp[..table_end];
        if hdr.block_count == 0 || lz4_boot::declared_crc32(prefix, &hdr) != Some(r.pin.crc) {
            return Err(HalError::Corrupt.into());
        }
        let hashes = lz4_boot::block_hashes(prefix, &hdr).ok_or(HalError::Corrupt)?;
        let root = lz4_boot::elf_merkle_from_table(hdr.uncompressed_len, hdr.block_size, hashes)
            .ok_or(HalError::Corrupt)?;
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(hashes.len()).map_err(|_| HalError::OutOfMemory)?;
        for entry in lz4_boot::blocks(prefix, &hdr) {
            blocks.push(ImageBlock { entry, busy: 0.into() });
        }
        if blocks.len() != hashes.len() { return Err(HalError::Corrupt.into()); }
        // Continue from the table's last disk block, including its partial
        // payload. No program header can guide a read until leaf zero verifies.
        let first = &blocks[0].entry;
        let end = first.comp_off + first.comp_len;
        r.reserve(end)?;
        r.until(end, |_| {})?;
        let mut head = staging(first.raw_len)?;
        lz4_boot::decode_block(first, &r.comp[..end], &mut head).map_err(|_| HalError::Corrupt)?;
        let parsed = parse_jit_prefix(&head, hdr.uncompressed_len as usize).map_err(LoadError::Image)?;
        boot_prof::mark("elf_prefix_verified");
        let hot = lz4_boot::elf_hot_prefix(&r.comp[..table_end], &hdr, parsed.segments()).ok_or(HalError::Corrupt)?;
        if hot.blocks == 1 {
            boot_prof::mark("elf_read_done");
        } else if r.reserve(hot.stored_len).is_ok() && head.try_reserve_exact(hot.raw_len - head.len()).is_ok() {
            head.resize(hot.raw_len, 0);
            r.decode(hdr, table_end, &mut head, Some(hot), parallel)?;
            boot_prof::mark("elf_hot_verified");
        } else {
            kprintln!("[jit] no memory for hot prefix, loading on demand");
            boot_prof::mark("elf_read_done");
        }
        let image = mm_heap::try_box(Self { pin: r.pin, blocks, parsed, root }).map_err(|_| HalError::OutOfMemory)?;
        Ok(JitElf::Paged { head, image: IrqSpinLock::new(Some(image)) })
    }

    fn read(&self, range: Range<usize>) -> Result<Vec<u8>, HalError> {
        let origin = range.start * BLOCK;
        let mut blocks = self.blocks.get(range).ok_or(HalError::Corrupt)?;
        let mut raw = staging(blocks.len() * BLOCK)?;
        let mut count = blocks.len();
        while !blocks.is_empty() {
            // Stored blocks are contiguous. Round once at each end of the
            // range, splitting only if the combined scratch allocation fails.
            count = count.min(blocks.len());
            let base = blocks[0].entry.comp_off / STORE_BLOCK_SIZE;
            let last = &blocks[count - 1].entry;
            let end = (last.comp_off + last.comp_len).div_ceil(STORE_BLOCK_SIZE);
            let Ok(mut stored) = staging((end - base) * STORE_BLOCK_SIZE) else {
                if count == 1 { return Err(HalError::OutOfMemory); }
                count /= 2;
                continue;
            };
            self.pin.read_blocks(base, &mut stored)?;
            for block in &blocks[..count] {
                let e = &block.entry;
                let offset = e.comp_off - base * STORE_BLOCK_SIZE;
                let dst = &mut raw[e.raw_off - origin..][..e.raw_len];
                lz4_boot::decode_stored_block(e, &stored[offset..offset + e.comp_len], dst)
                    .map_err(|_| HalError::Corrupt)?;
            }
            blocks = &blocks[count..];
        }
        Ok(raw)
    }

    fn fill(&self, index: usize, page: u64, demand: bool) -> Result<(), HalError> {
        let start = timer::monotonic_ns();
        let leaf = Board::LEAF;
        let seg = &self.parsed.segments()[index];
        let run = lz4_boot::elf_page_run(seg, page, leaf).ok_or(HalError::Corrupt)?;
        let blocks = &self.blocks[run.blocks.clone()];
        let _claim = BlockClaim::acquire(blocks);
        // A waiter may find its whole request satisfied. With skewed file
        // alignment a neighbour may have published part of our two-block run.
        let mut lo = page;
        let mut hi = page + leaf;
        {
            let regions = lock_regions();
            if !matches!(pal_arm64::find(&regions, page).map(|r| r.kind),
                Some(Kind::Lz4Image { segment, prot }) if segment == index && prot == run.prot) {
                return Err(HalError::NotMapped);
            }
            if Board::translate(page).is_some() { return Ok(()); }
            while lo > run.pages.start && Board::translate(lo - leaf).is_none() { lo -= leaf; }
            while hi < run.pages.end && Board::translate(hi).is_none() { hi += leaf; }
        }
        let origin = (run.blocks.start * BLOCK) as u64;
        let raw = self.read(run.blocks.clone())?;
        let mut pages = loop {
            if let Ok(mut pages) = SegmentPages::new(((hi - lo) / leaf) as usize) {
                if fill_pages(&raw, origin, seg, lo, &mut pages.leaves) { break pages; }
                // Drop returns every private frame before the smaller retry.
            }
            if hi - lo == leaf { return Err(HalError::OutOfMemory); }
            lo = page;
            hi = page + leaf;
        };
        drop(raw);
        // Only this PT_LOAD's leaves are published, even for a shared block.
        // Invalidate I-side aliases after PoU cleans and before publishing RX.
        if seg.flags & PF_X != 0 { mmu::icache_invalidate_all(); }
        {
            let regions = lock_regions();
            let region = pal_arm64::find(&regions, lo).ok_or(HalError::NotMapped)?;
            if region.kind != (Kind::Lz4Image { segment: index, prot: run.prot }) || hi > region.base + region.len {
                return Err(HalError::NotMapped);
            }
            board::vm::map_pages_owned(lo, &pages.leaves, anon_flags(run.prot).unwrap())?;
            PageOwner::Image.mapped(pages.frames());
            pages.leaves.clear();
        }
        if demand {
            record_blocks(run.blocks);
            let bytes = blocks.iter().map(|b| b.entry.comp_len).sum();
            boot_prof::record_elf_fill(blocks.len(), bytes, timer::monotonic_ns().saturating_sub(start));
        }
        Ok(())
    }

    fn populate(&self, index: usize, va: u64, len: u64) -> Result<(), HalError> {
        let first = va & !(Board::LEAF - 1);
        for page in (first..va + len).step_by(Board::LEAF as usize) {
            if Board::translate(page).is_none() { self.fill(index, page, false)?; }
        }
        Ok(())
    }
}

pub(super) fn fault(index: usize, page: u64) -> Result<(), HalError> {
    let image = (*RESIDENT.lock()).ok_or(HalError::NotMapped)?;
    image.fill(index, page, true)
}

// Hard-RT threads cannot sleep on an instruction or data miss. Arbitrary
// guest entry points can reach any resident routine, including unwind code.
pub(super) fn prepare_rt() -> Result<(), HalError> {
    static READY: AtomicBool = AtomicBool::new(false);
    if READY.load(Acquire) { return Ok(()); }
    let image = *RESIDENT.lock();
    if let Some(image) = image {
        boot_prof::mark("elf_rt_prefault_begin");
        for (i, seg) in image.parsed.segments().iter().enumerate() {
            if seg.flags & PF_W == 0 && seg.filesz != 0 {
                image.populate(i, seg.vaddr, seg.filesz)?;
            }
        }
        READY.store(true, Release);
        boot_prof::mark("elf_rt_prefault_end");
    }
    Ok(())
}

// Private until the first thread is published. Drop rolls back only mappings made
// by this attempt. Collisions with an early identity block must never unmap it.
struct ImageMapping {
    base: u64,
    mapped: u64,
}

impl Drop for ImageMapping {
    fn drop(&mut self) {
        let mut regions = lock_regions();
        release_pages(self.base, self.mapped, PageOwner::Image);
        regions.retain(|r| !(r.base >= self.base && r.base < self.base + self.mapped
            && matches!(r.kind, Kind::Image(_) | Kind::Lz4Image { .. })));
    }
}

// Before the batch is installed these frames belong to the loader, including a partial
// allocation on OOM. Only the base leaf of each allocator frame carries ownership.
struct SegmentPages { leaves: Vec<(u64, bool)> }
impl SegmentPages {
    fn frames(&self) -> u64 { self.leaves.iter().filter(|(_, owned)| *owned).count() as u64 }

    fn new(count: usize) -> Result<Self, HalError> {
        let mut leaves = Vec::new();
        leaves.try_reserve_exact(count).map_err(|_| HalError::OutOfMemory)?;
        leaves.resize(count, (0, false));
        Ok(Self { leaves })
    }
}
impl Drop for SegmentPages {
    fn drop(&mut self) {
        for &(pa, owned) in &self.leaves {
            if owned { mm_heap::free_frames(pa, 0); }
        }
    }
}

const MAP_CORES: usize = 4;
const MAP_ALIGN: u64 = 2 << 20;

// Split only file-backed pages. Round interior cuts to the nearest 2 MiB,
// keeping the small, unaligned ends on the adjacent worker.
fn map_slices(lo: u64, hi: u64, online: usize) -> impl Iterator<Item = core::ops::Range<u64>> {
    let count = ((hi - lo) / MAP_ALIGN).min(online.min(MAP_CORES) as u64).max(1);
    let mut start = lo;
    (1..=count).map(move |i| {
        let cut = lo + (hi - lo) * i / count;
        let end = if i == count { hi } else { (cut + MAP_ALIGN / 2) & !(MAP_ALIGN - 1) };
        let slice = start..end;
        start = end;
        slice
    })
}

// SAFETY: dst must point to an exclusive frame of the stated size. The page
// intersects the file-backed portion of the validated segment.
unsafe fn copy_frame(elf: &[u8], origin: u64, seg: &ElfSegment, page: u64, dst: *mut u8, frame: usize) {
    let (head, src) = lz4_boot::elf_page_bytes(seg, page, frame as u64, origin, elf)
        .expect("verified image window covers the requested leaf");
    let n = src.len();
    // SAFETY: head, payload and tail partition this fresh frame.
    unsafe {
        if head != 0 { ptr::write_bytes(dst, 0, head); }
        ptr::copy_nonoverlapping(src.as_ptr(), dst.add(head), n);
        let tail = frame - head - n;
        if tail != 0 { ptr::write_bytes(dst.add(head + n), 0, tail); }
    }
}

#[test]
fn map_slices_partition_file_pages() {
    for online in [1, 2, 3, 4, 6] {
        for lo in [0, 4096, MAP_ALIGN - 16384] {
            for len in [0, 4096, MAP_ALIGN, 4 * MAP_ALIGN, 27 * MAP_ALIGN + 4096] {
                let mut next = lo;
                let mut count = 0;
                for range in map_slices(lo, lo + len, online) {
                    assert_eq!(range.start, next);
                    if next != lo { assert_eq!(next % MAP_ALIGN, 0); }
                    assert!(range.end > next || len == 0);
                    next = range.end;
                    count += 1;
                }
                assert_eq!(next, lo + len);
                assert!(count <= online.min(4));
                if len >= 4 * MAP_ALIGN { assert_eq!(count, online.min(4)); }
            }
        }
    }
}

#[test]
fn file_pages_zero_gaps_and_copy_across_a_split() {
    for frame in [4096, 16384] {
        let lo = MAP_ALIGN - frame;
        let seg = ElfSegment { vaddr: lo + 7, offset: 3, filesz: frame + 5, memsz: frame * 4, ..Default::default() };
        let elf: Vec<_> = (0..seg.offset + seg.filesz).map(|i| (i % 251) as u8).collect();
        let mut pages = alloc::vec![0xff; 2 * frame as usize];
        for (i, dst) in pages.chunks_mut(frame as usize).enumerate() {
            // SAFETY: these two disjoint pages each intersect the file payload.
            unsafe { copy_frame(&elf, 0, &seg, lo + i as u64 * frame, dst.as_mut_ptr(), dst.len()); }
        }
        let end = 7 + seg.filesz as usize;
        assert_eq!(&pages[..7], &[0; 7]);
        assert_eq!(&pages[7..end], &elf[3..]);
        assert!(pages[end..].iter().all(|&b| b == 0));
    }
}

fn fill_pages(elf: &[u8], origin: u64, seg: &ElfSegment, lo: u64, leaves: &mut [(u64, bool)]) -> bool {
    const _: () = assert!(Board::LEAF == mm_heap::PAGE as u64);
    let frame = Board::LEAF;
    for (i, slot) in leaves.iter_mut().enumerate() {
        let page = lo + i as u64 * frame;
        let Some(pa) = mm_heap::alloc_frames(0) else { return false };
        *slot = (pa, true);
        let dst = mmu::phys_to_virt(pa) as *mut u8;
        // SAFETY: newly allocated frame, exclusively owned by this slice.
        unsafe { copy_frame(elf, origin, seg, page, dst, mm_heap::PAGE); }
        // The writer completes its PoU clean before publishing completion to the mapper.
        if seg.flags & PF_X != 0 { mmu::dcache_clean_pou_range(dst as u64, frame as usize); }
    }
    true
}

struct MapTask<'a> {
    elf: &'a [u8],
    seg: &'a ElfSegment,
    lo: u64,
    leaves: &'a mut [(u64, bool)],
    done: Arc<AtomicU32>,
}

extern "C" fn map_worker(arg: *mut u8) {
    // SAFETY: prepare_pages transfers this box once and waits for every worker,
    // even on OOM. Only the completion word outlives the borrowed slices.
    let MapTask { elf, seg, lo, leaves, done } = *unsafe { Box::from_raw(arg.cast::<MapTask>()) };
    prefer_big();
    let ok = fill_pages(elf, 0, seg, lo, leaves);
    done.store(if ok { 1 } else { 2 }, Release);
    sched_arm64::futex_wake(done.as_ptr(), 1);
}

fn prepare_pages(elf: &[u8], seg: &ElfSegment, lo: u64, file_hi: u64, mut leaves: &mut [(u64, bool)]) -> Result<(), &'static str> {
    let mut workers = [const { None }; MAP_CORES - 1];
    let mut ok = true;
    for (i, range) in map_slices(lo, file_hi, super::psci::online_count()).enumerate() {
        let (chunk, rest) = leaves.split_at_mut(((range.end - range.start) / Board::LEAF) as usize);
        if rest.is_empty() {
            ok = fill_pages(elf, 0, seg, range.start, chunk);
            break;
        }
        leaves = rest;
        let done = Arc::new(AtomicU32::new(0));
        let task = MapTask { elf, seg, lo: range.start, leaves: chunk, done: done.clone() };
        let task = match mm_heap::try_box(task) {
            Ok(task) => {
                let arg = Box::into_raw(task);
                if sched_arm64::spawn_kernel_thread(map_worker, arg.cast(), None).is_some() {
                    workers[i] = Some(done);
                    continue;
                }
                // SAFETY: no worker took the box.
                *unsafe { Box::from_raw(arg) }
            }
            Err(task) => task,
        };
        if !fill_pages(elf, 0, seg, task.lo, task.leaves) { ok = false; break; }
    }
    // No early return: SegmentPages may free partial allocations only after all
    // writes have stopped. The same join orders all cleans before the single IALLUIS.
    for done in workers.into_iter().flatten() {
        wait_until(&done, || done.load(Acquire) != 0);
        ok &= done.load(Acquire) == 1;
    }
    ok.then_some(()).ok_or("no frame for JIT image")
}

fn map_segment(elf: &[u8], seg: &ElfSegment, index: usize, image: Option<&DemandImage>) -> Result<ImageMapping, &'static str> {
    let leaf = Board::LEAF;
    let lo = seg.aligned_vaddr(leaf);
    let hi = (seg.vaddr + seg.memsz).next_multiple_of(leaf);
    let file_end = seg.vaddr + seg.filesz;
    let file_hi = if seg.filesz == 0 { lo } else { file_end.next_multiple_of(leaf) };
    let prot = PAL_PROT_READ | if seg.flags & PF_X != 0 { PAL_PROT_EXEC } else if seg.flags & PF_W != 0 { PAL_PROT_WRITE } else { 0 };
    let lazy = image.is_some() && seg.flags & PF_W == 0 && file_hi != lo;
    let eager_end = if lazy { lo } else { file_hi };
    let mut pages = SegmentPages::new(((eager_end - lo) / leaf) as usize).map_err(|_| "no memory for image pages")?;
    if eager_end != lo {
        if let Some(image) = image {
            let first = seg.offset as usize / BLOCK;
            let end = ((seg.offset + seg.filesz) as usize).div_ceil(BLOCK);
            let raw = image.read(first..end).map_err(|_| "cannot verify writable JIT segment")?;
            let local = ElfSegment { offset: seg.offset % BLOCK as u64, ..*seg };
            prepare_pages(&raw, &local, lo, file_hi, &mut pages.leaves)?;
        } else {
            prepare_pages(elf, seg, lo, file_hi, &mut pages.leaves)?;
        }
    }
    {
        let mut regions = lock_regions();
        if regions.iter().any(|r| r.base < hi && lo < r.base + r.len)
            || (eager_end..hi).step_by(leaf as usize).any(|p| Board::translate(p).is_some()) {
            return Err("JIT image overlaps an existing mapping");
        }
        regions.try_reserve(2).map_err(|_| "no memory for image reservation")?;
        if lazy {
            regions.push(Region { base: lo, len: file_hi - lo, kind: Kind::Lz4Image { segment: index, prot } });
            if hi > file_hi {
                regions.push(Region { base: file_hi, len: hi - file_hi, kind: Kind::Image(prot) });
            }
        } else {
            board::vm::map_pages_owned(lo, &pages.leaves, anon_flags(prot).unwrap()).map_err(|e| match e {
                HalError::AlreadyMapped => "JIT image overlaps an existing mapping", _ => "cannot map JIT image",
            })?;
            PageOwner::Image.mapped(pages.frames());
            pages.leaves.clear(); // The installed leaves own the frames.
            regions.push(Region { base: lo, len: hi - lo, kind: Kind::Image(prot) });
        }
    }
    Ok(ImageMapping { base: lo, mapped: hi - lo })
}

/// Initrd and eager launches measure the same unpacked ELF as the packer.
pub fn start_jit_host_from_bytes(elf: &[u8], sha256: [u8; 32], source: &str, splash: Splash) -> Result<u64, &'static str> {
    if sha256 != [0; 32] && Sha256::digest(elf) != sha256 { return Err("wrong JIT image digest"); }
    launch(elf, None, source, splash)
}

/// Whether the interfaces the image names are this kernel's. `elf` is all of it, or what was read
/// ahead of a paged one.
fn admit(elf: &[u8], image: Option<&DemandImage>, source: &str) -> Result<(), &'static str> {
    let len = image.map_or(elf.len(), |i| i.blocks.last().map_or(0, |b| b.entry.raw_off + b.entry.raw_len));
    // the section table and its names end the file, mostly in one block
    let mut tail: Option<(usize, Vec<u8>)> = None;
    let mut read = |off: usize, out: &mut [u8]| {
        if out.is_empty() { return off <= len; }
        let Some(end) = off.checked_add(out.len()) else { return false };
        if let Some(b) = elf.get(off..end) { out.copy_from_slice(b); return true; }
        let Some(image) = image else { return false };
        let blocks = off / BLOCK..end.div_ceil(BLOCK);
        let at = blocks.start * BLOCK;
        if tail.as_ref().is_none_or(|(base, raw)| off < *base || end > base + raw.len()) {
            tail = image.read(blocks).ok().map(|raw| (at, raw));
        }
        let Some((base, raw)) = &tail else { return false };
        raw.get(off - base..end - base).map(|b| out.copy_from_slice(b)).is_some()
    };
    KernelInterfaces::OWN.admit_image(len, &mut read).map_err(|why| {
        kprintln!("[jit] the JIT image from {} is not for this kernel: {:?}", source, why);
        "the JIT image is not for this kernel"
    })
}

fn launch(elf: &[u8], image: Option<Box<DemandImage>>, source: &str, splash: Splash) -> Result<u64, &'static str> {
    if HOST_TID_STATE
        .compare_exchange(HOST_TID_NONE, HOST_TID_STARTING, AcqRel, Acquire)
        .is_err()
    {
        return Err("resident JIT is already running");
    }
    /// Gives the slot back on a failed launch. Declared before `mappings`, so on an error
    /// return the partial `ImageMapping`s are unmapped (under `REGIONS`) before the slot frees.
    struct HostLaunchGuard(bool);
    impl Drop for HostLaunchGuard {
        fn drop(&mut self) {
            if self.0 {
                HOST_TID_STATE.store(HOST_TID_NONE, Release);
            }
        }
    }
    let mut launch_guard = HostLaunchGuard(true);
    prefer_big();
    admit(elf, image.as_deref(), source)?;
    let (parsed, sha256) = match &image {
        Some(i) => (i.parsed, i.root),
        None => (parse_jit_elf(elf)?, lz4_boot::elf_merkle_sha256(elf)),
    };
    let phoff = u64::from_le_bytes(elf[32..40].try_into().unwrap()) as usize;
    let entsize = u16::from_le_bytes(elf[54..56].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes(elf[56..58].try_into().unwrap()) as usize;
    let mut headers = Vec::<u64>::new();
    headers.try_reserve_exact(count * entsize / 8).map_err(|_| "no memory for program headers")?;
    for word in elf[phoff..phoff + count * entsize].chunks_exact(8) {
        headers.push(u64::from_le_bytes(word.try_into().unwrap()));
    }

    let mut mappings = Vec::new();
    mappings.try_reserve_exact(parsed.segment_count).map_err(|_| "no memory for image mappings")?;
    let mut eager_exec = false;
    for (index, seg) in parsed.segments().iter().enumerate() {
        splash.check_cancelled()?;
        // A flag is only a hint. Only complete file ranges in the verified
        // prefix may take the eager path, including after an allocation fallback.
        let demand = image.as_deref().filter(|_| seg.flags & lz4_boot::PF_MAKEPAD_HOT == 0
            || seg.offset + seg.filesz > elf.len() as u64);
        mappings.push(map_segment(elf, seg, index, demand)?);
        eager_exec |= demand.is_none() && seg.flags & PF_X != 0;
        if let Some(i) = demand.filter(|_| seg.flags & PF_W == 0) {
            let contains = |va| va >= seg.vaddr && va < seg.vaddr + seg.filesz;
            if contains(parsed.entry_va) {
                i.populate(index, parsed.entry_va, 4).map_err(|_| "cannot verify JIT entry")?;
            }
            if parsed.tls.filesz != 0 && contains(parsed.tls.vaddr) {
                i.populate(index, parsed.tls.vaddr, parsed.tls.filesz).map_err(|_| "cannot verify JIT TLS")?;
            }
        }
    }
    if eager_exec {
        mmu::icache_invalidate_all();
    }
    boot_prof::mark("map_done");
    splash.draw(milestone::RUNTIME, "Starting JIT runtime...");
    let base = parsed.segments().iter().map(|s| s.vaddr).min().unwrap();
    let end = parsed.segments().iter().map(|s| s.vaddr + s.memsz).max().unwrap();
    let mut table = mm_heap::try_box(pal_arm64::build()).map_err(|_| "no memory for JIT PAL")?;
    if image.is_some() { table.boot_notify = image_boot_notify; }
    table.jit_image_base = base;
    table.jit_image_len = end - base;
    table.jit_eh_frame_hdr_va = parsed.eh_frame_hdr_va;
    table.jit_eh_frame_hdr_len = parsed.eh_frame_hdr_len;
    table.jit_phdrs_va = headers.as_ptr() as u64;
    table.jit_phdrs_count = count as u32;
    table.jit_phdrs_entsize = entsize as u32;
    table.jit_image_sha256 = sha256;

    // Wait for parallel touch + PCIe BAR0/BAR1 discovery (if still running) right before launching
    // the app entry thread so `dho900_bridge` immediately sees Xilinx XDMA + Zynq FPGA BARs.
    boot_prof::mark("wait_ready_begin");
    #[cfg(not(feature = "board-apple"))]
    if !cfg!(feature = "board-virt") {
        super::dho900_hw::wait_ready();
    }
    boot_prof::mark("wait_ready_end");

    splash.check_cancelled()?;
    // SAFETY: the aligned ELF entry is in an executable segment, populated before spawn.
    let entry = unsafe { core::mem::transmute::<usize, extern "C" fn(*mut u8)>(parsed.entry_va as usize) };
    let tid = sched_arm64::spawn_jit_before_publish(entry, ptr::from_mut(&mut *table).cast(), JIT_STACK_MAX, true, &parsed.tls, || {
        if let Some(i) = image { *RESIDENT.lock() = Some(Box::leak(i)); }
        super::vectors::publish_jit_text(parsed.segments());
        *IMAGE_TLS.lock() = parsed.tls;
        #[cfg(not(feature = "board-apple"))]
        if !cfg!(feature = "board-virt") {
            super::dho900_display::release_to_userspace();
            super::dho900_hw::release_to_userspace();
        }
    }).ok_or("cannot create first JIT thread")?;
    boot_prof::mark("jit_thread_spawned");
    // The table, its aligned PHDRs and image pages belong to this resident until kexec.
    core::mem::forget(table);
    core::mem::forget(headers);
    for m in mappings { core::mem::forget(m); }
    launch_guard.0 = false;
    HOST_TID_STATE.store(tid, Release);
    kprintln!("[jit] {} at {:#x}, {} KiB, tid {}", source, parsed.entry_va, (end - base) >> 10, tid);
    Ok(tid)
}
