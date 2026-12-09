//! Store-backed resident ELF loading. Each watermark transfers an immutable prefix to the next stage.
use super::{boot_prof, mm_heap, mmu, pal_arm64, rk3399_sd, sched_arm64, Arm64};
use super::pal_arm64::{anon_flags, lock_regions, release_pages, staging, Kind, Region, EXT_IO_CHUNK, IMAGE_TLS};
use super::rk3399_boot::{with_store, StoreDev};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{ptr, slice, sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::{AcqRel, Acquire, Release}}};
use makepad_os_core::{
    abi::{CORE_PREF_PREFER_BIG, JIT_STACK_MAX, PAL_PROT_EXEC, PAL_PROT_READ, PAL_PROT_WRITE, SCHED_CLASS_NORMAL, VA_JIT_HOST_BASE, VA_JIT_HOST_END},
    elf::{ElfSegment, ParsedElf64, EM_AARCH64, PF_W, PF_X}, hal::HalError,
    lz4_boot::{self, Lz4BootHeader, MKPLZ4_BLOCK_ENTRY_LEN, MKPLZ4_HEADER_LEN},
    ota::{store_key, Sha256}, store::{KvChunk, KvReadCursor, Store, STORE_BLOCK_SIZE}, sync::IrqSpinLock,
};

const MAX_JIT_IMAGE_BYTES: u64 = 128 << 20;
type Image = Result<Vec<u8>, &'static str>;
static ABORT_PRELOAD: AtomicBool = AtomicBool::new(false);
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
    unsafe { drop(Arc::from_raw(arg)) };
    false
}

struct Pipeline {
    comp_ptr: *const u8, comp_len: usize, elf_ptr: *mut u8, elf_len: usize,
    hdr: Lz4BootHeader, table_end: usize,
    read_bytes: AtomicUsize, read_wake: AtomicU32,
    decoded_bytes: AtomicUsize, decode_wake: AtomicU32,
    cancel: &'static AtomicBool,
    abort: AtomicBool, decode_err: AtomicBool, hash_err: AtomicBool,
    decode_done: AtomicBool, hash_done: AtomicBool, done_wake: AtomicU32,
}

// SAFETY: reader and decoder are the sole writers of their buffers. Each writes only the next
// unpublished range. Acquire/Release watermarks protect all reads. run() joins both workers
// before either allocation can move, be reused by synchronous decode, or be freed.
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
            return Err(LoadError::Image("corrupt compressed JIT image"));
        }
        Ok(true)
    }
}

extern "C" fn decode(arg: *mut u8) {
    let p = unsafe { Arc::from_raw(arg.cast::<Pipeline>()) };
    prefer_big();
    // SAFETY: the complete validated table was published before spawn.
    let table = unsafe { slice::from_raw_parts(p.comp_ptr, p.table_end) };
    for e in lz4_boot::blocks(table, &p.hdr) {
        let end = e.comp_off + e.comp_len;
        wait_until(&p.read_wake, || p.read_bytes.load(Acquire) >= end || p.stopping());
        if p.stopping() { p.abort(); break; } // Wake a hasher waiting for this block.
        // SAFETY: the reader published this prefix. Validated output blocks partition elf in
        // order, and the hasher cannot access this block until the following Release store.
        let src = unsafe { slice::from_raw_parts(p.comp_ptr, end) };
        let dst = unsafe { slice::from_raw_parts_mut(p.elf_ptr.add(e.raw_off), e.raw_len) };
        if lz4_boot::decode_block(&e, src, dst).is_err() {
            p.decode_err.store(true, Release);
            p.abort();
            break;
        }
        p.decoded_bytes.store(e.raw_off + e.raw_len, Release);
        signal(&p.decode_wake);
    }
    boot_prof::mark("decode_done");
    p.decode_done.store(true, Release);
    signal(&p.done_wake);
}

extern "C" fn hash(arg: *mut u8) {
    let p = unsafe { Arc::from_raw(arg.cast::<Pipeline>()) };
    prefer_big();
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
    boot_prof::mark("sha_done");
    p.hash_done.store(true, Release);
    signal(&p.done_wake);
}

