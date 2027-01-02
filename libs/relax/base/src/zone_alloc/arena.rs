use super::arenas_closed;
use crate::CachePadded;
use std::alloc::Layout;
use std::cell::{Cell, UnsafeCell};
use std::marker::PhantomData;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};

/// A chunk holds one thread's blocks of one size class. The web target's linear memory takes
/// 512 KB chunks: every thread keeps a current chunk per class, and at 2 MB the program's few
/// threads committed 1.5 GB of the 2 GB for 250 MB live (a game in the trace host).
pub const CHUNK: usize = if WEB_AT != 0 { 512 << 10 } else { 2 << 20 };
const MAX_SHIFT: usize = 18; // 16 B .. 256 KB; >256 KB gets an exclusive mapping
                             // Size classes. The burst arena keeps powers of two. The compiler arena holds its blocks for a
                             // long time, so rounding every one up to a power of two would waste a quarter of its pages:
                             // it has 16-byte steps up to 128 B, then four steps per doubling (at most 25% above the
                             // request, 12% on average). Strides that are not powers of two only guarantee 16-byte alignment,
                             // so a request aligned wider than that takes the power-of-two class.
const CLASSES: usize = 8 + 4 * (MAX_SHIFT - 7);
const fn class_size(c: usize) -> usize {
    if c < 8 {
        (c + 1) * 16
    } else {
        let b = 7 + (c - 8) / 4;
        (1 << b) + ((c - 8) % 4 + 1) * ((1 << b) / 4)
    }
}
/// The smallest class whose size is at least `need` (16 <= need <= 256 KB).
#[inline(always)]
fn class_for(need: usize) -> usize {
    if need <= SMALL_MAX {
        SMALL_CLASS[(need + 15) >> 4] as usize
    } else {
        class_calc(need)
    }
}
const fn class_calc(need: usize) -> usize {
    if need <= 128 {
        (if need < 16 { 16 } else { need } + 15) / 16 - 1
    } else {
        let b = (usize::BITS - 1 - (need - 1).leading_zeros()) as usize;
        let p = 1usize << b;
        let step = p / 4;
        8 + (b - 7) * 4 + (need - p + step - 1) / step - 1
    }
}
/// `class_for` up to 4 KB by 16-byte granule: every class size there is a multiple of 16, so
/// the class depends only on the granule count (one load instead of the log2 arithmetic).
const SMALL_MAX: usize = 4096;
const SMALL_CLASS: [u8; SMALL_MAX / 16 + 1] = {
    let mut t = [0u8; SMALL_MAX / 16 + 1];
    let mut g = 0;
    while g <= SMALL_MAX / 16 {
        t[g] = class_calc(g * 16) as u8;
        g += 1;
    }
    t
};

/// The burst arena's class of a small request, by the same granules: the power of two it rounds to.
const BURST_CLASS: [u8; SMALL_MAX / 16 + 1] = {
    let mut t = [0u8; SMALL_MAX / 16 + 1];
    let mut g = 1;
    while g <= SMALL_MAX / 16 {
        t[g] = class_calc((g * 16).next_power_of_two()) as u8;
        g += 1;
    }
    t
};

// The reservation of one region of an arena: a domain heap whose region is full reserves another
// (`grow`), so a heap's address space runs out only with the process's.
#[cfg(all(target_pointer_width = "64", not(target_os = "android")))]
const PLATFORM_MAX_ORDER: usize = 15; // 64 GB of virtual address space, not resident memory
// Android arm64 kernels give a process 39 bits of address space (512 GB) and ART reserves its
// own share: at 64 GB per arena the phone WM ran out after six domains ('reserving domain heap'
// for the next app opened). 8 GB each leaves room for dozens.
#[cfg(all(target_pointer_width = "64", target_os = "android"))]
const PLATFORM_MAX_ORDER: usize = 12;
#[cfg(not(target_pointer_width = "64"))]
const PLATFORM_MAX_ORDER: usize = 7; // 256 MB on 32-bit
// The web target's linear memory (zone_alloc/web.rs): 2 GB (4096 chunks of 512 KB) at a fixed
// address inside one 4 GB window, so a pointer's low 32 bits are its wasm address.
const MAX_ORDER: usize = if WEB_AT != 0 { 12 } else { PLATFORM_MAX_ORDER };
const N: usize = 1 << MAX_ORDER;
const RESERVE: usize = N * CHUNK;
const NONE: usize = usize::MAX;
// Compatible with 4/16/64 KB OS pages and Windows allocation granularity.
const PAGE: usize = 64 << 10;
/// What a small chunk commits at first (a slot of any class fits). Windows charges a committed page
/// whether or not it is ever touched, and a thread has one chunk per size class it has used: a
/// program's threads hold many chunks they barely touch. A chunk carved past this commits the rest
/// at once: at most one more call per chunk. Elsewhere only touched pages count, so a chunk commits
/// whole.
const FIRST_COMMIT: usize = if cfg!(windows) { 1 << MAX_SHIFT } else { CHUNK };
// A warm chunk was never carved past its first commit, so it serves any class as it is.
const _: () = assert!(WARM_TOUCHED_MAX <= FIRST_COMMIT);

/// Slow-path event counts (relaxed; the fast paths count nothing): contended lock acquisitions,
/// scheduler yields while waiting, commits, decommits, partial-list pushes and pops.
/// Each thread counts on its own stripe's line.
static EVENTS: [CachePadded<[AtomicUsize; 9]>; STRIPES] = [const { CachePadded::new([const { AtomicUsize::new(0) }; 9]) }; STRIPES];
// contended acquisitions by lock: 0 chunk state, 1 pool, 2 warm list, 3 partial list
const E_YIELD: usize = 4;
const E_COMMIT: usize = 5;
const E_DECOMMIT: usize = 6;
const E_PUSH: usize = 7;
const E_POP: usize = 8;
pub fn events() -> [usize; 9] {
    std::array::from_fn(|i| EVENTS.iter().map(|e| e[i].load(Ordering::Relaxed)).sum())
}
fn event(i: usize) {
    EVENTS[stripe()][i].fetch_add(1, Ordering::Relaxed);
}

/// The shared lists of an arena are cut into this many stripes, each with a lock on its own cache
/// line. A thread starts at its own stripe and goes on to the others before it takes fresh pages,
/// so what one stripe holds free serves every thread.
const STRIPES: usize = 16;
/// The calling thread's stripe.
fn stripe() -> usize {
    thread_slot() % STRIPES
}
/// One bit per stripe, changed only under that stripe's lock. Read without a lock it is a hint: a
/// stripe found through it is looked at again under its lock, and one missed serves the next call.
#[repr(transparent)]
struct StripeSet(AtomicU16);
const _: () = assert!(STRIPES == u16::BITS as usize);
impl StripeSet {
    fn set(&self, k: usize, on: bool) {
        if on {
            self.0.fetch_or(1 << k, Ordering::Relaxed);
        } else {
            self.0.fetch_and(!(1 << k), Ordering::Relaxed);
        }
    }
    fn get(&self) -> u16 {
        self.0.load(Ordering::Relaxed)
    }
}
/// The stripes of `set`, the calling thread's own first.
fn stripes_from_own(set: u16) -> impl Iterator<Item = usize> {
    let own = if set == 0 { 0 } else { stripe() };
    let mut left = set.rotate_right(own as u32);
    std::iter::from_fn(move || {
        if left == 0 {
            return None;
        }
        let k = left.trailing_zeros() as usize;
        left &= left - 1;
        Some((own + k) % STRIPES)
    })
}

/// Warm chunks: emptied small-class chunks kept committed for reuse (see the module doc).
/// At most WARM_MAX of them, touched bytes summed at most WARM_BYTES_MAX; a chunk that had
/// more than WARM_TOUCHED_MAX touched is decommitted as before.
const WARM_MAX: usize = 256;
const WARM_TOUCHED_MAX: usize = 256 << 10;
const WARM_BYTES_MAX: usize = 32 << 20;
// A worker can reuse a fully carved burst unit. The indices are into DEFAULT
// and are published only after the last block is freed. Shards stay visible
// to the thread trimming the process, including after a worker exits.
const BURST_WARM_TOUCHED_MAX: usize = CHUNK;
const BURST_WARM_SUB_TOUCHED_MAX: usize = SUB_CHUNK;
const THREAD_WARM_MAX: usize = 16;

struct BurstWarm {
    chunks: [(usize, usize); THREAD_WARM_MAX],
    subs: [usize; 32],
    chunk_len: usize,
    sub_len: usize,
    bytes: usize,
    limit: Option<usize>,
}
impl BurstWarm {
    const EMPTY: Self = Self {
        chunks: [(0, 0); THREAD_WARM_MAX], subs: [0; 32],
        chunk_len: 0, sub_len: 0, bytes: 0, limit: None,
    };
    fn fits(&mut self, bytes: usize) -> bool {
        self.bytes + bytes <= *self.limit.get_or_insert_with(burst_warm_limit)
    }
    fn put_chunk(&mut self, index: usize, committed: usize) -> bool {
        if self.chunk_len == self.chunks.len() || !self.fits(committed) {
            return false;
        }
        self.chunks[self.chunk_len] = (index, committed);
        self.chunk_len += 1;
        self.bytes += committed;
        true
    }
    fn take_chunk(&mut self) -> Option<usize> {
        self.chunk_len = self.chunk_len.checked_sub(1)?;
        let (index, committed) = self.chunks[self.chunk_len];
        self.bytes -= committed;
        Some(index)
    }
    fn put_sub(&mut self, index: usize) -> bool {
        if self.sub_len == self.subs.len() || !self.fits(SUB_CHUNK) {
            return false;
        }
        self.subs[self.sub_len] = index;
        self.sub_len += 1;
        self.bytes += SUB_CHUNK;
        true
    }
    fn take_sub(&mut self) -> Option<usize> {
        self.sub_len = self.sub_len.checked_sub(1)?;
        self.bytes -= SUB_CHUNK;
        Some(self.subs[self.sub_len])
    }
}
type BurstWarmSlot = CachePadded<Mutex<BurstWarm, 2>>;
static BURST_WARM: [BurstWarmSlot; 64] = [const { BurstWarmSlot::new(Mutex::new(BurstWarm::EMPTY)) }; 64];
static BURST_NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static BURST_SLOT: Cell<usize> = const { Cell::new(NONE) };
}
fn burst_warm_slot() -> &'static Mutex<BurstWarm, 2> {
    &BURST_WARM[thread_slot()]
}
/// Threads take the slots in turn.
#[inline]
fn thread_slot() -> usize {
    BURST_SLOT.try_with(|slot| {
        let i = slot.get();
        if i != NONE {
            return i;
        }
        let i = BURST_NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % BURST_WARM.len();
        slot.set(i);
        i
    }).unwrap_or(0)
}

fn burst_warm_limit() -> usize {
    // The global allocator can be on the stack. Read the environment without allocating.
    #[cfg(unix)]
    let mb = unsafe {
        extern "C" { fn getenv(name: *const core::ffi::c_char) -> *mut core::ffi::c_char; }
        let p = getenv(c"RELAX_BURST_WARM_MB".as_ptr());
        if p.is_null() { None } else { std::ffi::CStr::from_ptr(p).to_str().ok().and_then(|v| v.parse::<usize>().ok()) }
    };
    #[cfg(windows)]
    let mb = {
        let name = b"RELAX_BURST_WARM_MB\0".map(u16::from);
        let mut buf = [0u16; 32];
        let n = unsafe { relax_session::win32::GetEnvironmentVariableW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        let digits = buf.map(|c| u8::try_from(c).unwrap_or(0xff));
        digits.get(..n).and_then(|v| std::str::from_utf8(v).ok()).and_then(|v| v.parse::<usize>().ok())
    };
    mb.map_or_else(|| (crate::stack::physical_memory() / 1024).clamp(2 << 20, 32 << 20), |n| n.saturating_mul(1 << 20))
}

/// Warm large runs: a freed large block's run (one exclusive allocation,
/// above the small classes) stays committed for the next large block of as many chunks, instead
/// of being decommitted and faulted in again. A program that builds a large Vec each frame (a large app:
/// `collect_lm_movers`, 230 KB a frame by `push`) otherwise paid a commit, a decommit and a page
/// fault per 4 KB on every growth step, every frame (~350 faults a frame; the system heap keeps
/// such memory). Bounded like the small warm list; runs above WARM_LARGE_ONE_MAX go back at once.
const WARM_LARGE_MAX: usize = 64;
const WARM_LARGE_ONE_MAX: usize = 8 << 20;
const WARM_LARGE_BYTES_MAX: usize = 32 << 20;
/// An emptied chunk of a thread that was carved beyond this goes back to the shared state at once
/// (the warm list or the OS); a lighter one stays the thread's for its next block.
const OWNED_KEEP_MAX: usize = 32 << 10;
/// A thread's current chunk of a program heap carved at least this far may give its whole free
/// granules back while attached (`owned_tick`).
const OWNED_TRIM_MIN: usize = 256 << 10;
/// A warm stripe with less room than this counts as full.
const WARM_ROOM_MIN: usize = 4 << 10;
/// The warm units of one kind, `BYTES` touched bytes at most. A stripe holds its share of the
/// bounds; one without room passes a unit on to the next, so one thread can fill them all.
#[repr(C)]
struct Warm<const BYTES: usize> {
    /// The stripes that hold a unit, and those out of entries or room (`is_full`).
    stocked: CachePadded<StripeSet>,
    full: CachePadded<StripeSet>,
    shards: [CachePadded<Mutex<WarmShard, 2>>; STRIPES],
}
struct WarmShard {
    runs: [(usize, usize); WARM_MAX / STRIPES], // (unit index, touched bytes)
    len: usize,
    bytes: usize,
}
const _: () = assert!(WARM_MAX % STRIPES == 0 && WARM_TOUCHED_MAX <= WARM_BYTES_MAX / STRIPES);
impl<const BYTES: usize> Warm<BYTES> {
    fn is_full(w: &WarmShard) -> bool {
        w.len == w.runs.len() || w.bytes + WARM_ROOM_MIN > BYTES / STRIPES
    }
    fn take(&self) -> Option<usize> {
        for k in stripes_from_own(self.stocked.get()) {
            let mut w = lock(&self.shards[k]);
            if w.len == 0 {
                continue;
            }
            let was_full = Self::is_full(&w);
            w.len -= 1;
            let (i, touched) = w.runs[w.len];
            w.bytes -= touched;
            if w.len == 0 {
                self.stocked.set(k, false);
            }
            if was_full && !Self::is_full(&w) {
                self.full.set(k, false);
            }
            return Some(i);
        }
        None
    }
    /// False: no stripe has room, the unit is still the caller's.
    fn put(&self, index: usize, touched: usize) -> bool {
        debug_assert!(touched <= BYTES / STRIPES);
        for k in stripes_from_own(!self.full.get()) {
            let mut w = lock(&self.shards[k]);
            // (a unit may not fit where the stripe is not full)
            if w.len == w.runs.len() || w.bytes + touched > BYTES / STRIPES {
                continue;
            }
            let n = w.len;
            w.runs[n] = (index, touched);
            w.len += 1;
            w.bytes += touched;
            if n == 0 {
                self.stocked.set(k, true);
            }
            if Self::is_full(&w) {
                self.full.set(k, true);
            }
            return true;
        }
        false
    }
}
/// The warm large runs: (chunk index, committed bytes, chunks). The size is kept here so a take
/// never locks a chunk while holding this list (a release holds its chunk, then takes the list).
struct WarmLarge {
    runs: [(usize, usize, usize); WARM_LARGE_MAX],
    len: usize,
    bytes: usize,
}

/// A thread's current chunk for one class: attached to the thread until it hands it back.
#[derive(Clone, Copy)]
struct Current {
    index: usize,
}
const NO_CURRENT: Current = Current { index: NONE };
/// Slot size of every class, as a table (`class_size` is a chain of branches).
const STRIDE: [usize; CLASSES] = {
    let mut t = [0; CLASSES];
    let mut i = 0;
    while i < CLASSES {
        t[i] = class_size(i);
        i += 1;
    }
    t
};
/// Compiler arena: bumped by every trim. A thread whose current chunks predate the last trim
/// hands them all back on its next allocation slow path (`alloc_slow`), so the trim after that
/// can release their free pages: a busy thread (the owner, the UI thread, an O3 worker) never
/// goes idle and would otherwise keep its chunks attached, out of every trim's reach, and the
/// frees other threads queued on them unapplied. At most one hand-back per thread per trim.
static HAND_BACK: AtomicU64 = AtomicU64::new(0);
thread_local! {
    /// The `HAND_BACK` epoch this thread's current chunks were last handed back at.
    static HAND_SEEN: Cell<u64> = const { Cell::new(0) };
    /// This thread takes only fresh chunks, never ones listed with free slots (`fresh_chunks`).
    static FRESH: Cell<bool> = const { Cell::new(false) };
    /// The open scratch scopes that route this thread's blocks, and those a `copy_out` suspended:
    /// a scope that ends leaves whichever count holds it.
    static DEPTH: Cell<usize> = const { Cell::new(0) };
    static SUSPENDED: Cell<usize> = const { Cell::new(0) };
    static CURRENT: Cell<[Current; CLASSES]> = const { Cell::new([NO_CURRENT; CLASSES]) };
    /// The thread's TLS destructors have started: its chunks are handed back and it takes no new
    /// ones (compiler arena); it allocates one slot at a time from the shared lists.
    static EXITED: Cell<bool> = const { Cell::new(false) };
    /// This thread has a destructor registered that hands its chunks back when it ends.
    static EXIT_REGISTERED: Cell<bool> = const { Cell::new(false) };
    static EXIT_GUARD: ExitGuard = const { ExitGuard };
    /// Armed when the thread enters a domain arena: hands the chunks it holds there back when
    /// the thread ends (`DomainExitGuard`).
    static DOMAIN_EXIT_GUARD: DomainExitGuard = const { DomainExitGuard };
    /// The domain arena this thread is inside and its chunk cache of it (`DomainTls`).
    static DOMAIN: DomainTls = const {
        DomainTls { arena: Cell::new(std::ptr::null()), id: Cell::new(0), current: Cell::new([NO_CURRENT; CLASSES]), pass: Cell::new(0), quiet: AtomicU8::new(QUIET_RUNNING) }
    };
}

/// The domain arena a thread is inside (`enter_domain`; null: none) and the thread's current
/// chunk per class of it. One destructor-free thread-local, so the program allocator's fast path
/// reads it with one thread-pointer-relative access and no lazy-init check. `id` is the arena's
/// (ids are never reused): a free into another arena compares it, so a stale record can never
/// match a new arena allocated at a dropped one's address. Entering another arena hands these
/// chunks back first.
struct DomainTls {
    arena: Cell<*const Arena>,
    id: Cell<usize>,
    current: Cell<[Current; CLASSES]>,
    /// The trim epoch of the thread's last pass over all its current chunks (`owner_pass`)
    pass: Cell<usize>,
    /// Whether the thread is blocked in a wait (`domain_wait` .. `domain_wait_done`) and so does
    /// not touch its current chunks: QUIET_WAITING lets the monitor take one (QUIET_SETTLING) and
    /// settle it for the owner (`densify`); the owner, waking, waits until it is handed back.
    quiet: AtomicU8,
}
/// The address of the calling thread's `DomainTls::quiet` (0: its thread-locals are gone).
fn quiet_here() -> usize {
    DOMAIN.try_with(|t| &t.quiet as *const AtomicU8 as usize).unwrap_or(0)
}
const QUIET_RUNNING: u8 = 0;
const QUIET_WAITING: u8 = 1;
const QUIET_SETTLING: u8 = 2;
/// The claim on the current chunks of an owner blocked in a wait: it does not touch them until this
/// drops (`domain_wait_done` waits for it).
struct Settling<'a>(&'a AtomicU8);
impl Drop for Settling<'_> {
    fn drop(&mut self) {
        self.0.store(QUIET_WAITING, Ordering::Release);
    }
}
/// The calling thread's `DomainTls`. A const thread-local without drop glue cannot fail.
#[inline(always)]
fn domain_tls() -> &'static DomainTls {
    match DOMAIN.try_with(|t| t as *const DomainTls) {
        Ok(t) => unsafe { &*t },
        Err(_) => std::process::abort(),
    }
}

/// x86-64 Linux: `DOMAIN`'s offset from the thread pointer. The executable's static TLS sits at
/// the same offset on every thread (the JIT's own block cell relies on it too, os/tls.rs). The
/// compiled `try_with` is the general-dynamic model: a `__tls_get_addr` call that the linker
/// relaxes to fs:0 + offset, but the argument registers it would clobber stay saved around it;
/// the program allocator's fast paths read fs:0 + this offset instead and save nothing.
/// The arm64 MakepadOS image needs none of this: it is built with `relocation-model=static`, so
/// `try_with` is the local-exec model there (`mrs tpidr_el0` and two adds, no call and no frame),
/// and a slot or an offset to read would only be one load more.
/// Not under Relax: its thread-local blocks are allocated per thread, at no fixed offset from
/// the thread pointer.
#[cfg(all(target_os = "linux", target_arch = "x86_64", not(relax)))]
static DOMAIN_OFFSET: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(target_os = "linux", target_arch = "x86_64", not(relax)))]
#[inline(always)]
fn thread_pointer() -> usize {
    let tp: usize;
    // fs:0 holds the thread pointer itself (x86-64 TLS ABI)
    unsafe { std::arch::asm!("mov {}, qword ptr fs:[0]", out(reg) tp, options(pure, readonly, nostack, preserves_flags)) };
    tp
}
/// macOS arm64: `DOMAIN` is a thread-local variable whose address comes from a call through its
/// descriptor (`_tlv_get_addr`: a `blr` per alloc and free, and a frame around it). The program
/// allocator's fast paths read a pthread TSD slot instead (tpidrro_el0[key], the read the JIT's own
/// thread-local block uses, os/tls.rs), which holds the address of the thread's `DOMAIN`: three
/// instructions and no call. A null slot (the thread's first program allocation, or its
/// thread-local destructors have started) takes the cold path, which reads `DOMAIN` the ordinary
/// way and fills the slot. `SLOT_GUARD`'s destructor clears the slot in the thread's thread-local
/// destructor round, before the thread-local storage it points into is released.
#[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
static DOMAIN_KEY: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
extern "C" {
    fn pthread_key_create(key: *mut usize, dtor: Option<extern "C" fn(*mut u8)>) -> i32;
    fn pthread_getspecific(key: usize) -> *mut u8;
    fn pthread_setspecific(key: usize, v: *const u8) -> i32;
}
#[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
struct SlotGuard;
#[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
impl Drop for SlotGuard {
    fn drop(&mut self) {
        unsafe { pthread_setspecific(DOMAIN_KEY.load(Ordering::Relaxed), std::ptr::null()) };
    }
}
#[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
thread_local! {
    static SLOT_GUARD: SlotGuard = const { SlotGuard };
}
/// The calling thread's TSD slot `key` (macOS: tpidrro_el0 is the slot array, its low 3 bits the
/// cpu number).
#[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
#[inline(always)]
fn tsd_slot(key: usize) -> usize {
    let v: usize;
    unsafe {
        std::arch::asm!("mrs {t}, tpidrro_el0", "and {t}, {t}, #0xfffffffffffffff8", "ldr {v}, [{t}, {k}, lsl #3]",
            t = out(reg) _, k = in(reg) key, v = lateout(reg) v, options(readonly, nostack, preserves_flags));
    }
    v
}
/// Called before the program allocator's entries are handed out (domain.rs `symbol`).
pub fn bind_program_tls() {
    if arenas_closed() { return; } // the closed allocator never uses the fast TLS slot
    #[cfg(all(target_os = "linux", target_arch = "x86_64", not(relax)))]
    DOMAIN_OFFSET.store((domain_tls() as *const DomainTls as usize).wrapping_sub(thread_pointer()), Ordering::Relaxed);
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let mut key = 0usize;
            if pthread_key_create(&mut key, None) != 0 {
                std::process::abort();
            }
            // the inline read must see what pthread stores
            pthread_setspecific(key, 0x5a5a_0000 as *const u8);
            if tsd_slot(key) != 0x5a5a_0000 || pthread_getspecific(key) as usize != 0x5a5a_0000 {
                std::process::abort();
            }
            pthread_setspecific(key, std::ptr::null());
            DOMAIN_KEY.store(key, Ordering::Release);
        });
    }
}
/// `domain_tls` for the program allocator's fast paths (after `bind_program_tls`); None (macOS
/// arm64): the slot is not filled, the caller tail-calls its cold path (`program_tls_fill`).
#[inline(always)]
fn program_tls() -> Option<&'static DomainTls> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64", not(relax)))]
    unsafe {
        Some(&*(thread_pointer().wrapping_add(DOMAIN_OFFSET.load(Ordering::Relaxed)) as *const DomainTls))
    }
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    {
        let p = tsd_slot(DOMAIN_KEY.load(Ordering::Relaxed));
        if p == 0 { None } else { Some(unsafe { &*(p as *const DomainTls) }) }
    }
    #[cfg(not(any(all(target_os = "linux", target_arch = "x86_64", not(relax)), all(target_vendor = "apple", target_arch = "aarch64"))))]
    Some(domain_tls())
}
/// The thread's `DomainTls`, read the ordinary way; fills the fast paths' TSD slot (macOS arm64)
/// unless the thread's thread-local destructors have started.
#[inline(always)]
fn program_tls_fill() -> &'static DomainTls {
    let t = domain_tls();
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    if SLOT_GUARD.try_with(|_| ()).is_ok() {
        unsafe { pthread_setspecific(DOMAIN_KEY.load(Ordering::Relaxed), t as *const DomainTls as *const u8) };
    }
    t
}

/// Hands the thread's chunks back when it ends, however it was started (a thread without
/// `compiler_thread()` that allocated in the compiler phase would otherwise keep them for good).
struct ExitGuard;
/// Threads whose exit destructor was armed (`register_exit`) and that ran it (`ExitGuard`): a
/// test that finds chunks left after its threads ended says which of the two steps was missing.
#[cfg(test)]
pub static EXIT_COUNTS: [std::sync::atomic::AtomicUsize; 2] = [const { std::sync::atomic::AtomicUsize::new(0) }; 2];
impl Drop for ExitGuard {
    fn drop(&mut self) {
        #[cfg(test)]
        EXIT_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        // first: a chunk attached once they are handed back would never be
        let _ = EXITED.try_with(|e| e.set(true));
        DEFAULT.detach_thread();
    }
}

/// Hands a program thread's chunks of the domain arena it is inside back when the thread ends,
/// from its thread-local destructor round: `DOMAIN` (the chunk cache) is gone after it. macOS frees
/// a thread's thread-local variables in dyld's own pthread key destructor, which runs before the
/// JIT's (jit.rs `tls_exit`, which leaves the domain at the end of the program's destructors): a
/// detach from there read a fresh `DOMAIN` with no chunks, every chunk an exited thread held
/// stayed attached for good, and a large app's thread churn (thousands of short pool and scope
/// threads, ~10 attached 2 MB chunks each) used up the program heap's 64 GB reservation: "memory
/// allocation of 68 bytes failed" in a thread start, an abort (exit -6). The thread is still
/// registered in its domain here, so the arena is alive. A program destructor that allocates
/// after this takes fresh chunks, handed back by the JIT's leave at the end of its round.
struct DomainExitGuard;
impl Drop for DomainExitGuard {
    fn drop(&mut self) {
        if let Ok(a) = DOMAIN.try_with(|t| t.arena.get()) {
            if !a.is_null() {
                unsafe { leave(a) };
            }
        }
    }
}

/// Keeps routing active on the entering thread. Nested scopes and unwinding are safe.
/// The end of the outermost one hands the thread's chunks back: a thread between jobs holds none.
/// Deliberately !Send and !Sync: dropping it on another thread would alter the wrong TLS.
pub struct ScratchGuard(bool, PhantomData<*mut ()>);
impl Drop for ScratchGuard {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        let depth = DEPTH.try_with(Cell::get).unwrap_or(0);
        let suspended = SUSPENDED.try_with(Cell::get).unwrap_or(0);
        // (still routing: a transient job's empty units skip the shared lists, `transient_active`)
        if depth + suspended <= 1 {
            DEFAULT.detach_thread();
        }
        if depth != 0 {
            let _ = DEPTH.try_with(|d| d.set(depth - 1));
        } else {
            // it ends inside a `copy_out` of its own scope
            let _ = SUSPENDED.try_with(|s| s.set(suspended.saturating_sub(1)));
        }
    }
}

// std::sync::Mutex can allocate on first lock (notably Darwin's pthread backend).
// That recurses when used under a global allocator. These locks never allocate or park.
// `ID` is the event a contended acquisition counts as.
struct Mutex<T, const ID: usize = 0> {
    held: AtomicBool,
    value: UnsafeCell<T>,
}
unsafe impl<T: Send, const ID: usize> Sync for Mutex<T, ID> {}
impl<T, const ID: usize> Mutex<T, ID> {
    const fn new(value: T) -> Self {
        Self {
            held: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }
}
struct MutexGuard<'a, T, const ID: usize>(&'a Mutex<T, ID>, PhantomData<*mut ()>);
impl<T, const ID: usize> std::ops::Deref for MutexGuard<'_, T, ID> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.0.value.get() }
    }
}
impl<T, const ID: usize> std::ops::DerefMut for MutexGuard<'_, T, ID> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.0.value.get() }
    }
}
impl<T, const ID: usize> Drop for MutexGuard<'_, T, ID> {
    fn drop(&mut self) {
        self.0.held.store(false, Ordering::Release);
    }
}
#[inline(always)]
fn lock<T, const ID: usize>(m: &Mutex<T, ID>) -> MutexGuard<'_, T, ID> {
    if m.held.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
        return MutexGuard(m, PhantomData);
    }
    lock_contended(m)
}
#[cold]
#[inline(never)]
fn lock_contended<T, const ID: usize>(m: &Mutex<T, ID>) -> MutexGuard<'_, T, ID> {
    let mut spins = 0;
    loop {
        if !m.held.load(Ordering::Relaxed)
            && m.held
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            return MutexGuard(m, PhantomData);
        }
        if spins == 0 {
            event(ID);
        }
        std::hint::spin_loop();
        spins += 1;
        if spins == 64 {
            event(E_YIELD);
            std::thread::yield_now();
            spins = 0;
        }
    }
}

/// A job's result leaves its job arena: `f` runs with this thread's scratch routing off (nested
/// scopes included), so what it builds -- typically a clone of something the job made -- lives in
/// the heap of the thread's phase (the compiler arena on a compiler thread) and outlives the job.
/// A result that skips this stays in the job arena: it is still freed by its owner's Drop, it only
/// pins a job-arena chunk (counted as a job survivor, RELAX_JOB_CHECK).
pub fn copy_out<R>(f: impl FnOnce() -> R) -> R {
    /// The scopes suspended before this call.
    struct Resume(usize);
    impl Drop for Resume {
        fn drop(&mut self) {
            // the scopes suspended here route again, less the ones `f` ended
            let mine = SUSPENDED.try_with(|s| {
                let mine = s.get().saturating_sub(self.0);
                s.set(s.get() - mine);
                mine
            }).unwrap_or(0);
            let _ = DEPTH.try_with(|d| d.set(d.get() + mine));
        }
    }
    let depth = DEPTH.try_with(|d| d.replace(0)).unwrap_or(0);
    let _r = Resume(SUSPENDED.try_with(|s| s.replace(s.get() + depth)).unwrap_or(0));
    f()
}