enum LoadError { Changed, Store(HalError), Image(&'static str) }
impl From<HalError> for LoadError { fn from(e: HalError) -> Self { Self::Store(e) } }

// with_store automatically recovers Corrupt. Defer that recovery until workers have joined.
fn read_store<T>(f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> {
    with_store(|s| Ok(f(s)))?
}

struct Reader { cur: KvReadCursor, comp: Vec<u8>, pos: usize, cancel: &'static AtomicBool }
impl Reader {
    fn new(cur: KvReadCursor, cancel: &'static AtomicBool) -> Result<Self, HalError> {
        let comp = staging(cur.len().next_multiple_of(STORE_BLOCK_SIZE))?;
        Ok(Self { cur, comp, pos: 0, cancel })
    }

    fn next(&mut self, store: &mut Store<'_, StoreDev>) -> Result<bool, HalError> {
        if self.cancel.load(Acquire) { return Err(HalError::Io); }
        let len = EXT_IO_CHUNK.min(self.comp.len() - self.pos);
        // SAFETY: only materialize the current unpublished chunk. A mutable slice of the
        // whole Vec would alias the decoder's immutable prefix. Neither Vec changes capacity.
        let dst = unsafe { slice::from_raw_parts_mut(self.comp.as_mut_ptr().add(self.pos), len) };
        match store.read_kv_chunk(&mut self.cur, dst)? {
            KvChunk::Data { off, n } if off == self.pos && n != 0 => { self.pos += n; Ok(true) }
            KvChunk::Changed => Ok(false),
            _ => Err(HalError::Corrupt),
        }
    }

    fn until(&mut self, end: usize, publish: impl Fn(usize)) -> Result<(), LoadError> {
        while self.pos < end {
            if !read_store(|s| self.next(s))? { return Err(LoadError::Changed); }
            publish(self.pos);
        }
        Ok(())
    }

    fn locked(store: &mut Store<'_, StoreDev>, key: &[u8], cancel: &'static AtomicBool) -> Result<Self, HalError> {
        let mut r = Self::new(store.open_kv_read(key)?, cancel)?;
        while r.pos < r.cur.len() {
            if !r.next(store)? { return Err(HalError::Corrupt); }
        }
        Ok(r)
    }
}

fn unpack(mut r: Reader, name: &str, parallel: bool) -> Result<Vec<u8>, LoadError> {
    let total = r.cur.len();
    r.until(total.min(EXT_IO_CHUNK), |_| {})?;
    if !lz4_boot::is_mkplz4(&r.comp[..r.pos]) {
        r.until(total, |_| {})?;
        boot_prof::mark("elf_read_done");
        r.comp.truncate(total);
        return Ok(r.comp);
    }

    // The block count is little-endian at byte 28 of the fixed MKPLZ401 header.
    if r.pos < MKPLZ4_HEADER_LEN { return Err(LoadError::Image("invalid compressed JIT header")); }
    let count = u32::from_le_bytes(r.comp[28..32].try_into().unwrap()) as usize;
    let table_end = MKPLZ4_HEADER_LEN + count * MKPLZ4_BLOCK_ENTRY_LEN;
    r.until(table_end.min(total), |_| {})?;
    let hdr = match lz4_boot::parse_header_prefix(&r.comp[..table_end.min(total)], total, MAX_JIT_IMAGE_BYTES) {
        Ok(h) => h,
        Err(_) => {
            r.until(total, |_| {})?; // A store CRC failure can recover even a damaged prefix.
            return Err(LoadError::Image("invalid compressed JIT header"));
        }
    };
    let elf_len = hdr.uncompressed_len as usize;
    if elf_len == 0 { return Err(LoadError::Image("empty compressed JIT image")); }
    let mut elf = staging(elf_len).map_err(|_| LoadError::Image("no memory for decompressed JIT"))?;
    let pipelined = parallel && Arc::new(Pipeline {
        comp_ptr: r.comp.as_mut_ptr(), comp_len: total, elf_ptr: elf.as_mut_ptr(), elf_len, hdr, table_end,
        read_bytes: r.pos.into(), read_wake: 0.into(), decoded_bytes: 0.into(), decode_wake: 0.into(),
        cancel: r.cancel, abort: false.into(), decode_err: false.into(), hash_err: false.into(),
        decode_done: false.into(), hash_done: false.into(), done_wake: 0.into(),
    }).run(&mut r)?;
    if !pipelined {
        r.until(total, |_| {})?;
        boot_prof::mark("elf_read_done");
        let src = &r.comp[..total];
        let mut sha = Sha256::new();
        for e in lz4_boot::blocks(src, &hdr) {
            if r.cancel.load(Acquire) { return Err(LoadError::Image(CANCELLED)); }
            let dst = &mut elf[e.raw_off..e.raw_off + e.raw_len];
            lz4_boot::decode_block(&e, src, dst).map_err(|_| LoadError::Image("corrupt compressed JIT image"))?;
            sha.update(dst);
        }
        if sha.finalize() != hdr.payload_sha256 { return Err(LoadError::Image("corrupt compressed JIT image")); }
        boot_prof::mark("decode_done");
        boot_prof::mark("sha_done");
    }
    kprintln!("[jit] decompressed {} ({} KiB -> {} KiB)", name, total >> 10, elf_len >> 10);
    Ok(elf)
}

fn load_elf_from_store(key: &[u8], cancel: &'static AtomicBool) -> Image {
    boot_prof::mark("jit_load_begin");
    prefer_big();
    let name = store_key(key).ok_or("invalid JIT store key")?;
    let mut serial = false;
    let mut recovered = false;
    loop {
        if cancel.load(Acquire) { return Err(CANCELLED); }
        let reader = if serial { read_store(|s| Reader::locked(s, key, cancel)) }
            else { read_store(|s| s.open_kv_read(key)).and_then(|cur| Reader::new(cur, cancel)) };
        let image = reader.map_err(LoadError::Store).and_then(|r| unpack(r, name, !serial));
        if cancel.load(Acquire) { return Err(CANCELLED); }
        match image {
            Ok(elf) => return Ok(elf),
            Err(LoadError::Changed) => serial = true,
            Err(LoadError::Store(HalError::Corrupt)) if !recovered &&
                with_store(rk3399_sd::recover_store_corrupt).map_err(|_| "cannot recover JIT store")? => {
                recovered = true;
                serial = true;
            }
            Err(LoadError::Store(HalError::NotFound)) => return Err("JIT image absent"),
            Err(LoadError::Store(HalError::OutOfMemory)) => return Err("no memory for JIT image"),
            Err(LoadError::Store(_)) => return Err("cannot read JIT image"),
            Err(LoadError::Image(msg)) => return Err(msg),
        }
    }
}

struct PreloadState { key: &'static [u8], result: IrqSpinLock<Option<Image>, Arm64>, done: AtomicU32 }
pub(super) struct Preload(Arc<PreloadState>);

extern "C" fn preload_entry(arg: *mut u8) {
    let state = unsafe { Arc::from_raw(arg.cast::<PreloadState>()) };
    let result = load_elf_from_store(state.key, &ABORT_PRELOAD);
    *state.result.lock() = Some(result);
    signal(&state.done);
    PRELOAD_RUNNING.store(false, Release);
}

pub(super) fn spawn_preload(key: &'static [u8]) -> Option<Preload> {
    // The boot responder owns spawn and cancellation. Publish before the worker can finish.
    ABORT_PRELOAD.store(false, Release);
    let state = Arc::new(PreloadState { key, result: IrqSpinLock::new(None), done: 0.into() });
    PRELOAD_RUNNING.store(true, Release);
    if spawn(&state, preload_entry) { return Some(Preload(state)); }
    PRELOAD_RUNNING.store(false, Release);
    None
}

pub(super) fn abort_preload() {
    ABORT_PRELOAD.store(true, Release);
    // A reader finishes its current transfer, wakes both stages and joins them. For the
    // crash-recovery path, kexec itself drains STORE, parks the cores and quiesces DMA.
    let watchdog = makepad_os_rk3399_soc::tsadc_pwm_wdt::Watchdog::new(super::rk3399_boot::soc_mmio());
    let deadline = super::timer::monotonic_ns().saturating_add(3_000_000_000);
    while PRELOAD_RUNNING.load(Acquire) && !super::pstore_console::faulted() && super::timer::monotonic_ns() < deadline {
        watchdog.kick();
        sched_arm64::yield_now();
    }
}

impl Preload {
    pub(super) fn finish(self) -> Image {
        wait_until(&self.0.done, || self.0.done.load(Acquire) != 0);
        if ABORT_PRELOAD.load(Acquire) { return Err(CANCELLED); }
        self.0.result.lock().take().unwrap()
    }
}

pub fn start_jit_host_from_store(key: &[u8]) -> Result<u64, &'static str> {
    static NEVER_CANCEL: AtomicBool = AtomicBool::new(false);
    let name = store_key(key).ok_or("invalid JIT store key")?;
    start_jit_host_from_bytes(&load_elf_from_store(key, &NEVER_CANCEL)?, name)
}

/// The resident JIT host: `HOST_TID_NONE`, `HOST_TID_STARTING` while one launch owns the slot,
/// then its first thread's id. Lockless, so no lock is held across the launch's waits.
const HOST_TID_NONE: u64 = 0;
const HOST_TID_STARTING: u64 = u64::MAX;
static HOST_TID_STATE: AtomicU64 = AtomicU64::new(HOST_TID_NONE);

// Private until the first thread is published. Drop rolls back only mappings made
// by this attempt. Collisions with an early identity block must never unmap it.
struct ImageMapping {
    base: u64,
    mapped: u64,
}

impl Drop for ImageMapping {
    fn drop(&mut self) {
        let mut regions = lock_regions();
        release_pages(self.base, self.mapped);
        regions.retain(|r| !(r.base == self.base && matches!(r.kind, Kind::Image(_))));
    }
}

// Before the batch is installed these frames belong to the loader, including a partial
// allocation on OOM. Only the base leaf of each allocator frame carries ownership.
struct SegmentPages { leaves: Vec<(u64, bool)> }
impl Drop for SegmentPages {
    fn drop(&mut self) {
        for &(pa, owned) in &self.leaves {
            if owned { mm_heap::free_frames(pa, 0); }
        }
    }
}

fn map_segment(elf: &[u8], seg: &ElfSegment) -> Result<ImageMapping, &'static str> {
    let leaf = mmu::PAGE_SIZE;
    let frame = mm_heap::PAGE as u64;
    let lo = seg.aligned_vaddr(leaf);
    let hi = (seg.vaddr + seg.memsz).next_multiple_of(leaf);
    let file_end = seg.vaddr + seg.filesz;
    let file_hi = if seg.filesz == 0 { lo } else { file_end.next_multiple_of(leaf) };
    let prot = PAL_PROT_READ | if seg.flags & PF_X != 0 { PAL_PROT_EXEC } else if seg.flags & PF_W != 0 { PAL_PROT_WRITE } else { 0 };
    let flags = anon_flags(prot).unwrap();
    let mut pages = SegmentPages { leaves: Vec::new() };
    pages.leaves.try_reserve_exact(((file_hi - lo) / leaf) as usize).map_err(|_| "no memory for image pages")?;
    for page in (lo..file_hi).step_by(frame as usize) {
        let pa = mm_heap::alloc_frames(0).ok_or("no frame for JIT image")?;
        let dst = mmu::phys_to_virt(pa) as *mut u8;
        let start = page.max(seg.vaddr);
        let head = (start - page) as usize;
        let n = (file_end.min(page + frame) - start) as usize;
        // SAFETY: this new frame is exclusive. The parser bounds the file range. Only
        // head and tail gaps need zeroing, the copy initializes all bytes between them.
        unsafe {
            if head != 0 { ptr::write_bytes(dst, 0, head); }
            ptr::copy_nonoverlapping(elf.as_ptr().add((seg.offset + (start - seg.vaddr)) as usize), dst.add(head), n);
            let tail = frame as usize - head - n;
            if tail != 0 { ptr::write_bytes(dst.add(head + n), 0, tail); }
        }
        // PT_LOAD permissions change on 4 KiB boundaries even with a 16 KiB allocator.
        for off in (0..frame.min(file_hi - page)).step_by(leaf as usize) {
            pages.leaves.push((pa + off, off == 0));
        }
    }
    {
        let mut regions = lock_regions();
        if regions.iter().any(|r| r.base < hi && lo < r.base + r.len)
            || (file_hi..hi).step_by(leaf as usize).any(|p| mmu::translate(p).is_some()) {
            return Err("JIT image overlaps an existing mapping");
        }
        regions.try_reserve(1).map_err(|_| "no memory for image reservation")?;
        mmu::map_pages_owned(lo, &pages.leaves, flags).map_err(|e| match e {
            HalError::AlreadyMapped => "JIT image overlaps an existing mapping", _ => "cannot map JIT image",
        })?;
        regions.push(Region { base: lo, len: hi - lo, kind: Kind::Image(prot) });
    }
    if flags.executable() {
        for &(pa, owned) in &pages.leaves {
            if owned { mmu::dcache_clean_pou_range(mmu::phys_to_virt(pa), frame as usize); }
        }
    }
    let mapped = pages.leaves.len() as u64 * leaf;
    pages.leaves.clear(); // The installed leaves own the frames.
    Ok(ImageMapping { base: lo, mapped })
}

pub fn start_jit_host_from_bytes(elf: &[u8], source: &str) -> Result<u64, &'static str> {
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
    let parsed = ParsedElf64::parse_in_range(elf, EM_AARCH64, VA_JIT_HOST_BASE, VA_JIT_HOST_END)
        .map_err(|_| "invalid static AArch64 JIT image")?;
    if parsed.entry_va & 3 != 0 { return Err("unaligned AArch64 entry"); }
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
    for seg in parsed.segments() {
        mappings.push(map_segment(elf, seg)?);
    }
    if parsed.segments().iter().any(|s| s.flags & PF_X != 0) {
        mmu::icache_invalidate_all();
    }
    boot_prof::mark("map_done");
    let base = parsed.segments().iter().map(|s| s.vaddr).min().unwrap();
    let end = parsed.segments().iter().map(|s| s.vaddr + s.memsz).max().unwrap();
    let mut table = Box::new(pal_arm64::build());
    table.jit_image_base = base;
    table.jit_image_len = end - base;
    table.jit_eh_frame_hdr_va = parsed.eh_frame_hdr_va;
    table.jit_eh_frame_hdr_len = parsed.eh_frame_hdr_len;
    table.jit_phdrs_va = headers.as_ptr() as u64;
    table.jit_phdrs_count = count as u32;
    table.jit_phdrs_entsize = entsize as u32;
    // Wait for parallel touch + PCIe BAR0/BAR1 discovery (if still running) right before launching
    // the app entry thread so `dho900_bridge` immediately sees Xilinx XDMA + Zynq FPGA BARs.
    boot_prof::mark("wait_ready_begin");
    super::dho900_hw::wait_ready();
    boot_prof::mark("wait_ready_end");

    let entry = unsafe { core::mem::transmute::<usize, extern "C" fn(*mut u8)>(parsed.entry_va as usize) };
    let tid = sched_arm64::spawn_jit_before_publish(entry, ptr::from_mut(&mut *table).cast(), JIT_STACK_MAX, true, &parsed.tls, || {
        *IMAGE_TLS.lock() = parsed.tls;
        super::dho900_display::release_to_userspace();
        super::dho900_hw::release_to_userspace();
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