pub fn scratch(runtime: &crate::options::RuntimeOptions) -> ScratchGuard {
    if !runtime.burst_arena {
        return ScratchGuard(false, PhantomData);
    }
    enter_scratch()
}

/// Until the guard drops, this thread's compiler-arena blocks come from fresh chunks only: state
/// built to replace old state (a settle rebuild's restore and replace) is not scattered into the
/// old state's partly free chunks, which would then hold it -- one live block per page -- once the
/// old state is dropped. The thread's current chunks are handed back at both ends.
pub struct FreshGuard(bool, PhantomData<*mut ()>);
impl Drop for FreshGuard {
    fn drop(&mut self) {
        DEFAULT.detach_thread();
        let _ = FRESH.try_with(|f| f.set(self.0));
    }
}
pub fn fresh_chunks() -> FreshGuard {
    DEFAULT.detach_thread();
    FreshGuard(FRESH.try_with(|f| f.replace(true)).unwrap_or(false), PhantomData)
}

/// A guard that enters nothing (the job arena is off).
pub fn no_scratch() -> ScratchGuard {
    ScratchGuard(false, PhantomData)
}

/// `scratch` without the options (the job scope decides once from the environment).
pub fn enter_scratch() -> ScratchGuard {
    let entered = init() && DEPTH.try_with(|d| d.set(d.get() + 1)).is_ok();
    ScratchGuard(entered, PhantomData)
}

#[inline]
pub fn active() -> bool {
    // (a scope counts only once the arena is reserved: `enter_scratch`)
    DEPTH.try_with(|d| d.get() != 0).unwrap_or(false)
}

// Owner fields are touched only by the thread that has the chunk as its current chunk (attached).
// Handoff holds state's lock and closes the remote list before making these fields available
// to another thread.
struct Owned {
    free: usize,
    stride: usize,
    /// The arena's trim epoch this chunk's owner last looked at (`owned_tick`)
    trim_seen: usize,
    /// How far the bump may go without committing more (`State::committed`)
    limit: usize,
}
/// The atomic head is zero while detached, 1 while open and empty, or the
/// first block address + 1. Links inside freed blocks stay plain nullable pointers.
#[repr(transparent)]
struct Remote(AtomicUsize);
impl Remote {
    fn open(&self) {
        self.0.store(1, Ordering::Release);
    }
    #[inline(always)]
    fn pending(&self) -> bool {
        self.0.load(Ordering::Relaxed) > 1
    }
    /// The published blocks, newest first.
    ///
    /// SAFETY: nobody takes the list meanwhile (the caller is the owner, or holds it still). The
    /// links of published blocks are then stable, and the acquire load sees them written.
    unsafe fn queued(&self) -> usize {
        let mut p = self.0.load(Ordering::Acquire).saturating_sub(1);
        let mut n = 0;
        while p != 0 {
            n += 1;
            p = *(p as *const usize);
        }
        n
    }
    fn take(&self) -> usize {
        self.0.swap(1, Ordering::Acquire) - 1
    }
    fn close(&self) -> usize {
        self.0.swap(0, Ordering::AcqRel) - 1
    }
    /// The caller owns this freed block until the CAS publishes it to the owner.
    unsafe fn push(&self, p: *mut u8, load: Ordering) -> bool {
        let mut head = self.0.load(load);
        while head != 0 {
            // SAFETY: every slot fits a usize link and stays live until publication.
            *(p as *mut usize) = head - 1;
            match self.0.compare_exchange_weak(head, p as usize + 1, Ordering::Release, load) {
                Ok(_) => return true,
                Err(next) => head = next,
            }
        }
        false
    }
}

/// The live requested bytes of one unit, for diagnostics. Its owner and the threads that free into it
/// go on between the two loads, so the difference may come out below zero: none then.
fn net_bytes(account: &AtomicUsize, remote_bytes: &AtomicUsize) -> usize {
    (account.load(Ordering::Relaxed).wrapping_sub(remote_bytes.load(Ordering::Relaxed)) as isize).max(0) as usize
}

/// Frees block `p` onto an attached chunk's remote list. False: the chunk is detached and the block
/// is still the caller's to free, its first word perhaps overwritten (a push writes the link
/// before the CAS that can find the chunk handed back).
///
/// SAFETY: `p` is a live allocation of `requested` bytes in the chunk these belong to.
#[inline(always)]
unsafe fn free_remote(remote: &Remote, remote_bytes: &AtomicUsize, p: *mut u8, requested: usize) -> bool {
    if remote.0.load(Ordering::Relaxed) == 0 {
        return false;
    }
    // Publish accounting before the block: after publication the owner may recycle
    // the slot or even release its mapping, so this producer never touches it again.
    remote_bytes.fetch_add(requested, Ordering::Relaxed);
    if remote.push(p, Ordering::Acquire) {
        return true;
    }
    // handed back meanwhile
    remote_bytes.fetch_sub(requested, Ordering::Relaxed);
    false
}

/// A chunk is attached to at most one thread, the one that has it as its current
/// chunk for the class (remote list open while attached). That thread allocates and frees its own
/// blocks lock-free through `owned`; frees from other threads are pushed onto `remote`, and the
/// chunk lock is taken only to attach, hand off or free into a detached chunk.
/// Remote frees publish into a different cache line from the owner's bump pointer and accounting.
#[repr(C)]
struct Chunk {
    owner: CachePadded<ChunkOwner>,
    shared: CachePadded<ChunkShared>,
}
#[repr(C)]
struct ChunkOwner {
    /// Net requested bytes of the chunk, cumulative across handoffs: the owner stores it without an
    /// RMW, a detached chunk adds under the lock. Live bytes = account - remote_bytes.
    account: AtomicUsize,
    // The owner's bump and live count. Diagnostics on other threads read them, so they stay
    // outside `owned`, which the owner borrows whole (relaxed: plain loads and stores for it).
    bump: AtomicUsize,
    live: AtomicUsize,
    owned: UnsafeCell<Owned>,
}
#[repr(C)]
struct ChunkShared {
    /// Program heaps, while the chunk is attached: the owner thread's `DomainTls::quiet` (0: none).
    /// Set at attach and cleared at handoff, both under the chunk's lock, so a thread holding the
    /// lock may read it: the owner's thread-local record outlives its attached chunks (a thread
    /// hands every chunk back before its thread-locals go, DomainExitGuard).
    owner_quiet: AtomicUsize,
    remote: Remote,
    remote_bytes: AtomicUsize,
    live: AtomicUsize,
    /// Mirrors membership of the partial list (compiler arena); written under its stripe's lock.
    in_part: AtomicBool,
    /// Domain heaps: the chunk's pages are marked for huge pages (`densify`). The mark belongs to
    /// the address range, not to one use of the chunk: it is cleared when the pages go back.
    huge: AtomicBool,
    /// Committed before the last `mark_old` (a settle rebuild): `states` counts what such chunks
    /// still hold apart (the cold state's survivors). Cleared when the chunk is carved anew.
    old: AtomicBool,
    /// This chunk is cut into sub-chunks for the small classes (`SubChunk`); its own
    /// state stays released and uncommitted meanwhile. Set and cleared under its `sub_pool` lock.
    subdivided: AtomicBool,
    /// Under the chunk's `partial` stripe lock.
    part: UnsafeCell<PartLink>,
    /// Under the chunk's `sub_pool` stripe lock.
    cut: UnsafeCell<Cut>,
    state: Mutex<State>,
}
unsafe impl Sync for Chunk {}
struct State {
    in_use: bool,
    generation: u64,
    free: usize, // detached list; an attached chunk uses Owned instead
    bump: usize,
    stride: usize, // zero for an exclusive large allocation
    class: usize,
    /// A thread allocates from this chunk (it is that thread's current chunk for its class). Only
    /// detached chunks go to the partial list, so two threads never share one.
    attached: bool,
    committed: usize,
    run: usize,
    /// The chunks of the run starting at `run` (1: a small chunk)
    units: usize,
    /// Bytes already committed when this large run was taken from the warm list.
    /// Only this prefix can hold old data. Newly committed pages read as zero.
    warm_prefix: usize,
    /// Detached: the live blocks this chunk had when it last gave its whole free granules back
    /// (`trim_detached`; usize::MAX: not since it was last handed back). Attached to a waiting
    /// owner: the monitor's `idle_mark` of the chunk at its last pass (`settle_for_waiting_owner`).
    trim_live: usize,
    /// Bytes of the carved part given back to the OS (`drop_free_granules`): their slots left the
    /// free list until the chunk is released.
    dropped: usize,
}

// A buddy free-chunk list supports both single chunks and contiguous large mappings.
// Links and order markers stay outside mappings; splitting/merging never touches pages.
// A run of any whole number of chunks is cut from the buddy block it rounds up to, and the rest
// goes back at once: rounded up to a power of two, a 33-chunk Vec held 64 chunks of address.
// List links and free orders are one-based so untouched entries are all zero.
#[repr(C)]
struct Pool {
    heads: [usize; MAX_ORDER + 1],
    // The head's next link lives here. Splitting a fresh run leaves a
    // singleton at each order without touching the large link tables.
    second: [usize; MAX_ORDER + 1],
    order_plus1: [u8; N],
    next: [usize; N],
    prev: [usize; N],
}
impl Pool {
    fn remove(&mut self, i: usize, order: usize) {
        if self.heads[order] == i + 1 {
            let next = self.second[order];
            self.heads[order] = next;
            if next != 0 {
                self.second[order] = self.next[next - 1];
            }
        } else {
            let (prev, next) = (self.prev[i], self.next[i]);
            if self.heads[order] == prev {
                self.second[order] = next;
            } else {
                self.next[prev - 1] = next;
            }
            if next != 0 {
                self.prev[next - 1] = prev;
            }
        }
        self.order_plus1[i] = 0;
    }
    fn push(&mut self, i: usize, order: usize) {
        let next = self.heads[order];
        if next != 0 {
            self.next[next - 1] = self.second[order];
            self.prev[next - 1] = i + 1;
            self.second[order] = next;
        }
        self.heads[order] = i + 1;
        self.order_plus1[i] = (order + 1) as u8;
    }
    fn take(&mut self, order: usize) -> Option<usize> {
        let found = (order..=MAX_ORDER).find(|&o| self.heads[o] != 0)?;
        let i = self.heads[found] - 1;
        self.remove(i, found);
        for o in (order..found).rev() {
            self.push(i + (1 << o), o);
        }
        Some(i)
    }
    /// A run of `units` chunks: the buddy block it rounds up to, less its tail, which goes back
    /// as the aligned blocks it splits into (a run starts on a multiple of that block's size, so
    /// every piece of it is a buddy block too).
    fn take_units(&mut self, units: usize) -> Option<usize> {
        let order = units.next_power_of_two().trailing_zeros() as usize;
        let i = self.take(order)?;
        let mut o = units;
        while o < 1 << order {
            let b = o.trailing_zeros() as usize;
            self.release(i + o, b);
            o += 1 << b;
        }
        Some(i)
    }
    /// Gives back the run `take_units` gave, as its buddy blocks (largest first).
    fn release_units(&mut self, run: usize, units: usize) {
        let mut o = 0;
        for b in (0..=MAX_ORDER).rev() {
            if units & 1 << b != 0 {
                self.release(run + o, b);
                o += 1 << b;
            }
        }
    }
    fn release(&mut self, mut i: usize, mut order: usize) {
        while order < MAX_ORDER {
            let buddy = i ^ (1 << order);
            if self.order_plus1[buddy] != (order + 1) as u8 {
                break;
            }
            self.remove(buddy, order);
            i = i.min(buddy);
            order += 1;
        }
        self.push(i, order);
    }
}

// Compiler arena only: chunks that have free slots but are nobody's current chunk. The compiler
// holds most blocks for a long time, so a chunk rarely empties; without this list the slots
// freed in a chunk a thread has moved on from would never be reused. A unit (a chunk, or a
// sub-chunk of the classes that live in them) always lists on the stripe its index names, so one
// lock guards its membership, links and class for good (a unit's lock may be held when taking a
// stripe's, never the other way round); `in_part` is a lock-free filter for the common "already
// listed" case. Entries are index + 1 (0 = none) so the tables are zero-initialised.
struct Partial {
    heads: [u32; CLASSES],
}
/// A unit's place in its stripe's list of the class.
struct PartLink {
    next: u32,
    prev: u32,
    class: u8, // class + 1 while listed
}

// ---------------------------------------------------------------- sub-chunks
//
// The static arenas (burst, compiler, slots) cut a 2 MB chunk into 128 KB sub-chunks for the small
// classes (16 B .. 4 KB): a block that outlives its neighbours pins 128 KB of address and one
// 16 KB granule of memory instead of 2 MB. A sub-chunk's header lives outside its payload, in a
// table reserved beside the arena (`Arena::sub_meta`, 256 B per sub-chunk, committed as chunks are
// first cut and never given back), so a stale thread cache or a diagnostic read never faults and
// a payload overrun cannot reach a lock. Program heaps (`dynamic`) do the same on MakepadOS
// (`domain_subs`), where a program's threads committed 2 MB per class each. Elsewhere they keep
// whole 2 MB chunks: their dense chunks get huge pages (`densify`), and their fast paths stay as
// they are.
//
// A sub-chunk has 8 granules of 16 KB, each with its own free list (slots that start in it) and a
// count of the live slots that overlap it. A granule whose count is 0 goes back to the OS
// (`drop_empty_granules_raw`): the top ones roll the bump back, the others are unlinked, and an
// unlinked granule is linked again when the sub-chunk has no other free slot (`relink_granule`),
// so no slot is ever lost. The invariants, for a sub-chunk carved to `bump` in slots of `stride`
// (slot k at k * stride; its home granule is the one its first byte is in; k0(g) the first slot
// whose home is g):
//  1. every carved slot is exactly one of: live, queued on `remote`, listed on its home granule's
//     `free_head`, or free in an unlinked home granule;
//  2. `granule_live[g]` counts the live and queued slots whose bytes overlap granule g (a slot
//     across a boundary counts in both);
//  3. a released granule has `granule_live == 0` and no list;
//  4. `active_mask` bit g is set exactly when `free_head[g] != 0`;
//  5. an unlinked granule lies wholly below the bump (k0(g + 1) * stride <= bump) and has no list;
//  6. a granule at or above the bump (bump <= k0(g) * stride) has no list and is not unlinked.
// A slot's first 16 bytes are always inside its home granule (16 divides every stride and the
// granule), so both links (the list's u32, the remote stack's usize) stay out of the next one.
//
// Lock order: `first.growing`, then a chunk's or sub-chunk's `state` (never two), then `partial`,
// then `warm` / `warm_sub` / `warm_large`, then `sub_refill`, then `sub_pool`, then
// `pool`. Never two stripes of one.
const CHUNK_SHIFT: usize = CHUNK.trailing_zeros() as usize;
pub const SUB_SHIFT: usize = 17;
pub const SUB_CHUNK: usize = 1 << SUB_SHIFT;
const SUBS_PER_CHUNK: usize = CHUNK / SUB_CHUNK;
/// The classes that live in sub-chunks: 16 B ..= 4096 B.
const SUB_CLASSES: usize = 28;
pub const SUB_GRANULE_SHIFT: usize = 14;
pub const SUB_GRANULE: usize = 1 << SUB_GRANULE_SHIFT;
const SUB_GRANULES: usize = SUB_CHUNK / SUB_GRANULE;
const SUB_HDR_SHIFT: usize = 8;
const SUB_HDR_SIZE: usize = 1 << SUB_HDR_SHIFT;
/// Header bytes of one chunk's sub-chunks.
const SUB_TABLE_BYTES: usize = SUBS_PER_CHUNK * SUB_HDR_SIZE;
/// The header table is committed for this many chunks at a time (16 KB; Windows 64 KB).
const META_GROUP_CHUNKS: usize = if cfg!(windows) { PAGE / SUB_TABLE_BYTES } else { 4 };
const META_COMMIT_BYTES: usize = META_GROUP_CHUNKS * SUB_TABLE_BYTES;
const META_GROUPS: usize = N / META_GROUP_CHUNKS;
const SUB_META_RESERVE: usize = N * SUB_TABLE_BYTES;
/// Every sub-chunk of a chunk (`SubPool::free_mask`).
const SUB_ALL: u16 = ((1u32 << SUBS_PER_CHUNK) - 1) as u16;

/// Warm sub-chunks: emptied ones kept committed for reuse, like `Warm`. One carved past
/// WARM_SUB_TOUCHED_MAX (a MakepadOS program heap's: at any fill), or with a granule given back, is
/// decommitted instead.
const WARM_SUB_TOUCHED_MAX: usize = 32 << 10;
const WARM_SUB_BYTES_MAX: usize = 8 << 20;
const _: () = assert!(SUB_CHUNK <= WARM_SUB_BYTES_MAX / STRIPES);
/// An emptied sub-chunk of a thread carved beyond this goes back at once (`OWNED_KEEP_MAX`).
const OWNED_SUB_KEEP_MAX: usize = 32 << 10;
/// A thread's current sub-chunk carved at least this far gives its empty granules back while
/// attached, when its live slots fill under a quarter of it (`owned_sub_tick`).
const OWNED_SUB_TRIM_MIN: usize = 32 << 10;

const _: () = assert!(STRIDE[SUB_CLASSES - 1] == SMALL_MAX);
const _: () = assert!(STRIDE[SUB_CLASSES] > SMALL_MAX);
const _: () = assert!(CHUNK % SUB_CHUNK == 0 && SUBS_PER_CHUNK <= 16);
const _: () = assert!(CHUNK_SHIFT > SUB_SHIFT && 1 << CHUNK_SHIFT == CHUNK);
const _: () = assert!(SUB_GRANULES == 8 && SUB_CHUNK == SUB_GRANULES * SUB_GRANULE);
const _: () = assert!(SUB_GRANULE % 16 == 0 && SMALL_MAX <= SUB_GRANULE);
const _: () = assert!(SUB_GRANULE / 16 < u16::MAX as usize);
const _: () = assert!(SUB_CHUNK <= FIRST_COMMIT);
const _: () = assert!(N % META_GROUP_CHUNKS == 0);
const _: () = assert!(META_COMMIT_BYTES % (16 << 10) == 0);
const _: () = assert!(N * SUBS_PER_CHUNK < u32::MAX as usize);

/// What only the owner thread of an attached sub-chunk reads and writes. With the bump and live
/// count after it (`SubOwner`) it fills one 64-byte line.
#[repr(C)]
struct SubOwned {
    /// Per granule, the list of free slots that start in it: 0 = empty, else byte offset + 1; a
    /// free slot's first 4 bytes hold the next entry.
    free_head: [u32; SUB_GRANULES],
    /// Per granule, the live slots that overlap it (invariant 2).
    granule_live: [u16; SUB_GRANULES],
    stride: u16,
    /// bit g: `free_head[g] != 0`
    active_mask: u8,
    /// bit g: the slots that start in granule g are free and off its list
    unlinked_mask: u8,
    /// bit g: the granule's pages were given back and not taken again (`os::reacquire`)
    released_mask: u8,
    _pad: [u8; 3],
}
/// The owner-written half of the 256-byte sub-chunk header.
#[cfg_attr(target_arch = "aarch64", repr(C, align(128)))]
#[cfg_attr(not(target_arch = "aarch64"), repr(C, align(64)))]
struct SubOwner {
    owned: UnsafeCell<SubOwned>,
    // outside `owned`, as in `ChunkOwner`
    bump: AtomicU32,
    live: AtomicU32,
    /// Net requested bytes, cumulative across handoffs (`ChunkOwner::account`).
    account: AtomicUsize,
    /// Program heaps: `ChunkShared::owner_quiet`, under the same rules.
    quiet: AtomicUsize,
    /// The arena's trim epoch at the attach, or at the last trim since (program heaps).
    trim_seen: AtomicU32,
}
/// A sub-chunk's state under its lock: all of it while detached. An attached sub-chunk keeps its
/// lists in `SubOwned`.
#[repr(C)]
struct SubState {
    free_head: [u32; SUB_GRANULES],
    granule_live: [u16; SUB_GRANULES],
    /// Counts the uses of this sub-chunk; never reset (its header is never zeroed again).
    generation: u64,
    bump: u32,
    committed: u32, // 0 or SUB_CHUNK
    /// `State::trim_live` (attached: a `sub_idle_mark`)
    trim_live: u32,
    stride: u16,
    class: u8,
    in_use: bool,
    attached: bool,
    active_mask: u8,
    unlinked_mask: u8,
    released_mask: u8,
}
/// The shared half starts at byte 128 on both cache-line sizes.
#[cfg_attr(target_arch = "aarch64", repr(C, align(128)))]
#[cfg_attr(not(target_arch = "aarch64"), repr(C, align(64)))]
struct SubShared {
    remote: Remote,
    remote_bytes: AtomicUsize,
    live: AtomicU32,
    /// Under the sub-chunk's `partial` stripe lock.
    part: UnsafeCell<PartLink>,
    in_part: AtomicBool,
    old: AtomicBool,
    state: Mutex<SubState>,
}
#[repr(C)]
struct SubChunk {
    owner: SubOwner,
    shared: SubShared,
}
unsafe impl Sync for SubChunk {}
const _: () = assert!(std::mem::offset_of!(SubOwner, account) == 64);
const _: () = assert!(std::mem::size_of::<SubOwner>() == 128);
const _: () = assert!(std::mem::size_of::<SubState>() == 80);
const _: () = assert!(std::mem::size_of::<SubShared>() == 128);
const _: () = assert!(std::mem::size_of::<SubChunk>() == SUB_HDR_SIZE);
const _: () = assert!(std::mem::align_of::<SubChunk>() == std::mem::align_of::<CachePadded<u8>>());

/// One stripe of the chunks cut into sub-chunks: the list of those with a free (decommitted)
/// sub-chunk (index + 1; 0 = none).
struct SubPool {
    head: u32,
}
/// Which sub-chunks of a cut chunk are free, and its place in its stripe's list.
struct Cut {
    next: u32,
    prev: u32,
    /// bit j: sub-chunk j of the chunk is free and decommitted
    free_mask: u16,
}
/// The stripe of chunk `sup`: the chunks whose headers are committed together share one, so its
/// lock guards that commit too.
fn cut_stripe(sup: usize) -> usize {
    sup / META_GROUP_CHUNKS % STRIPES
}

/// The offset of the first slot that starts in granule `g` (k0(g) * stride).
#[inline(always)]
fn sub_k0_off(g: usize, stride: usize) -> usize {
    (g * SUB_GRANULE).div_ceil(stride) * stride
}
/// The granule's pages are in use again, if they were given back.
#[inline(always)]
unsafe fn sub_reacquire(sub_base: usize, released_mask: &mut u8, g: usize) {
    let bit = 1u8 << g;
    if *released_mask & bit != 0 {
        *released_mask &= !bit;
        os::reacquire((sub_base + g * SUB_GRANULE) as *mut u8, SUB_GRANULE);
    }
}
/// Links the slots that start in granule `g` (all below the bump, all free) into a list, lowest
/// first: at most 1024 stores.
#[cold]
#[inline(never)]
unsafe fn relink_granule(sub_base: usize, g: usize, stride: usize, head: &mut u32) {
    let lo = sub_k0_off(g, stride);
    let hi = if g + 1 < SUB_GRANULES { sub_k0_off(g + 1, stride) } else { SUB_CHUNK / stride * stride };
    let mut next = 0u32;
    let mut off = hi;
    while off > lo {
        off -= stride;
        *((sub_base + off) as *mut u32) = next;
        next = off as u32 + 1;
    }
    *head = next;
}
/// A free slot of a sub-chunk (its offset): a listed one of the lowest granule that has any, else
/// the bump, else an unlinked granule's (linked again here). None: every slot is live.
#[inline]
unsafe fn sub_take_raw(
    sub_base: usize,
    stride: usize,
    bump: &mut u32,
    free_head: &mut [u32; SUB_GRANULES],
    granule_live: &mut [u16; SUB_GRANULES],
    active_mask: &mut u8,
    unlinked_mask: &mut u8,
    released_mask: &mut u8,
) -> Option<usize> {
    if *active_mask == 0 {
        let b = *bump as usize;
        if b + stride <= SUB_CHUNK {
            let (g, e) = (b >> SUB_GRANULE_SHIFT, (b + stride - 1) >> SUB_GRANULE_SHIFT);
            sub_reacquire(sub_base, released_mask, g);
            granule_live[g] += 1;
            if e != g {
                sub_reacquire(sub_base, released_mask, e);
                granule_live[e] += 1;
            }
            *bump = (b + stride) as u32;
            return Some(b);
        }
        if *unlinked_mask == 0 {
            return None;
        }
        let g = unlinked_mask.trailing_zeros() as usize;
        *unlinked_mask &= !(1 << g);
        sub_reacquire(sub_base, released_mask, g);
        relink_granule(sub_base, g, stride, &mut free_head[g]);
        *active_mask |= 1 << g;
    }
    let g = active_mask.trailing_zeros() as usize;
    let off = free_head[g] as usize - 1;
    let next = *((sub_base + off) as *const u32);
    free_head[g] = next;
    if next == 0 {
        *active_mask &= !(1 << g);
    }
    granule_live[g] += 1;
    let e = (off + stride - 1) >> SUB_GRANULE_SHIFT;
    if e != g {
        sub_reacquire(sub_base, released_mask, e);
        granule_live[e] += 1;
    }
    Some(off)
}
/// The slot at `p` is free again: on its home granule's list.
#[inline(always)]
unsafe fn sub_put_raw(p: usize, stride: usize, free_head: &mut [u32; SUB_GRANULES], granule_live: &mut [u16; SUB_GRANULES], active_mask: &mut u8) {
    let off = p & (SUB_CHUNK - 1);
    let g = off >> SUB_GRANULE_SHIFT;
    *(p as *mut u32) = *free_head.get_unchecked(g);
    *free_head.get_unchecked_mut(g) = off as u32 + 1;
    *active_mask |= 1 << g;
    *granule_live.get_unchecked_mut(g) -= 1;
    let e = (off + stride - 1) >> SUB_GRANULE_SHIFT;
    if e != g {
        *granule_live.get_unchecked_mut(e) -= 1;
    }
}
/// Gives the OS every granule no live slot overlaps, including uncarved ones above the bump
/// left resident by a prior `warm_sub` or macOS recommit. Top down: empty carved granules at
/// the top roll the bump back (over granules unlinked before, too); one below a live granule
/// is unlinked. Neighbouring granules go in one call. At most 8 steps, no walk of any list.
/// Returns the bytes newly given back. The caller owns the lists.
unsafe fn drop_empty_granules_raw(
    sub_base: usize,
    stride: usize,
    bump: &mut u32,
    free_head: &mut [u32; SUB_GRANULES],
    granule_live: &[u16; SUB_GRANULES],
    active_mask: &mut u8,
    unlinked_mask: &mut u8,
    released_mask: &mut u8,
) -> usize {
    let carved = *bump as usize;
    if carved == 0 {
        return 0;
    }
    let ngr = carved.div_ceil(SUB_GRANULE).min(SUB_GRANULES);
    let mut to_release: u8 = 0;
    for g in (0..SUB_GRANULES).rev() {
        if granule_live[g] != 0 {
            continue;
        }
        let bit = 1u8 << g;
        if g < ngr {
            let next_k0_off = if g + 1 < SUB_GRANULES { sub_k0_off(g + 1, stride).min(SUB_CHUNK) } else { SUB_CHUNK };
            let is_top = (*bump as usize) <= next_k0_off;
            free_head[g] = 0;
            *active_mask &= !bit;
            if is_top {
                *unlinked_mask &= !bit;
                *bump = sub_k0_off(g, stride) as u32;
            } else {
                *unlinked_mask |= bit;
            }
        }
        if *released_mask & bit == 0 {
            *released_mask |= bit;
            to_release |= bit;
        }
    }
    let mut released_bytes = 0usize;
    let mut g = 0;
    while g < SUB_GRANULES {
        if to_release & (1u8 << g) != 0 {
            let start = g;
            while g < SUB_GRANULES && to_release & (1u8 << g) != 0 {
                g += 1;
            }
            let len = (g - start) * SUB_GRANULE;
            os::release((sub_base + start * SUB_GRANULE) as *mut u8, len);
            released_bytes += len;
        } else {
            g += 1;
        }
    }
    released_bytes
}
/// Whether `drop_empty_granules_raw` would give a granule back (no lock, no store).
#[inline]
fn sub_has_empty_granule(bump: usize, granule_live: &[u16; SUB_GRANULES], released_mask: u8) -> bool {
    let ngr = bump.div_ceil(SUB_GRANULE).min(SUB_GRANULES);
    (0..ngr).any(|g| granule_live[g] == 0 && released_mask & (1 << g) == 0)
}
impl SubState {
    #[inline]
    unsafe fn take(&mut self, sub_base: usize) -> Option<usize> {
        sub_take_raw(sub_base, self.stride as usize, &mut self.bump, &mut self.free_head, &mut self.granule_live, &mut self.active_mask, &mut self.unlinked_mask, &mut self.released_mask)
    }
    #[inline]
    unsafe fn put(&mut self, p: usize) {
        sub_put_raw(p, self.stride as usize, &mut self.free_head, &mut self.granule_live, &mut self.active_mask)
    }
    unsafe fn drop_empty(&mut self, sub_base: usize) -> usize {
        drop_empty_granules_raw(sub_base, self.stride as usize, &mut self.bump, &mut self.free_head, &self.granule_live, &mut self.active_mask, &mut self.unlinked_mask, &mut self.released_mask)
    }
    /// A slot can still be taken here.
    fn has_room(&self) -> bool {
        self.active_mask != 0 || self.unlinked_mask != 0 || self.bump as usize + self.stride as usize <= SUB_CHUNK
    }
}

/// Granule of the page release: the OS page on x86-64 (4 KB), else a multiple of every page
/// size in use there (4 KB, 16 KB). A chunk that keeps a few scattered blocks pins one granule
/// each: after a settle rebuild the compiler arena held 120-220 MB live in 575-720 MB resident
/// (a game) at 16 KB.
#[cfg(target_arch = "x86_64")]
const GRANULE: usize = 4 << 10;
#[cfg(not(target_arch = "x86_64"))]
const GRANULE: usize = 16 << 10;

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
mod os {
    use std::ffi::c_void;
    #[cfg(target_vendor = "apple")]
    const ANON: i32 = 0x1000;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const ANON: i32 = 0x20;
    extern "C" {
        // mmap64 keeps the offset ABI identical on 32-bit Linux.
        #[cfg_attr(all(target_os = "linux", target_pointer_width = "32"), link_name = "mmap64")]
        fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
        fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        fn madvise(addr: *mut c_void, len: usize, advice: i32) -> i32;
    }
    pub unsafe fn reserve(size: usize, align: usize, label: &'static std::ffi::CStr) -> usize {
        let p = mmap(std::ptr::null_mut(), size + align, 0, 2 | ANON, -1, 0);
        if p as isize == -1 {
            return 0;
        }
        let raw = p as usize;
        let base = (raw + align - 1) & !(align - 1);
        if base != raw {
            munmap(p, base - raw);
        }
        let tail = raw + size + align - (base + size);
        if tail != 0 {
            munmap((base + size) as *mut c_void, tail);
        }
        crate::memstat::name_mapping(base, size, label);
        base
    }
    /// Linux with transparent huge pages "always": the first touch of a 2 MB-aligned chunk
    /// faults in a whole huge page, so a chunk with a few KB carved (or a few survivors after
    /// `release`) stays 2 MB resident. Relax's own arenas opt out (a large app's cold start, x64: 2 GB of
    /// AnonHugePages; the compiler mapping 1.36 GB resident for 254 MB carved). Other targets: nothing.
    pub unsafe fn no_huge_pages(base: usize, size: usize) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        madvise(base as *mut c_void, size, 15); // MADV_NOHUGEPAGE
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = (base, size);
    }
    /// Huge pages for program heaps are managed per chunk (`Arena::densify`).
    pub const THP: bool = cfg!(any(target_os = "linux", target_os = "android"));
    /// Marks `[base, base + size)` for huge pages and collapses it into them now (`on`), or takes
    /// the mark away (khugepaged then leaves the range alone). Linux only.
    pub unsafe fn huge_pages(base: usize, size: usize, on: bool) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            if on {
                madvise(base as *mut c_void, size, 14); // MADV_HUGEPAGE
                madvise(base as *mut c_void, size, 25); // MADV_COLLAPSE (6.1+; EINVAL before: khugepaged does it)
            } else {
                madvise(base as *mut c_void, size, 15); // MADV_NOHUGEPAGE
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = (base, size, on);
    }
    /// Reserves exactly `[at, at + size)`, or nothing (0): never moved, never over a mapping.
    pub unsafe fn reserve_at(at: usize, size: usize, label: &'static std::ffi::CStr) -> usize {
        // Linux: MAP_FIXED_NOREPLACE; macOS has none: the hint, kept only when it was honoured
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const FLAGS: i32 = 2 | ANON | 0x100000;
        #[cfg(target_vendor = "apple")]
        const FLAGS: i32 = 2 | ANON;
        let p = mmap(at as *mut c_void, size, 0, FLAGS, -1, 0);
        if p as isize == -1 {
            return 0;
        }
        if p as usize != at {
            munmap(p, size);
            return 0;
        }
        crate::memstat::name_mapping(at, size, label);
        at
    }
    pub unsafe fn unreserve(base: usize, size: usize) {
        munmap(base as *mut c_void, size);
    }
    // The host page size can differ even within one OS (including Intel and
    // Apple silicon Macs). Use it for both the query buffer and the byte count.
    unsafe fn query_page_size(at: usize, size: usize) -> Option<usize> {
        extern "C" { fn getpagesize() -> i32; }
        let page = usize::try_from(getpagesize()).ok()?;
        // A rounded-down start could count a neighbouring page or truncate
        // the dispositions. Reject an unrepresentable end before batching.
        (page.is_power_of_two() && at % page == 0 && at.checked_add(size).is_some()).then_some(page)
    }
    /// Resident bytes of `[at, at + size)` (diagnostics only). macOS: the pages the task's footprint
    /// counts, present and not reusable: a page given back with MADV_FREE_REUSABLE (`release`) stays
    /// present until the kernel takes it, and mincore counted it (the devhub panel's old chunks:
    /// 319 MB "resident" for 2 MB live).
    #[cfg(target_vendor = "apple")]
    pub unsafe fn resident(at: usize, size: usize) -> Option<usize> {
        extern "C" {
            static mach_task_self_: u32;
            fn mach_vm_page_range_query(task: u32, address: u64, size: u64, dispositions: u64, count: *mut u64) -> i32;
        }
        let page = query_page_size(at, size)?;
        // VM_PAGE_QUERY_PAGE_PRESENT, VM_PAGE_QUERY_PAGE_REUSABLE
        const PRESENT: i32 = 0x1;
        const REUSABLE: i32 = 0x800;
        let mut v = [0i32; 512];
        let (mut n, mut off) = (0, 0);
        while off < size {
            let len = (size - off).min(512 * page);
            let pages = len.div_ceil(page);
            let mut count = pages as u64;
            if mach_vm_page_range_query(mach_task_self_, (at + off) as u64, len as u64, v.as_mut_ptr() as u64, &mut count) != 0 || count != pages as u64 {
                return None;
            }
            n += v[..pages].iter().filter(|&&d| d & PRESENT != 0 && d & REUSABLE == 0).count() * page;
            off += len;
        }
        Some(n)
    }
    /// Resident bytes of `[at, at + size)` (mincore; diagnostics only).
    #[cfg(not(target_vendor = "apple"))]
    pub unsafe fn resident(at: usize, size: usize) -> Option<usize> {
        extern "C" {
            fn mincore(addr: *mut c_void, len: usize, vec: *mut u8) -> i32;
        }
        let page = query_page_size(at, size)?;
        let mut v = [0u8; 512];
        let (mut n, mut off) = (0, 0);
        while off < size {
            let len = (size - off).min(512 * page);
            if mincore((at + off) as *mut c_void, len, v.as_mut_ptr()) != 0 {
                return None;
            }
            n += v[..len.div_ceil(page)].iter().filter(|&&b| b & 1 != 0).count() * page;
            off += len;
        }
        Some(n)
    }
    pub unsafe fn commit(p: *mut u8, size: usize) -> bool {
        if mprotect(p.cast(), size, 1 | 2) != 0 {
            return false;
        }
        #[cfg(target_vendor = "apple")]
        {
            madvise(p.cast(), size, 8);
        } // MADV_FREE_REUSE, balances FREE_REUSABLE
        true
    }
    /// Returns the pages to the OS and keeps the mapping readable and writable.
    pub unsafe fn release(p: *mut u8, size: usize) -> bool {
        #[cfg(target_vendor = "apple")]
        const ADVICE: i32 = 7; // MADV_FREE_REUSABLE
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const ADVICE: i32 = 4; // MADV_DONTNEED
        madvise(p.cast(), size, ADVICE) == 0
    }
    /// Pages given back with `release` are in use again (macOS: the footprint counts them again;
    /// elsewhere the first touch does it).
    pub unsafe fn reacquire(p: *mut u8, size: usize) {
        #[cfg(target_vendor = "apple")]
        {
            madvise(p.cast(), size, 8); // MADV_FREE_REUSE
        }
        #[cfg(not(target_vendor = "apple"))]
        let _ = (p, size);
    }
    /// Drops the pages and keeps the address reservation; stale payload access faults. The next
    /// commit of the range reads as zeros. On macOS MADV_FREE_REUSABLE would keep the old bytes
    /// until the kernel reclaims them, so the range becomes a fresh PROT_NONE mapping instead.
    pub unsafe fn decommit(p: *mut u8, size: usize) -> bool {
        #[cfg(target_vendor = "apple")]
        {
            // MAP_PRIVATE | MAP_ANON | MAP_FIXED
            mmap(p.cast(), size, 0, 2 | ANON | 0x10, -1, 0) as usize == p as usize
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            if madvise(p.cast(), size, 4) != 0 { // MADV_DONTNEED
                return false;
            }
            mprotect(p.cast(), size, 0);
            true
        }
    }
}

#[cfg(windows)]
mod os {
    use relax_session::win32::{DiscardVirtualMemory, GetCurrentProcess, K32QueryWorkingSetEx, MemoryBasicInformation, VirtualAlloc, VirtualFree, VirtualQuery, WorkingSetExInformation};
    pub unsafe fn no_huge_pages(_base: usize, _size: usize) {}
    pub const THP: bool = false;
    pub unsafe fn huge_pages(_base: usize, _size: usize, _on: bool) {}
    /// Resident bytes of `[at, at + size)`: the pages in the working set (diagnostics only).
    pub unsafe fn resident(at: usize, size: usize) -> Option<usize> {
        const P: usize = 4096;
        let mut v = [WorkingSetExInformation { addr: std::ptr::null_mut(), attributes: 0 }; 512];
        let (mut n, mut off) = (0, 0);
        while off < size {
            let pages = ((size - off + P - 1) / P).min(512);
            for (i, e) in v[..pages].iter_mut().enumerate() {
                e.addr = (at + off + i * P) as *mut u8;
            }
            if K32QueryWorkingSetEx(GetCurrentProcess(), v.as_mut_ptr(), (pages * std::mem::size_of::<WorkingSetExInformation>()) as u32) == 0 {
                return None;
            }
            n += v[..pages].iter().filter(|e| e.attributes & 1 != 0).count() * P;
            off += pages * P;
        }
        Some(n)
    }
    pub unsafe fn reserve(size: usize, align: usize, _label: &'static std::ffi::CStr) -> usize {
        let raw = VirtualAlloc(std::ptr::null_mut(), size + align, 0x2000, 1) as usize;
        if raw == 0 {
            return 0;
        }
        // Windows cannot release reservation prefixes; retain the <=2 MB slop.
        (raw + align - 1) & !(align - 1)
    }
    /// Reserves exactly `[at, at + size)`, or nothing (0).
    pub unsafe fn reserve_at(at: usize, size: usize, _label: &'static std::ffi::CStr) -> usize {
        VirtualAlloc(at as *mut _, size, 0x2000, 1) as usize
    }
    pub unsafe fn unreserve(base: usize, _size: usize) {
        let mut info: MemoryBasicInformation = std::mem::zeroed();
        if VirtualQuery(base as *const u8, &mut info, std::mem::size_of::<MemoryBasicInformation>()) != 0 {
            VirtualFree(info.allocation_base, 0, 0x8000);
        }
    }
    pub unsafe fn commit(p: *mut u8, size: usize) -> bool {
        !VirtualAlloc(p.cast(), size, 0x1000, 4).is_null()
    }
    /// The pages leave the working set now (MEM_RESET only marks them, for later); still committed.
    pub unsafe fn release(p: *mut u8, size: usize) -> bool {
        DiscardVirtualMemory(p, size) == 0
    }
    /// Pages given back with `release` are in use again: the first touch brings them back.
    pub unsafe fn reacquire(_p: *mut u8, _size: usize) {}
    pub unsafe fn decommit(p: *mut u8, size: usize) -> bool {
        VirtualFree(p.cast(), size, 0x4000) != 0
    }
}

/// A reserved heap with independent ownership tables. Runtime domains use the same allocator
/// as the compiler; their tables and address reservation disappear together after the last thread.
/// Ids of domain arenas: never reused, so a thread's stale `DOMAIN_ARENA` cannot match a new arena
/// allocated at the address of a dropped one.
static NEXT_ARENA_ID: AtomicUsize = AtomicUsize::new(1);
/// An extra region keeps its Arena just after its tables in the same mapping.
const TABLE_BYTES: usize = std::mem::size_of::<ArenaTables>();
const REGION_TABLES: usize = (TABLE_BYTES + std::mem::size_of::<Arena>() + PAGE - 1) & !(PAGE - 1);
/// Every domain heap region's addresses lie in [HEAPS_LOW, HEAPS_HIGH): conservative bounds that
/// only widen, so a native free of any other block skips the heap lookup (domain.rs).
pub static HEAPS_LOW: AtomicUsize = AtomicUsize::new(usize::MAX);
pub static HEAPS_HIGH: AtomicUsize = AtomicUsize::new(0);
/// Unmaps a region `add_region` made (its range and tables).
unsafe fn drop_region(r: *mut Arena) {
    let tables = (&*r).tables;
    std::ptr::drop_in_place(r);
    give_up(tables, REGION_TABLES);
}
/// Unmaps a domain heap's reservation. After `test_points::begin` it stays reserved with no access:
/// a use after free faults, and no later heap gets the address.
unsafe fn give_up(base: usize, size: usize) {
    #[cfg(any(test, feature = "test-points"))]
    if crate::test_points::on() {
        assert!(os::decommit(base as *mut u8, size), "poison a freed heap");
        return;
    }
    os::unreserve(base, size)
}


/// Region identity and address bounds, read on allocation and free. These are set during
/// setup and stay together on the read path while other threads commit and recycle chunks.
#[repr(C)]
pub struct ArenaRo {
    base: AtomicUsize,
    /// Domain regions own a mapping. The static arena embeds its tables.
    tables: usize,
    /// The owning heap's allocator entries, installed before publication and cleared at teardown.
    pub(super) program: AtomicPtr<super::domain::ProgramAllocator>,
    dynamic: bool,
    /// This program heap's small classes live in sub-chunks (`domain_subs`).
    #[cfg(test)]
    subs: bool,
    id: usize,
    /// The heap's first region (null: this is it), as named by `current_domain`.
    first: AtomicPtr<Arena>,
    /// A region reserved for one block larger than RESERVE: its size (0: a RESERVE region).
    single: AtomicUsize,
    /// RELAX_HEAP_CHECK (program heaps): one bit per 16 bytes of the reservation, set while
    /// a block starts there (0: off). See `heap_check_on`.
    live_bits: AtomicUsize,
}

/// A commit or decommit changes the byte count and the corresponding unit count together.
#[repr(C)]
struct ArenaCounts {
    committed: AtomicUsize,
    chunks: AtomicUsize,
    sub_chunks: AtomicUsize,
    decommit_calls: AtomicU64,
    decommitted_bytes: AtomicU64,
}

#[repr(C)]
pub struct Arena {
    ro: CachePadded<ArenaRo>,
    counts: CachePadded<ArenaCounts>,
    init: CachePadded<Mutex<bool>>,
    /// Advanced by the monitor; owners release free granules at most once per epoch.
    trim_epoch: CachePadded<AtomicUsize>,
    /// The next region, published while the first region's growing lock is held.
    next: CachePadded<AtomicPtr<Arena>>,
    growing: CachePadded<Mutex<()>>,
    /// First region only: the threads inside this heap (`enter_thread` .. `leave`), and
    /// `HEAP_GONE` once its `DomainHeap` is dropped.
    inside: CachePadded<AtomicUsize>,
    /// First region only: the owner's lease of the heap, for the last thread inside to release.
    kept: AtomicPtr<super::domain::Heap>,
}
/// In `Arena::inside`: the heap's owner is gone. Its memory goes with the last thread inside, and
/// with none inside it takes no thread in any more.
const HEAP_GONE: usize = 1 << (usize::BITS - 1);

#[repr(C)]
pub struct ArenaTables {
    /// One sub-chunk header per 128 KB of the reservation (0: this region has no sub-chunks).
    sub_meta: AtomicUsize,
    /// One bit per header ever used, including chunks split into sub-chunks.
    /// Scans must not fault in the rest of the table by taking their locks.
    visited: [AtomicU64; N / 64],
    warm: Warm<WARM_BYTES_MAX>,
    /// Warm large runs: (chunk index, committed bytes, chunks); see WARM_LARGE_MAX.
    warm_large: CachePadded<Mutex<WarmLarge, 2>>,
    warm_sub: Warm<WARM_SUB_BYTES_MAX>,
    pool: CachePadded<Mutex<Pool, 1>>,
    /// Per class, the stripes of `partial` that list a unit of it.
    listed: [CachePadded<StripeSet>; CLASSES],
    partial: [CachePadded<Mutex<Partial, 3>>; STRIPES],
    /// The stripes of `sub_pool` with a free sub-chunk.
    sub_free: CachePadded<StripeSet>,
    sub_pool: [CachePadded<Mutex<SubPool, 1>>; STRIPES],
    /// Held by the thread that cuts a chunk of the pool, until its sub-chunks are in `sub_pool`.
    sub_refill: CachePadded<Mutex<(), 1>>,
    /// 1: this group of the header table is committed and initialised (`cut_stripe`'s lock)
    meta_committed: [AtomicU8; META_GROUPS],
    headers: [Chunk; N],
}

// Preserve direct read access to the region fields, including `program` in the domain allocator.
impl std::ops::Deref for Arena {
    type Target = ArenaRo;
    fn deref(&self) -> &ArenaRo { &self.ro }
}
impl std::ops::Deref for ArenaRo {
    type Target = ArenaTables;
    #[inline(always)]
    fn deref(&self) -> &ArenaTables {
        if self.tables == 0 {
            return &DEFAULT.storage;
        }
        // SAFETY: the aligned mapping lives as long as this region and its
        // address is immutable after publication.
        unsafe { &*(self.tables as *const ArenaTables) }
    }
}
struct StaticArena {
    arena: Arena,
    storage: ArenaTables,
}
impl std::ops::Deref for StaticArena {
    type Target = Arena;
    fn deref(&self) -> &Arena { &self.arena }
}
// SAFETY: every field has a valid zero representation. Keep the tables in zero-fill.
static DEFAULT: StaticArena = unsafe { std::mem::zeroed() };
/// The heaps' true bounds in the child of a plain fork, which opened HEAPS_LOW/HIGH to every
/// address (`close_for_fork_child`): the parent's, and those of regions reserved since.
static PARENT_LOW: AtomicUsize = AtomicUsize::new(usize::MAX);
static PARENT_HIGH: AtomicUsize = AtomicUsize::new(0);
/// In the child of a plain fork: whether `p` may be a block of a domain heap (the true bounds).
#[inline]
pub fn in_parent_heaps(p: *mut u8) -> bool {
    let a = p as usize;
    a >= PARENT_LOW.load(Ordering::Acquire) && a < PARENT_HIGH.load(Ordering::Acquire)
}
/// Close every arena before releasing any inherited guards in the child of a plain fork. The
/// paths a parent takes read nothing new for it: the closing changes what they read already.
/// The calling thread, the child's only one, forgets its chunks ([`forget_thread_chunks`]), so
/// its allocations and frees miss the fast paths and reach the slow ones, where the closed flag
/// is read, before any arena lock (`alloc_slow`, `dealloc_slow`). The heaps' bounds open to
/// every address, so every free that is not an arena's reaches `dealloc_other` (domain.rs),
/// which finds the child's own system blocks first and leaves the rest to the true bounds
/// (`in_parent_heaps`). A check at the head of every allocation and free cost a burst arena's
/// frees 7% and a cold JIT compile 1% (11-23).
pub fn close_for_fork_child() {
    // (a nested fork's child: the bounds were opened by its parent, the true ones kept)
    if !super::ARENAS_CLOSED.swap(true, Ordering::AcqRel) {
        PARENT_LOW.fetch_min(HEAPS_LOW.swap(0, Ordering::AcqRel), Ordering::AcqRel);
        PARENT_HIGH.fetch_max(HEAPS_HIGH.swap(usize::MAX, Ordering::AcqRel), Ordering::AcqRel);
    }
    forget_thread_chunks();
}

/// The calling thread's chunk caches, forgotten in the child of a plain fork: nothing is handed
/// back (that takes the locks), the chunks stay as they are for good.
pub fn forget_thread_chunks() {
    let mine = CURRENT.try_with(|c| c.replace([NO_CURRENT; CLASSES]));
    let domain = DOMAIN.try_with(|t| t.current.replace([NO_CURRENT; CLASSES]));
    // (a test's simulated child: its thread takes them back as it reopens)
    #[cfg(test)]
    let _ = FORGOTTEN.try_with(|f| f.set(Some((mine.unwrap_or([NO_CURRENT; CLASSES]), domain.unwrap_or([NO_CURRENT; CLASSES])))));
    #[cfg(not(test))]
    let _ = (mine, domain);
}

#[cfg(test)]
thread_local! { static FORGOTTEN: Cell<Option<([Current; CLASSES], [Current; CLASSES])>> = const { Cell::new(None) }; }

/// The chunks `forget_thread_chunks` made this thread forget, its own again (a test's reopen).
#[cfg(test)]
pub(super) fn remember_thread_chunks() {
    if let Some((mine, domain)) = FORGOTTEN.try_with(|f| f.take()).ok().flatten() {
        let _ = CURRENT.try_with(|c| c.set(mine));
        let _ = DOMAIN.try_with(|t| t.current.set(domain));
    }
}

#[cfg(test)]
pub(super) fn reopen_after_test() {
    super::ARENAS_CLOSED.store(false, Ordering::Relaxed);
    HEAPS_LOW.store(PARENT_LOW.swap(usize::MAX, Ordering::AcqRel), Ordering::Release);
    HEAPS_HIGH.store(PARENT_HIGH.swap(0, Ordering::AcqRel), Ordering::Release);
    remember_thread_chunks();
}

#[cfg(test)]
thread_local! {
    /// The program heaps this thread makes from now on cut chunks into sub-chunks, as MakepadOS's do.
    pub(super) static SUBS_FOR_NEW_HEAPS: Cell<bool> = const { Cell::new(false) };
}
/// Whether the fast paths' read of the thread's record (`program_tls`) finds the one `DOMAIN` names.
#[cfg(test)]
pub(super) fn program_tls_agrees() -> bool {
    std::ptr::eq(program_tls().unwrap_or_else(program_tls_fill), domain_tls())
}

#[cfg(test)]
pub(super) fn hold_partial() -> impl Sized { DEFAULT.partial.each_ref().map(|p| lock(p)) }

impl Arena {
    /// Before publication, seed the one free run. Untouched
    /// chunks are already detached and released, including their remote lists.
    unsafe fn init_zeroed(&self) {
        let pool = &mut *self.pool.value.get();
        pool.heads[MAX_ORDER] = 1;
        pool.order_plus1[0] = (MAX_ORDER + 1) as u8;
    }

    /// The system allocator may eagerly clear over-aligned allocations. Map
    /// the cache-aligned tables directly so their untouched pages stay absent.
    unsafe fn map_tables() -> Option<usize> {
        let at = os::reserve(REGION_TABLES, PAGE, c"relax-domain tables");
        if at == 0 {
            return None;
        }
        os::no_huge_pages(at, REGION_TABLES);
        if !os::commit(at as *mut u8, REGION_TABLES) {
            os::unreserve(at, REGION_TABLES);
            return None;
        }
        Some(at)
    }

    pub fn create() -> Option<Box<Self>> {
        // SAFETY: every field has a valid all-zero representation. Install the
        // fresh mapping before any table access and before publishing the box.
        unsafe {
            let tables = Self::map_tables()?;
            let mut a = Box::<Self>::new_zeroed().assume_init();
            a.ro.tables = tables;
            a.ro.dynamic = true;
            #[cfg(test)]
            { a.ro.subs = SUBS_FOR_NEW_HEAPS.with(Cell::get); }
            a.ro.id = NEXT_ARENA_ID.fetch_add(1, Ordering::Relaxed);
            a.init_zeroed();
            if heap_check_on() {
                a.live_bits.store(os_bits_map(), Ordering::Relaxed);
            }
            // Private until DomainHeap publishes it. A child may create a domain,
            // but takes no arena lock and serves its allocations from the system heap.
            a.reserve_region();
            if a.base.load(Ordering::Relaxed) != 0 {
                Some(a)
            } else {
                None
            }
        }
    }
    /// The first region of this one's heap: the heap as `current_domain` names it.
    #[inline]
    fn first(&self) -> &Arena {
        match unsafe { self.first.load(Ordering::Relaxed).as_ref() } {
            Some(f) => f,
            None => self,
        }
    }
    /// The regions of this one's heap, first to last (a domain heap; any other arena is one region).
    pub fn regions(&self) -> impl Iterator<Item = &Arena> {
        std::iter::successors(Some(self.first()), |r| unsafe { r.next.load(Ordering::Acquire).as_ref() })
    }
    /// The resident bytes of this region's bookkeeping: its `Arena` and the touched pages of its
    /// tables, sub-chunk headers and RELAX_HEAP_CHECK bits (each mapping is reserved whole and
    /// faults in as it is used).
    pub fn metadata_resident_bytes(&self) -> usize {
        // SAFETY: each nonzero address is a mapping this region owns until it drops.
        let resident = |at: usize, size: usize| if at == 0 { 0 } else { unsafe { os::resident(at, size) }.unwrap_or(size) };
        // A domain heap's first region is boxed; an extra region's Arena sits in its tables mapping.
        let own = if self.dynamic && self.first.load(Ordering::Relaxed).is_null() { std::mem::size_of::<Self>() } else { 0 };
        own + resident(self.tables, REGION_TABLES) + self.sub_meta_resident()
            + resident(self.live_bits.load(Ordering::Relaxed), RESERVE / 128)
    }
    /// The resident bytes of the committed groups of the sub-chunk header table (the chunks ever
    /// used name them: most of its 128 MB was never committed).
    fn sub_meta_resident(&self) -> usize {
        let meta = self.sub_meta.load(Ordering::Acquire);
        if meta == 0 {
            return 0;
        }
        let (mut bytes, mut seen) = (0, NONE);
        for (index, _) in self.chunks() {
            let group = index / META_GROUP_CHUNKS;
            if group == seen {
                continue;
            }
            seen = group;
            if self.meta_committed[group].load(Ordering::Acquire) != 0 {
                // SAFETY: the group lies in the table, which stays mapped while the region does.
                bytes += unsafe { os::resident(meta + group * META_COMMIT_BYTES, META_COMMIT_BYTES) }.unwrap_or(META_COMMIT_BYTES);
            }
        }
        bytes
    }
    /// The address of the sub-chunk header table.
    #[cfg(test)]
    pub(super) fn sub_table(&self) -> usize {
        self.sub_meta.load(Ordering::Relaxed)
    }
    /// The bytes this region reserved.
    fn reach(&self) -> usize {
        match self.single.load(Ordering::Relaxed) {
            0 => RESERVE,
            n => n,
        }
    }
    fn holds(&self, p: *mut u8) -> bool {
        let base = self.base.load(Ordering::Relaxed);
        base != 0 && (p as usize).wrapping_sub(base) < self.reach()
    }
    /// The region of this one's heap that holds `p`, this one first.
    #[inline]
    pub fn region_of(&self, p: *mut u8) -> Option<&Arena> {
        if self.owns(p) {
            return Some(self);
        }
        self.other_region_of(p)
    }
    #[cold]
    #[inline(never)]
    fn other_region_of(&self, p: *mut u8) -> Option<&Arena> {
        self.regions().find(|r| r.holds(p))
    }
    /// A new region at the end of this heap's chain (`single`: reserved for one block of that many
    /// bytes; 0: a RESERVE region). Its tables are mapped, not allocated: in the run phase a domain
    /// thread's native allocations come from its own heap (memstat `run_alloc`), the full one.
    unsafe fn add_region(&self, single: usize) -> Option<&Arena> {
        let first = self.first();
        let tables = Self::map_tables()?;
        // SAFETY: the mapping includes an aligned zeroed Arena after the tables.
        let r = &mut *((tables + TABLE_BYTES) as *mut Arena);
        r.ro.tables = tables;
        *r.ro.program.get_mut() = first.program.load(Ordering::Relaxed);
        r.ro.dynamic = true;
        #[cfg(test)]
        { r.ro.subs = first.subs; }
        r.ro.id = NEXT_ARENA_ID.fetch_add(1, Ordering::Relaxed);
        r.init_zeroed();
        r.first.store(first as *const Arena as *mut Arena, Ordering::Relaxed);
        r.single.store(single, Ordering::Relaxed);
        if single != 0 {
            // the one block takes chunk 0 (`take_run`): nothing for the pool
            let pool = &mut *r.pool.value.get();
            pool.heads[MAX_ORDER] = 0;
            pool.order_plus1[0] = 0;
        } else if heap_check_on() {
            r.live_bits.store(os_bits_map(), Ordering::Relaxed);
        }
        if !r.init() {
            drop_region(r);
            return None;
        }
        let mut last = first;
        while let Some(n) = last.next.load(Ordering::Acquire).as_ref() {
            last = n;
        }
        last.next.store(r as *mut Arena, Ordering::Release);
        Some(r)
    }
    /// A domain heap's block this region has no room for (`alloc_slow` step 2 or 3): another region
    /// of the heap serves it, first to last (the earliest have had the longest to free space), or
    /// a new one; a block larger than a region gets a region of its own. A thread inside this
    /// region moves into the region that serves it: its current chunks go back here, and its next
    /// blocks come from there. One thread at a time adds a region, so a burst of threads that
    /// find the heap full adds one.
    #[cold]
    #[inline(never)]
    unsafe fn grow(&self, l: Layout, small: bool, class: usize, requested: usize, span: usize, step: u32) -> *mut u8 {
        let single = if span > RESERVE { (span + CHUNK - 1) & !(CHUNK - 1) } else { 0 };
        // (a block of a region of its own starts at the region: chunk 0 holds its state)
        if !self.dynamic || WEB_AT != 0 || single != 0 && l.align() > CHUNK {
            self.alloc_failed(step, l);
            return null_mut();
        }
        let first = self.first();
        let enter = self.cache_fast() && single == 0;
        let _adding = lock(&first.growing);
        for r in first.regions() {
            let fits = if single != 0 { r.single.load(Ordering::Relaxed) >= single } else { r.single.load(Ordering::Relaxed) == 0 };
            if !std::ptr::eq(r, self) && fits {
                let p = r.alloc_moved(l, small, class, requested, enter);
                if !p.is_null() {
                    return p;
                }
            }
        }
        let p = match first.add_region(single) {
            Some(r) => r.alloc_moved(l, small, class, requested, enter),
            None => null_mut(),
        };
        if p.is_null() {
            self.alloc_failed(step, l);
        }
        p
    }
    /// `grow`'s allocation in this region; `enter`: the calling thread moves into it first.
    unsafe fn alloc_moved(&self, l: Layout, small: bool, class: usize, requested: usize, enter: bool) -> *mut u8 {
        if enter {
            // the thread stays inside the heap: its count is the first region's, whichever it is in
            if let Some(cur) = domain_tls().arena.get().as_ref() {
                cur.detach_thread();
            }
            self.attach_thread();
        }
        self.alloc_slow(l, small, class, requested, false)
    }
    /// A run of `units` chunks of this region: from the pool, or a region for one block its chunk
    /// 0 while that is free (a claim under its lock; `unclaim` and the free put it back).
    fn take_run(&self, units: usize) -> Option<usize> {
        if self.single.load(Ordering::Relaxed) == 0 {
            return lock(&self.pool).take_units(units);
        }
        let mut s = lock(&self.headers[0].shared.state);
        if units * CHUNK > self.reach() || s.in_use || s.committed != 0 {
            return None;
        }
        s.in_use = true;
        Some(0)
    }
    /// A run `take_run` gave that was never used.
    fn unclaim(&self, run: usize, units: usize) {
        if self.single.load(Ordering::Relaxed) == 0 {
            lock(&self.pool).release_units(run, units);
        } else {
            lock(&self.headers[0].shared.state).in_use = false;
        }
    }
    /// A run whose chunk state is released and decommitted (its lock held) goes back: to the pool,
    /// or (a region for one block) it is free once its state says so.
    fn give_back(&self, run: usize, units: usize) {
        if self.single.load(Ordering::Relaxed) == 0 {
            lock(&self.pool).release_units(run, units);
        }
    }
    /// `with` on the thread's chunk cache. `try_with` of a const TLS without a destructor never
    /// fails and inlines to one thread-pointer-relative access; `with` stays a call.
    #[inline(always)]
    fn with_current<R>(&self, f: impl FnOnce(&Cell<[Current; CLASSES]>) -> R) -> R {
        if self.dynamic {
            return f(&domain_tls().current);
        }
        match CURRENT.try_with(f) {
            Ok(r) => r,
            // a const, destructor-free TLS cannot fail; if it somehow does, stop rather than guess
            Err(_) => std::process::abort(),
        }
    }
    fn try_current<R>(&self, f: impl FnOnce(&Cell<[Current; CLASSES]>) -> R) -> Result<R, makepad_thread_local::AccessError> {
        if self.dynamic {
            Ok(f(&domain_tls().current))
        } else {
            CURRENT.try_with(f)
        }
    }
    #[inline(always)]
    fn current_of(&self, class: usize) -> Current {
        self.with_current(|c| unsafe { c.as_ptr().cast::<Current>().add(class).read() })
    }
    #[inline(always)]
    fn set_current(&self, class: usize, v: Current) {
        self.with_current(|c| unsafe { c.as_ptr().cast::<Current>().add(class).write(v) })
    }
    /// Makes unit `index`, attached under its lock, the calling thread's current one of `class`.
    /// The thread has none: one overwritten here would stay attached with no owner.
    fn install_current(&self, class: usize, index: usize) {
        debug_assert!(self.current_of(class).index == NONE);
        self.set_current(class, Current { index });
    }
    #[inline]
    pub unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        self.alloc_counted(l, l.size())
    }
    #[inline]
    pub unsafe fn alloc_counted(&self, l: Layout, requested: usize) -> *mut u8 {
        self.alloc_inner(l, requested)
    }
    /// The calling thread enters this heap (its first region), unless its memory went.
    fn enter_thread(&self) {
        let count = |n: usize| (n != HEAP_GONE).then_some(n + 1);
        if self.inside.try_update(Ordering::AcqRel, Ordering::Acquire, count).is_ok() {
            self.attach_thread();
        }
    }
    /// First region only: every region that routes through the program's allocator routes through
    /// `ended` from now on, and so does one added later (it copies the first's entry).
    pub(super) fn end_program(&self, ended: *mut super::domain::ProgramAllocator) {
        let _adding = lock(&self.growing);
        for r in self.regions() {
            if !r.program.load(Ordering::Acquire).is_null() {
                r.program.store(ended, Ordering::Release);
            }
        }
    }
    /// The heap's owner is gone and hands its lease `heap` over: the last thread inside releases
    /// it as it leaves (`leave`). Returns how many are inside; with none, `heap` is still the caller's.
    pub(super) unsafe fn disown(&self, heap: *const super::domain::Heap) -> usize {
        self.kept.store(heap.cast_mut(), Ordering::Relaxed);
        self.inside.fetch_or(HEAP_GONE, Ordering::AcqRel)
    }
    /// The calling thread now allocates in this region of the heap it is inside.
    fn attach_thread(&self) {
        // (first access arms the destructor; past the thread's destructor round it fails: the
        // JIT's leave hands the chunks back then)
        let _ = DOMAIN_EXIT_GUARD.try_with(|_| {});
        let t = domain_tls();
        t.arena.set(self);
        t.id.set(self.id);
    }
    /// May this thread use its per-class chunk cache of this arena? A domain arena only for the
    /// threads that entered it (the cache holds the chunks of the arena they are in); the compiler
    /// arena for every thread (a thread without chunks has empty slots).
    #[inline(always)]
    fn cache_fast(&self) -> bool {
        !self.dynamic || domain_tls().id.get() == self.id
    }
    /// `cache_fast`, and the thread is not past its TLS destructors (it would never hand a new chunk back).
    fn cache_here(&self) -> bool {
        // a checked program heap has no thread chunk caches: every block goes through the
        // locked paths, which keep the live bits
        self.cache_fast() && (self.dynamic || !EXITED.try_with(|e| e.get()).unwrap_or(true)) && self.live_bits.load(Ordering::Relaxed) == 0
    }
    /// RELAX_HEAP_CHECK: sets (`live`) or clears the live bit of the block at `p`; returns
    /// whether it was set before. No-op (true for a clear, false for a set) when the check is off.
    #[inline]
    fn mark(&self, p: usize, live: bool) -> bool {
        let bits = self.live_bits.load(Ordering::Relaxed);
        if bits == 0 {
            return !live;
        }
        let k = (p - self.base.load(Ordering::Relaxed)) / 16;
        let w = unsafe { &*((bits + (k / 64) * 8) as *const AtomicU64) };
        let m = 1u64 << (k % 64);
        let old = if live { w.fetch_or(m, Ordering::Relaxed) } else { w.fetch_and(!m, Ordering::Relaxed) };
        old & m != 0
    }
    /// RELAX_HEAP_CHECK: a block marked in the `committed` bytes at offset `at` (a chunk or
    /// sub-chunk being released), or None.
    fn live_in(&self, at: usize, committed: usize) -> Option<usize> {
        let bits = self.live_bits.load(Ordering::Relaxed);
        if bits == 0 {
            return None;
        }
        let k0 = at / 16;
        for wi in k0 / 64..(k0 + committed / 16 + 63) / 64 {
            let v = unsafe { &*((bits + wi * 8) as *const AtomicU64) }.load(Ordering::Relaxed);
            if v != 0 {
                return Some(self.base.load(Ordering::Relaxed) + (wi * 64 + v.trailing_zeros() as usize) * 16);
            }
        }
        None
    }
    fn visit(&self, index: usize) {
        let word = &self.visited[index / 64];
        let bit = 1 << (index % 64);
        if word.load(Ordering::Relaxed) & bit == 0 {
            word.fetch_or(bit, Ordering::Relaxed);
        }
    }
    /// The bits only grow. The state lock or subdivided flag still guards the
    /// contents, so a concurrent first use can be seen on the next pass.
    fn chunks(&self) -> impl Iterator<Item = (usize, &Chunk)> {
        self.visited.iter().enumerate().flat_map(move |(word, bits)| {
            let mut bits = bits.load(Ordering::Relaxed);
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let index = word * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some((index, &self.headers[index]))
            })
        })
    }
    pub fn requested_bytes(&self) -> usize {
        // Owner stores and remote additions avoid an RMW on the owner's path. Counters are
        // cumulative across handoffs, so a delayed remote free cannot hit a reset counter. Like
        // other allocator stats, concurrent inspection is approximate.
        let chunks = self.chunks().fold(0usize, |n, (_, h)| n.wrapping_add(
            h.owner.account.load(Ordering::Relaxed).wrapping_sub(h.shared.remote_bytes.load(Ordering::Relaxed))
        ));
        // (a free sub-chunk's two counters are equal)
        let all = self.subs().fold(chunks, |n, (_, h)| n.wrapping_add(
            h.owner.account.load(Ordering::Relaxed).wrapping_sub(h.shared.remote_bytes.load(Ordering::Relaxed))
        ));
        (all as isize).max(0) as usize
    }
    /// Makes the chunk the calling thread's: its free list, bump and live count move to `owned`
    /// and the remote list opens. Called with the chunk's lock held.
    unsafe fn attach(&self, h: &Chunk, s: &State) {
        // (a chunk taken from the lists had its free pages released there: no trim before the next epoch)
        *h.owner.owned.get() = Owned { free: s.free, stride: s.stride, limit: s.committed, trim_seen: self.trim_epoch.load(Ordering::Relaxed) };
        h.owner.bump.store(s.bump, Ordering::Relaxed);
        h.owner.live.store(h.shared.live.load(Ordering::Relaxed), Ordering::Relaxed);
        if self.dynamic {
            h.shared.owner_quiet.store(quiet_here(), Ordering::Relaxed);
        }
        h.shared.remote.open();
    }
    /// Takes the blocks other threads freed into the owner's free list.
    unsafe fn drain(&self, h: &Chunk, mut p: usize) {
        let o = &mut *h.owner.owned.get();
        while p != 0 {
            let next = *(p as *const usize);
            h.owner.live.store(h.owner.live.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
            *(p as *mut usize) = o.free;
            o.free = p;
            p = next;
        }
    }
    /// Gives the owner's chunk back to the shared state (the owner thread only; its lock is held).
    unsafe fn handoff(&self, index: usize, s: &mut State) {
        let h = &self.headers[index];
        self.drain(h, h.shared.remote.close());
        h.shared.owner_quiet.store(0, Ordering::Relaxed);
        let o = &*h.owner.owned.get();
        s.free = o.free;
        s.bump = h.owner.bump.load(Ordering::Relaxed);
        h.shared.live.store(h.owner.live.load(Ordering::Relaxed), Ordering::Relaxed);
        s.attached = false;
        s.trim_live = usize::MAX;
        if h.owner.live.load(Ordering::Relaxed) == 0 {
            self.release_empty(index, s);
        } else if COMPILER && (s.free != 0 || s.bump + s.stride <= CHUNK) {
            self.partial_push(index, s.class);
        }
    }
    /// The owner freed a block of its current chunk `index` of `class`, leaving `live` blocks
    /// (`tick_at`), with more than OWNED_KEEP_MAX carved (cheap tests on the free path; the checks
    /// here are rare). An emptied chunk that has been carved far goes back at once (its pages are released as before; a lightly
    /// used one stays the thread's, ready for its next block). In a program heap, a chunk carved
    /// far whose live blocks fill under a quarter of it gives its whole free granules to the OS,
    /// once per trim epoch: a thread's current chunks keep what a burst left free (a large app: 122 MB
    /// of whole free 4 KB pages in 800 current chunks of 55 threads), and only the owner may
    /// rewrite its free list. The released slots leave the list until the chunk is handed back.
    #[inline]
    unsafe fn owned_tick(&self, index: usize, class: usize, live: usize) {
        if live == 0 {
            // (no free of another thread waits on its remote list: those count as live)
            self.release_emptied(index, class);
            return;
        }
        if !self.dynamic {
            return;
        }
        let epoch = self.trim_epoch.load(Ordering::Relaxed);
        // (the pass looks at this chunk too)
        if self.epoch_pass(epoch) {
            return;
        }
        self.trim_owned(index, live, epoch);
    }
    /// Once per epoch the calling thread, inside this heap, settles all its current chunks, not only
    /// the one a tick looks at: the blocks other threads freed into them wait on their remote lists,
    /// and the classes it stopped using have no other moment for it (a thread that never waits in
    /// std, as a UI thread in its event loop). (Only the pass reads the remote lists: other threads
    /// write that line.) False: it did in this epoch already.
    unsafe fn epoch_pass(&self, epoch: usize) -> bool {
        DOMAIN.try_with(|t| {
            if t.pass.get() != epoch && std::ptr::eq(t.arena.get(), self) {
                t.pass.set(epoch);
                self.owner_pass(t);
                true
            } else {
                false
            }
        }) == Ok(true)
    }
    /// A sparse current chunk `index` of the calling owner (`live` blocks) gives its whole free
    /// granules back, once per trim epoch.
    unsafe fn trim_owned(&self, index: usize, live: usize, epoch: usize) {
        let h = self.headers.get_unchecked(index);
        let o = &mut *h.owner.owned.get();
        let bump = h.owner.bump.load(Ordering::Relaxed);
        if bump < OWNED_TRIM_MIN || live * o.stride * 4 >= bump || o.trim_seen == epoch {
            return;
        }
        o.trim_seen = epoch;
        let mut s = lock(&h.shared.state);
        let chunk = self.base.load(Ordering::Relaxed) + index * CHUNK;
        if let Some(head) = self.drop_free_granules(index, &mut s, chunk, o.stride, bump, o.free) {
            o.free = head;
        }
    }
    /// A detached chunk `index` of a program heap (its lock held, `live` blocks) that a free left
    /// sparse, its live blocks filling under a quarter of what it carved, gives its whole free
    /// granules back at once, and again each time its live blocks halve: a chunk emptied by a
    /// burst of frees is walked a few times, not at every free. They went back only on a trim,
    /// which a program at rest gets only when something compiles (a large app kept them through hours of
    /// edits).
    unsafe fn trim_detached(&self, index: usize, s: &mut State, live: usize) {
        if s.stride == 0 || s.committed == 0 || s.bump < OWNED_TRIM_MIN || live * s.stride * 4 >= s.bump || live * 2 > s.trim_live {
            return;
        }
        s.trim_live = live;
        let chunk = self.base.load(Ordering::Relaxed) + index * CHUNK;
        let (stride, bump, free) = (s.stride, s.bump, s.free);
        if let Some(head) = self.drop_free_granules(index, s, chunk, stride, bump, free) {
            s.free = head;
        }
    }
    /// The monitor (`densify`, chunk `index` attached, its lock held) settles a current chunk whose
    /// owner is blocked in a wait, as the owner's own pass would: the blocks other threads freed
    /// into it are its free list's again, and, sparse, it gives its whole free pages back. A pool
    /// worker that did a job and now waits for the next kept what the others freed of its blocks
    /// (25-55 MB on the remote lists of waiting workers in one measured app). A chunk that sat through a whole
    /// epoch unchanged gives its whole free pages back at any fill, once: the waiting pool workers
    /// of one measured app session held 155 MB of whole free pages in current chunks at least a quarter
    /// live, which the sparse rule never trims. A busy owner changes its chunks between passes and
    /// is never walked for it. A trim the program asks for (`trim`, `force`) walks it at once, at
    /// any fill, unless it was walked at this very state. The owner's `quiet` word makes it safe:
    /// taken from QUIET_WAITING, the owner, waking, waits for it to be handed back.
    unsafe fn settle_for_waiting_owner(&self, index: usize, h: &Chunk, s: &mut State, epoch: usize, force: bool) {
        if !COMPILER {
            return;
        }
        let Some(_claim) = self.claim_waiting_owner(&h.shared.owner_quiet) else { return };
        if h.shared.remote.pending() {
            self.drain(h, h.shared.remote.take());
        }
        let o = &mut *h.owner.owned.get();
        let (live, bump) = (h.owner.live.load(Ordering::Relaxed), h.owner.bump.load(Ordering::Relaxed));
        let mark = idle_mark(o.free, live, bump);
        let sparse = live * o.stride * 4 < bump && o.trim_seen != epoch;
        let idle = s.trim_live == mark;
        let walked = s.trim_live == mark | 1;
        if bump >= OWNED_TRIM_MIN && (sparse || idle || force && !walked) {
            o.trim_seen = epoch;
            let chunk = self.base.load(Ordering::Relaxed) + index * CHUNK;
            if let Some(head) = self.drop_free_granules(index, s, chunk, o.stride, bump, o.free) {
                o.free = head;
            }
            // walked at this state: the next pass walks it only after it changed and sat again
            s.trim_live = idle_mark(o.free, live, bump) | 1;
        } else if s.trim_live & !1 != mark {
            s.trim_live = mark;
        }
    }
    /// Claims an attached chunk or sub-chunk from its owner, whose quiet word `owner` names, while
    /// that is blocked in a wait. None: it runs.
    ///
    /// SAFETY: the chunk's lock is held until the claim drops (the owner's record lives as long as
    /// the chunk is attached). The owner keeps off its chunks meanwhile: `domain_wait`'s contract.
    unsafe fn claim_waiting_owner<'a>(&self, owner: &'a AtomicUsize) -> Option<Settling<'a>> {
        let q = (owner.load(Ordering::Relaxed) as *const AtomicU8).as_ref()?;
        q.compare_exchange(QUIET_WAITING, QUIET_SETTLING, Ordering::Acquire, Ordering::Relaxed).ok()?;
        Some(Settling(q))
    }
    /// Is unit `index` the calling thread's own current one of `class`?
    #[inline(always)]
    fn is_mine(&self, index: usize, class: usize) -> bool {
        self.cache_fast() && self.current_of(class).index == index
    }
    /// The owner thread `t` of this program heap settles its current chunks (`domain_wait`, the
    /// first tick of an epoch): what other threads freed into them is its own again, an emptied
    /// one goes back, a sparse one gives its whole free pages back.
    unsafe fn owner_pass(&self, t: &DomainTls) {
        if !COMPILER || !self.dynamic {
            return;
        }
        let epoch = self.trim_epoch.load(Ordering::Relaxed);
        for class in 0..CLASSES {
            let c = t.current.as_ptr().cast::<Current>().add(class).read();
            if c.index == NONE {
                continue;
            }
            if self.subbed(class) {
                self.settle_owned_sub(c.index, class, epoch, false);
                continue;
            }
            let h = self.headers.get_unchecked(c.index);
            if h.shared.remote.pending() {
                self.drain(h, h.shared.remote.take());
            }
            let (live, bump) = (h.owner.live.load(Ordering::Relaxed), h.owner.bump.load(Ordering::Relaxed));
            if live == 0 && bump > OWNED_KEEP_MAX {
                self.release_emptied(c.index, class);
            } else if live != 0 {
                self.trim_owned(c.index, live, epoch);
            }
        }
    }
    /// A trim the program asked for (`trim`), on its own thread `t` inside this program heap: its
    /// current chunks give their whole free pages back at any fill, as a waiting owner's do,
    /// after taking what other threads freed into them; an emptied one goes back. An app asks from
    /// a pool worker at its quiet points, and its own chunks were the ones the trim skipped.
    /// Inside a wait the thread announced it ends the announcement first: the pass needs the chunks
    /// back from whoever settles one.
    unsafe fn owner_trim(&self, t: &DomainTls) {
        domain_wait_done();
        let epoch = self.trim_epoch.load(Ordering::Relaxed);
        for class in 0..CLASSES {
            let c = t.current.as_ptr().cast::<Current>().add(class).read();
            if c.index == NONE {
                continue;
            }
            if self.subbed(class) {
                self.settle_owned_sub(c.index, class, epoch, true);
                continue;
            }
            let h = self.headers.get_unchecked(c.index);
            if h.shared.remote.pending() {
                self.drain(h, h.shared.remote.take());
            }
            let o = &mut *h.owner.owned.get();
            let (live, bump) = (h.owner.live.load(Ordering::Relaxed), h.owner.bump.load(Ordering::Relaxed));
            if live == 0 && bump > OWNED_KEEP_MAX {
                self.release_emptied(c.index, class);
                continue;
            }
            if bump < OWNED_TRIM_MIN {
                continue;
            }
            let mut s = lock(&h.shared.state);
            if s.trim_live == idle_mark(o.free, live, bump) | 1 {
                continue;
            }
            o.trim_seen = epoch;
            let chunk = self.base.load(Ordering::Relaxed) + c.index * CHUNK;
            if let Some(head) = self.drop_free_granules(c.index, &mut s, chunk, o.stride, bump, o.free) {
                o.free = head;
            }
            s.trim_live = idle_mark(o.free, live, bump) | 1;
        }
    }
    /// The thread's current chunk of `class` has no live block left and a large carved part: it
    /// leaves the thread and its pages go back to the OS (or the warm list).
    #[cold]
    #[inline(never)]
    unsafe fn release_emptied(&self, index: usize, class: usize) {
        self.set_current(class, NO_CURRENT);
        let mut s = lock(&self.headers[index].shared.state);
        self.handoff(index, &mut s);
    }
    unsafe fn release_empty(&self, index: usize, s: &mut State) {
        let h = &self.headers[index];
        if let Some(p) = self.live_in(index * CHUNK, s.committed) {
            heap_check_fail(b"a chunk with no live block by its count still holds the block at", p, index, s.stride);
        }
        s.in_use = false;
        if h.shared.in_part.load(Ordering::Relaxed) {
            self.partial_remove(index, s.class);
        }
        if !COMPILER && s.stride != 0 && s.bump <= BURST_WARM_TOUCHED_MAX && s.dropped == 0
            && lock(burst_warm_slot()).put_chunk(index, s.committed) {
            return;
        }
        // (a transient job leaves nothing in the shared lists)
        let share = COMPILER || !super::transient_active();
        // (one with pages given back never waits warm: its next user would not take them again)
        if share && s.stride != 0 && s.bump <= WARM_TOUCHED_MAX && s.dropped == 0 && self.warm.put(index, s.bump) {
            return;
        }
        // (nor one shrunk to fewer chunks than its run has: it would hold the run's address space)
        if share && s.stride == 0 && index == s.run && s.committed <= WARM_LARGE_ONE_MAX && s.committed.div_ceil(CHUNK) == s.units && self.warm_large_put(index, s.committed, s.units) {
            return;
        }
        // The chunk goes back to the shared pool, where a later large block expects zeros
        // (alloc_zeroed skips the write): `decommit` guarantees them. An OS failure quarantines
        // it: released and committed, never reused.
        event(E_DECOMMIT);
        let address = self.base.load(Ordering::Relaxed) + index * CHUNK;
        self.unhuge(index, address, s.committed);
        if self.decommit(address as *mut u8, s.committed) {
            self.counts.committed.fetch_sub(s.committed, Ordering::Relaxed);
            self.counts.chunks.fetch_sub((s.committed + CHUNK - 1) / CHUNK, Ordering::Relaxed);
            s.committed = 0;
            self.give_back(s.run, s.units);
        }
    }
    unsafe fn decommit(&self, address: *mut u8, size: usize) -> bool {
        if !os::decommit(address, size) {
            return false;
        }
        if !self.dynamic {
            self.counts.decommit_calls.fetch_add(1, Ordering::Relaxed);
            self.counts.decommitted_bytes.fetch_add(size as u64, Ordering::Relaxed);
        }
        true
    }
    pub fn committed(&self) -> usize {
        self.counts.committed.load(Ordering::Relaxed)
    }
    /// This region's address range.
    pub fn range(&self) -> (usize, usize) {
        (self.base.load(Ordering::Acquire), self.reach())
    }
    /// Reserves the address range on first use. False when the OS refused (callers then fall back
    /// to the system heap).
    pub fn init(&self) -> bool {
        if arenas_closed() { return false; }
        if self.base.load(Ordering::Acquire) == 0 {
            let mut tried = lock(&self.init);
            if !*tried {
                *tried = true;
                self.reserve_region();
            }
        }
        self.base.load(Ordering::Relaxed) != 0
    }
    // Called under init, or on a freshly created domain arena before publication.
    fn reserve_region(&self) {
        // the static arena's non-zero state (a domain arena's was set by `create`)
        if !self.dynamic {
            unsafe { self.init_zeroed() };
        }
        let base = unsafe {
            if WEB_AT != 0 {
                os::reserve_at(WEB_AT, RESERVE, LABEL)
            } else {
                os::reserve(self.reach(), CHUNK, if self.dynamic { c"relax-domain" } else { LABEL })
            }
        };
        // every arena. A domain heap (the program's heap, as its malloc would be) gets
        // them back per chunk once a chunk is dense (`densify`): huge pages everywhere cost
        // a large app 2-2.4 GB resident for 100 MB in use, none at all cost a game's warm
        // frames +4% UI-thread CPU and cold start +5 s on a node (JITMEM.REPORT.md)
        if base != 0 {
            unsafe { os::no_huge_pages(base, self.reach()) };
        }
        // the sub-chunk header table: reserved here, committed as chunks are cut. Without it the
        // arena stays closed (a static one's callers fall back to the system heap). A region for
        // one block never cuts a chunk.
        let base = if base != 0 && self.small_subbed() && self.single.load(Ordering::Relaxed) == 0 {
            let meta = unsafe { os::reserve(SUB_META_RESERVE, PAGE, if self.dynamic { c"relax-domain tables" } else { LABEL }) };
            if meta == 0 {
                unsafe { os::unreserve(base, self.reach()) };
                0
            } else {
                unsafe { os::no_huge_pages(meta, SUB_META_RESERVE) };
                self.sub_meta.store(meta, Ordering::Release);
                base
            }
        } else {
            base
        };
        if base != 0 && self.dynamic {
            HEAPS_LOW.fetch_min(base, Ordering::Release);
            HEAPS_HIGH.fetch_max(base + self.reach(), Ordering::Release);
            if arenas_closed() {
                PARENT_LOW.fetch_min(base, Ordering::AcqRel);
                PARENT_HIGH.fetch_max(base + self.reach(), Ordering::AcqRel);
            }
        }
        self.base.store(base, Ordering::Release);
    }
    #[inline(always)]
    /// Whether `p` lies in this region's first RESERVE bytes (all of it but for a region for one
    /// block, `region_of`).
    pub fn owns(&self, p: *mut u8) -> bool {
        let base = self.base.load(Ordering::Relaxed);
        base != 0 && (p as usize).wrapping_sub(base) < RESERVE
    }
    /// (committed payload bytes, requested live bytes, committed 2 MB chunk equivalents).
    /// Counters are independent snapshots. Headers/pool metadata are fixed static storage.
    pub fn stats(&self) -> (usize, usize, usize) {
        if arenas_closed() { return (0, 0, 0); }
        (
            self.counts.committed.load(Ordering::Relaxed),
            // live bytes are kept per chunk: a process-wide counter was one contended cache line
            // written by every compile thread on every alloc and free
            self.requested_bytes(),
            self.counts.chunks.load(Ordering::Relaxed) + self.counts.sub_chunks.load(Ordering::Relaxed).div_ceil(SUBS_PER_CHUNK),
        )
    }
    /// (bytes touched, bytes in live slots, bytes in large blocks, chunks in the partial list):
    /// touched - live slots = what small chunks hold free; slots - requested = rounding up to the class.
    pub fn detail(&self) -> (usize, usize, usize, usize) {
        if arenas_closed() { return (0, 0, 0, 0); }
        let (mut touched, mut slots, mut large, mut listed) = (0, 0, 0, 0);
        for (_, h) in self.chunks() {
            let s = lock(&h.shared.state);
            if s.committed == 0 {
                continue;
            }
            if s.stride == 0 {
                large += s.committed;
            } else if s.attached {
                // the owner thread updates these without the lock: a racy, approximate read
                touched += h.owner.bump.load(Ordering::Relaxed).min(CHUNK);
                slots += h.owner.live.load(Ordering::Relaxed) * s.stride;
            } else {
                touched += s.bump.min(CHUNK);
                slots += h.shared.live.load(Ordering::Relaxed) * s.stride;
            }
            if h.shared.in_part.load(Ordering::Relaxed) {
                listed += 1;
            }
        }
        for (_, h) in self.subs() {
            let s = lock(&h.shared.state);
            if s.committed == 0 {
                continue;
            }
            let (bump, live) = Self::sub_carved_live(h, &s);
            touched += bump;
            slots += live * s.stride as usize;
            if h.shared.in_part.load(Ordering::Relaxed) {
                listed += 1;
            }
        }
        (touched, slots, large, listed)
    }
    /// Where the committed bytes are (`memory`'s arena census): [small chunks, their touched bytes,
    /// their live blocks, their live slot bytes, touched bytes of small chunks with <= 4 live
    /// blocks (pinned by a few survivors), large runs, large committed bytes, the 4 largest runs].
    pub fn census(&self) -> [usize; 11] {
        if arenas_closed() { return [0; 11]; }
        let mut c = [0usize; 11];
        for (_, h) in self.chunks() {
            let s = lock(&h.shared.state);
            if s.committed == 0 {
                continue;
            }
            if s.stride == 0 {
                c[5] += 1;
                c[6] += s.committed;
                let mut v = s.committed;
                for k in 7..11 {
                    if v > c[k] {
                        std::mem::swap(&mut v, &mut c[k]);
                    }
                }
                continue;
            }
            let (bump, live) = if s.attached {
                // the owner thread updates these without the lock: a racy, approximate read
                (h.owner.bump.load(Ordering::Relaxed).min(CHUNK), h.owner.live.load(Ordering::Relaxed))
            } else {
                (s.bump.min(CHUNK), h.shared.live.load(Ordering::Relaxed))
            };
            c[0] += 1;
            c[1] += bump;
            c[2] += live;
            c[3] += live * s.stride;
            if live <= 4 {
                c[4] += bump;
            }
        }
        for (_, h) in self.subs() {
            let s = lock(&h.shared.state);
            if s.committed == 0 {
                continue;
            }
            let (bump, live) = Self::sub_carved_live(h, &s);
            c[0] += 1;
            c[1] += bump;
            c[2] += live;
            c[3] += live * s.stride as usize;
            if live <= 4 {
                c[4] += bump;
            }
        }
        c
    }
    /// (carved bytes, live blocks) of a committed sub-chunk whose lock is held (`s`).
    fn sub_carved_live(h: &SubChunk, s: &SubState) -> (usize, usize) {
        if !s.in_use {
            (s.bump as usize, 0)
        } else if s.attached {
            // the owner thread updates these without the lock: a racy, approximate read
            (h.owner.bump.load(Ordering::Relaxed) as usize, h.owner.live.load(Ordering::Relaxed) as usize)
        } else {
            (s.bump as usize, h.shared.live.load(Ordering::Relaxed) as usize)
        }
    }
    /// Domain heaps: the chunk's huge-page mark goes (its pages are going back, or it turned
    /// sparse): khugepaged would otherwise fill a sparse chunk's holes back to 2 MB.
    unsafe fn unhuge(&self, index: usize, address: usize, len: usize) {
        if self.dynamic && self.headers[index].shared.huge.swap(false, Ordering::Relaxed) {
            os::huge_pages(address, len, false);
        }
    }
    /// Domain heaps, once a second on every platform: the next trim epoch starts (each thread
    /// settles its current chunks again, `owned_tick`) and the current chunks of threads blocked in
    /// a wait are settled for them (`settle_for_waiting_owner`). With transparent huge pages
    /// (Linux), a program heap's chunks are reserved without huge pages, and only dense ones get
    /// them. A thread keeps a current chunk per size class, so a program with 37 threads held 1212
    /// chunks with 166 MB carved (a large app); with huge pages everywhere, khugepaged turned every one of
    /// them into 2 MB resident (2-2.4 GB for 100 MB in use), while huge pages are worth having on
    /// dense heap data (a game's UI-thread CPU). Each pass marks for huge pages, and collapses
    /// at once: a thread's current chunk carved at least half way, another small chunk at least
    /// half full of live blocks, a large block of a whole 2 MB or more. A marked chunk no thread
    /// allocates in that fell under 1/8 live loses its mark (the trim's page release then shrinks
    /// it). At most `budget` collapses per pass. Returns the collapses done.
    pub fn densify(&self, budget: usize) -> usize {
        if arenas_closed() { return 0; }
        let base = self.base.load(Ordering::Relaxed);
        if !self.dynamic || base == 0 {
            return 0;
        }
        // (the pass is the monitor's second: the threads' current chunks may trim again)
        let epoch = self.trim_epoch.fetch_add(1, Ordering::Relaxed) + 1;
        let mut done = 0;
        for (index, h) in self.chunks() {
            let mut s = lock(&h.shared.state);
            if s.committed == 0 || !s.in_use {
                continue;
            }
            if s.attached && s.stride != 0 {
                unsafe { self.settle_for_waiting_owner(index, h, &mut s, epoch, false) };
            }
            if !os::THP {
                continue;
            }
            let address = base + index * CHUNK;
            let huge = h.shared.huge.load(Ordering::Relaxed);
            if s.stride == 0 {
                let whole = s.committed & !(CHUNK - 1);
                if !huge && index == s.run && whole != 0 && done < budget {
                    h.shared.huge.store(true, Ordering::Relaxed);
                    unsafe { os::huge_pages(address, whole, true) };
                    done += 1;
                }
                continue;
            }
            // a thread's current chunk is hot whatever is live in it at this moment (a frame's
            // temporaries come and go there): carved half way, it is dense enough -- unless its
            // live blocks fill under a quarter of what it carved: that one gives its free pages
            // back (`owned_tick`), and a huge page would keep them. A chunk that gave pages back
            // never gets one: the collapse would fill those pages again, resident, while their
            // slots stay off the free list until the chunk is released.
            let attached = s.attached;
            let (dense, sparse) = if attached {
                // the owner thread updates these without the lock: a racy, approximate read
                let (bump, live) = (h.owner.bump.load(Ordering::Relaxed), h.owner.live.load(Ordering::Relaxed));
                let sparse = bump >= OWNED_TRIM_MIN && live * s.stride * 4 < bump;
                (bump >= CHUNK / 2 && !sparse, sparse)
            } else {
                (h.shared.live.load(Ordering::Relaxed) * s.stride >= CHUNK / 2, h.shared.live.load(Ordering::Relaxed) * s.stride < CHUNK / 8)
            };
            if !huge && s.committed == CHUNK && dense && s.dropped == 0 && done < budget {
                h.shared.huge.store(true, Ordering::Relaxed);
                unsafe { os::huge_pages(address, CHUNK, true) };
                done += 1;
            } else if huge && sparse {
                h.shared.huge.store(false, Ordering::Relaxed);
                unsafe { os::huge_pages(address, CHUNK, false) };
            }
        }
        // (a cut chunk gets no huge page: its sub-chunks give their granules back one by one)
        if self.domain_subs() {
            for (idx, h) in self.subs() {
                let mut s = lock(&h.shared.state);
                if s.in_use && s.attached {
                    // SAFETY: the lock of `idx` is held, and `s` is its state.
                    unsafe { self.settle_sub_for_waiting_owner(idx, h, &mut s, epoch, false) };
                }
            }
        }
        done
    }
    /// Where the committed bytes of the small chunks are, by chunk state, with what is resident
    /// (mincore): rows [attached to a thread, listed for reuse, released (warm), detached and
    /// unlisted (full)], columns [chunks, touched bytes, live slot bytes, resident bytes]; then
    /// [large runs, committed, resident]; then [sparse chunks (live slots under 1/8 of touched),
    /// their resident bytes]; then [chunks committed before the last `mark_old`, their live slot
    /// bytes, their resident bytes]; then the free granules of attached and of listed chunks, the
    /// requested bytes of attached ones, and their slots on remote lists (for attached chunks the
    /// free granules and remote slots only of the calling thread and of waiting owners); then the
    /// requested bytes of the large blocks (`memory`'s arena states).
    /// Does block `p` (of this arena) lie in a chunk marked old (`mark_old`)?
    pub fn is_old(&self, p: *const u8) -> bool {
        let base = self.base.load(Ordering::Relaxed);
        let off = (p as usize).wrapping_sub(base);
        if base == 0 || off >= RESERVE {
            return false;
        }
        let h = &self.headers[off / CHUNK];
        if h.shared.subdivided.load(Ordering::Acquire) {
            return self.sub_hdr(off >> SUB_SHIFT).shared.old.load(Ordering::Relaxed);
        }
        h.shared.old.load(Ordering::Relaxed)
    }
    /// Every committed chunk is old from now on (`states`' last row; a settle rebuild calls it,
    /// before it drops the cold state). Old chunks drain: they leave the list of chunks with free
    /// slots and never join it again, so what is allocated from now on packs into fresh chunks
    /// instead of filling the holes between the cold state's blocks, and an old chunk is released
    /// once its last block goes. (Filled holes kept every page of every cold chunk resident: 39 MB
    /// live held 841 MB on 16 KB pages.) The threads hand their current chunks back at their next
    /// slow path, so those drain too.
    pub fn mark_old(&self) {
        if arenas_closed() { return; }
        for (index, h) in self.chunks() {
            let s = lock(&h.shared.state);
            h.shared.old.store(s.committed != 0, Ordering::Relaxed);
            if s.committed != 0 && h.shared.in_part.load(Ordering::Relaxed) {
                self.partial_remove(index, s.class);
            }
        }
        for (idx, h) in self.subs() {
            let s = lock(&h.shared.state);
            h.shared.old.store(s.committed != 0, Ordering::Relaxed);
            if s.committed != 0 && h.shared.in_part.load(Ordering::Relaxed) {
                self.partial_remove(idx, s.class as usize);
            }
        }
        if COMPILER && !self.dynamic {
            HAND_BACK.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn states(&self) -> [usize; 29] {
        if arenas_closed() { return [0; 29]; }
        let mut c = [0usize; 29];
        let base = self.base.load(Ordering::Relaxed);
        if base == 0 {
            return c;
        }
        for (index, h) in self.chunks() {
            let s = lock(&h.shared.state);
            if s.committed == 0 {
                continue;
            }
            let res = unsafe { os::resident(base + index * CHUNK, s.committed) }.unwrap_or(s.committed);
            if s.stride == 0 {
                c[16] += 1;
                c[17] += s.committed;
                c[18] += res;
                // the requested bytes of the live large block (a warm run: none)
                if s.in_use {
                    c[28] += net_bytes(&h.owner.account, &h.shared.remote_bytes);
                }
                continue;
            }
            let (row, bump, live) = if !s.in_use {
                (2, s.bump.min(CHUNK), 0)
            } else if s.attached {
                // the owner thread updates these without the lock: a racy, approximate read
                (0, h.owner.bump.load(Ordering::Relaxed).min(CHUNK), h.owner.live.load(Ordering::Relaxed))
            } else if h.shared.in_part.load(Ordering::Relaxed) {
                (1, s.bump.min(CHUNK), h.shared.live.load(Ordering::Relaxed))
            } else {
                (3, s.bump.min(CHUNK), h.shared.live.load(Ordering::Relaxed))
            };
            c[row * 4] += 1;
            c[row * 4 + 1] += bump;
            c[row * 4 + 2] += live * s.stride;
            c[row * 4 + 3] += res;
            if row != 2 && live * s.stride * 8 < bump {
                c[19] += 1;
                c[20] += res;
            }
            if row != 2 && h.shared.old.load(Ordering::Relaxed) {
                c[21] += 1;
                c[22] += live * s.stride;
                c[23] += res;
            }
            // whole free granules in the carved part (what a page release could give back)
            if row == 1 {
                c[25] += Self::free_granule_bytes(base + index * CHUNK, bump, s.stride, s.free);
            }
            // attached chunks: the requested bytes of their live blocks. The free granules, and the
            // blocks other threads freed that wait on the remote list, only where the lists hold
            // still: the calling thread's own chunk, or that of an owner blocked in a wait. A
            // running owner changes its lists without the lock, and reuses the blocks they link.
            if row == 0 {
                c[26] += net_bytes(&h.owner.account, &h.shared.remote_bytes);
                let mine = self.is_mine(index, s.class);
                // SAFETY: the chunk's lock is held past the claim.
                let claim = if mine { None } else { unsafe { self.claim_waiting_owner(&h.shared.owner_quiet) } };
                if mine || claim.is_some() {
                    // SAFETY: the owner is this thread or waits for the claim to drop.
                    let (head, queued) = unsafe { ((*h.owner.owned.get()).free, h.shared.remote.queued()) };
                    c[24] += Self::free_granule_bytes(base + index * CHUNK, h.owner.bump.load(Ordering::Relaxed), s.stride, head);
                    c[27] += queued * s.stride;
                }
            }
        }
        // the sub-chunks, each a row entry like a chunk
        for (idx, h) in self.subs() {
            let s = lock(&h.shared.state);
            if s.committed == 0 {
                continue;
            }
            let at = base + (idx << SUB_SHIFT);
            let res = unsafe { os::resident(at, SUB_CHUNK) }.unwrap_or(SUB_CHUNK);
            let stride = s.stride as usize;
            let (bump, live) = Self::sub_carved_live(h, &s);
            let row = if !s.in_use {
                2
            } else if s.attached {
                0
            } else if h.shared.in_part.load(Ordering::Relaxed) {
                1
            } else {
                3
            };
            c[row * 4] += 1;
            c[row * 4 + 1] += bump;
            c[row * 4 + 2] += live * stride;
            c[row * 4 + 3] += res;
            if row != 2 && live * stride * 8 < bump {
                c[19] += 1;
                c[20] += res;
            }
            if row != 2 && h.shared.old.load(Ordering::Relaxed) {
                c[21] += 1;
                c[22] += live * stride;
                c[23] += res;
            }
            // empty granules of the carved part not given back yet (an attached one's only for the
            // calling thread's own and a waiting owner's, as above)
            let mine = row == 0 && self.is_mine(idx, s.class as usize);
            // SAFETY: the sub-chunk's lock is held past the claim.
            let claim = if row != 0 || mine { None } else { unsafe { self.claim_waiting_owner(&h.owner.quiet) } };
            let still = mine || claim.is_some();
            if still || row == 1 {
                let (granule_live, released_mask) = if still {
                    // SAFETY: the owner, the only writer, is this thread or waits for the claim to drop.
                    let o = unsafe { &*h.owner.owned.get() };
                    (o.granule_live, o.released_mask)
                } else {
                    (s.granule_live, s.released_mask)
                };
                let ngr = bump.div_ceil(SUB_GRANULE).min(SUB_GRANULES);
                c[24 + row] += (0..ngr).filter(|&g| granule_live[g] == 0 && released_mask & (1 << g) == 0).count() * SUB_GRANULE;
            }
            if row == 0 {
                c[26] += net_bytes(&h.owner.account, &h.shared.remote_bytes);
            }
            if still {
                // SAFETY: the owner, the only one to take the list, is this thread or waits.
                c[27] += unsafe { h.shared.remote.queued() } * stride;
            }
        }
        c
    }
    /// Exact census of the live blocks in the chunks marked old (`mark_old`), by `key(block)` (the
    /// caller's 0..64; memstat passes its tag byte): per key [blocks, slot bytes, granules its blocks
    /// keep], then [old chunks walked, their blocks, distinct granules kept, old chunks attached to a
    /// thread (not walked: their free list is the owner's)]. A slot is live when it is off the
    /// chunk's free list and its granule is resident (a granule given back holds no live block), so
    /// the count is exact, where `heap top` samples one block per 64 KB.
    pub fn old_census(&self, key: &dyn Fn(usize) -> usize, per_key: &mut [[usize; 3]; 64]) -> [usize; 4] {
        if arenas_closed() { return [0; 4]; }
        let mut total = [0usize; 4];
        let base = self.base.load(Ordering::Relaxed);
        if base == 0 {
            return total;
        }
        const GRANULES: usize = CHUNK / GRANULE;
        for (index, h) in self.chunks() {
            if !h.shared.old.load(Ordering::Relaxed) {
                continue;
            }
            let s = lock(&h.shared.state);
            if s.committed == 0 || s.stride == 0 || !s.in_use {
                continue;
            }
            if s.attached {
                total[3] += 1;
                continue;
            }
            let (chunk, stride, carved) = (base + index * CHUNK, s.stride, s.bump.min(CHUNK));
            let nslots = carved / stride;
            // (no allocation: this holds the chunk's lock)
            let mut free = [0u64; (CHUNK / 16) / 64];
            let mut p = s.free;
            let mut steps = 0;
            while p != 0 && steps < nslots {
                if p < chunk || p >= chunk + nslots * stride || (p - chunk) % stride != 0 {
                    break;
                }
                let k = (p - chunk) / stride;
                free[k / 64] |= 1 << (k % 64);
                p = unsafe { std::ptr::read_volatile(p as *const usize) };
                steps += 1;
            }
            let mut resident = [0u64; GRANULES.div_ceil(64)];
            for g in 0..carved.div_ceil(GRANULE) {
                if unsafe { os::resident(chunk + g * GRANULE, GRANULE) }.is_some_and(|n| n != 0) {
                    resident[g / 64] |= 1 << (g % 64);
                }
            }
            let bit = |m: &[u64], i: usize| m[i / 64] >> (i % 64) & 1 == 1;
            // granules kept, per key and in all
            let mut kept = [[0u64; GRANULES.div_ceil(64)]; 64];
            let mut any = [0u64; GRANULES.div_ceil(64)];
            for k in 0..nslots {
                let at = k * stride;
                if bit(&free, k) || !bit(&resident, at / GRANULE) {
                    continue;
                }
                let t = key(chunk + at).min(63);
                per_key[t][0] += 1;
                per_key[t][1] += stride;
                total[1] += 1;
                for g in at / GRANULE..=(at + stride - 1) / GRANULE {
                    kept[t][g / 64] |= 1 << (g % 64);
                    any[g / 64] |= 1 << (g % 64);
                }
            }
            for t in 0..64 {
                per_key[t][2] += kept[t].iter().map(|w| w.count_ones() as usize).sum::<usize>();
            }
            total[0] += 1;
            total[2] += any.iter().map(|w| w.count_ones() as usize).sum::<usize>();
        }
        // old sub-chunks: a slot is live when it is carved, off its granule's list and its
        // granule is not unlinked
        for (idx, h) in self.subs() {
            if !h.shared.old.load(Ordering::Relaxed) {
                continue;
            }
            let s = lock(&h.shared.state);
            if s.committed == 0 || !s.in_use {
                continue;
            }
            if s.attached {
                total[3] += 1;
                continue;
            }
            let (at, stride) = (base + (idx << SUB_SHIFT), s.stride as usize);
            let nslots = s.bump as usize / stride;
            let mut free = [0u64; (SUB_CHUNK / 16) / 64];
            for g in 0..SUB_GRANULES {
                if s.unlinked_mask >> g & 1 == 1 {
                    let mut off = sub_k0_off(g, stride);
                    while off >> SUB_GRANULE_SHIFT == g && off / stride < nslots {
                        free[off / stride / 64] |= 1 << (off / stride % 64);
                        off += stride;
                    }
                }
                let mut link = s.free_head[g] as usize;
                let mut steps = 0;
                while link != 0 && steps <= SUB_GRANULE / 16 {
                    let off = link - 1;
                    if off >= nslots * stride || off % stride != 0 {
                        break;
                    }
                    free[off / stride / 64] |= 1 << (off / stride % 64);
                    link = unsafe { std::ptr::read_volatile((at + off) as *const u32) } as usize;
                    steps += 1;
                }
            }
            // (a sub-chunk has at most 32 granules of the census: one word per key)
            let mut kept = [0u64; 64];
            let mut any = 0u64;
            for k in 0..nslots {
                if free[k / 64] >> (k % 64) & 1 == 1 {
                    continue;
                }
                let off = k * stride;
                let t = key(at + off).min(63);
                per_key[t][0] += 1;
                per_key[t][1] += stride;
                total[1] += 1;
                for g in off / GRANULE..=(off + stride - 1) / GRANULE {
                    kept[t] |= 1 << g;
                    any |= 1 << g;
                }
            }
            for t in 0..64 {
                per_key[t][2] += kept[t].count_ones() as usize;
            }
            total[0] += 1;
            total[2] += any.count_ones() as usize;
        }
        total
    }
    /// Bytes of the granules of `[chunk, chunk + carved)` whose slots are all on the free list
    /// starting at `head` (`states`' census). The caller keeps the list still.
    fn free_granule_bytes(chunk: usize, carved: usize, stride: usize, head: usize) -> usize {
        if stride == 0 || carved == 0 {
            return 0;
        }
        let nslots = carved / stride;
        // (no allocation: the caller holds the chunk's lock)
        let mut free = [0u64; (CHUNK / 16) / 64];
        let mut p = head;
        let mut steps = 0;
        while p != 0 && steps < nslots {
            if p < chunk || p >= chunk + nslots * stride || (p - chunk) % stride != 0 {
                break;
            }
            let k = (p - chunk) / stride;
            free[k / 64] |= 1 << (k % 64);
            p = unsafe { std::ptr::read_volatile(p as *const usize) };
            steps += 1;
        }
        let is_free = |k: usize| free[k / 64] >> (k % 64) & 1 == 1;
        let mut bytes = 0;
        for g in 0..carved / GRANULE {
            let (lo, hi) = (g * GRANULE, (g + 1) * GRANULE);
            if (lo / stride..=(hi - 1) / stride).all(|k| k < nslots && is_free(k)) {
                bytes += GRANULE;
            }
        }
        bytes
    }
    /// Unit `i` of `class`: its partial-list links, and the header flag that mirrors them.
    fn part(&self, i: usize, class: usize) -> (*mut PartLink, &AtomicBool) {
        if self.subbed(class) {
            let h = &self.sub_hdr(i).shared;
            (h.part.get(), &h.in_part)
        } else {
            let h = &self.headers[i].shared;
            (h.part.get(), &h.in_part)
        }
    }
    /// Lists unit `i` of `class`, which has free slots and is nobody's.
    fn partial_push(&self, i: usize, class: usize) {
        let sub = self.subbed(class);
        // an old unit drains (`mark_old`): its free slots are never handed out again
        let old = if sub { &self.sub_hdr(i).shared.old } else { &self.headers[i].shared.old };
        if old.load(Ordering::Relaxed) {
            return;
        }
        let k = i % STRIPES;
        let mut p = lock(&self.partial[k]);
        let empty = if sub {
            self.sub_hdr(i).shared.live.load(Ordering::Relaxed) == 0
        } else {
            self.headers[i].shared.live.load(Ordering::Relaxed) == 0
        };
        let (link, in_part) = self.part(i, class);
        // SAFETY: every unit on this stripe's lists, and `i`, has its links under the lock held.
        unsafe {
            // one that emptied meanwhile is on its way to the pool: never list it
            if (*link).class != 0 || empty {
                return;
            }
            let head = p.heads[class];
            *link = PartLink { next: head, prev: 0, class: class as u8 + 1 };
            if head != 0 {
                (*self.part(head as usize - 1, class).0).prev = i as u32 + 1;
            } else {
                self.listed[class].set(k, true);
            }
        }
        p.heads[class] = i as u32 + 1;
        in_part.store(true, Ordering::Relaxed);
        drop(p);
        event(E_PUSH);
    }
    /// Takes unit `i` of `class` off its list, if it is on one. `p` is its stripe, locked.
    fn partial_unlink(&self, p: &mut Partial, i: usize, class: usize) {
        let (link, in_part) = self.part(i, class);
        // SAFETY: as in `partial_push`.
        unsafe {
            if (*link).class == 0 {
                return;
            }
            debug_assert_eq!((*link).class as usize, class + 1);
            let PartLink { next, prev, .. } = link.replace(PartLink { next: 0, prev: 0, class: 0 });
            if prev == 0 {
                p.heads[class] = next;
                if next == 0 {
                    self.listed[class].set(i % STRIPES, false);
                }
            } else {
                (*self.part(prev as usize - 1, class).0).next = next;
            }
            if next != 0 {
                (*self.part(next as usize - 1, class).0).prev = prev;
            }
        }
        in_part.store(false, Ordering::Relaxed);
    }
    fn partial_remove(&self, i: usize, class: usize) {
        self.partial_unlink(&mut lock(&self.partial[i % STRIPES]), i, class);
    }
    /// A listed unit of `class`, off its list: from the thread's stripe, else from another.
    fn partial_pop(&self, class: usize) -> Option<usize> {
        for k in stripes_from_own(self.listed[class].get()) {
            let mut p = lock(&self.partial[k]);
            let head = p.heads[class];
            if head == 0 {
                continue;
            }
            let i = head as usize - 1;
            self.partial_unlink(&mut p, i, class);
            drop(p);
            event(E_POP);
            return Some(i);
        }
        None
    }
    /// Takes a slot from a listed chunk of `stride`. `attach`: the chunk becomes the thread's
    /// current one for the class; otherwise it stays listed (a thread past its TLS destructors).
    unsafe fn from_partial(&self, i: usize, stride: usize, class: usize, accounted: usize, attach: bool) -> *mut u8 {
        let h = &self.headers[i];
        let mut s = lock(&h.shared.state);
        if s.stride != stride || s.committed == 0 || !s.in_use || s.attached {
            return null_mut(); // reused for something else since it was listed
        }
        let p = if s.free != 0 {
            let p = s.free as *mut u8;
            s.free = *(p as *const usize);
            p
        } else if s.bump + s.stride <= CHUNK {
            if s.bump + s.stride > s.committed && !self.commit_rest(i, &mut s) {
                return null_mut();
            }
            let p = (self.base.load(Ordering::Relaxed) + i * CHUNK + s.bump) as *mut u8;
            s.bump += s.stride;
            p
        } else {
            return null_mut();
        };
        h.shared.live.fetch_add(1, Ordering::Relaxed);
        h.owner.account.fetch_add(accounted, Ordering::Relaxed);
        if !attach {
            if s.free != 0 || s.bump + s.stride <= CHUNK {
                self.partial_push(i, class);
            }
            return p;
        }
        s.attached = true;
        self.attach(h, &s);
        drop(s);
        self.install_current(class, i);
        p
    }
    /// (class) of a small request: `need` is the size raised to the alignment and 16.
    #[inline(always)]
    fn class_idx(&self, need: usize, align: usize) -> usize {
        if !COMPILER && need <= SMALL_MAX {
            return BURST_CLASS[(need + 15) >> 4] as usize;
        }
        let n = if COMPILER && align <= 16 { need } else { need.next_power_of_two() };
        class_for(n)
    }
    /// A slot of the thread's current chunk of `class`, or null (no chunk, or full).
    ///
    /// SAFETY: `class < CLASSES`, and the arena is initialized.
    #[inline(always)]
    unsafe fn from_current(&self, class: usize, accounted: usize) -> *mut u8 {
        let c = self.current_of(class);
        if c.index == NONE {
            return null_mut();
        }
        if self.subbed(class) { self.pop_sub_owned(c.index, class, accounted) } else { self.pop_owned(c.index, class, accounted) }
    }
    /// A slot of the calling thread's own chunk `index` of `class` (owned
    /// free list, then bump), or null when the chunk is full (it is handed back).
    #[inline(always)]
    unsafe fn pop_owned(&self, index: usize, class: usize, accounted: usize) -> *mut u8 {
        let h = self.headers.get_unchecked(index);
        let o = &mut *h.owner.owned.get();
        let p = o.free;
        let p = if p != 0 {
            o.free = *(p as *const usize);
            p
        } else {
            let b = h.owner.bump.load(Ordering::Relaxed);
            if b + o.stride > o.limit || h.shared.remote.pending() {
                return self.pop_owned_slow(index, class, accounted);
            }
            h.owner.bump.store(b + o.stride, Ordering::Relaxed);
            self.base.load(Ordering::Relaxed) + index * CHUNK + b
        };
        h.owner.live.store(h.owner.live.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_add(accounted), Ordering::Relaxed);
        p as *mut u8
    }
    /// Small chunk `index` (its lock held) commits the rest of itself. False: the OS refused.
    #[cold]
    #[inline(never)]
    unsafe fn commit_rest(&self, index: usize, s: &mut State) -> bool {
        let at = self.base.load(Ordering::Relaxed) + index * CHUNK + s.committed;
        if !os::commit(at as *mut u8, CHUNK - s.committed) {
            return false;
        }
        event(E_COMMIT);
        self.counts.committed.fetch_add(CHUNK - s.committed, Ordering::Relaxed);
        s.committed = CHUNK;
        true
    }
    /// The owner's next carve from its chunk `index` is committed. False: the OS refused (the chunk
    /// goes back, and the alloc takes the path that reports it).
    unsafe fn commit_owned(&self, index: usize, h: &Chunk, o: &mut Owned) -> bool {
        if h.owner.bump.load(Ordering::Relaxed) + o.stride <= o.limit {
            return true;
        }
        let mut s = lock(&h.shared.state);
        let ok = self.commit_rest(index, &mut s);
        o.limit = s.committed;
        ok
    }
    /// `pop_owned` with an empty owned list: the blocks other threads freed first, then the bump;
    /// a full chunk goes back (later frees into it make it listable) and the thread moves on.
    #[cold]
    #[inline(never)]
    unsafe fn pop_owned_slow(&self, index: usize, class: usize, accounted: usize) -> *mut u8 {
        if self.hand_back_due() {
            // alloc_slow hands every current chunk back (this one included) and allocates anew
            return null_mut();
        }
        let h = self.headers.get_unchecked(index);
        if h.shared.remote.pending() {
            self.drain(h, h.shared.remote.take());
        }
        // (`drain` borrows the owner's record itself)
        let o = &mut *h.owner.owned.get();
        let p = o.free;
        let p = if p != 0 {
            o.free = *(p as *const usize);
            p
        } else if h.owner.bump.load(Ordering::Relaxed) + o.stride <= CHUNK && self.commit_owned(index, h, o) {
            let b = h.owner.bump.load(Ordering::Relaxed);
            h.owner.bump.store(b + o.stride, Ordering::Relaxed);
            self.base.load(Ordering::Relaxed) + index * CHUNK + b
        } else {
            let mut s = lock(&h.shared.state);
            self.handoff(index, &mut s);
            drop(s);
            self.set_current(class, NO_CURRENT);
            return null_mut();
        };
        h.owner.live.store(h.owner.live.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_add(accounted), Ordering::Relaxed);
        p as *mut u8
    }
    /// A block of the calling thread's own chunk `index` of `class` goes back on its owned list.
    #[inline(always)]
    unsafe fn push_owned(&self, index: usize, class: usize, p: *mut u8, requested: usize) {
        let h = self.headers.get_unchecked(index);
        let o = &mut *h.owner.owned.get();
        *(p as *mut usize) = o.free;
        o.free = p as usize;
        let live = h.owner.live.load(Ordering::Relaxed) - 1;
        h.owner.live.store(live, Ordering::Relaxed);
        h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_sub(requested), Ordering::Relaxed);
        // A compiler worker hands its chunks back in batches. Until then
        // reuse the pages the shared warm list would keep anyway.
        let keep = if self.dynamic { OWNED_KEEP_MAX } else { WARM_TOUCHED_MAX };
        // (a burst chunk stays the thread's until its scope ends)
        if COMPILER && tick_at(live) && h.owner.bump.load(Ordering::Relaxed) > keep {
            self.owned_tick(index, class, live);
        }
    }
    /// The program allocator's fast path (`domain_alloc`): this is the domain arena the calling
    /// thread is inside and `t` its record, so the chunk cache is the thread's without a check.
    /// A small block with at most 16-byte alignment, from the thread's current chunk of its class
    /// (owned list, then bump); everything else takes the general path in one tail call.
    #[inline(always)]
    unsafe fn alloc_in(&self, t: &DomainTls, l: Layout) -> *mut u8 {
        debug_assert!(t.quiet.load(Ordering::Relaxed) == QUIET_RUNNING, "an allocation inside an announced wait");
        let size = l.size();
        if COMPILER && size <= SMALL_MAX && l.align() <= 16 {
            // the compiler arena's class of `need` = max(size, 16), no power-of-two rounding
            // (granules 0 and 1 are both class 0)
            let class = SMALL_CLASS[(size + 15) >> 4] as usize;
            let index = t.current.as_ptr().cast::<Current>().add(class).read().index;
            if index != NONE {
                if self.domain_subs() {
                    let p = self.take_sub_owned(index, size);
                    return if p.is_null() { alloc_in_slow(size, l.align(), self) } else { p };
                }
                let h = self.headers.get_unchecked(index);
                let o = &mut *h.owner.owned.get();
                let mut p = o.free;
                if p != 0 {
                    o.free = *(p as *const usize);
                } else {
                    let b = h.owner.bump.load(Ordering::Relaxed);
                    if b + o.stride > o.limit || h.shared.remote.pending() {
                        return alloc_in_slow(size, l.align(), self);
                    }
                    h.owner.bump.store(b + o.stride, Ordering::Relaxed);
                    p = self.base.load(Ordering::Relaxed) + index * CHUNK + b;
                }
                h.owner.live.store(h.owner.live.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
                h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_add(size), Ordering::Relaxed);
                return p as *mut u8;
            }
        }
        alloc_in_slow(size, l.align(), self)
    }
    /// `alloc_in`'s free of block `p` at `off` in this arena: a block of the thread's current
    /// chunk of its class goes on the owned list.
    #[inline(always)]
    unsafe fn dealloc_in(&self, t: &DomainTls, p: *mut u8, off: usize, l: Layout) {
        debug_assert!(t.quiet.load(Ordering::Relaxed) == QUIET_RUNNING, "a free inside an announced wait");
        let size = l.size();
        if COMPILER && size <= SMALL_MAX && l.align() <= 16 {
            let class = SMALL_CLASS[(size + 15) >> 4] as usize;
            let index = if self.domain_subs() { off >> SUB_SHIFT } else { off / CHUNK };
            if t.current.as_ptr().cast::<Current>().add(class).read().index == index {
                if self.domain_subs() {
                    return self.push_sub_owned(index, class, p, size);
                }
                let h = self.headers.get_unchecked(index);
                let o = &mut *h.owner.owned.get();
                *(p as *mut usize) = o.free;
                o.free = p as usize;
                let live = h.owner.live.load(Ordering::Relaxed) - 1;
                h.owner.live.store(live, Ordering::Relaxed);
                h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_sub(size), Ordering::Relaxed);
                // emptied, or at a tick count of live blocks, and carved far: `owned_tick` looks at it
                if tick_at(live) && h.owner.bump.load(Ordering::Relaxed) > OWNED_KEEP_MAX {
                    owned_tick_c(index, class, live, self);
                }
                return;
            }
        }
        dealloc_in_slow(p, size, l.align(), self)
    }
    #[inline(always)]
    unsafe fn alloc_inner(&self, l: Layout, requested: usize) -> *mut u8 {
        let need = l.size().max(l.align()).max(16);
        if need <= 1 << MAX_SHIFT {
            let class = self.class_idx(need, l.align());
            if self.cache_fast() {
                let p = self.from_current(class, requested);
                if !p.is_null() {
                    return p;
                }
            }
            return self.alloc_slow(l, true, class, requested, true);
        }
        self.alloc_slow(l, false, 0, requested, true)
    }
    /// Registers (once per thread) the destructor that hands the thread's chunks back.
    #[cold]
    fn register_exit(&self) {
        if !EXIT_REGISTERED.try_with(|r| r.replace(true)).unwrap_or(true) {
            #[cfg(test)]
            EXIT_COUNTS[0].fetch_add(1, Ordering::Relaxed);
            // First access arms the destructor, which may allocate. The caller is about to install
            // a chunk: an allocation here must not install one of its class first, so it goes to
            // the system heap. (The bare phase guard: `super::kept` could enter `init`.)
            let _kept = relax_session::phase::kept();
            let _ = EXIT_GUARD.try_with(|_| {});
        }
    }
    /// An allocation of a program (domain) arena failed: one line on stderr naming the step
    /// (no allocation: the program's own report of the failure follows).
    #[cold]
    #[inline(never)]
    fn alloc_failed(&self, step: u32, l: Layout) {
        if !self.dynamic {
            return;
        }
        #[cfg(unix)]
        extern "C" {
            fn write(fd: i32, buf: *const core::ffi::c_void, n: usize) -> isize;
        }
        // (stderr without allocation; Windows has no C `write` to link against)
        #[cfg(windows)]
        unsafe fn write(_fd: i32, buf: *const core::ffi::c_void, n: usize) -> isize {
            use relax_session::win32::{GetStdHandle, WriteFile};
            let mut done = 0u32;
            WriteFile(GetStdHandle(-12i32 as u32), buf.cast(), n as u32, &mut done, std::ptr::null_mut());
            done as isize
        }
        let mut b = [0u8; 900];
        let mut k = 0;
        let mut put = |s: &[u8]| {
            for &c in s {
                if k < b.len() {
                    b[k] = c;
                    k += 1;
                }
            }
        };
        let num = |mut v: usize, out: &mut [u8; 20]| -> usize {
            let mut i = out.len();
            loop {
                i -= 1;
                out[i] = b'0' + (v % 10) as u8;
                v /= 10;
                if v == 0 {
                    break i;
                }
            }
        };
        let mut t = [0u8; 20];
        put(b"relax alloc: program arena ");
        let i = num(self.id, &mut t);
        put(&t[i..]);
        put(b" refused ");
        let i = num(l.size(), &mut t);
        put(&t[i..]);
        put(b" bytes at step ");
        let i = num(step as usize, &mut t);
        put(&t[i..]);
        put(b", committed ");
        let i = num(self.counts.committed.load(Ordering::Relaxed) >> 20, &mut t);
        put(&t[i..]);
        put(b" MB, regions ");
        let i = num(self.regions().count(), &mut t);
        put(&t[i..]);
        // the first failure also says what holds the arena (one header walk)
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            let (mut small, mut large, mut large_units, mut large_bytes, mut released, mut warmish) = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
            let (mut attached, mut touched, mut live_slots, mut empty, mut listed) = (0usize, 0usize, 0usize, 0usize, 0usize);
            for (_, h) in self.chunks() {
                let st = lock(&h.shared.state);
                if st.committed == 0 {
                    continue;
                }
                if !st.in_use {
                    released += 1;
                }
                if st.stride == 0 {
                    large += 1;
                    large_units += st.units;
                    large_bytes += st.committed;
                    if h.shared.live.load(Ordering::Relaxed) == 0 {
                        warmish += 1;
                    }
                } else {
                    small += 1;
                    if st.attached {
                        attached += 1;
                        touched += h.owner.bump.load(Ordering::Relaxed).min(CHUNK);
                        live_slots += h.owner.live.load(Ordering::Relaxed);
                    } else {
                        touched += st.bump.min(CHUNK);
                        live_slots += h.shared.live.load(Ordering::Relaxed);
                        if h.shared.live.load(Ordering::Relaxed) == 0 {
                            empty += 1;
                        }
                    }
                    if h.shared.in_part.load(Ordering::Relaxed) {
                        listed += 1;
                    }
                }
            }
            for (_, h) in self.subs() {
                let st = lock(&h.shared.state);
                if st.committed == 0 {
                    continue;
                }
                let (bump, live) = Self::sub_carved_live(h, &st);
                small += 1;
                released += usize::from(!st.in_use);
                attached += usize::from(st.attached);
                touched += bump;
                live_slots += live;
                empty += usize::from(!st.attached && live == 0);
                listed += usize::from(h.shared.in_part.load(Ordering::Relaxed));
            }
            for (label, v) in [(&b"; small chunks "[..], small), (b"; large blocks ", large), (b" spanning ", large_units), (b" chunks, committed MB ", large_bytes >> 20), (b"; released-but-committed ", released), (b"; large with no live ", warmish), (b"; small attached ", attached), (b", touched MB ", touched >> 20), (b", live slots ", live_slots), (b", empty unattached ", empty), (b", listed ", listed)] {
                put(label);
                let i = num(v, &mut t);
                put(&t[i..]);
            }
        }
        put(b"\n");
        unsafe { write(2, b.as_ptr().cast(), k) };
    }
    /// A trim ran since this thread last handed its current chunks back (compiler arena).
    #[inline]
    fn hand_back_due(&self) -> bool {
        COMPILER && !self.dynamic && HAND_SEEN.try_with(|e| e.get()).map_or(false, |e| e != HAND_BACK.load(Ordering::Relaxed))
    }
    #[cold]
    /// `may_grow`: a domain heap that has no room here tries its other regions (`grow`).
    unsafe fn alloc_slow(&self, l: Layout, small: bool, class: usize, requested: usize, may_grow: bool) -> *mut u8 {
        // the child of a plain fork comes here for every allocation (its thread forgot its
        // chunks) and takes no arena lock: a program heap's block comes from the system heap,
        // any other arena refuses (its caller falls back to the system heap)
        if arenas_closed() {
            return if self.dynamic { super::domain::child_alloc(l, false) } else { null_mut() };
        }
        if self.hand_back_due() {
            let _ = HAND_SEEN.try_with(|e| e.set(HAND_BACK.load(Ordering::Relaxed)));
            self.detach_thread();
        }
        let stride = if small { STRIDE[class] } else { 0 };
        let cache = small && self.cache_here();
        if cache && !self.dynamic {
            self.register_exit();
        }
        if small && self.subbed(class) {
            return self.alloc_slow_sub(l, class, requested, cache, may_grow);
        }
        if small && COMPILER && !(!self.dynamic && FRESH.try_with(|f| f.get()).unwrap_or(false)) {
            while let Some(i) = self.partial_pop(class) {
                let p = self.from_partial(i, stride, class, requested, cache);
                if !p.is_null() {
                    if self.mark(p as usize, true) {
                        heap_check_fail(b"the allocator handed out a live block at", p as usize, i, stride);
                    }
                    return p;
                }
            }
        }
        let committed = if small {
            FIRST_COMMIT
        } else {
            match l.size().checked_add(PAGE - 1) {
                Some(n) => n & !(PAGE - 1),
                None => { self.alloc_failed(1, l); return null_mut(); },
            }
        };
        // Extra virtual space allows alignments above 2 MB; only the payload is committed.
        let span = match committed.checked_add(l.align().saturating_sub(CHUNK)) {
            Some(n) => n,
            None => { self.alloc_failed(2, l); return null_mut(); },
        };
        if span > self.reach() {
            return if may_grow { self.grow(l, small, class, requested, span, 2) } else { null_mut() };
        }
        let units = (span + CHUNK - 1) / CHUNK;
        // a warm chunk (committed, nothing live) serves a small class without an OS call; a warm
        // large run of as many chunks serves a large block (committing only what it lacks)
        let warm_large = if !small && l.align() <= CHUNK { self.warm_large_take(units) } else { None };
        let warm = if !small {
            warm_large.map(|w| w.0)
        } else if !COMPILER {
            let local = lock(burst_warm_slot()).take_chunk();
            local.or_else(|| self.warm.take())
        } else {
            self.warm.take()
        };
        let kept = warm_large.map_or(0, |w| w.1);
        let run = match warm {
            Some(i) => i,
            None => match self.take_run(units) {
                Some(i) => i,
                None => return if may_grow { self.grow(l, small, class, requested, span, 3) } else { null_mut() },
            },
        };
        let start = self.base.load(Ordering::Relaxed) + run * CHUNK;
        let address = (start + l.align() - 1) & !(l.align() - 1);
        let index = (address - self.base.load(Ordering::Relaxed)) / CHUNK;
        let p = address as *mut u8;
        if warm.is_none() {
            event(E_COMMIT);
        }
        if warm.is_none() && !os::commit(p, committed) {
            self.unclaim(run, units);
            { self.alloc_failed(4, l); return null_mut(); }
        }
        if warm_large.is_some() && committed > kept && !os::commit((address + kept) as *mut u8, committed - kept) {
            // the run cannot grow: it goes back to the pool decommitted (zero), and this alloc fails over
            let mut s = lock(&self.headers[index].shared.state);
            if self.decommit(p, kept) {
                self.counts.committed.fetch_sub(kept, Ordering::Relaxed);
                self.counts.chunks.fetch_sub((kept + CHUNK - 1) / CHUNK, Ordering::Relaxed);
                s.committed = 0;
                drop(s);
                self.give_back(run, units);
            }
            { self.alloc_failed(5, l); return null_mut(); }
        }
        // A warm large run gives back what it had committed beyond this block. Kept, it stayed
        // with a block that is never resized (an `Arc<[T]>` made from a Vec) for the block's whole
        // life: a large app's program heap held 5.1 GB committed for 4.3 GB of large blocks.
        // (A burst block is short-lived: it keeps them, so that its run serves the next one whole.)
        let committed = if kept > committed && COMPILER && self.decommit((address + committed) as *mut u8, kept - committed) {
            self.counts.committed.fetch_sub(kept - committed, Ordering::Relaxed);
            self.counts.chunks.fetch_sub((kept + CHUNK - 1) / CHUNK - (committed + CHUNK - 1) / CHUNK, Ordering::Relaxed);
            committed
        } else {
            committed.max(kept)
        };
        self.visit(index);
        let h = &self.headers[index];
        {
            let mut s = lock(&h.shared.state);
            // On Windows a warm chunk may already have grown past FIRST_COMMIT.
            let committed = if small && warm.is_some() { s.committed } else { committed };
            let generation = s.generation.wrapping_add(1);
            *s = State {
                in_use: true,
                generation,
                free: 0,
                bump: stride,
                stride,
                class,
                attached: cache,
                committed,
                run,
                units,
                warm_prefix: kept,
                trim_live: usize::MAX,
                dropped: 0,
            };
            h.shared.live.store(1, Ordering::Relaxed);
            h.shared.old.store(false, Ordering::Relaxed);
            if warm.is_none() {
                self.counts.committed.fetch_add(committed, Ordering::Relaxed);
                self.counts.chunks.fetch_add((committed + CHUNK - 1) / CHUNK, Ordering::Relaxed);
            } else if warm_large.is_some() && committed > kept {
                self.counts.committed.fetch_add(committed - kept, Ordering::Relaxed);
                self.counts.chunks.fetch_add((committed + CHUNK - 1) / CHUNK - (kept + CHUNK - 1) / CHUNK, Ordering::Relaxed);
            }
            h.owner.account.fetch_add(requested, Ordering::Relaxed);
            if s.attached {
                self.attach(h, &s);
            } else if COMPILER && small {
                self.partial_push(index, class);
            }
        }
        if cache {
            self.install_current(class, index);
        }
        if self.mark(p as usize, true) {
            heap_check_fail(b"the allocator handed out a live block at", p as usize, index, stride);
        }
        p
    }
    /// A thread is ending, or its scratch scope is: its current chunks go back to the shared state
    /// (the partial list, or a warm list or the pool when empty), so what it left free is reused.
    pub fn detach_thread(&self) {
        if arenas_closed() { return; }
        if !self.cache_fast() {
            return;
        }
        if self.dynamic {
            let t = domain_tls();
            t.arena.set(std::ptr::null());
            t.id.set(0);
        }
        let Ok(slots) = self.try_current(|c| c.replace([NO_CURRENT; CLASSES])) else {
            return;
        };
        for (class, c) in slots.iter().enumerate() {
            if c.index == NONE {
                continue;
            }
            if self.subbed(class) {
                let mut s = lock(&self.sub_hdr(c.index).shared.state);
                if s.committed != 0 && s.attached {
                    unsafe { self.handoff_sub(c.index, &mut s) };
                }
                continue;
            }
            let mut s = lock(&self.headers[c.index].shared.state);
            if s.committed != 0 && s.attached {
                unsafe { self.handoff(c.index, &mut s) };
            }
        }
    }
    /// Like `alloc`, zeroed. A large block is zero when it comes out of the pool (never committed,
    /// or decommitted), so its pages stay untouched until used: a 128 MB zeroed scratch block
    /// costs no memory until it is written.
    pub unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        self.alloc_zeroed_counted(l, l.size())
    }
    pub unsafe fn alloc_zeroed_counted(&self, l: Layout, requested: usize) -> *mut u8 {
        let p = self.alloc_counted(l, requested);
        if p.is_null() {
            return p;
        }
        if l.size().max(l.align()).max(16) <= 1 << MAX_SHIFT {
            std::ptr::write_bytes(p, 0, l.size());
        } else {
            // (a fork child's block is the system heap's, `alloc_slow`: no region's)
            if arenas_closed() {
                std::ptr::write_bytes(p, 0, l.size());
                return p;
            }
            // a large block from the warm large list holds old bytes (the region that gave it: a
            // full heap's block may come from another, `grow`)
            let r = self.region_of(p).unwrap_or(self);
            let index = ((p as usize) - r.base.load(Ordering::Relaxed)) / CHUNK;
            let kept = lock(&r.headers[index].shared.state).warm_prefix;
            if kept != 0 {
                std::ptr::write_bytes(p, 0, kept.min(l.size()));
            }
        }
        p
    }
    /// Changes a block's size without moving it when the new size needs the same slot size (small
    /// blocks) or the same mapping size (large ones). `old` is the layout it was allocated with.
    ///
    /// SAFETY: `p` is a live block of this arena with layout `old`, and the caller owns it.
    pub unsafe fn resize_in_place(&self, p: *mut u8, old: Layout, new_size: usize) -> bool {
        if arenas_closed() { return false; }
        if self.small_subbed() && old.size().max(old.align()).max(16) <= SMALL_MAX {
            return self.resize_in_place_sub(p, old, new_size);
        }
        let address = (p as usize) & !(CHUNK - 1);
        let index = (address - self.base.load(Ordering::Relaxed)) / CHUNK;
        let h = &self.headers[index];
        // a block of the thread's own current chunk: no lock
        let need = old.size().max(old.align()).max(16);
        let c = if need <= 1 << MAX_SHIFT && self.cache_fast() { self.current_of(self.class_idx(need, old.align())) } else { NO_CURRENT };
        if c.index == index {
            let stride = (*h.owner.owned.get()).stride;
            if new_size.max(old.align()) <= 1 << MAX_SHIFT && self.class_of(new_size, old.align()).1 == stride {
                h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_sub(old.size()).wrapping_add(new_size), Ordering::Relaxed);
                return true;
            }
            return false;
        }
        let mut s = lock(&h.shared.state);
        // another thread's current chunk: the block moves
        if s.attached {
            return false;
        }
        let need = new_size.max(old.align()).max(16);
        let same = if s.stride != 0 {
            need <= 1 << MAX_SHIFT && self.class_of(new_size, old.align()).1 == s.stride
        } else if need <= 1 << MAX_SHIFT {
            false
        } else {
            // a large block owns a run of chunks and commits only what it uses: it grows and
            // shrinks inside that run without moving
            let start = self.base.load(Ordering::Relaxed) + s.run * CHUNK;
            let span = CHUNK * s.units - (p as usize - start);
            match new_size.checked_add(PAGE - 1).map(|n| n & !(PAGE - 1)) {
                Some(nc) if nc == s.committed => true,
                // a burst block is short-lived: shrunk, it keeps what it committed, up to twice
                // what it needs (it may outlive its job after all)
                Some(nc) if !COMPILER && nc < s.committed && s.committed - nc <= nc => true,
                Some(nc) if nc <= span => {
                    let ok = if nc > s.committed {
                        os::commit((p as usize + s.committed) as *mut u8, nc - s.committed)
                    } else {
                        self.decommit((p as usize + nc) as *mut u8, s.committed - nc)
                    };
                    if ok {
                        if nc > s.committed {
                            self.counts.committed.fetch_add(nc - s.committed, Ordering::Relaxed);
                        } else {
                            self.counts.committed.fetch_sub(s.committed - nc, Ordering::Relaxed);
                        }
                        let (was, now) = ((s.committed + CHUNK - 1) / CHUNK, (nc + CHUNK - 1) / CHUNK);
                        self.counts.chunks.fetch_add(now, Ordering::Relaxed);
                        self.counts.chunks.fetch_sub(was, Ordering::Relaxed);
                        s.committed = nc;
                    }
                    ok
                }
                _ => false,
            }
        };
        if same {
            h.owner.account.fetch_add(new_size.wrapping_sub(old.size()), Ordering::Relaxed);
        }
        same
    }
    #[inline]
    pub unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        self.dealloc_counted(p, l, l.size());
    }
    #[inline(always)]
    pub unsafe fn dealloc_counted(&self, p: *mut u8, l: Layout, requested: usize) {
        let need = l.size().max(l.align()).max(16);
        if self.small_subbed() && need <= SMALL_MAX {
            let idx = (p as usize - self.base.load(Ordering::Relaxed)) >> SUB_SHIFT;
            let class = self.class_idx(need, l.align());
            if self.is_mine(idx, class) {
                self.push_sub_owned(idx, class, p, requested);
                return;
            }
            return self.dealloc_sub_slow(p, requested, idx);
        }
        let index = (p as usize - self.base.load(Ordering::Relaxed)) / CHUNK;
        // a block of the thread's own current chunk of its class goes back on the owned list
        if need <= 1 << MAX_SHIFT && self.cache_fast() {
            let class = self.class_idx(need, l.align());
            if self.current_of(class).index == index {
                self.push_owned(index, class, p, requested);
                return;
            }
        }
        self.dealloc_slow(p, requested, index);
    }
    /// The free of a block outside the calling thread's current chunks: another thread's current
    /// chunk takes it on its remote list; a detached one, or a large block's run, under its lock.
    ///
    /// SAFETY: `p` is a live allocation of `requested` bytes inside chunk `index` of `self`.
    #[inline(never)]
    unsafe fn dealloc_slow(&self, p: *mut u8, requested: usize, index: usize) {
        // the child of a plain fork comes here for every free of an arena block (its thread forgot
        // its chunks): the block stays where it is, no arena lock taken
        if arenas_closed() { return; }
        let h = &self.headers[index];
        if !self.mark(p as usize, false) {
            heap_check_fail(b"free of a block that is not live (a double free, or not a block start) at", p as usize, index, lock(&h.shared.state).stride);
        }
        if free_remote(&h.shared.remote, &h.shared.remote_bytes, p, requested) {
            return;
        }
        let mut s = lock(&h.shared.state);
        // The owner may have attached while this free was waiting for the lock. Attach and
        // handoff happen under the lock, so the chunk stays as it is found now.
        if free_remote(&h.shared.remote, &h.shared.remote_bytes, p, requested) {
            return;
        }
        // (a detached chunk's counts are written under its lock only: no read-modify-write)
        h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_sub(requested), Ordering::Relaxed);
        let live = h.shared.live.load(Ordering::Relaxed) - 1;
        h.shared.live.store(live, Ordering::Relaxed);
        if live == 0 {
            // No live block and no thread's chunk: nothing can allocate here past this lock.
            self.release_empty(index, &mut s);
            return;
        }
        *(p as *mut usize) = s.free;
        s.free = p as usize;
        if COMPILER && s.stride != 0 && !h.shared.in_part.load(Ordering::Relaxed) {
            self.partial_push(index, s.class);
        }
        if self.dynamic {
            self.trim_detached(index, &mut s, live);
        }
    }
    /// Parks an emptied large run committed (see WARM_LARGE_MAX).
    fn warm_large_put(&self, index: usize, committed: usize, units: usize) -> bool {
        let mut w = lock(&self.warm_large);
        if w.len == WARM_LARGE_MAX || w.bytes + committed > WARM_LARGE_BYTES_MAX {
            return false;
        }
        let n = w.len;
        w.runs[n] = (index, committed, units);
        w.len += 1;
        w.bytes += committed;
        true
    }
    /// The most recently parked warm large run of `units` chunks, with its committed bytes.
    fn warm_large_take(&self, units: usize) -> Option<(usize, usize)> {
        let mut w = lock(&self.warm_large);
        let n = w.len;
        let k = (0..n).rev().find(|&k| w.runs[k].2 == units)?;
        let e = w.runs[k];
        w.runs[k] = w.runs[n - 1];
        w.len -= 1;
        w.bytes -= e.1;
        Some((e.0, e.1))
    }
    /// Decommits the warm chunks and returns them to the pool (settle's heap trim, the program's
    /// `malloc_trim`, tests). A program heap's current chunks give their whole free pages back at
    /// any fill: the calling thread's own and those of the threads blocked in a wait (the others
    /// are in use). Only the lists were trimmed before: a large app's trims at its quiet points gave back
    /// 13-49 MB each while its waiting pool workers' chunks held 894 MB resident for 310 MB live.
    pub fn trim(&self) {
        if arenas_closed() { return; }
        // a job that trims goes on with the units it has (the compiler arena finds them listed)
        let held = if COMPILER { None } else { CURRENT.try_with(Cell::get).ok() };
        let held = held.map(|held| std::array::from_fn::<_, CLASSES, _>(|class| match held[class].index {
            NONE => None,
            index => Some((index, self.generation(class, index))),
        }));
        self.trim_lists();
        // burst arena too: blocks that outlived their compile pin the chunks they were carved
        // in (a game: 925 MB touched in 636 chunks held 6.5 MB of live blocks); the free
        // granules around them go back
        self.release_free_pages();
        for (class, unit) in held.iter().flatten().enumerate() {
            if let &Some((index, generation)) = unit {
                // SAFETY: the calling thread handed all its units back above and allocated nothing since.
                unsafe { self.attach_again(class, index, generation) };
            }
        }
    }
    /// The use unit `index` of `class` is in: another one once it was released and taken again.
    fn generation(&self, class: usize, index: usize) -> u64 {
        if self.subbed(class) { lock(&self.sub_hdr(index).shared.state).generation } else { lock(&self.headers[index].shared.state).generation }
    }
    /// Makes unit `index` the calling thread's current one of `class` again if it is still in the
    /// use `generation` and nobody's.
    ///
    /// SAFETY: the calling thread has no current unit of `class`, and the unit was one of `class`
    /// in that use.
    unsafe fn attach_again(&self, class: usize, index: usize, generation: u64) {
        if self.subbed(class) {
            let h = self.sub_hdr(index);
            let mut s = lock(&h.shared.state);
            if !s.in_use || s.attached || s.generation != generation {
                return;
            }
            s.attached = true;
            self.attach_sub(h, &s);
        } else {
            let h = &self.headers[index];
            let mut s = lock(&h.shared.state);
            if !s.in_use || s.attached || s.generation != generation {
                return;
            }
            s.attached = true;
            self.attach(h, &s);
        }
        self.install_current(class, index);
    }
    fn trim_lists(&self) {
        // the calling thread's own current chunks go back first (the lists are what the trim walks)
        if !self.dynamic {
            self.detach_thread();
        }
        if COMPILER && !self.dynamic {
            let _ = HAND_SEEN.try_with(|e| e.set(HAND_BACK.fetch_add(1, Ordering::Relaxed) + 1));
        }
        if COMPILER && self.dynamic {
            let _ = DOMAIN.try_with(|t| {
                if std::ptr::eq(t.arena.get(), self) {
                    unsafe { self.owner_trim(t) };
                }
            });
        }
        self.warm_drain();
    }
    fn warm_drain(&self) {
        loop {
            let e = {
                let mut w = lock(&self.warm_large);
                if w.len == 0 {
                    break;
                }
                w.len -= 1;
                let e = w.runs[w.len];
                w.bytes -= e.1;
                e
            };
            let mut s = lock(&self.headers[e.0].shared.state);
            let address = self.base.load(Ordering::Relaxed) + e.0 * CHUNK;
            event(E_DECOMMIT);
            unsafe { self.unhuge(e.0, address, s.committed) };
            if !unsafe { self.decommit(address as *mut u8, s.committed) } {
                continue;
            }
            self.counts.committed.fetch_sub(s.committed, Ordering::Relaxed);
            self.counts.chunks.fetch_sub((s.committed + CHUNK - 1) / CHUNK, Ordering::Relaxed);
            s.committed = 0;
            let (run, units) = (s.run, s.units);
            drop(s);
            self.give_back(run, units);
        }
        if !COMPILER {
            self.reset_statics();
        }
        while let Some(index) = self.warm.take() {
            self.decommit_warm_chunk(index);
        }
        while let Some(idx) = self.warm_sub.take() {
            self.decommit_warm_sub(idx);
        }
    }

    // Detach each complete shard before taking any chunk lock: a free takes
    // the locks in the opposite order. Concurrent later frees belong to the next trim.
    fn reset_statics(&self) {
        for slot in &BURST_WARM {
            self.drain_burst_slot(slot);
        }
    }

    fn drain_burst_slot(&self, slot: &Mutex<BurstWarm, 2>) {
        let mut parked = std::mem::replace(&mut *lock(slot), BurstWarm::EMPTY);
        while let Some(index) = parked.take_chunk() {
            self.decommit_warm_chunk(index);
        }
        while let Some(index) = parked.take_sub() {
            self.decommit_warm_sub(index);
        }
    }

    fn decommit_warm_chunk(&self, index: usize) {
        let h = &self.headers[index];
        let mut s = lock(&h.shared.state);
        let address = self.base.load(Ordering::Relaxed) + index * CHUNK;
        // Released, and not reachable from an owner cache: safe to drop pages.
        event(E_DECOMMIT);
        unsafe { self.unhuge(index, address, s.committed) };
        if !unsafe { self.decommit(address as *mut u8, s.committed) } {
            return; // quarantined, as in dealloc
        }
        self.counts.committed.fetch_sub(s.committed, Ordering::Relaxed);
        self.counts.chunks.fetch_sub((s.committed + CHUNK - 1) / CHUNK, Ordering::Relaxed);
        s.committed = 0;
        let (run, units) = (s.run, s.units);
        drop(s);
        self.give_back(run, units);
    }
    /// Gives the OS every granule of a small chunk whose slots are all free. Such a
    /// granule's slots leave the free list for good (the chunk stays attached to its live blocks and
    /// is released whole when they are gone); the rest of the free list is relinked. What malloc_trim
    /// does for the system heap. A program heap's chunk attached to a thread blocked in a wait is
    /// settled for it (`settle_for_waiting_owner`, at any fill).
    fn release_free_pages(&self) {
        let base = self.base.load(Ordering::Relaxed);
        if base == 0 {
            return;
        }
        let epoch = self.trim_epoch.load(Ordering::Relaxed);
        for (index, h) in self.chunks() {
            let mut s = lock(&h.shared.state);
            if s.attached {
                if self.dynamic && s.stride != 0 && s.committed != 0 && s.in_use {
                    unsafe { self.settle_for_waiting_owner(index, h, &mut s, epoch, true) };
                }
                continue;
            }
            if s.stride == 0 || s.committed == 0 || h.shared.live.load(Ordering::Relaxed) == 0 || s.free == 0 {
                continue;
            }
            let chunk = base + index * CHUNK;
            let (stride, bump, free) = (s.stride, s.bump, s.free);
            if let Some(head) = unsafe { self.drop_free_granules(index, &mut s, chunk, stride, bump, free) } {
                s.free = head;
            }
        }
        self.release_free_pages_sub();
    }
    /// Releases the granules of chunk `index` (at `chunk`, `carved` bytes carved in slots of
    /// `stride`) whose slots are all on the free list from `head`, and returns the relinked list of
    /// the other free slots; None when no granule was whole. The caller owns the list (the chunk's
    /// lock for a detached chunk, the owner thread for its current one) and holds the chunk's lock,
    /// whose `dropped` count the released bytes join.
    unsafe fn drop_free_granules(&self, index: usize, s: &mut State, chunk: usize, stride: usize, carved: usize, head: usize) -> Option<usize> {
        let nslots = carved / stride;
        let mut free = [0u64; (CHUNK / 16) / 64];
        let mut p = head;
        while p != 0 {
            let k = (p - chunk) / stride;
            free[k / 64] |= 1 << (k % 64);
            p = *(p as *const usize);
        }
        let is_free = |k: usize| free[k / 64] >> (k % 64) & 1 == 1;
        // granules whose overlapping slots are all free (a granule past the carved end only counts its carved part)
        let mut run: Option<(usize, usize)> = None;
        let mut released = 0usize;
        let mut newhead = 0usize;
        // pass 1: find the dropped byte ranges and release them; remember them as a bitmap over granules
        let ngr = (carved + GRANULE - 1) / GRANULE;
        let mut gone_gr = [0u64; (CHUNK / GRANULE + 63) / 64];
        for g in 0..ngr {
            let (lo, hi) = (g * GRANULE, ((g + 1) * GRANULE).min(carved));
            let (k0, k1) = (lo / stride, (hi - 1) / stride);
            if (k0..=k1).all(|k| is_free(k)) {
                gone_gr[g / 64] |= 1 << (g % 64);
                run = match run {
                    Some((a, b)) if b == lo => Some((a, g * GRANULE + GRANULE)),
                    Some((a, b)) => {
                        released += b - a;
                        os::release((chunk + a) as *mut u8, b - a);
                        Some((lo, lo + GRANULE))
                    }
                    None => Some((lo, lo + GRANULE)),
                };
            }
        }
        if let Some((a, b)) = run {
            released += b - a;
            os::release((chunk + a) as *mut u8, b - a);
        }
        if released == 0 {
            return None;
        }
        s.dropped += released;
        self.unhuge(index, chunk, CHUNK);
        // pass 2: relink the free slots that do not touch a dropped granule
        let dropped = |k: usize| {
            let (g0, g1) = (k * stride / GRANULE, ((k + 1) * stride - 1) / GRANULE);
            (g0..=g1).any(|g| gone_gr[g / 64] >> (g % 64) & 1 == 1)
        };
        for k in (0..nslots).rev() {
            if is_free(k) && !dropped(k) {
                let slot = chunk + k * stride;
                *(slot as *mut usize) = newhead;
                newhead = slot;
            }
        }
        Some(newhead)
}
    /// (class, stride) of a small request.
    #[inline]
    fn class_of(&self, size: usize, align: usize) -> (usize, usize) {
        let need = size.max(align).max(16);
        let n = if COMPILER && align <= 16 { need } else { need.next_power_of_two() };
        let c = class_for(n);
        (c, STRIDE[c])
    }
}
/// The sub-chunk paths of the static arenas and of MakepadOS's program heaps (see the sub-chunk
/// notes above `SubOwned`).
impl Arena {
    /// Does `class` live in sub-chunks in this arena?
    #[inline(always)]
    fn subbed(&self, class: usize) -> bool {
        class < SUB_CLASSES && self.small_subbed()
    }
    /// Do this arena's small classes live in sub-chunks?
    #[inline(always)]
    fn small_subbed(&self) -> bool {
        !self.dynamic || self.domain_subs()
    }
    /// Is this a program heap that cuts chunks into sub-chunks? On MakepadOS all do, elsewhere none
    /// (a constant: their fast paths test nothing). A test chooses per heap (`SUBS_FOR_NEW_HEAPS`).
    #[inline(always)]
    fn domain_subs(&self) -> bool {
        #[cfg(test)]
        return self.subs;
        #[cfg(not(test))]
        return cfg!(makepad_os) && self.dynamic;
    }
    /// The header of sub-chunk `idx` (one the arena has cut: its table page is committed).
    /// The static arena's table is named directly.
    #[inline(always)]
    fn sub_hdr(&self, idx: usize) -> &SubChunk {
        debug_assert!(self.small_subbed());
        let table = if self.domain_subs() { &self.sub_meta } else { &DEFAULT.storage.sub_meta };
        // SAFETY: the table stays mapped, and its page was committed when sub-chunk `idx` was cut.
        unsafe { &*((table.load(Ordering::Relaxed) + (idx << SUB_HDR_SHIFT)) as *const SubChunk) }
    }
    #[inline(always)]
    fn sub_addr(&self, idx: usize) -> usize {
        self.base.load(Ordering::Relaxed) + (idx << SUB_SHIFT)
    }
    /// Every sub-chunk of the chunks cut at this moment, with its index.
    fn subs(&self) -> impl Iterator<Item = (usize, &SubChunk)> + '_ {
        let on = self.sub_meta.load(Ordering::Acquire) != 0;
        self.chunks()
            .filter(move |(_, h)| on && h.shared.subdivided.load(Ordering::Acquire))
            .flat_map(move |(sup, _)| (0..SUBS_PER_CHUNK).map(move |j| (sup * SUBS_PER_CHUNK + j, self.sub_hdr(sup * SUBS_PER_CHUNK + j))))
    }
    /// A free (decommitted) sub-chunk: of a chunk already cut, else of a chunk from the pool, cut
    /// here (its headers' table page committed first). Err: the step that failed (`alloc_failed`),
    /// 3 for a full region, 4 for a commit the OS refused.
    fn take_sub(&self) -> Result<usize, u32> {
        if let Some(i) = self.take_cut() {
            return Ok(i);
        }
        // One thread cuts at a time: those that came meanwhile share what it cut.
        let _refill = lock(&self.sub_refill);
        let sup = loop {
            if let Some(i) = self.take_cut() {
                return Ok(i);
            }
            let mut pool = lock(&self.pool);
            if let Some(sup) = pool.take_units(1) {
                break sup;
            }
            // Full only if no cut chunk has a free sub-chunk either: one on its way back to the
            // pool leaves `sub_free` under the pool's lock (`sub_give_back`).
            if self.sub_free.get() == 0 {
                return Err(3);
            }
        };
        let mut sp = lock(&self.sub_pool[cut_stripe(sup)]);
        let group = sup / META_GROUP_CHUNKS;
        if self.meta_committed[group].load(Ordering::Acquire) == 0 {
            let at = self.sub_meta.load(Ordering::Relaxed) + group * META_COMMIT_BYTES;
            if !unsafe { os::commit(at as *mut u8, META_COMMIT_BYTES) } {
                lock(&self.pool).release_units(sup, 1);
                return Err(4);
            }
            self.meta_committed[group].store(1, Ordering::Release);
        }
        // SAFETY: the chunk's stripe is locked.
        unsafe {
            (*self.headers[sup].shared.cut.get()).free_mask = SUB_ALL & !1;
            if SUB_ALL != 1 {
                self.cut_link(&mut sp, sup);
            }
        }
        self.visit(sup);
        self.headers[sup].shared.subdivided.store(true, Ordering::Release);
        Ok(sup * SUBS_PER_CHUNK)
    }
    /// A free sub-chunk of a chunk already cut.
    fn take_cut(&self) -> Option<usize> {
        for k in stripes_from_own(self.sub_free.get()) {
            let mut sp = lock(&self.sub_pool[k]);
            if sp.head == 0 {
                continue;
            }
            let sup = sp.head as usize - 1;
            let cut = self.headers[sup].shared.cut.get();
            // SAFETY: a listed chunk's `cut` is under its stripe's lock, held here.
            let j = unsafe {
                let j = (*cut).free_mask.trailing_zeros() as usize;
                (*cut).free_mask &= !(1 << j);
                if (*cut).free_mask == 0 {
                    self.cut_unlink(&mut sp, sup);
                }
                j
            };
            return Some(sup * SUBS_PER_CHUNK + j);
        }
        None
    }
    /// Sub-chunk `idx` is free and decommitted again. A chunk whose sub-chunks are all free goes
    /// back to the pool whole.
    fn sub_give_back(&self, idx: usize) {
        let (sup, j) = (idx / SUBS_PER_CHUNK, idx % SUBS_PER_CHUNK);
        let mut sp = lock(&self.sub_pool[cut_stripe(sup)]);
        let cut = self.headers[sup].shared.cut.get();
        // SAFETY: the chunk's stripe is locked.
        unsafe {
            let was = (*cut).free_mask;
            (*cut).free_mask = was | 1 << j;
            if was == 0 {
                self.cut_link(&mut sp, sup);
            }
            if (*cut).free_mask == SUB_ALL {
                // (the chunk is free in one of the two at every moment `take_sub` holds the pool)
                let mut pool = lock(&self.pool);
                self.cut_unlink(&mut sp, sup);
                (*cut).free_mask = 0;
                self.headers[sup].shared.subdivided.store(false, Ordering::Release);
                pool.release_units(sup, 1);
            }
        }
    }
    /// SAFETY (both): `sp` is the locked stripe of chunk `sup`, which is off (on) its list.
    unsafe fn cut_link(&self, sp: &mut SubPool, sup: usize) {
        let cut = self.headers[sup].shared.cut.get();
        (*cut).next = sp.head;
        (*cut).prev = 0;
        if sp.head != 0 {
            (*self.headers[sp.head as usize - 1].shared.cut.get()).prev = sup as u32 + 1;
        } else {
            self.sub_free.set(cut_stripe(sup), true);
        }
        sp.head = sup as u32 + 1;
    }
    unsafe fn cut_unlink(&self, sp: &mut SubPool, sup: usize) {
        let cut = self.headers[sup].shared.cut.get();
        let (prev, next) = ((*cut).prev, (*cut).next);
        if prev == 0 {
            sp.head = next;
            if next == 0 {
                self.sub_free.set(cut_stripe(sup), false);
            }
        } else {
            (*self.headers[prev as usize - 1].shared.cut.get()).next = next;
        }
        if next != 0 {
            (*self.headers[next as usize - 1].shared.cut.get()).prev = prev;
        }
        (*cut).next = 0;
        (*cut).prev = 0;
    }
    fn decommit_warm_sub(&self, idx: usize) {
        let mut s = lock(&self.sub_hdr(idx).shared.state);
        event(E_DECOMMIT);
        if !unsafe { self.decommit(self.sub_addr(idx) as *mut u8, SUB_CHUNK) } {
            return; // quarantined, as in dealloc
        }
        self.counts.committed.fetch_sub(SUB_CHUNK, Ordering::Relaxed);
        self.counts.sub_chunks.fetch_sub(1, Ordering::Relaxed);
        s.committed = 0;
        self.sub_give_back(idx);
    }
    /// `from_partial` for a sub-chunk.
    unsafe fn from_partial_sub(&self, i: usize, stride: usize, class: usize, accounted: usize, attach: bool) -> *mut u8 {
        let h = self.sub_hdr(i);
        let mut s = lock(&h.shared.state);
        if s.stride as usize != stride || s.committed == 0 || !s.in_use || s.attached {
            return null_mut(); // reused for something else since it was listed
        }
        let base = self.sub_addr(i);
        let Some(off) = s.take(base) else {
            return null_mut();
        };
        h.shared.live.fetch_add(1, Ordering::Relaxed);
        h.owner.account.fetch_add(accounted, Ordering::Relaxed);
        if !attach {
            if s.has_room() {
                self.partial_push(i, class);
            }
            return (base + off) as *mut u8;
        }
        s.attached = true;
        self.attach_sub(h, &s);
        drop(s);
        self.install_current(class, i);
        (base + off) as *mut u8
    }
    /// Makes the sub-chunk the calling thread's (`attach`). Called with its lock held.
    unsafe fn attach_sub(&self, h: &SubChunk, s: &SubState) {
        *h.owner.owned.get() = SubOwned {
            free_head: s.free_head,
            granule_live: s.granule_live,
            stride: s.stride,
            active_mask: s.active_mask,
            unlinked_mask: s.unlinked_mask,
            released_mask: s.released_mask,
            _pad: [0; 3],
        };
        h.owner.bump.store(s.bump, Ordering::Relaxed);
        h.owner.live.store(h.shared.live.load(Ordering::Relaxed), Ordering::Relaxed);
        h.owner.trim_seen.store(self.trim_epoch.load(Ordering::Relaxed) as u32, Ordering::Relaxed);
        if self.domain_subs() {
            h.owner.quiet.store(quiet_here(), Ordering::Relaxed);
        }
        h.shared.remote.open();
    }
    /// Takes the blocks other threads freed (the chain from `p`) into the owner's lists. A block's
    /// remote link is read before the list's link overwrites its first bytes.
    unsafe fn drain_sub(&self, h: &SubChunk, mut p: usize) {
        let o = &mut *h.owner.owned.get();
        let stride = o.stride as usize;
        let mut live = h.owner.live.load(Ordering::Relaxed);
        while p != 0 {
            let next = *(p as *const usize);
            sub_put_raw(p, stride, &mut o.free_head, &mut o.granule_live, &mut o.active_mask);
            live -= 1;
            p = next;
        }
        h.owner.live.store(live, Ordering::Relaxed);
    }
    /// Gives the owner's sub-chunk back to the shared state (the owner thread only; lock held).
    unsafe fn handoff_sub(&self, idx: usize, s: &mut SubState) {
        let h = self.sub_hdr(idx);
        self.drain_sub(h, h.shared.remote.close());
        h.owner.quiet.store(0, Ordering::Relaxed);
        let o = &*h.owner.owned.get();
        s.free_head = o.free_head;
        s.granule_live = o.granule_live;
        s.bump = h.owner.bump.load(Ordering::Relaxed);
        s.active_mask = o.active_mask;
        s.unlinked_mask = o.unlinked_mask;
        s.released_mask = o.released_mask;
        let live = h.owner.live.load(Ordering::Relaxed);
        h.shared.live.store(live, Ordering::Relaxed);
        s.attached = false;
        s.trim_live = u32::MAX;
        if live == 0 {
            self.release_empty_sub(idx, s);
        } else if COMPILER && s.has_room() {
            self.partial_push(idx, s.class as usize);
        }
    }
    /// A sub-chunk with no live block (its lock held) leaves use: lightly carved and with every
    /// page still its own it waits warm; otherwise it is decommitted and free again.
    unsafe fn release_empty_sub(&self, idx: usize, s: &mut SubState) {
        let h = self.sub_hdr(idx);
        if let Some(p) = self.live_in(idx << SUB_SHIFT, s.committed as usize) {
            heap_check_fail(b"a sub-chunk with no live block by its count still holds the block at", p, idx, s.stride as usize);
        }
        s.in_use = false;
        s.attached = false;
        if h.shared.in_part.load(Ordering::Relaxed) {
            self.partial_remove(idx, s.class as usize);
        }
        if !COMPILER && s.released_mask == 0 && s.bump as usize <= BURST_WARM_SUB_TOUCHED_MAX
            && lock(burst_warm_slot()).put_sub(idx) {
            return;
        }
        // (a program that fills and empties one each frame reuses it whole: no commit, no faults)
        let warm_max = if self.domain_subs() { SUB_CHUNK } else { WARM_SUB_TOUCHED_MAX };
        if s.released_mask == 0 && s.bump as usize <= warm_max
            && (COMPILER || !super::transient_active()) && self.warm_sub.put(idx, s.bump as usize) {
            return;
        }
        event(E_DECOMMIT);
        // (an OS failure quarantines it: released and committed, never reused)
        if self.decommit(self.sub_addr(idx) as *mut u8, SUB_CHUNK) {
            self.counts.committed.fetch_sub(SUB_CHUNK, Ordering::Relaxed);
            self.counts.sub_chunks.fetch_sub(1, Ordering::Relaxed);
            s.committed = 0;
            self.sub_give_back(idx);
        }
    }
    /// A slot of the calling thread's own sub-chunk `idx` of `class`.
    #[inline(always)]
    unsafe fn pop_sub_owned(&self, idx: usize, class: usize, accounted: usize) -> *mut u8 {
        let p = self.take_sub_owned(idx, accounted);
        if p.is_null() { self.pop_sub_owned_slow(idx, class, accounted) } else { p }
    }
    /// `pop_sub_owned`'s fast path: a listed slot of the lowest granule that has one, then the
    /// bump. Null, with nothing changed: `pop_sub_owned_slow` decides. It calls nothing.
    ///
    /// SAFETY: `idx` is a current sub-chunk of the calling thread.
    #[inline(always)]
    unsafe fn take_sub_owned(&self, idx: usize, accounted: usize) -> *mut u8 {
        let h = self.sub_hdr(idx);
        let o = &mut *h.owner.owned.get();
        let base = self.sub_addr(idx);
        let stride = o.stride as usize;
        let off = if o.active_mask != 0 {
            let g = o.active_mask.trailing_zeros() as usize;
            let off = *o.free_head.get_unchecked(g) as usize - 1;
            let e = (off + stride - 1) >> SUB_GRANULE_SHIFT;
            if o.released_mask & 1 << e != 0 {
                // the slot runs into the next granule, and that one was given back
                return null_mut();
            }
            let next = *((base + off) as *const u32);
            *o.free_head.get_unchecked_mut(g) = next;
            if next == 0 {
                o.active_mask &= !(1 << g);
            }
            *o.granule_live.get_unchecked_mut(g) += 1;
            if e != g {
                *o.granule_live.get_unchecked_mut(e) += 1;
            }
            off
        } else {
            let b = h.owner.bump.load(Ordering::Relaxed) as usize;
            let (g, e) = (b >> SUB_GRANULE_SHIFT, (b + stride - 1) >> SUB_GRANULE_SHIFT);
            if b + stride > SUB_CHUNK || h.shared.remote.pending() || o.released_mask & (1 << g | 1 << e) != 0 {
                return null_mut();
            }
            h.owner.bump.store((b + stride) as u32, Ordering::Relaxed);
            *o.granule_live.get_unchecked_mut(g) += 1;
            if e != g {
                *o.granule_live.get_unchecked_mut(e) += 1;
            }
            b
        };
        h.owner.live.store(h.owner.live.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_add(accounted), Ordering::Relaxed);
        (base + off) as *mut u8
    }
    /// `pop_sub_owned` off its fast path: the blocks other threads freed first, then any free slot
    /// (a granule given back comes back here); a sub-chunk with none is handed back and the thread
    /// moves on.
    #[cold]
    #[inline(never)]
    unsafe fn pop_sub_owned_slow(&self, idx: usize, class: usize, accounted: usize) -> *mut u8 {
        if self.hand_back_due() {
            // alloc_slow hands every current chunk back (this one included) and allocates anew
            return null_mut();
        }
        let h = self.sub_hdr(idx);
        if h.shared.remote.pending() {
            self.drain_sub(h, h.shared.remote.take());
        }
        let o = &mut *h.owner.owned.get();
        let base = self.sub_addr(idx);
        let mut bump = h.owner.bump.load(Ordering::Relaxed);
        let got = sub_take_raw(base, o.stride as usize, &mut bump, &mut o.free_head, &mut o.granule_live, &mut o.active_mask, &mut o.unlinked_mask, &mut o.released_mask);
        h.owner.bump.store(bump, Ordering::Relaxed);
        let Some(off) = got else {
            let mut s = lock(&h.shared.state);
            self.handoff_sub(idx, &mut s);
            drop(s);
            self.set_current(class, NO_CURRENT);
            return null_mut();
        };
        h.owner.live.store(h.owner.live.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_add(accounted), Ordering::Relaxed);
        (base + off) as *mut u8
    }
    /// A block of the calling thread's own sub-chunk `idx` of `class` goes back on its granule's list.
    #[inline(always)]
    unsafe fn push_sub_owned(&self, idx: usize, class: usize, p: *mut u8, requested: usize) {
        let h = self.sub_hdr(idx);
        let o = &mut *h.owner.owned.get();
        sub_put_raw(p as usize, o.stride as usize, &mut o.free_head, &mut o.granule_live, &mut o.active_mask);
        let live = h.owner.live.load(Ordering::Relaxed) - 1;
        h.owner.live.store(live, Ordering::Relaxed);
        h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_sub(requested), Ordering::Relaxed);
        // (a burst sub-chunk stays the thread's until its scope ends)
        if COMPILER && tick_at(live as usize) && (!self.domain_subs() || h.owner.bump.load(Ordering::Relaxed) as usize > OWNED_SUB_KEEP_MAX) {
            self.owned_sub_tick(idx, class, live as usize);
        }
    }
    /// The owner freed a block of its current sub-chunk, leaving `live` (`tick_at`). An emptied one
    /// carved far goes back at once. A trim since the thread last handed its chunks back makes it
    /// hand them all back now: a thread that only frees never reaches an allocation slow path, and
    /// its chunks would stay out of every trim's reach. A sparse one gives its empty granules back
    /// while it stays the thread's. (`extern "C"`: `dealloc_in` needs no unwind guard around it.)
    #[cold]
    #[inline(never)]
    unsafe extern "C" fn owned_sub_tick(&self, idx: usize, class: usize, live: usize) {
        let h = self.sub_hdr(idx);
        let bump = h.owner.bump.load(Ordering::Relaxed) as usize;
        if live == 0 && bump > OWNED_SUB_KEEP_MAX {
            // (no free of another thread waits on its remote list: those count as live)
            self.release_emptied_sub(idx, class);
            return;
        }
        if self.hand_back_due() {
            let _ = HAND_SEEN.try_with(|e| e.set(HAND_BACK.load(Ordering::Relaxed)));
            self.detach_thread();
            return;
        }
        if self.domain_subs() {
            // (as `owned_tick`: the pass once per epoch looks at this one too)
            let epoch = self.trim_epoch.load(Ordering::Relaxed);
            if !self.epoch_pass(epoch) {
                self.trim_owned_sub(h, idx, live, epoch);
            }
            return;
        }
        let o = &*h.owner.owned.get();
        if bump < OWNED_SUB_TRIM_MIN || live * o.stride as usize * 4 >= bump || !sub_has_empty_granule(bump, &o.granule_live, o.released_mask) {
            return;
        }
        let _s = lock(&h.shared.state);
        self.drop_empty_owned(h, idx);
    }
    /// Attached sub-chunk `idx` gives its empty granules back.
    ///
    /// SAFETY: the caller is its owner, or holds the claim on a waiting one, and its lock is held.
    unsafe fn drop_empty_owned(&self, h: &SubChunk, idx: usize) {
        let o = &mut *h.owner.owned.get();
        let mut bump = h.owner.bump.load(Ordering::Relaxed);
        drop_empty_granules_raw(self.sub_addr(idx), o.stride as usize, &mut bump, &mut o.free_head, &o.granule_live, &mut o.active_mask, &mut o.unlinked_mask, &mut o.released_mask);
        h.owner.bump.store(bump, Ordering::Relaxed);
    }
    /// `trim_owned` for a current sub-chunk of the calling owner.
    ///
    /// SAFETY: `h` is the header of sub-chunk `idx`, a current one of the calling thread.
    unsafe fn trim_owned_sub(&self, h: &SubChunk, idx: usize, live: usize, epoch: usize) {
        let o = &*h.owner.owned.get();
        let bump = h.owner.bump.load(Ordering::Relaxed) as usize;
        if bump < OWNED_SUB_TRIM_MIN || live * o.stride as usize * 4 >= bump || h.owner.trim_seen.load(Ordering::Relaxed) == epoch as u32
            || !sub_has_empty_granule(bump, &o.granule_live, o.released_mask) {
            return;
        }
        h.owner.trim_seen.store(epoch as u32, Ordering::Relaxed);
        let _s = lock(&h.shared.state);
        self.drop_empty_owned(h, idx);
    }
    /// The calling owner settles its current sub-chunk `idx` of `class` in a pass over all of them
    /// (`owner_pass`; `force`, at any fill: `owner_trim`).
    ///
    /// SAFETY: `idx` is the calling thread's current sub-chunk of `class`, and no wait is announced.
    unsafe fn settle_owned_sub(&self, idx: usize, class: usize, epoch: usize, force: bool) {
        let h = self.sub_hdr(idx);
        if h.shared.remote.pending() {
            self.drain_sub(h, h.shared.remote.take());
        }
        let live = h.owner.live.load(Ordering::Relaxed) as usize;
        if live == 0 && h.owner.bump.load(Ordering::Relaxed) as usize > OWNED_SUB_KEEP_MAX {
            self.release_emptied_sub(idx, class);
        } else if force {
            let _s = lock(&h.shared.state);
            self.drop_empty_owned(h, idx);
        } else if live != 0 {
            self.trim_owned_sub(h, idx, live, epoch);
        }
    }
    /// `settle_for_waiting_owner` for attached sub-chunk `idx` (its lock held). One that sat through
    /// a whole epoch unchanged gives its empty granules back however little it carved: a program's
    /// idle threads hold one per class each.
    ///
    /// SAFETY: `h` is the header of attached sub-chunk `idx`, and `s` holds its lock.
    unsafe fn settle_sub_for_waiting_owner(&self, idx: usize, h: &SubChunk, s: &mut SubState, epoch: usize, force: bool) {
        if !COMPILER {
            return;
        }
        let Some(_claim) = self.claim_waiting_owner(&h.owner.quiet) else { return };
        if h.shared.remote.pending() {
            self.drain_sub(h, h.shared.remote.take());
        }
        let (live, bump) = (h.owner.live.load(Ordering::Relaxed) as usize, h.owner.bump.load(Ordering::Relaxed) as usize);
        let sparse = bump >= OWNED_SUB_TRIM_MIN && live * s.stride as usize * 4 < bump && h.owner.trim_seen.load(Ordering::Relaxed) != epoch as u32;
        if force || sparse || s.trim_live == sub_idle_mark(h) {
            h.owner.trim_seen.store(epoch as u32, Ordering::Relaxed);
            self.drop_empty_owned(h, idx);
        }
        s.trim_live = sub_idle_mark(h);
    }
    /// `trim_detached` for sub-chunk `idx` of a program heap.
    ///
    /// SAFETY: `h` is the header of `idx`, `s` holds its lock, and no thread has it attached.
    unsafe fn trim_detached_sub(&self, h: &SubChunk, s: &mut SubState, idx: usize) {
        let live = h.shared.live.load(Ordering::Relaxed);
        if (s.bump as usize) < OWNED_SUB_TRIM_MIN || live * s.stride as u32 * 4 >= s.bump || live * 2 > s.trim_live {
            return;
        }
        s.trim_live = live;
        s.drop_empty(self.sub_addr(idx));
    }
    /// `release_emptied` for a sub-chunk.
    #[cold]
    #[inline(never)]
    unsafe fn release_emptied_sub(&self, idx: usize, class: usize) {
        self.set_current(class, NO_CURRENT);
        let mut s = lock(&self.sub_hdr(idx).shared.state);
        self.handoff_sub(idx, &mut s);
    }
    /// `alloc_slow` for a class that lives in sub-chunks: a listed sub-chunk with a free slot, a
    /// warm one, or a fresh one. `may_grow` as in `alloc_slow`.
    ///
    /// SAFETY: `class < SUB_CLASSES`, and the calling thread has no current sub-chunk of it.
    #[cold]
    unsafe fn alloc_slow_sub(&self, l: Layout, class: usize, requested: usize, cache: bool, may_grow: bool) -> *mut u8 {
        let stride = STRIDE[class];
        if COMPILER && !(!self.dynamic && FRESH.try_with(|f| f.get()).unwrap_or(false)) {
            while let Some(i) = self.partial_pop(class) {
                let p = self.from_partial_sub(i, stride, class, requested, cache);
                if !p.is_null() {
                    if self.mark(p as usize, true) {
                        heap_check_fail(b"the allocator handed out a live block at", p as usize, i, stride);
                    }
                    return p;
                }
            }
        }
        let local = if COMPILER { None } else { lock(burst_warm_slot()).take_sub() };
        let idx = match local.or_else(|| self.warm_sub.take()) {
            Some(i) => i,
            None => {
                let i = match self.take_sub() {
                    Ok(i) => i,
                    Err(3) => return if may_grow { self.grow(l, true, class, requested, SUB_CHUNK, 3) } else { null_mut() },
                    Err(step) => { self.alloc_failed(step, l); return null_mut(); },
                };
                event(E_COMMIT);
                if !os::commit(self.sub_addr(i) as *mut u8, SUB_CHUNK) {
                    self.sub_give_back(i);
                    self.alloc_failed(4, l);
                    return null_mut();
                }
                self.counts.committed.fetch_add(SUB_CHUNK, Ordering::Relaxed);
                self.counts.sub_chunks.fetch_add(1, Ordering::Relaxed);
                i
            }
        };
        let h = self.sub_hdr(idx);
        {
            let mut s = lock(&h.shared.state);
            let generation = s.generation.wrapping_add(1);
            let mut granule_live = [0u16; SUB_GRANULES];
            granule_live[0] = 1;
            *s = SubState {
                free_head: [0; SUB_GRANULES],
                granule_live,
                generation,
                bump: stride as u32,
                committed: SUB_CHUNK as u32,
                trim_live: u32::MAX,
                stride: stride as u16,
                class: class as u8,
                in_use: true,
                attached: cache,
                active_mask: 0,
                unlinked_mask: 0,
                released_mask: 0,
            };
            h.shared.live.store(1, Ordering::Relaxed);
            h.shared.old.store(false, Ordering::Relaxed);
            h.owner.account.fetch_add(requested, Ordering::Relaxed);
            if cache {
                self.attach_sub(h, &s);
            } else if COMPILER {
                self.partial_push(idx, class);
            }
        }
        if cache {
            self.install_current(class, idx);
        }
        let p = self.sub_addr(idx);
        if self.mark(p, true) {
            heap_check_fail(b"the allocator handed out a live block at", p, idx, stride);
        }
        p as *mut u8
    }
    /// `dealloc_slow` for a block of sub-chunk `idx`.
    ///
    /// SAFETY: `p` is a live allocation of `requested` bytes inside sub-chunk `idx` of `self`.
    #[inline(never)]
    unsafe fn dealloc_sub_slow(&self, p: *mut u8, requested: usize, idx: usize) {
        // (the child of a plain fork: the block stays where it is, no arena lock taken)
        if arenas_closed() {
            return;
        }
        let h = self.sub_hdr(idx);
        if !self.mark(p as usize, false) {
            heap_check_fail(b"free of a block that is not live (a double free, or not a block start) at", p as usize, idx, lock(&h.shared.state).stride as usize);
        }
        if free_remote(&h.shared.remote, &h.shared.remote_bytes, p, requested) {
            return;
        }
        let mut s = lock(&h.shared.state);
        // The owner may have attached while this free was waiting for the lock. Attach and
        // handoff happen under the lock, so the sub-chunk stays as it is found now.
        if free_remote(&h.shared.remote, &h.shared.remote_bytes, p, requested) {
            return;
        }
        h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_sub(requested), Ordering::Relaxed);
        self.free_locked_sub(h, &mut s, p, idx);
        if COMPILER && s.in_use && !h.shared.in_part.load(Ordering::Relaxed) {
            self.partial_push(idx, s.class as usize);
        }
        if self.domain_subs() && s.in_use {
            self.trim_detached_sub(h, &mut s, idx);
        }
    }
    /// Block `p` of a sub-chunk no thread owns is free (its lock held); the last one releases it.
    ///
    /// SAFETY: `s` holds `h.shared.state` for sub-chunk `idx`, and `p` is a live slot in it.
    #[inline(always)]
    unsafe fn free_locked_sub(&self, h: &SubChunk, s: &mut SubState, p: *mut u8, idx: usize) {
        let live = h.shared.live.load(Ordering::Relaxed) - 1;
        h.shared.live.store(live, Ordering::Relaxed);
        if live == 0 {
            self.release_empty_sub(idx, s);
        } else {
            s.put(p as usize);
        }
    }
    /// `resize_in_place` for a block of a sub-chunk: it stays when the new size has the same slot size.
    unsafe fn resize_in_place_sub(&self, p: *mut u8, old: Layout, new_size: usize) -> bool {
        let idx = (p as usize - self.base.load(Ordering::Relaxed)) >> SUB_SHIFT;
        let h = self.sub_hdr(idx);
        let same = |stride: usize| new_size.max(old.align()).max(16) <= 1 << MAX_SHIFT && self.class_of(new_size, old.align()).1 == stride;
        // a block of the thread's own current sub-chunk: no lock
        let class = self.class_idx(old.size().max(old.align()).max(16), old.align());
        if self.is_mine(idx, class) {
            if same((*h.owner.owned.get()).stride as usize) {
                h.owner.account.store(h.owner.account.load(Ordering::Relaxed).wrapping_sub(old.size()).wrapping_add(new_size), Ordering::Relaxed);
                return true;
            }
            return false;
        }
        let s = lock(&h.shared.state);
        // another thread's current sub-chunk: the block moves
        if s.attached {
            return false;
        }
        let same = same(s.stride as usize);
        if same {
            h.owner.account.fetch_add(new_size.wrapping_sub(old.size()), Ordering::Relaxed);
        }
        same
    }
    /// The trim's page release for the sub-chunks: every one nobody allocates in lock-free gives
    /// its empty granules back (a compiler thread's current ones are its own: `owned_sub_tick`; a
    /// program thread's are settled for it while it waits).
    fn release_free_pages_sub(&self) {
        for (idx, h) in self.subs() {
            let mut s = lock(&h.shared.state);
            if self.domain_subs() && s.in_use && s.attached {
                // SAFETY: the lock of `idx` is held, and `s` is its state.
                unsafe { self.settle_sub_for_waiting_owner(idx, h, &mut s, self.trim_epoch.load(Ordering::Relaxed), true) };
                continue;
            }
            if s.committed == 0 || !s.in_use || s.attached || h.shared.live.load(Ordering::Relaxed) == 0 {
                continue;
            }
            unsafe { s.drop_empty(self.sub_addr(idx)) };
            s.trim_live = h.shared.live.load(Ordering::Relaxed);
        }
    }
    /// The burst arena, at the end of a job: the calling thread hands its current chunks back, so
    /// its next jobs carve fresh ones and never touch the pages around a survivor again, and each
    /// chunk that still holds live blocks, once the frees of other threads are drained, gives its
    /// empty granules back now, not at the next trim. Returns (chunks left with live blocks, their
    /// live blocks, bytes given back, their live blocks by class).
    pub fn quarantine_thread_survivors(&self) -> (usize, usize, usize, [u32; 64]) {
        let mut q = (0usize, 0usize, 0usize, [0u32; 64]);
        let base = self.base.load(Ordering::Relaxed);
        if COMPILER || self.dynamic || base == 0 || arenas_closed() {
            return q;
        }
        let Ok(slots) = CURRENT.try_with(|c| c.replace([NO_CURRENT; CLASSES])) else {
            return q;
        };
        for (class, c) in slots.iter().enumerate() {
            if c.index == NONE {
                continue;
            }
            if class < SUB_CLASSES {
                let h = self.sub_hdr(c.index);
                let mut s = lock(&h.shared.state);
                if s.committed == 0 || !s.attached {
                    continue;
                }
                // SAFETY: it was this thread's current sub-chunk of the class, and its lock is held.
                unsafe { self.handoff_sub(c.index, &mut s) };
                let live = h.shared.live.load(Ordering::Relaxed) as usize;
                if live == 0 {
                    continue;
                }
                q.2 += unsafe { s.drop_empty(self.sub_addr(c.index)) };
                q.0 += 1;
                q.1 += live;
                q.3[class] += live as u32;
            } else {
                let h = &self.headers[c.index];
                let mut s = lock(&h.shared.state);
                if s.committed == 0 || !s.attached {
                    continue;
                }
                // SAFETY: it was this thread's current chunk of the class, and its lock is held.
                unsafe { self.handoff(c.index, &mut s) };
                let live = h.shared.live.load(Ordering::Relaxed);
                if live == 0 {
                    continue;
                }
                if s.free != 0 {
                    let before = s.dropped;
                    let (stride, bump, free) = (s.stride, s.bump, s.free);
                    if let Some(head) = unsafe { self.drop_free_granules(c.index, &mut s, base + c.index * CHUNK, stride, bump, free) } {
                        s.free = head;
                    }
                    q.2 += s.dropped - before;
                }
                q.0 += 1;
                q.1 += live;
                q.3[class] += live as u32;
            }
        }
        q
    }
}
const _: () = assert!(CLASSES <= 64);
/// A current chunk's state as the monitor sees it between passes (its free list's head, live
/// blocks, bump), bit 0 clear: the same mark at two passes means its owner did not touch it.
fn idle_mark(free: usize, live: usize, bump: usize) -> usize {
    (free ^ live.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ bump.rotate_left(32)) & !1
}
/// `idle_mark` of an attached sub-chunk whose owner keeps off it.
///
/// SAFETY: the caller holds the claim on the owner (`claim_waiting_owner`).
unsafe fn sub_idle_mark(h: &SubChunk) -> u32 {
    let heads = (*h.owner.owned.get()).free_head.iter().fold(0u32, |m, &f| m.rotate_left(5) ^ f);
    heads ^ h.owner.live.load(Ordering::Relaxed).wrapping_mul(0x9e37_79b9) ^ h.owner.bump.load(Ordering::Relaxed).rotate_left(8)
}
impl Drop for Arena {
    fn drop(&mut self) {
        unsafe { self.unmap() };
        // (every field is plain data: none has a drop that would read this)
        #[cfg(any(test, feature = "test-points"))]
        if crate::test_points::on() {
            unsafe { std::ptr::write_bytes(self as *mut Arena, crate::test_points::POISON, 1) };
        }
    }
}
impl Arena {
    /// Gives back all this region reserved, and a heap's other regions with its first. Only the
    /// record itself is left: no thread is inside, and none enters (`enter_thread`).
    pub(super) unsafe fn unmap(&self) {
        // a heap's first region takes the others with it
        let mut n = self.next.swap(null_mut(), Ordering::Acquire);
        while let Some(r) = unsafe { n.as_mut() } {
            n = r.next.swap(null_mut(), Ordering::Acquire);
            unsafe { drop_region(r) };
        }
        let base = self.base.load(Ordering::Acquire);
        if self.dynamic && base != 0 {
            unsafe { give_up(base, self.reach()) };
        }
        let bits = self.live_bits.load(Ordering::Relaxed);
        if bits != 0 {
            unsafe { give_up(bits, RESERVE / 128) };
        }
        let meta = self.sub_meta.load(Ordering::Relaxed);
        if meta != 0 {
            unsafe { give_up(meta, SUB_META_RESERVE) };
        }
        // Extra regions share the mapping with their Arena (drop_region).
        if self.dynamic && self.first.load(Ordering::Relaxed).is_null() {
            unsafe { give_up(self.tables, REGION_TABLES) };
        }
    }
}

/// 0 = not read, 1 = off, 2 = RELAX_HEAP_CHECK is set.
static HEAP_CHECK: AtomicU8 = AtomicU8::new(0);

/// RELAX_HEAP_CHECK=1: every program heap (domain arena) made from then on keeps a live bit
/// per block and runs without thread chunk caches; a free of a block that is not live (double
/// free, a pointer into a block), a live block handed out again, or a chunk released while a block
/// in it is live aborts at once with one line naming the address (and the JIT's abort report
/// with the frames). Off: no cost outside the slow paths (one load there).
pub fn heap_check_on() -> bool {
    match HEAP_CHECK.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            #[cfg(unix)]
            let on = unsafe {
                extern "C" {
                    fn getenv(name: *const core::ffi::c_char) -> *mut core::ffi::c_char;
                }
                !getenv(c"RELAX_HEAP_CHECK".as_ptr().cast()).is_null()
            };
            #[cfg(windows)]
            let on = unsafe {
                use relax_session::win32::{GetEnvironmentVariableW, GetLastError, SetLastError};
                // Presence enables the check, including an empty value, just like getenv.
                // Stay allocation-free: this is called while creating an allocator.
                let name = b"RELAX_HEAP_CHECK\0".map(u16::from);
                let mut value = 0u16;
                SetLastError(0);
                GetEnvironmentVariableW(name.as_ptr(), &mut value, 1) != 0 || GetLastError() == 0
            };
            #[cfg(not(any(unix, windows)))]
            let on = false;
            HEAP_CHECK.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// The live-bit map of one program heap: RESERVE / 16 bits, mapped readable and writable (the OS
/// backs only the pages that are touched). 0 when the mapping is refused (the check stays off).
fn os_bits_map() -> usize {
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android", windows))]
    unsafe {
        let b = os::reserve(RESERVE / 128, GRANULE, c"relax heap check");
        if b != 0 && !os::commit(b as *mut u8, RESERVE / 128) {
            os::unreserve(b, RESERVE / 128);
            return 0;
        }
        b
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android", windows)))]
    0
}

/// A RELAX_HEAP_CHECK failure: one line on stderr (no allocation: this runs inside
/// the allocator, under its locks), then abort.
#[cold]
#[inline(never)]
fn heap_check_fail(what: &[u8], p: usize, index: usize, stride: usize) -> ! {
    let mut buf = [0u8; 256];
    let mut n = 0;
    let mut put = |bytes: &[u8]| {
        for &b in bytes {
            if n < buf.len() {
                buf[n] = b;
                n += 1;
            }
        }
    };
    let num = |v: usize, hex: bool, out: &mut [u8; 20]| -> usize {
        let (mut v, r, mut k) = (v, if hex { 16 } else { 10 }, 20);
        loop {
            k -= 1;
            let d = (v % r) as u8;
            out[k] = if d < 10 { b'0' + d } else { b'a' + d - 10 };
            v /= r;
            if v == 0 {
                break;
            }
        }
        k
    };
    let mut d = [0u8; 20];
    put(b"relax heap check: ");
    put(what);
    put(b" 0x");
    let k = num(p, true, &mut d);
    put(&d[k..]);
    put(b" (chunk ");
    let k = num(index, false, &mut d);
    put(&d[k..]);
    put(b", slot size ");
    let k = num(stride, false, &mut d);
    put(&d[k..]);
    put(b")\n");
    #[cfg(unix)]
    unsafe {
        extern "C" {
            fn write(fd: i32, buf: *const core::ffi::c_void, n: usize) -> isize;
            fn abort() -> !;
        }
        write(2, buf.as_ptr().cast(), n);
        abort();
    }
    #[cfg(windows)]
    unsafe {
        use relax_session::win32::{GetStdHandle, WriteFile};
        let mut done = 0u32;
        WriteFile(GetStdHandle(-12i32 as u32), buf.as_ptr(), n as u32, &mut done, std::ptr::null_mut());
    }
    #[cfg(not(unix))]
    {
        let _ = n;
        std::process::abort();
    }
}

// The fast paths' callees are `extern "C"` (they cannot unwind), so the program allocator's
// extern "C" entries reach them in tail calls (no unwind guard around the call). The arena comes
// last: the request's arguments stay in the registers they arrived in.
#[cold]
#[inline(never)]
unsafe extern "C" fn alloc_in_slow(size: usize, align: usize, a: &Arena) -> *mut u8 {
    a.alloc_inner(Layout::from_size_align_unchecked(size, align), size)
}
#[cold]
#[inline(never)]
unsafe extern "C" fn dealloc_in_slow(p: *mut u8, size: usize, align: usize, a: &Arena) {
    a.dealloc_counted(p, Layout::from_size_align_unchecked(size, align), size)
}
/// The live counts at which an owner's free looks at its chunk (`owned_tick`): 0, the powers of
/// two, and above 64 the counts with at most one bit set in their low six (1 in 9 of them): a
/// sparse chunk with few survivors is seen as it empties, a busy one every few dozen frees.
#[inline(always)]
fn tick_at(live: usize) -> bool {
    live & live.wrapping_sub(1) & 63 == 0
}
#[cold]
#[inline(never)]
unsafe extern "C" fn owned_tick_c(index: usize, class: usize, live: usize, a: &Arena) {
    a.owned_tick(index, class, live)
}
/// The domain arena the calling thread is inside (`enter_domain`; null: none).
/// The heap's first region: whichever region of it the thread allocates in (`grow`).
pub fn current_domain() -> *const Arena {
    match unsafe { domain_tls().arena.get().as_ref() } {
        Some(a) => a.first(),
        None => std::ptr::null(),
    }
}
/// Puts the calling thread inside domain arena `a` (a heap's first region; null: none): the
/// chunks it holds in the arena it leaves go back to that arena (alive: the thread is still
/// registered in its domain); the next arena starts with an empty cache. A thread already in a
/// region of `a`'s heap stays in it.
///
/// `a` may name a heap that has gone since (a scoped entry putting back what it found): its record
/// is never freed, and the thread is then inside none.
pub unsafe fn enter_domain(a: *const Arena) {
    if arenas_closed() {
        // (the heap of an ended domain may have gone before the fork, or been going at it)
        let gone = a.as_ref().is_some_and(|a| a.inside.load(Ordering::Acquire) & HEAP_GONE != 0);
        domain_tls().arena.set(if gone { std::ptr::null() } else { a });
        return;
    }
    let old = domain_tls().arena.get();
    if old == a {
        return;
    }
    if let Some(r) = old.as_ref() {
        if std::ptr::eq(r.first(), a) {
            return;
        }
        leave(old);
    }
    if let Some(a) = a.as_ref() {
        test_point!("zone-enter");
        a.enter_thread();
    }
}
/// The calling thread leaves the heap whose region `a` it is inside. The last one to leave a heap
/// whose owner is gone frees its memory.
unsafe fn leave(a: *const Arena) {
    if arenas_closed() { return; }
    let first: *const Arena = (*a).first();
    (*a).detach_thread();
    test_point!("zone-leave");
    if (*first).inside.fetch_sub(1, Ordering::AcqRel) == HEAP_GONE | 1 {
        drop(super::domain::HeapLease::from_raw((*first).kept.load(Ordering::Relaxed)));
    }
}
/// The calling program thread is about to block (a wait of std's wait registry: lock, condvar,
/// park, sleep): it takes the blocks other threads freed into its current chunks (they wait on
/// the remote lists for the owner, which drained them only when its own free list of the class
/// ran dry: a large app had 69 MB of its attached chunks' 115 MB of slots there), and gives the free
/// pages of its sparse current chunks back (`owned_tick`, once per trim epoch). What other
/// threads free into them during the wait waits for the owner's next wait or tick (handing the
/// chunks back at a wait instead made an app's threads carve 2-3x more: measured, dropped).
///
/// At most once per trim epoch (a second) per thread: a pass reads the header of every current
/// chunk (a cache miss each), and threads that wait thousands of times a second paid 20-30 ms/s
/// of CPU for it at every wait (an app).
///
/// SAFETY: until `domain_wait_done` the thread neither allocates nor frees in its program heap, nor
/// leaves it: from here on other threads may change its current chunks' lists (`claim_waiting_owner`).
pub unsafe fn domain_wait() {
    // (a wait announced inside another: the pass below needs the chunks back first)
    domain_wait_done();
    // (a wait inside the thread's thread-local destructors finds no record: nothing to do)
    let _ = DOMAIN.try_with(|t| {
        if let Some(a) = t.arena.get().as_ref() {
            let epoch = a.trim_epoch.load(Ordering::Relaxed);
            // (a fork child's thread forgot its chunks: nothing to pass over, no lock taken)
            if t.pass.get() != epoch && !arenas_closed() {
                t.pass.set(epoch);
                a.owner_pass(t);
            }
            // from here until `domain_wait_done` the thread does not touch its chunks
            t.quiet.store(QUIET_WAITING, Ordering::Release);
        }
    });
}
/// The wait `domain_wait` announced has ended: the thread takes its chunks back (it waits while
/// the monitor settles one of them, a bounded pass under that chunk's lock).
pub fn domain_wait_done() {
    let _ = DOMAIN.try_with(|t| {
        while t.quiet.load(Ordering::Relaxed) != QUIET_RUNNING {
            if t.quiet.compare_exchange(QUIET_WAITING, QUIET_RUNNING, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                break;
            }
            std::hint::spin_loop();
        }
    });
}
/// The domain arena the calling thread is inside.
#[inline(always)]
pub fn domain_here() -> Option<&'static Arena> {
    unsafe { domain_tls().arena.get().as_ref() }
}
/// Allocates in the domain arena the calling thread is inside; `none` (a thread inside no
/// domain) otherwise. Every path but the fast one ends in a tail call, so the fast path saves
/// no registers.
#[inline(always)]
pub unsafe fn domain_alloc(l: Layout, none: unsafe extern "C" fn(usize, usize) -> *mut u8) -> *mut u8 {
    let Some(t) = program_tls() else {
        return domain_alloc_fill(l.size(), l.align(), none);
    };
    match t.arena.get().as_ref() {
        Some(a) => a.alloc_in(t, l),
        None => none(l.size(), l.align()),
    }
}
/// `domain_alloc` when the fast paths' thread-local slot is not filled (`program_tls`).
#[cold]
#[inline(never)]
unsafe extern "C" fn domain_alloc_fill(size: usize, align: usize, none: unsafe extern "C" fn(usize, usize) -> *mut u8) -> *mut u8 {
    let t = program_tls_fill();
    match t.arena.get().as_ref() {
        Some(a) => a.alloc_in(t, Layout::from_size_align_unchecked(size, align)),
        None => none(size, align),
    }
}
/// Frees `p` like `domain_dealloc`; a block that is not of the current domain arena goes to
/// `other` (in a tail call, as every path but the fast one).
#[inline(always)]
pub unsafe fn domain_free(p: *mut u8, l: Layout, other: unsafe extern "C" fn(*mut u8, usize, usize)) {
    let Some(t) = program_tls() else {
        return domain_free_fill(p, l.size(), l.align(), other);
    };
    domain_free_in(t, p, l, other)
}
/// `domain_free` when the fast paths' thread-local slot is not filled (`program_tls`).
#[cold]
#[inline(never)]
unsafe extern "C" fn domain_free_fill(p: *mut u8, size: usize, align: usize, other: unsafe extern "C" fn(*mut u8, usize, usize)) {
    domain_free_in(program_tls_fill(), p, Layout::from_size_align_unchecked(size, align), other)
}
#[inline(always)]
unsafe fn domain_free_in(t: &'static DomainTls, p: *mut u8, l: Layout, other: unsafe extern "C" fn(*mut u8, usize, usize)) {
    let Some(a) = t.arena.get().as_ref() else {
        return other(p, l.size(), l.align());
    };
    let off = (p as usize).wrapping_sub(a.base.load(Ordering::Relaxed));
    if off >= RESERVE {
        return free_elsewhere(p, l.size(), l.align(), a, other);
    }
    a.dealloc_in(t, p, off, l)
}
/// `domain_free` of a block outside the thread's region: another region of its heap, or `other`.
#[cold]
#[inline(never)]
unsafe extern "C" fn free_elsewhere(p: *mut u8, size: usize, align: usize, a: &Arena, other: unsafe extern "C" fn(*mut u8, usize, usize)) {
    match a.other_region_of(p) {
        Some(r) => r.dealloc(p, Layout::from_size_align_unchecked(size, align)),
        None => other(p, size, align),
    }
}
/// Frees a block of the domain arena the calling thread is inside; false when the block is not
/// one (the caller finds its owner).
#[inline(always)]
pub unsafe fn domain_dealloc(p: *mut u8, l: Layout, handled: impl FnOnce(&Arena) -> bool) -> bool {
    let t = domain_tls();
    let Some(a) = t.arena.get().as_ref() else {
        return false;
    };
    // an entered arena is reserved (`Arena::create` fails otherwise): its base is not 0
    let off = (p as usize).wrapping_sub(a.base.load(Ordering::Relaxed));
    if off >= RESERVE {
        return dealloc_elsewhere(p, l, a, handled);
    }
    if !handled(a) { a.dealloc_in(t, p, off, l); }
    true
}
/// `domain_dealloc` of a block outside the thread's region: another region of its heap's, or false.
#[cold]
#[inline(never)]
unsafe fn dealloc_elsewhere(p: *mut u8, l: Layout, a: &Arena, handled: impl FnOnce(&Arena) -> bool) -> bool {
    match a.other_region_of(p) {
        Some(r) => {
            if !handled(r) { r.dealloc(p, l); }
            true
        }
        None => false,
    }
}
pub fn init() -> bool {
    DEFAULT.init()
}
#[inline(always)]
pub fn owns(p: *mut u8) -> bool {
    DEFAULT.owns(p)
}
pub fn stats() -> (usize, usize, usize) {
    DEFAULT.stats()
}

/// Read each committed payload under its state lock, without following an
/// owner's mutable free lists. Remote frees can race the two accounting loads.
pub(super) fn memory_stats() -> super::ArenaStats {
    // SAFETY: the scan supplies an aligned static page or a committed payload
    // under the lock guarding its mapping.
    scan_memory(|at, size| unsafe { os::resident(at, size) })
}

fn scan_memory(mut resident: impl FnMut(usize, usize) -> Option<usize>) -> super::ArenaStats {
    let mut stats = super::ArenaStats::default();
    if arenas_closed() { return stats; }
    let a = &DEFAULT;
    let base = a.base.load(Ordering::Acquire);
    if base != 0 {
        stats.reserved_bytes = RESERVE;
        stats.resident_bytes = Some(0);
        let mut add = |at, committed: usize, account: &AtomicUsize, remote: &AtomicUsize| {
            let live = net_bytes(account, remote);
            let chunks = committed.div_ceil(CHUNK);
            stats.chunks_total += chunks;
            if live == 0 { stats.chunks_idle += chunks; } else { stats.chunks_active += chunks; }
            stats.live_bytes += live;
            stats.committed_bytes += committed;
            stats.resident_bytes = stats.resident_bytes.and_then(|n| resident(at, committed).map(|r| n + r));
        };
        for (index, h) in a.chunks() {
            let s = lock(&h.shared.state);
            if s.committed != 0 {
                add(base + index * CHUNK, s.committed, &h.owner.account, &h.shared.remote_bytes);
            }
        }
        for (index, h) in a.subs() {
            let s = lock(&h.shared.state);
            if s.committed != 0 {
                add(a.sub_addr(index), s.committed as usize, &h.owner.account, &h.shared.remote_bytes);
            }
        }
    }
    if stats.committed_bytes == 0 {
        // Even for an empty arena verify the hook exists (e.g. mincore may
        // return ENOSYS). Probe inside the static table without opening an arena.
        let at = (&DEFAULT.storage as *const ArenaTables as usize + PAGE - 1) & !(PAGE - 1);
        stats.resident_bytes = resident(at, PAGE).map(|_| 0);
    }
    stats.mem_valid = stats.resident_bytes.is_some();
    stats.decommit_calls = a.counts.decommit_calls.load(Ordering::Relaxed);
    stats.decommitted_bytes = a.counts.decommitted_bytes.load(Ordering::Relaxed);
    stats
}

// Included once per static arena. Use an exclusive large run so no allocator
// metadata or other block shares the pages we discard.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[test]
fn snapshot_tracks_touch_and_release() {
    use super::{memory_snapshot, RelaxAlloc};
    use std::alloc::GlobalAlloc;
    let _serial = super::test_serial();
    assert!(init());
    let layout = Layout::from_size_align(CHUNK - 1, PAGE).unwrap();
    let before = memory_stats();
    // SAFETY: this test owns both allocations until the matching frees. The
    // arena rounds the large run up to PAGE and holds it through release.
    unsafe {
        let p = alloc(layout);
        assert!(!p.is_null());
        let kept = { let _phase = super::kept(); RelaxAlloc.alloc(layout) };
        assert!(!kept.is_null());
        assert!(!super::compiler::owns(kept) && !super::burst::owns(kept) && !super::slots::owns(kept));
        let run = memory_stats();
        assert_eq!(run.live_bytes, before.live_bytes + layout.size());
        assert_eq!(run.committed_bytes, before.committed_bytes + CHUNK);
        assert!(os::release(p, CHUNK));
        let cold = memory_snapshot();
        assert!(cold.mem_valid && cold.compiler.mem_valid && cold.burst.mem_valid && cold.slots.mem_valid);
        assert_eq!(os::resident(p as usize, CHUNK), Some(0));
        os::reacquire(p, CHUNK);
        p.write_bytes(0x5a, layout.size());
        let hot = memory_snapshot();
        assert!(hot.mem_valid);
        assert_eq!(hot.total.resident_bytes.unwrap(), cold.total.resident_bytes.unwrap() + CHUNK);
        assert_eq!(hot.total.live_bytes, cold.total.live_bytes);
        assert_eq!(hot.total.committed_bytes, cold.total.committed_bytes);
        assert!(os::release(p, CHUNK));
        let released = memory_snapshot();
        assert_eq!(released, cold);
        let failed = scan_memory(|at, len| os::resident(at + 1, len));
        assert!(!failed.mem_valid && failed.resident_bytes.is_none());
        assert_eq!(failed.committed_bytes, run.committed_bytes);
        assert_eq!(failed.live_bytes, run.live_bytes);
        os::reacquire(p, CHUNK);
        dealloc(p, layout);
        RelaxAlloc.dealloc(kept, layout);
    }
}

pub fn detail() -> (usize, usize, usize, usize) {
    DEFAULT.detail()
}
pub fn census() -> [usize; 11] {
    DEFAULT.census()
}
pub fn states() -> [usize; 29] {
    DEFAULT.states()
}
pub fn old_census(key: &dyn Fn(usize) -> usize, per_key: &mut [[usize; 3]; 64]) -> [usize; 4] {
    DEFAULT.old_census(key, per_key)
}
pub const GRANULE_BYTES: usize = GRANULE;
pub fn mark_old() {
    DEFAULT.mark_old()
}
pub fn is_old(p: *const u8) -> bool {
    DEFAULT.is_old(p)
}
/// The calling thread's current sub-chunk of small class `class` (NONE: none).
#[inline(always)]
fn current_sub(class: usize) -> usize {
    debug_assert!(class < CLASSES);
    // SAFETY: `class` is in bounds, and only this thread reads or writes its table.
    match CURRENT.try_with(|c| unsafe { c.as_ptr().cast::<Current>().add(class).read().index }) {
        Ok(i) => i,
        // (as `with_current`)
        Err(_) => std::process::abort(),
    }
}
/// `Arena::alloc` of the static arena, whose small blocks all live in sub-chunks: decided by the
/// size alone.
///
/// SAFETY: as `GlobalAlloc::alloc`.
#[inline(always)]
pub unsafe fn alloc(l: Layout) -> *mut u8 {
    let need = l.size().max(l.align()).max(16);
    if need > SMALL_MAX {
        return DEFAULT.alloc(l);
    }
    let class = DEFAULT.class_idx(need, l.align());
    let idx = current_sub(class);
    if idx != NONE {
        let p = DEFAULT.pop_sub_owned(idx, class, l.size());
        if !p.is_null() {
            return p;
        }
    }
    DEFAULT.alloc_slow(l, true, class, l.size(), true)
}
/// The largest block `alloc_small` serves.
pub const SMALL: usize = SMALL_MAX;
/// A block of `size` bytes aligned to at most 16 from the calling thread's current sub-chunk. Null,
/// with nothing changed, when that takes more than its fast path: `alloc` decides. It calls nothing.
///
/// SAFETY: `size <= SMALL`.
#[inline(always)]
pub unsafe fn alloc_small(size: usize) -> *mut u8 {
    let table = if COMPILER { &SMALL_CLASS } else { &BURST_CLASS };
    let idx = current_sub(*table.get_unchecked((size + 15) >> 4) as usize);
    if idx == NONE { null_mut() } else { DEFAULT.take_sub_owned(idx, size) }
}
pub fn detach_thread() {
    DEFAULT.detach_thread()
}
/// Return only this worker's chunks and warm shard. Its entries were published by last
/// frees. A transient job need not scan other workers or trim the whole arena.
pub(super) fn hand_back_burst() {
    if arenas_closed() { return; }
    DEFAULT.detach_thread();
    if let Ok(i) = BURST_SLOT.try_with(Cell::get) {
        if i != NONE {
            DEFAULT.drain_burst_slot(&BURST_WARM[i]);
        }
    }
}
pub unsafe fn alloc_zeroed(l: Layout) -> *mut u8 {
    DEFAULT.alloc_zeroed(l)
}
pub unsafe fn resize_in_place(p: *mut u8, old: Layout, new_size: usize) -> bool {
    DEFAULT.resize_in_place(p, old, new_size)
}
/// `Arena::dealloc` of the static arena (as `alloc`).
///
/// SAFETY: `p` is a live block of this arena, allocated (or last resized in place) with layout `l`.
#[inline(always)]
pub unsafe fn dealloc(p: *mut u8, l: Layout) {
    let need = l.size().max(l.align()).max(16);
    if need > SMALL_MAX {
        return DEFAULT.dealloc(p, l);
    }
    let idx = (p as usize - DEFAULT.base.load(Ordering::Relaxed)) >> SUB_SHIFT;
    let class = DEFAULT.class_idx(need, l.align());
    if current_sub(class) == idx {
        DEFAULT.push_sub_owned(idx, class, p, l.size());
    } else {
        DEFAULT.dealloc_sub_slow(p, l.size(), idx);
    }
}
pub fn trim() {
    DEFAULT.trim()
}
/// `trim` beside running jobs: the free pages around survivors go back, while warm units stay
/// within their bounds for the running jobs until the last job ends and runs `drain_warm`.
pub(super) fn trim_beside_jobs() {
    if arenas_closed() { return; }
    DEFAULT.release_free_pages();
}
pub(super) fn drain_warm() {
    if arenas_closed() { return; }
    DEFAULT.trim_lists();
}
/// The burst arena at the end of a job (`Arena::quarantine_thread_survivors`).
pub fn quarantine_thread_survivors() -> (usize, usize, usize, [u32; 64]) {
    DEFAULT.quarantine_thread_survivors()
}
/// The slot size of size class `class` (0 past the last).
pub fn slot_size(class: usize) -> usize {
    if class < CLASSES { STRIDE[class] } else { 0 }
}

/// A sub-chunk as a test sees it: the owner's lists while it is attached (compiler arena; read by
/// the owner thread or with the arena at rest), else its locked state.
#[cfg(test)]
pub(super) struct SubProbe {
    pub base: usize,
    pub free_head: [u32; SUB_GRANULES],
    pub granule_live: [u16; SUB_GRANULES],
    pub bump: usize,
    pub live: usize,
    pub stride: usize,
    pub active_mask: u8,
    pub unlinked_mask: u8,
    pub released_mask: u8,
    pub attached: bool,
    pub in_use: bool,
    pub committed: usize,
    pub generation: u64,
    pub listed: bool,
    /// the 2 MB chunk around it is cut into sub-chunks, and that chunk's free sub-chunks
    pub subdivided: bool,
    pub free_mask: u16,
}
/// The sub-chunk that holds (or held) address `p` of this arena.
#[cfg(test)]
pub(super) fn sub_probe(p: *const u8) -> SubProbe {
    let a = &DEFAULT;
    let idx = (p as usize - a.base.load(Ordering::Relaxed)) >> SUB_SHIFT;
    let sup = idx / SUBS_PER_CHUNK;
    let (subdivided, free_mask) = {
        let _sp = lock(&a.sub_pool[cut_stripe(sup)]);
        // SAFETY: the chunk's stripe is locked.
        (a.headers[sup].shared.subdivided.load(Ordering::Acquire), unsafe { (*a.headers[sup].shared.cut.get()).free_mask })
    };
    assert!(a.meta_committed[sup / META_GROUP_CHUNKS].load(Ordering::Acquire) == 1, "no sub-chunk was ever cut at {p:?}");
    let h = a.sub_hdr(idx);
    let s = lock(&h.shared.state);
    let mut probe = SubProbe {
        base: a.sub_addr(idx),
        free_head: s.free_head,
        granule_live: s.granule_live,
        bump: s.bump as usize,
        live: h.shared.live.load(Ordering::Relaxed) as usize,
        stride: s.stride as usize,
        active_mask: s.active_mask,
        unlinked_mask: s.unlinked_mask,
        released_mask: s.released_mask,
        attached: s.attached,
        in_use: s.in_use,
        committed: s.committed as usize,
        generation: s.generation,
        listed: h.shared.in_part.load(Ordering::Relaxed),
        subdivided,
        free_mask,
    };
    if s.attached && s.in_use {
        let o = unsafe { &*h.owner.owned.get() };
        probe.free_head = o.free_head;
        probe.granule_live = o.granule_live;
        probe.bump = h.owner.bump.load(Ordering::Relaxed) as usize;
        probe.live = h.owner.live.load(Ordering::Relaxed) as usize;
        probe.active_mask = o.active_mask;
        probe.unlinked_mask = o.unlinked_mask;
        probe.released_mask = o.released_mask;
    }
    probe
}
/// Checks the six sub-chunk invariants on the live sub-chunk at `p` (no block of it queued on a
/// remote list, nothing else allocating in it) and returns its live slots, lowest first.
#[cfg(test)]
pub(super) fn sub_check(p: *const u8) -> Vec<usize> {
    let s = sub_probe(p);
    assert!(s.in_use && s.committed == SUB_CHUNK, "sub-chunk at {:#x} is not in use", s.base);
    let stride = s.stride;
    assert!(s.bump % stride == 0 && s.bump <= SUB_CHUNK, "bump {} stride {stride}", s.bump);
    let nslots = s.bump / stride;
    let mut free = vec![false; nslots];
    for g in 0..SUB_GRANULES {
        let (bit, lo) = (1u8 << g, sub_k0_off(g, stride));
        let hi = if g + 1 < SUB_GRANULES { sub_k0_off(g + 1, stride) } else { SUB_CHUNK / stride * stride };
        // 4
        assert_eq!(s.active_mask & bit != 0, s.free_head[g] != 0, "granule {g}: active bit and list disagree");
        // 6
        if s.bump <= lo {
            assert!(s.free_head[g] == 0 && s.unlinked_mask & bit == 0, "granule {g} is above the bump {} and has free slots", s.bump);
        }
        // 5
        if s.unlinked_mask & bit != 0 {
            assert!(g + 1 < SUB_GRANULES && hi <= s.bump && s.free_head[g] == 0, "granule {g} unlinked: bump {}, list {}", s.bump, s.free_head[g]);
            for off in (lo..hi).step_by(stride) {
                free[off / stride] = true;
            }
        }
        // 1: the list holds carved slots of this granule, each once
        let mut link = s.free_head[g] as usize;
        let mut steps = 0;
        while link != 0 {
            let off = link - 1;
            assert!(off % stride == 0 && off < s.bump && off >> SUB_GRANULE_SHIFT == g, "granule {g}: list entry {off} (bump {})", s.bump);
            assert!(!std::mem::replace(&mut free[off / stride], true), "granule {g}: slot {off} is free twice");
            steps += 1;
            assert!(steps <= SUB_GRANULE / 16 + 1, "granule {g}: list does not end");
            link = unsafe { *((s.base + off) as *const u32) } as usize;
        }
        // 3
        if s.released_mask & bit != 0 {
            assert!(s.granule_live[g] == 0 && s.free_head[g] == 0, "granule {g} was given back with live {} list {}", s.granule_live[g], s.free_head[g]);
        }
    }
    // 2
    let mut overlap = [0u16; SUB_GRANULES];
    let mut live = Vec::new();
    for k in (0..nslots).filter(|&k| !free[k]) {
        let off = k * stride;
        live.push(s.base + off);
        for g in off >> SUB_GRANULE_SHIFT..=(off + stride - 1) >> SUB_GRANULE_SHIFT {
            overlap[g] += 1;
        }
    }
    assert_eq!(overlap, s.granule_live, "live slots per granule (bump {}, stride {stride})", s.bump);
    assert_eq!(live.len(), s.live, "live slots");
    live
}
/// Resident bytes of `[at, at + len)` as the arena's census counts them.
#[cfg(test)]
pub(super) fn resident(at: usize, len: usize) -> usize {
    unsafe { os::resident(at, len) }.expect("residency query failed")
}
