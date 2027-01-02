//! The OS key holding each thread's thread-local block (jit.rs rt_tls_block), and the fast
//! path compiled code reads it through (`Inst::TlsAddr`: `Env::tls_key`).
//!
//! - `key_create(dtor)`: one key per process; `dtor(block)` runs at thread exit.
//! - `get(key)` / `set(key, block)`: the calling thread's block.
//! - `jit_offset(key, emit)`: the value of `Env::tls_key` for this OS (`emit` places glue code
//!   and returns its address). Linux x86-64 reads a native runtime's static-TLS cell via fs;
//!   under Relax it then reads this runtime's word in that block. macOS uses the TSD slot
//!   (checked against pthread_getspecific), Android bionic's TLS_SLOT_APP; under Relax on
//!   Android this runtime's word in the block that slot holds.
//! - `static_tls_*`: Linux x86-64's reserve of static TLS for programs' `#[thread_local]` statics.
//! - `TlsArena` / `TlsReservation`: a pending launch's places in the fixed reserve and the
//!   block, given back unless the launch commits them.

include!("../rt_abi.rs");
pub use imp::*;
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};

#[cfg(relax)]
extern "C" {
    pub(crate) fn __relax_tls_cell(key: u64) -> u64;
}

/// The words a runtime under Relax handed to its programs' runtimes (jit.rs relax_tls_cell).
/// Each key names a word in the outermost runtime's block. A run's end frees its words for
/// reuse, and a thread that stays clears them before entering the next run (jit.rs fresh_thread_now).
#[cfg(any(relax, test))]
pub struct Words {
    /// (key, in use)
    keys: Vec<(u64, bool)>,
}

#[cfg(any(relax, test))]
impl Words {
    pub const fn new() -> Words {
        Words { keys: Vec::new() }
    }

    /// Takes a free word, asking the runtime above for a fresh one when all are in use.
    /// A zero key means that runtime hands out no word.
    pub fn take(&mut self, fresh: impl FnOnce() -> u64) -> u64 {
        for (key, in_use) in &mut self.keys {
            if !*in_use {
                *in_use = true;
                return *key;
            }
        }
        let key = fresh();
        if key != 0 {
            self.keys.push((key, true));
        }
        key
    }

    /// The programs that took the words are gone. Every word is free for the next run.
    pub fn run_ended(&mut self) {
        for (_, in_use) in &mut self.keys {
            *in_use = false;
        }
    }

    /// Clears every word on the calling thread. Each address is its writable word there, or zero.
    pub fn clear(&self, addr: impl Fn(u64) -> u64) {
        for &(key, _) in &self.keys {
            let word = addr(key) as *mut u64;
            if !word.is_null() {
                unsafe { word.write_volatile(0) };
            }
        }
    }
}

/// This runtime keeps its words across runs so the next run's runtimes can reuse them.
#[cfg(relax)]
pub static NESTED_WORDS: relax_session::sync::Mutex<Words> = relax_session::sync::Mutex::new(Words::new());

#[cfg(unix)]
mod unix {
    extern "C" {
        pub fn pthread_key_create(key: *mut usize, dtor: Option<extern "C" fn(*mut u8)>) -> i32;
        pub fn pthread_getspecific(key: usize) -> *mut u8;
        pub fn pthread_setspecific(key: usize, v: *mut u8) -> i32;
    }

    pub fn key_create(dtor: extern "C" fn(*mut u8)) -> u64 {
        // pthread_key_t: unsigned long on macOS, unsigned int on Linux (zero-extended here)
        let mut key: usize = 0;
        let status = unsafe { pthread_key_create(&mut key, Some(dtor)) };
        assert_eq!(status, 0, "cannot create the JIT thread-local key");
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let key = key as u32 as usize;
        key as u64
    }

    pub fn get(key: u64) -> *mut u8 {
        unsafe { pthread_getspecific(key as usize) }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    pub use super::unix::{get, key_create};

    #[cfg(all(not(relax), not(all(feature = "makepados", makepad_os))))]
    thread_local! {
        /// this thread's block (static TLS: JIT code reads it at fs:[env.tls_key])
        static TLS_BLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    #[cfg(all(not(relax), not(all(feature = "makepados", makepad_os))))]
    fn set_cell(b: u64) { TLS_BLOCK.with(|c| c.set(b)); }

    /// MakepadOS keeps the block in a word of the thread's control block instead: a linked slab
    /// has the offset in its instructions, and this image's own thread-locals move with every build.
    #[cfg(all(not(relax), feature = "makepados", makepad_os))]
    fn set_cell(b: u64) {
        // SAFETY: the kernel gives every thread of the image a control block, whose word at this
        // offset is Relax's alone (std_shim `JIT_TCB_TLS_BLOCK`).
        #[cfg(target_arch = "x86_64")]
        unsafe {
            core::arch::asm!("mov qword ptr fs:[{o}], {b}", o = const super::makepados_block_offset(true), b = in(reg) b,
                options(nostack, preserves_flags))
        };
        // SAFETY: as above.
        #[cfg(target_arch = "aarch64")]
        unsafe {
            let tp: u64;
            core::arch::asm!("mrs {}, tpidr_el0", out(reg) tp, options(nomem, nostack, preserves_flags));
            (tp.wrapping_add_signed(super::makepados_block_offset(false)) as *mut u64).write(b)
        };
    }

    #[cfg(not(relax))]
    pub fn set(key: u64, b: *mut u8) {
        unsafe {
            super::unix::pthread_setspecific(key as usize, b);
        }
        set_cell(b as u64);
    }

    /// This (native) runtime's block cell's signed byte offset from the thread pointer (`fs:[0]`
    /// on x86-64 Linux, `tpidr_el0` on AArch64 Linux).
    #[cfg(all(not(relax), feature = "makepados", makepad_os))]
    fn cell_offset() -> i64 { super::makepados_block_offset(cfg!(target_arch = "x86_64")) }

    #[cfg(all(not(relax), not(all(feature = "makepados", makepad_os)), any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn cell_offset() -> i64 {
        let tp: u64;
        #[cfg(target_arch = "x86_64")]
        unsafe { core::arch::asm!("mov {}, qword ptr fs:[0]", out(reg) tp, options(nostack, readonly, preserves_flags)) };
        #[cfg(target_arch = "aarch64")]
        unsafe { core::arch::asm!("mrs {}, tpidr_el0", out(reg) tp, options(nomem, nostack, preserves_flags)) };
        TLS_BLOCK.with(|c| c as *const std::cell::Cell<u64> as u64).wrapping_sub(tp) as i64
    }

    /// Linux: the block pointer lives in a static-TLS cell of this (executable) runtime, at a
    /// fixed signed i32 byte offset from the thread pointer that JIT code reads via `fs` (x86-64)
    /// or `tpidr_el0` (AArch64).
    #[cfg(not(relax))]
    pub fn jit_offset(_key: u64, _emit: &dyn Fn(&[u8]) -> u64) -> u64 {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        let off = cell_offset();
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let off: i64 = compile_error!("the JIT does not build for Linux on this CPU: its thread-local fast path supports x86-64 and AArch64 on Linux");
        if off < i32::MIN as i64 || off > i32::MAX as i64 {
            // a plain error: nothing this run does moves the cell
            eprintln!("relax: this runtime's thread-local block cell is {off:#x} from the thread pointer, out of the reach of JIT code");
            std::process::exit(2);
        }
        off as u64
    }

    /// The key of word `off` of this runtime's thread-local block, for a runtime it runs under
    /// Relax (jit/runtime.rs relax_tls_cell): this runtime's block cell's signed i32 offset from
    /// the thread pointer in the high half, `off` in the low half (`TLS_TWO_LOAD`).
    #[cfg(all(not(relax), any(target_arch = "x86_64", target_arch = "aarch64")))]
    pub fn cell_key(off: u32) -> u64 {
        let cell = cell_offset();
        assert!(i32::try_from(cell).is_ok(), "thread-local block cell offset {cell:#x} out of i32 range");
        ((cell as i32 as u32 as u64) << 32) | off as u64
    }

    /// This runtime runs under Relax: the key of its word in the outermost runtime's thread-local
    /// block (`__relax_tls_cell`, jit.rs relax_tls_cell), taken once per process: a run's end keeps
    /// it (each run would take one more word).
    #[cfg(relax)]
    static CELL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

    #[cfg(relax)]
    fn cell() -> u64 {
        *CELL.get_or_init(|| unsafe { super::__relax_tls_cell(0) })
    }

    #[cfg(relax)]
    pub fn set(key: u64, b: *mut u8) {
        unsafe {
            super::unix::pthread_setspecific(key as usize, b);
        }
        let c = cell();
        if c != 0 {
            let w = unsafe { super::__relax_tls_cell(c) };
            if w != 0 {
                unsafe { (w as *mut u64).write_volatile(b as u64) };
            }
        }
    }

    /// Under Relax: the two-load key of this runtime's word in the outermost runtime's block,
    /// checked through the emitted two-load reader (relax_backend x64::tls2_reader).
    #[cfg(relax)]
    pub fn jit_offset(key: u64, emit: &dyn Fn(&[u8]) -> u64) -> u64 {
        let c = cell();
        if c == 0 {
            eprintln!("relax: the runtime that runs this one hands out no thread-local block word (__relax_tls_cell), so JIT code cannot reach this runtime's thread-local block");
            std::process::exit(2);
        }
        #[cfg(target_arch = "x86_64")]
        let reader = emit(&relax_backend::x64::tls2_reader());
        #[cfg(target_arch = "aarch64")]
        let reader = emit(&relax_backend::arm64::tls2_reader());
        let read: rt_fn_ty!(fn(u64) -> u64) = unsafe { std::mem::transmute(reader as usize) };
        let old = get(key);
        set(key, 0x5a5a_0000 as *mut u8);
        let seen = read(c);
        set(key, old);
        if seen != 0x5a5a_0000 {
            panic!("thread-local fast path: block word {:#x} (tp[{:#x}] + {:#x}) reads {:#x}", c, (c >> 32) as i32, c as u32, seen);
        }
        c
    }
}

/// MakepadOS: the word of a thread's control block that holds its thread-local block, and the size
/// of the control block (std_shim `JIT_TCB_TLS_BLOCK`, the OS's `JIT_TCB_SIZE`).
pub const MAKEPADOS_TCB_WORD: usize = 0x70;
pub const MAKEPADOS_TCB_SIZE: usize = 256;

/// That word's offset from the thread pointer: the control block starts at it on x86-64, and ends
/// at it on arm64. The same in every image, so a build machine links slabs with it.
pub const fn makepados_block_offset(x86_64: bool) -> i64 {
    if x86_64 { MAKEPADOS_TCB_WORD as i64 } else { MAKEPADOS_TCB_WORD as i64 - MAKEPADOS_TCB_SIZE as i64 }
}

const LINUX_TLS_RESERVE: usize = 16 << 10;

/// The fixed reserve is 64-aligned (the thread pointer is aligned to the executable's TLS
/// alignment): a place aligned at most that within it is aligned in memory.
const FIXED_MAX_ALIGN: u32 = 64;

/// A thread-local block is page-aligned: a place in it can be aligned up to a page.
const BLOCK_MAX_ALIGN: u32 = 4096;

/// Whether a variable can use Linux's fixed TLS image. A running process
/// must additionally have a valid base and enough room left in its reserve.
pub(crate) fn linux_static_tls_fits(size: u32, align: u32) -> bool {
    align <= FIXED_MAX_ALIGN && size as usize <= LINUX_TLS_RESERVE
}

/// Bounds on the fixed reserve in *any* replay order. Cache generation
/// chooses the addressing mode before it knows the definition order at link.
#[derive(Clone, Copy, Default)]
pub(crate) struct StaticTlsLayout {
    bounds: [u32; FIXED_MAX_ALIGN.trailing_zeros() as usize + 1],
}

impl StaticTlsLayout {
    pub(crate) fn reserve(&mut self, size: u32, align: u32) -> bool {
        if !linux_static_tls_fits(size, align) { return false; }
        let mut next = self.bounds;
        for (shift, bound) in next.iter_mut().enumerate() {
            // From a block-aligned upper bound on the prefix, the next
            // alignment costs at most align - block, or nothing. Rounding
            // the size up restores the invariant. The sum is commutative.
            let block = 1 << shift;
            *bound = bound.saturating_add(align.saturating_sub(block) + size.next_multiple_of(block));
        }
        if !next.iter().any(|&bound| linux_static_tls_fits(bound, align)) { return false; }
        self.bounds = next;
        true
    }
}

/// Bytes of one TLS form on every thread, `[first, cap)`: the fixed reserve (static TLS at one
/// offset from the thread pointer, `Inst::TlsStatic`) or the thread-local block (an offset in
/// the block, `Inst::TlsAddr`). A place comes from the spans uncommitted reservations gave back,
/// else from `next`, the end of what was handed out (a bump: a run that gives nothing back gets
/// the offsets it always got). A place no reservation holds is the process's until the run ends
/// and the arena's statics start over.
#[derive(Clone, Copy)]
pub struct TlsArena<'a> {
    next: &'a AtomicU32,
    freed: &'a relax_session::sync::Mutex<TlsFreed>,
    /// raised past every place (a thread-local block is zeroed up to it when its thread is done)
    used: Option<&'a AtomicU32>,
    first: u32,
    cap: u32,
}

/// The spans an arena got back below its `next`, sorted and apart, and the arena's run: a
/// reservation of an ended run gives nothing back to the next run's arena.
#[derive(Default)]
pub struct TlsFreed {
    run: u64,
    spans: Vec<Range<u32>>,
}

impl TlsFreed {
    pub const fn new() -> TlsFreed {
        TlsFreed { run: 0, spans: Vec::new() }
    }

    /// What a run's end leaves: no spans, and the next run.
    pub fn after_run_end(&self) -> TlsFreed {
        TlsFreed { run: self.run + 1, spans: Vec::new() }
    }
}

/// A place an arena handed out: its offset, and the bytes it took (with the alignment padding
/// before it, which goes back with it).
struct Taken {
    at: u32,
    span: Range<u32>,
    run: u64,
}

/// Why a TLS place could not be reserved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsError {
    /// This process has no fixed TLS: not Linux, under Relax, its reserve out of the thread
    /// pointer's reach, or not set up yet (`static_tls_init`).
    NoFixed,
    /// The form has no room left for it.
    Full,
    /// A zero size, an alignment that is no power of two or more than the form keeps, or an
    /// offset out of reach.
    Invalid,
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TlsError::NoFixed => "this process has no fixed thread-local storage",
            TlsError::Full => "no room left in that thread-local storage",
            TlsError::Invalid => "no valid thread-local place (size, alignment or offset)",
        })
    }
}

impl std::error::Error for TlsError {}

impl<'a> TlsArena<'a> {
    /// `[first, cap)` of a form, handed out from `next` and the spans in `freed`.
    pub const fn new(next: &'a AtomicU32, freed: &'a relax_session::sync::Mutex<TlsFreed>, first: u32, cap: u32) -> TlsArena<'a> {
        TlsArena { next, freed, used: None, first, cap }
    }

    /// The arena with a high-water mark: `used` is raised past every place it hands out.
    pub const fn with_high_water(self, used: &'a AtomicU32) -> TlsArena<'a> {
        TlsArena { used: Some(used), ..self }
    }

    pub fn capacity(&self) -> u32 {
        self.cap - self.first
    }

    /// Bytes held now, committed or reserved (with their padding): what was handed out less what
    /// came back.
    pub fn in_use(&self) -> u32 {
        let freed = self.freed.lock().unwrap_or_else(|e| e.into_inner());
        let back: u32 = freed.spans.iter().map(|s| s.end - s.start).sum();
        self.next.load(Ordering::Acquire).saturating_sub(self.first).saturating_sub(back)
    }

    /// A place of `size` bytes aligned to `align` that stays the process's (no reservation holds
    /// it): its offset.
    pub fn alloc(&self, size: u32, align: u32) -> Result<u32, TlsError> {
        self.take(size, align).map(|t| t.at)
    }

    fn take(&self, size: u32, align: u32) -> Result<Taken, TlsError> {
        if size == 0 || !align.is_power_of_two() {
            return Err(TlsError::Invalid);
        }
        let mut freed = self.freed.lock().unwrap_or_else(|e| e.into_inner());
        settle(&mut freed.spans, self.next);
        let run = freed.run;
        // the first span given back that holds it, its rest staying given back
        let fit = freed.spans.iter().enumerate().find_map(|(i, s)| {
            let at = s.start.checked_next_multiple_of(align)?;
            let end = at.checked_add(size).filter(|&end| end <= s.end)?;
            Some((i, at, end))
        });
        if let Some((i, at, end)) = fit {
            let s = freed.spans[i].clone();
            // (kept: the spans live as long as the process)
            let _kept = crate::zone_alloc::kept();
            freed.spans.splice(i..=i, [s.start..at, end..s.end].into_iter().filter(|r| !r.is_empty()));
            return Ok(self.taken(at, at..end, run));
        }
        let mut cur = self.next.load(Ordering::Relaxed);
        loop {
            let start = cur.max(self.first);
            let at = start.checked_next_multiple_of(align).ok_or(TlsError::Full)?;
            let end = at.checked_add(size).filter(|&end| end <= self.cap).ok_or(TlsError::Full)?;
            match self.next.compare_exchange_weak(cur, end, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Ok(self.taken(at, start..end, run)),
                Err(c) => cur = c,
            }
        }
    }

    fn taken(&self, at: u32, span: Range<u32>, run: u64) -> Taken {
        if let Some(used) = self.used {
            used.fetch_max(span.end, Ordering::Release);
        }
        Taken { at, span, run }
    }

    /// The bytes of a place no code has read go back: the next place can take them. (`used`
    /// stays: it is a high-water mark.)
    fn give_back(&self, t: &Taken) {
        let mut freed = self.freed.lock().unwrap_or_else(|e| e.into_inner());
        if freed.run != t.run {
            return;
        }
        let _kept = crate::zone_alloc::kept();
        let spans = &mut freed.spans;
        let i = spans.partition_point(|s| s.end <= t.span.start);
        debug_assert!(spans.get(i).is_none_or(|s| t.span.end <= s.start), "thread-local span {:?} given back twice", t.span);
        spans.insert(i, t.span.clone());
        if i + 1 < spans.len() && spans[i].end == spans[i + 1].start {
            spans[i].end = spans.remove(i + 1).end;
        }
        if i > 0 && spans[i - 1].end == spans[i].start {
            spans[i - 1].end = spans.remove(i).end;
        }
        settle(spans, self.next);
    }
}

/// Spans given back at the end of what was handed out go back to `next`, the bump starting over
/// from them, unless a place was handed out after them meanwhile.
fn settle(spans: &mut Vec<Range<u32>>, next: &AtomicU32) {
    while let Some(last) = spans.last() {
        if next.compare_exchange(last.end, last.start, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            return;
        }
        spans.pop();
    }
}

/// Where a place is: `Fixed`, its signed byte offset from the thread pointer (`Inst::TlsStatic`);
/// `Block`, its offset in the thread-local block (`Inst::TlsAddr`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsSlot {
    Fixed(i32),
    Block(u32),
}

/// A pending launch's TLS places in both forms: what `place_fixed`, `place_block` and `place`
/// took is the launch's alone. `commit` keeps them for the process once the launch's domain is
/// installed. Dropped uncommitted (a failed link, a bad last group, no memory, a cancel), it
/// gives every byte back, so failed launches never use a form up. Commit before any code that
/// reads a place can run: a place given back is handed out again, so no thread may have
/// written it.
#[must_use = "a reservation dropped uncommitted gives its places back"]
pub struct TlsReservation<'a> {
    /// the fixed form's arena and its reserve's offset from the thread pointer
    fixed: Option<(TlsArena<'a>, i32)>,
    block: TlsArena<'a>,
    taken: Vec<(TlsArena<'a>, Taken)>,
}

impl<'a> TlsReservation<'a> {
    /// A reservation in the fixed form's arena (`static_tls_arena`; None: the block only) and the
    /// block's.
    pub fn new(fixed: Option<(TlsArena<'a>, i32)>, block: TlsArena<'a>) -> TlsReservation<'a> {
        TlsReservation { fixed, block, taken: Vec::new() }
    }

    /// A place in the fixed form, as `static_tls_alloc` places one: its offset from the thread
    /// pointer.
    pub fn place_fixed(&mut self, size: u32, align: u32) -> Result<i32, TlsError> {
        let (arena, base) = self.fixed.ok_or(TlsError::NoFixed)?;
        if align > FIXED_MAX_ALIGN || i32::try_from(arena.cap).ok().and_then(|cap| base.checked_add(cap)).is_none() {
            return Err(TlsError::Invalid);
        }
        let t = arena.take(size, align)?;
        let off = base + t.at as i32;
        self.taken.push((arena, t));
        Ok(off)
    }

    /// A place in the thread-local block: its offset there.
    pub fn place_block(&mut self, size: u32, align: u32) -> Result<u32, TlsError> {
        if align > BLOCK_MAX_ALIGN {
            return Err(TlsError::Invalid);
        }
        let t = self.block.take(size, align)?;
        let at = t.at;
        self.taken.push((self.block, t));
        Ok(at)
    }

    /// A place where `Unit::thread_local_place` puts one: the fixed form where this process has
    /// it and the place fits there, else the block.
    pub fn place(&mut self, size: u32, align: u32) -> Result<TlsSlot, TlsError> {
        match self.place_fixed(size, align) {
            Ok(off) => Ok(TlsSlot::Fixed(off)),
            Err(_) => self.place_block(size, align).map(TlsSlot::Block),
        }
    }

    /// Gives back what it took, and places from `block` from here on.
    pub(crate) fn restart(&mut self, block: TlsArena<'a>) {
        self.give_back();
        self.block = block;
    }

    fn give_back(&mut self) { for (arena, t) in self.taken.drain(..).rev() { arena.give_back(&t); } }

    /// The launch's domain is installed: its places stay the process's until the run ends.
    pub fn commit(mut self) {
        self.taken.clear();
    }
}

impl Drop for TlsReservation<'_> {
    fn drop(&mut self) {
        self.give_back();
    }
}

/// Linux (x86-64 and AArch64): the executable's static TLS that JIT programs' `#[thread_local]`
/// statics share (jit/unit.rs Unit::thread_local_place, `Inst::TlsStatic`): `RESERVE` bytes at
/// one offset from the thread pointer on every thread (the executable's own static TLS, as
/// `TLS_BLOCK`), zero when a thread starts (its TLS image is .tbss). A place keeps its offset
/// until the run ends; only an uncommitted reservation's places come back sooner
/// (`TlsReservation`). Not when this runtime itself runs under Relax: its thread-locals are the
/// outer program's, which need not be at a fixed offset.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod fixed {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::LINUX_TLS_RESERVE as RESERVE;
    /// 64-aligned (FIXED_MAX_ALIGN): the thread pointer is aligned to the executable's TLS
    /// alignment, so a variable aligned at most that within the reserve is aligned in memory
    #[repr(C, align(64))]
    struct Reserve([Cell<u64>; RESERVE / 8]);
    thread_local! {
        static PROGRAM_TLS: Reserve = const { Reserve([const { Cell::new(0) }; RESERVE / 8]) };
    }
    static BASE: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    /// the end of the reserve handed out (the arena's `next`)
    static NEXT: AtomicU32 = AtomicU32::new(0);
    /// what uncommitted reservations gave back below NEXT
    static FREED: relax_session::sync::Mutex<super::TlsFreed> = relax_session::sync::Mutex::new(super::TlsFreed::new());

    fn reserve() -> *const Cell<u64> {
        PROGRAM_TLS.with(|r| r.0.as_ptr())
    }

    pub fn static_tls_init(emit: &dyn Fn(&[u8]) -> u64) {
        BASE.get_or_init(|| {
            if cfg!(relax) {
                return None;
            }
            #[cfg(target_arch = "x86_64")]
            let reader = emit(&relax_backend::x64::fs_reader());
            #[cfg(target_arch = "aarch64")]
            let reader = emit(&relax_backend::arm64::thread_pointer_reader());
            let thread_pointer: rt_fn_ty!(fn() -> u64) = unsafe { std::mem::transmute(reader as usize) };
            let off = (reserve() as u64).wrapping_sub(thread_pointer()) as i64;
            (off >= i32::MIN as i64 && off + RESERVE as i64 <= i32::MAX as i64).then_some(off as i32)
        });
    }

    pub fn static_tls_base() -> Option<i32> {
        BASE.get().copied().flatten()
    }

    /// The reserve's arena and its offset from the thread pointer, for a reservation's fixed
    /// places. None before `static_tls_init`, or where this process has no reserve in reach.
    pub fn static_tls_arena() -> Option<(super::TlsArena<'static>, i32)> {
        Some((super::TlsArena::new(&NEXT, &FREED, 0, RESERVE as u32), static_tls_base()?))
    }

    /// A place that stays the process's (no reservation holds it): its offset from the thread
    /// pointer.
    pub fn static_tls_alloc(size: u32, align: u32) -> Option<i32> {
        let (arena, base) = static_tls_arena()?;
        if !super::linux_static_tls_fits(size, align) {
            return None;
        }
        arena.alloc(size, align).ok().map(|at| base + at as i32)
    }

    /// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
    pub(crate) unsafe fn reset_statics() {
        use relax_session::reset_static as reset;
        // the offsets start over; jit.rs `fresh_thread` gives a thread that stays a clean reserve
        reset(&BASE, std::sync::OnceLock::new());
        reset(&NEXT, AtomicU32::new(0));
        // (a reservation of the ended run gives nothing back to the next run's)
        let next_run = FREED.lock().unwrap_or_else(|e| e.into_inner()).after_run_end();
        reset(&FREED, relax_session::sync::Mutex::new(next_run));
    }

    /// The calling thread's words are the ended run's: they go.
    pub fn static_tls_clear() {
        let r = reserve();
        for k in 0..RESERVE / 8 {
            unsafe { (*r.add(k)).set(0) };
        }
    }

    /// Exchanges the calling thread's static TLS words in use with `saved` (empty: zeros), so a
    /// scoped thread-local block (jit.rs domain_callback) starts from fresh values and the
    /// thread's own come back after it.
    pub fn static_tls_swap(saved: &mut Vec<u64>) {
        if static_tls_base().is_none() {
            return;
        }
        let n = (NEXT.load(Ordering::Acquire) as usize + 7) / 8;
        saved.resize(n, 0);
        let r = reserve();
        for (k, w) in saved.iter_mut().enumerate() {
            *w = unsafe { (*r.add(k)).replace(*w) };
        }
    }
}
#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
mod fixed {
    pub fn static_tls_init(_emit: &dyn Fn(&[u8]) -> u64) {}
    pub fn static_tls_base() -> Option<i32> {
        None
    }
    pub fn static_tls_arena() -> Option<(super::TlsArena<'static>, i32)> {
        None
    }
    pub fn static_tls_alloc(_size: u32, _align: u32) -> Option<i32> {
        None
    }
    pub fn static_tls_swap(_saved: &mut Vec<u64>) {}
    pub fn static_tls_clear() {}
    pub(crate) unsafe fn reset_statics() {}
}
pub use fixed::*;

#[cfg(target_os = "android")]
mod imp {
    pub use super::unix::{get, key_create};

    /// bionic TLS_SLOT_APP: word 2 of the slot array tpidr_el0 points at, "available for use by
    /// apps in API level 29 and later" (bionic libc/platform/bionic/tls_defines.h; the run host's
    /// minSdk is 29, cargo-makepad android HOST_MIN_SDK). The process is ours (one makepad run host), so Relax owns the slot. The pthread key
    /// stays for its thread-exit destructor; JIT code reads the slot (codegen arm64 tls_addr).
    #[cfg(not(relax))]
    const TLS_SLOT_APP: u64 = 2;

    #[cfg(not(relax))]
    fn slot() -> *mut u64 {
        let tp: u64;
        unsafe { core::arch::asm!("mrs {}, tpidr_el0", out(reg) tp, options(nomem, nostack, preserves_flags)); }
        (tp as *mut u64).wrapping_add(TLS_SLOT_APP as usize)
    }

    #[cfg(not(relax))]
    pub fn set(key: u64, block: *mut u8) {
        unsafe {
            super::unix::pthread_setspecific(key as usize, block);
            slot().write_volatile(block as u64);
        }
    }

    /// The slot index JIT code reads (`Env::tls_key`), checked through the emitted reader.
    #[cfg(not(relax))]
    pub fn jit_offset(key: u64, emit: &dyn Fn(&[u8]) -> u64) -> u64 {
        let reader = emit(&relax_backend::arm64::tsd_reader());
        let read: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(reader as usize) };
        let old = get(key);
        set(key, 0x5a5a_0000 as *mut u8);
        let seen = read(TLS_SLOT_APP);
        set(key, old);
        if seen != 0x5a5a_0000 {
            panic!("thread-local fast path: bionic TLS_SLOT_APP reads {:#x}", seen);
        }
        TLS_SLOT_APP
    }

    /// The key of word `off` of this runtime's thread-local block, for a runtime it runs under
    /// Relax (jit.rs relax_tls_cell): TLS_SLOT_APP's byte offset from tpidr_el0 in the high half,
    /// `off` in the low half (arm64::TLS_TWO_LOAD).
    #[cfg(not(relax))]
    pub fn cell_key(off: u32) -> u64 {
        ((TLS_SLOT_APP * 8) << 32) | off as u64
    }

    /// This runtime runs under Relax: the key of its word in the outermost runtime's thread-local
    /// block (`__relax_tls_cell`, jit.rs relax_tls_cell), taken once per process: a run's end keeps
    /// it (each run would take one more word). TLS_SLOT_APP is the outermost runtime's.
    #[cfg(relax)]
    static CELL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

    #[cfg(relax)]
    fn cell() -> u64 {
        *CELL.get_or_init(|| unsafe { super::__relax_tls_cell(0) })
    }

    #[cfg(relax)]
    pub fn set(key: u64, b: *mut u8) {
        unsafe {
            super::unix::pthread_setspecific(key as usize, b);
        }
        let c = cell();
        if c != 0 {
            let w = unsafe { super::__relax_tls_cell(c) };
            if w != 0 {
                unsafe { (w as *mut u64).write_volatile(b as u64) };
            }
        }
    }

    /// Under Relax: the two-load key of this runtime's word in the outermost runtime's block,
    /// checked through the emitted two-load reader (relax_backend arm64::tls2_reader).
    #[cfg(relax)]
    pub fn jit_offset(key: u64, emit: &dyn Fn(&[u8]) -> u64) -> u64 {
        let c = cell();
        if c == 0 {
            eprintln!("relax: the runtime that runs this one hands out no thread-local block word (__relax_tls_cell), so JIT code cannot reach this runtime's thread-local block");
            std::process::exit(2);
        }
        let reader = emit(&relax_backend::arm64::tls2_reader());
        let read: rt_fn_ty!(fn(u64) -> u64) = unsafe { std::mem::transmute(reader as usize) };
        let old = get(key);
        set(key, 0x5a5a_0000 as *mut u8);
        let seen = read(c);
        set(key, old);
        if seen != 0x5a5a_0000 {
            panic!("thread-local fast path: block word {:#x} (tpidr_el0[{:#x}] + {:#x}) reads {:#x}", c, c >> 32, c as u32, seen);
        }
        c
    }
}

#[cfg(target_vendor = "apple")]
mod imp {
    pub use super::unix::{get, key_create};
    use super::unix::pthread_setspecific;

    pub fn set(key: u64, b: *mut u8) {
        let status = unsafe { pthread_setspecific(key as usize, b) };
        assert_eq!(status, 0, "cannot set the JIT thread-local block");
    }

    /// The inline fast path reads the TSD slot directly: check it sees pthread's value.
    pub fn jit_offset(key: u64, emit: &dyn Fn(&[u8]) -> u64) -> u64 {
        if key >= 4096 {
            eprintln!("relax: macOS pthread TSD key {key} exceeds A64LdrUImm12X limit (< 4096)");
            std::process::exit(2);
        }
        #[cfg(target_arch = "aarch64")]
        let reader = emit(&relax_backend::arm64::tsd_reader());
        #[cfg(not(target_arch = "aarch64"))]
        let reader: u64 = compile_error!("the JIT does not build for x86-64 Apple targets: its thread-local fast path has no x86-64 Apple TLS reader (Apple hosts are AArch64)");
        let read: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(reader as usize) };
        let block = get(key) as u64;
        let seen = read(key);
        if block == 0 || seen != block {
            panic!("thread-local fast path: TSD slot {} reads {:#x}", key, seen);
        }
        key
    }
}

/// Windows: a TlsAlloc index, any of the 1088; compiled code reads the word TlsGetValue reads
/// with two loads (relax_backend::x64::win_tls_key): the TEB's TlsSlots for indexes below 64,
/// its TlsExpansionSlots array above (a process with GPU drivers loaded has used up the 64 direct
/// slots before Relax creates its key). The OS has no per-key destructor: a host thread-local
/// guard frees the block at thread exit.
#[cfg(windows)]
mod imp {
    use crate::os::win32::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static DTOR: AtomicUsize = AtomicUsize::new(0);

    struct Guard(std::cell::Cell<(u64, usize)>);
    impl Drop for Guard {
        fn drop(&mut self) {
            let (key, b) = self.0.get();
            let d = DTOR.load(Ordering::Acquire);
            if b != 0 && d != 0 {
                let dtor: extern "C" fn(*mut u8) = unsafe { std::mem::transmute(d) };
                unsafe { TlsSetValue(key as u32, std::ptr::null_mut()) };
                dtor(b as *mut u8);
            }
        }
    }
    thread_local! {
        static GUARD: Guard = const { Guard(std::cell::Cell::new((0, 0))) };
    }

    pub fn key_create(dtor: extern "C" fn(*mut u8)) -> u64 {
        DTOR.store(dtor as *const () as usize, Ordering::Release);
        let k = unsafe { TlsAlloc() };
        if k == u32::MAX {
            panic!("TlsAlloc failed");
        }
        k as u64
    }

    pub fn get(key: u64) -> *mut u8 {
        unsafe { TlsGetValue(key as u32) }
    }

    pub fn set(key: u64, b: *mut u8) {
        unsafe {
            TlsSetValue(key as u32, b);
        }
        let _ = GUARD.try_with(|g| g.0.set((key, b as usize)));
    }

    pub fn jit_offset(key: u64, emit: &dyn Fn(&[u8]) -> u64) -> u64 {
        let Some(off) = relax_backend::x64::win_tls_key(key) else {
            panic!("thread-local fast path: TlsAlloc index {} is past the TEB's 1088 slots", key);
        };
        let reader = emit(&relax_backend::x64::tls2_reader());
        let read: rt_fn_ty!(fn(u64) -> u64) = unsafe { std::mem::transmute(reader as usize) };
        let old = get(key);
        unsafe { TlsSetValue(key as u32, 0x5a5a_0000 as *mut u8) };
        let seen = read(off);
        unsafe { TlsSetValue(key as u32, old) };
        if seen != 0x5a5a_0000 {
            panic!("thread-local fast path: index {} (gs:[{:#x}] + {:#x}) reads {:#x}", key, off >> 32, off as u32, seen);
        }
        off
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    fixed::reset_statics();
    // run_end.rs ends the unit before reset_all. Its programs are gone, so the next run's
    // runtimes can take their words.
    #[cfg(relax)]
    NESTED_WORDS.lock().unwrap_or_else(|e| e.into_inner()).run_ended();
}

#[cfg(all(test, any(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")), target_os = "android")))]
mod tests {
    /// relax#263: runtimes nested under Relax at any depth each keep their thread's block pointer
    /// in a word of the outermost runtime's thread-local block. Four words, as four nested
    /// runtimes take them: on each of two threads the block pointers written at the words'
    /// addresses read back through the two-load reader JIT code inlines (Linux x86-64: negative
    /// fs offset; Linux arm64: positive Variant I tpidr_el0 offset; Android arm64: bionic's
    /// TLS_SLOT_APP), each thread its own, and lead to a variable of that runtime's block; a
    /// thread with no block, then a block with no word set, reads nulls. Under Relax the same
    /// requests go through the forward. A run's end frees the words a runtime handed out for its
    /// next runtimes, and a staying thread reads them as nulls after clearing.
    #[test]
    fn nested_runtimes_each_reach_their_word() {
        let keys: Vec<u64> = (0..4).map(|_| crate::jit::relax_tls_cell(0)).collect();
        for (i, &key) in keys.iter().enumerate() {
            assert_ne!(key, 0, "runtime {i} needs a nonzero key");
            assert!(!keys[..i].contains(&key), "runtime {i} shares key {key:#x} with an earlier runtime");
            let hi = (key >> 32) as i32;
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            assert!(hi < 0, "runtime {i}'s outer block cell needs a negative fs offset, got {hi}");
            #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
            assert!(hi >= 16, "runtime {i}'s outer block cell needs a Variant I offset >= 16 above tpidr_el0, got {hi}");
            #[cfg(target_os = "android")]
            assert_eq!(hi, 16, "runtime {i}'s outer block must be bionic's TLS_SLOT_APP (byte 16 of the slot array)");
            assert_eq!(hi, (keys[0] >> 32) as i32, "runtime {i} must use the same outer block cell");
            assert_eq!((key as u32) % 8, 0, "runtime {i}'s word must be 8-byte aligned");
        }

        #[cfg(target_arch = "x86_64")]
        let reader = relax_backend::x64::tls2_reader();
        #[cfg(target_arch = "aarch64")]
        let reader = relax_backend::arm64::tls2_reader();
        let code = relax_backend::exec::Code::new(&reader).expect("executable memory");
        let read: rt_fn_ty!(fn(u64) -> u64) = unsafe { std::mem::transmute(code.ptr()) };
        // Each word holds what a nested runtime keeps there: its thread's block (here a buffer per
        // thread and runtime), whose variables its JIT code reads at an offset after the two loads.
        let write_words = |t: u64| -> Vec<Box<[u64; 4]>> {
            let blocks: Vec<Box<[u64; 4]>> = (0..keys.len() as u64).map(|i| Box::new([t, i, t * 100 + i, !0])).collect();
            for (i, &key) in keys.iter().enumerate() {
                let word = crate::jit::relax_tls_cell(key) as *mut u64;
                assert!(!word.is_null(), "thread {t} needs an address for word {i}");
                unsafe { word.write_volatile(blocks[i].as_ptr() as u64) };
            }
            blocks
        };
        let check_words = |t: u64, blocks: &[Box<[u64; 4]>]| {
            for (i, &key) in keys.iter().enumerate() {
                let block = read(key) as *const u64;
                assert_eq!(block, blocks[i].as_ptr(), "thread {t} must read its own block pointer for word {i}");
                assert_eq!(unsafe { block.add(2).read_volatile() }, t * 100 + i as u64, "thread {t} must reach a variable of runtime {i}'s block through its word");
            }
        };
        std::thread::scope(|s| {
            s.spawn(|| {
                let mine = write_words(1);
                // Keep thread 1's words live across thread 2's writes and exit.
                s.spawn(|| {
                    let theirs = write_words(2);
                    check_words(2, &theirs);
                }).join().unwrap();
                check_words(1, &mine);
            });
        });
        std::thread::scope(|s| {
            s.spawn(|| {
                for &key in &keys {
                    assert_eq!(read(key), 0, "a fresh thread must read null for key {key:#x}");
                }
                crate::jit::tls_block();
                for &key in &keys {
                    assert_eq!(read(key), 0, "an unset word in an allocated block must read null for key {key:#x}");
                }
            });
        });

        let mut words = super::Words::new();
        let fresh = || crate::jit::relax_tls_cell(0);
        let a = words.take(fresh);
        let b = words.take(fresh);
        assert_ne!(a, 0, "the first runtime needs a word");
        assert_ne!(b, 0, "the second runtime needs a word");
        assert_ne!(a, b, "two live runtimes must have distinct words");
        std::thread::spawn(move || {
            for (key, value) in [(a, 11), (b, 22)] {
                let word = crate::jit::relax_tls_cell(key) as *mut u64;
                assert!(!word.is_null(), "the staying thread needs an address for key {key:#x}");
                unsafe { word.write_volatile(value) };
            }
            assert_eq!(read(a), 11, "the staying thread must see the first runtime's value");
            assert_eq!(read(b), 22, "the staying thread must see the second runtime's value");

            words.run_ended();
            let first = words.take(fresh);
            let second = words.take(fresh);
            assert!((first, second) == (a, b) || (first, second) == (b, a), "both ended runtimes' words must be reused");
            let third = words.take(fresh);
            assert_ne!(third, 0, "the third runtime needs a word");
            assert!(third != a && third != b, "the third runtime must get a fresh word while both reused words are in use");

            words.clear(|key| crate::jit::relax_tls_cell(key));
            for key in [a, b, third] {
                assert_eq!(read(key), 0, "the staying thread must read null for key {key:#x} after clearing");
            }
        }).join().unwrap();

        let mut words = super::Words::new();
        assert_eq!(words.take(|| 0), 0, "a runtime that hands out no word must return zero");
        words.run_ended();
        assert_eq!(words.take(|| 7), 7, "a zero key must never be kept for reuse");
    }
}

#[cfg(test)]
mod reservation_tests {
    use super::{TlsArena, TlsError, TlsFreed, TlsReservation, TlsSlot, LINUX_TLS_RESERVE};
    use relax_session::sync::Mutex;
    use std::ops::Range;
    use std::sync::atomic::{AtomicU32, Ordering};

    const FIXED_CAP: u32 = LINUX_TLS_RESERVE as u32;
    /// A thread-local block as the runtime's: 1 MB, its first 32 bytes the runtime's own words.
    const BLOCK_FIRST: u32 = 32;
    const BLOCK_CAP: u32 = 1 << 20;
    /// The reserve's offset from the thread pointer: below it on x86-64 (TLS variant II), above
    /// it on AArch64 (variant I).
    const BASES: [i32; 2] = [-(64 << 10), 16];

    #[test]
    fn target_reserve_survives_definition_order_replay() {
        let mut reserve = super::StaticTlsLayout::default();
        // Nonzero u64 array plus its first-use flag. A byte fits after
        // the flag but would force the array past the end if placed first.
        assert!(reserve.reserve(FIXED_CAP - 8 + 1, 8));
        assert!(!reserve.reserve(1, 1));
        let mut reversed = super::StaticTlsLayout::default();
        assert!(reversed.reserve(1, 1));
        assert!(!reversed.reserve(FIXED_CAP - 8 + 1, 8));
        assert!(reversed.reserve(FIXED_CAP - 8, 8));
        assert!(!reversed.reserve(1, 1));
    }

    /// A form's arena, in statics of its own as a process keeps one.
    struct Form {
        next: AtomicU32,
        freed: Mutex<TlsFreed>,
        used: AtomicU32,
        first: u32,
        cap: u32,
    }

    impl Form {
        fn new(first: u32, cap: u32) -> Form {
            Form { next: AtomicU32::new(first), freed: Mutex::new(TlsFreed::new()), used: AtomicU32::new(first), first, cap }
        }

        fn arena(&self) -> TlsArena<'_> {
            TlsArena::new(&self.next, &self.freed, self.first, self.cap).with_high_water(&self.used)
        }

        fn in_use(&self) -> u32 {
            self.arena().in_use()
        }

        /// As it started: nothing held, the bump back at its start.
        fn clean(&self) -> bool {
            self.in_use() == 0 && self.next.load(Ordering::Acquire) == self.first
        }

        /// A run's end, as `reset_statics` leaves the process's arenas.
        fn end_run(&self) {
            let next_run = self.freed.lock().unwrap().after_run_end();
            *self.freed.lock().unwrap() = next_run;
            self.next.store(self.first, Ordering::Release);
        }
    }

    fn reservation<'a>(fixed: &'a Form, base: i32, block: &'a Form) -> TlsReservation<'a> {
        TlsReservation::new(Some((fixed.arena(), base)), block.arena())
    }

    /// The places of one form (byte range, alignment) are aligned, inside it and apart.
    fn check_places(mut places: Vec<(Range<u32>, u32)>, form: &Form, what: &str) {
        places.sort_by_key(|p| p.0.start);
        for (r, align) in &places {
            assert!(r.start >= form.first && r.end <= form.cap, "{what}: place {r:?} outside [{}, {})", form.first, form.cap);
            assert_eq!(r.start % align, 0, "{what}: place {r:?} not aligned to {align}");
        }
        for w in places.windows(2) {
            assert!(w[0].0.end <= w[1].0.start, "{what}: places {:?} and {:?} meet", w[0].0, w[1].0);
        }
    }

    /// A place's byte range in its form (true: the fixed one).
    fn bytes(slot: TlsSlot, base: i32, size: u32) -> (bool, Range<u32>) {
        match slot {
            TlsSlot::Fixed(off) => (true, (off - base) as u32..(off - base) as u32 + size),
            TlsSlot::Block(at) => (false, at..at + size),
        }
    }

    /// The places of `slots` (place, size) are inside their forms and apart.
    fn check_slots(slots: &[(TlsSlot, u32)], base: i32, fixed: &Form, block: &Form) {
        let (f, k): (Vec<_>, Vec<_>) = slots.iter().map(|&(slot, size)| bytes(slot, base, size)).partition(|p| p.0);
        check_places(f.into_iter().map(|p| (p.1, 1)).collect(), fixed, "fixed");
        check_places(k.into_iter().map(|p| (p.1, 1)).collect(), block, "block");
    }

    /// G3: launches that fail after placing thread-locals in both forms (the last group finds
    /// no room, and every place is dropped uncommitted), more than twice each form's capacity in
    /// all, leave nothing behind, and the next launch gets each form whole. With both thread
    /// pointer layouts.
    #[test]
    fn failed_launches_leave_both_forms_whole() {
        const FIXED_SHAPES: [(u32, u32); 6] = [(1, 1), (24, 8), (3, 2), (64, 64), (200, 16), (8, 8)];
        const BLOCK_SHAPES: [(u32, u32); 8] = [(1, 1), (24, 8), (3, 2), (64, 64), (200, 16), (8, 8), (4096, 4096), (60000, 4096)];
        for base in BASES {
            let (fixed, block) = (Form::new(0, FIXED_CAP), Form::new(BLOCK_FIRST, BLOCK_CAP));
            let (mut fixed_bytes, mut block_bytes, mut launches) = (0u64, 0u64, 0);
            while fixed_bytes <= 2 * FIXED_CAP as u64 || block_bytes <= 2 * BLOCK_CAP as u64 {
                let mut r = reservation(&fixed, base, &block);
                let mut places = (Vec::new(), Vec::new());
                for &(size, align) in FIXED_SHAPES.iter().cycle() {
                    match r.place_fixed(size, align) {
                        Ok(off) => {
                            places.0.push((bytes(TlsSlot::Fixed(off), base, size).1, align));
                            fixed_bytes += size as u64;
                        }
                        Err(TlsError::Full) => break,
                        Err(e) => panic!("fixed place {size}/{align}: {e}"),
                    }
                }
                for &(size, align) in BLOCK_SHAPES.iter().cycle() {
                    match r.place_block(size, align) {
                        Ok(at) => {
                            places.1.push((at..at + size, align));
                            block_bytes += size as u64;
                        }
                        Err(TlsError::Full) => break,
                        Err(e) => panic!("block place {size}/{align}: {e}"),
                    }
                }
                check_places(places.0, &fixed, "fixed");
                check_places(places.1, &block, "block");
                drop(r);
                launches += 1;
                assert!(fixed.clean() && block.clean(), "failed launch {launches} left places behind");
            }
            assert!(launches >= 3, "{launches} launches");
            let mut r = reservation(&fixed, base, &block);
            assert_eq!(r.place_fixed(FIXED_CAP, 64), Ok(base), "the next launch gets the whole reserve");
            assert_eq!(r.place_block(BLOCK_CAP - BLOCK_FIRST, 32), Ok(BLOCK_FIRST), "and the whole block");
            assert_eq!(r.place(1, 1), Err(TlsError::Full), "both forms are full");
            r.commit();
            assert_eq!((fixed.in_use(), block.in_use()), (FIXED_CAP, BLOCK_CAP - BLOCK_FIRST), "a commit keeps its places");
            assert_eq!(block.used.load(Ordering::Acquire), BLOCK_CAP, "the block's high-water mark covers every place");
        }
    }

    /// Two domains launching at once, their places interleaved in both forms: the one that
    /// installs keeps its places, the one that fails gives back exactly its own, the next launch
    /// gets those very places back, and no later launch is handed a committed place.
    #[test]
    fn interleaved_launches_commit_or_roll_back_their_own() {
        const SHAPES: [(u32, u32); 5] = [(16, 8), (100, 4), (8, 8), (32, 32), (5, 1)];
        let place_all = |r: &mut TlsReservation, out: &mut Vec<(TlsSlot, u32)>, i: usize| {
            let (size, align) = SHAPES[i];
            out.push((r.place(size, align).unwrap(), size));
            out.push((TlsSlot::Block(r.place_block(size, align).unwrap()), size));
        };
        for base in BASES {
            let (fixed, block) = (Form::new(0, FIXED_CAP), Form::new(BLOCK_FIRST, 64 << 10));
            let (mut a, mut b) = (reservation(&fixed, base, &block), reservation(&fixed, base, &block));
            let (mut a_slots, mut b_slots) = (Vec::new(), Vec::new());
            for i in 0..SHAPES.len() {
                place_all(&mut a, &mut a_slots, i);
                place_all(&mut b, &mut b_slots, i);
            }
            check_slots(&[a_slots.as_slice(), b_slots.as_slice()].concat(), base, &fixed, &block);
            let held = (fixed.in_use(), block.in_use());
            a.commit();
            drop(b);
            let kept = (fixed.in_use(), block.in_use());
            assert!(kept.0 < held.0 && kept.1 < held.1, "the failed domain gave its places back: {held:?} -> {kept:?}");
            let mut c = reservation(&fixed, base, &block);
            let mut c_slots = Vec::new();
            for i in 0..SHAPES.len() {
                place_all(&mut c, &mut c_slots, i);
            }
            assert_eq!(c_slots, b_slots, "the next launch gets the failed launch's places");
            assert_eq!((fixed.in_use(), block.in_use()), held);
            drop(c);
            assert_eq!((fixed.in_use(), block.in_use()), kept, "a later failure leaves the committed places");
            // fill both forms: no place meets a committed one
            let mut d = reservation(&fixed, base, &block);
            let mut all = a_slots.clone();
            loop {
                match d.place(8, 8) {
                    Ok(slot) => all.push((slot, 8)),
                    Err(TlsError::Full) => break,
                    Err(e) => panic!("{e}"),
                }
            }
            check_slots(&all, base, &fixed, &block);
            drop(d);
            assert_eq!((fixed.in_use(), block.in_use()), kept);
        }
    }

    /// A launch still pending when the run ends gives nothing back to the next run's arenas,
    /// whose places another launch holds by then.
    #[test]
    fn a_launch_of_an_ended_run_gives_nothing_back() {
        let (fixed, block) = (Form::new(0, FIXED_CAP), Form::new(BLOCK_FIRST, BLOCK_CAP));
        let mut old = reservation(&fixed, BASES[1], &block);
        old.place_fixed(64, 8).unwrap();
        old.place_block(64, 8).unwrap();
        fixed.end_run();
        block.end_run();
        let mut new = reservation(&fixed, BASES[1], &block);
        let ours = (new.place_fixed(64, 8).unwrap(), new.place_block(64, 8).unwrap());
        new.commit();
        drop(old);
        assert_eq!((fixed.in_use(), block.in_use()), (64, 64), "the ended run's launch gave nothing back");
        let mut next = reservation(&fixed, BASES[1], &block);
        assert_ne!((next.place_fixed(64, 8).unwrap(), next.place_block(64, 8).unwrap()), ours, "a committed place is not handed out twice");
    }

    /// Bad places are refused before they take anything; with no fixed form a place goes to the
    /// block.
    #[test]
    fn bad_places_are_refused_and_take_nothing() {
        let (fixed, block) = (Form::new(0, FIXED_CAP), Form::new(BLOCK_FIRST, BLOCK_CAP));
        let mut r = reservation(&fixed, BASES[0], &block);
        assert_eq!(r.place_fixed(0, 8), Err(TlsError::Invalid), "no bytes");
        assert_eq!(r.place_fixed(8, 0), Err(TlsError::Invalid), "no alignment");
        assert_eq!(r.place_fixed(8, 3), Err(TlsError::Invalid), "an alignment that is no power of two");
        assert_eq!(r.place_fixed(8, 128), Err(TlsError::Invalid), "more than the reserve's alignment");
        assert_eq!(r.place_block(8, 8192), Err(TlsError::Invalid), "more than a page");
        assert_eq!(r.place_fixed(FIXED_CAP + 1, 8), Err(TlsError::Full));
        assert_eq!(r.place_block(BLOCK_CAP, 8), Err(TlsError::Full));
        assert_eq!(r.place_block(u32::MAX, 1), Err(TlsError::Full), "an overflowing end");
        let mut far = reservation(&fixed, i32::MAX - 100, &block);
        assert_eq!(far.place_fixed(8, 8), Err(TlsError::Invalid), "a reserve whose offsets leave the i32 range");
        let mut none = TlsReservation::new(None, block.arena());
        assert_eq!(none.place_fixed(8, 8), Err(TlsError::NoFixed));
        assert_eq!(none.place(8, 8), Ok(TlsSlot::Block(BLOCK_FIRST)));
        drop((r, far, none));
        assert!(fixed.clean() && block.clean());
    }

    /// A place no reservation holds (`static_tls_alloc`) is at the offset the bump always gave.
    #[test]
    fn alloc_hands_out_the_offsets_it_always_did() {
        let fixed = Form::new(0, FIXED_CAP);
        let mut cur = 0;
        for (size, align) in [(1, 1), (24, 8), (3, 2), (64, 64), (200, 16), (8, 8), (5, 4)] {
            let at = (cur + align - 1) / align * align;
            assert_eq!(fixed.arena().alloc(size, align), Ok(at));
            cur = at + size;
        }
        assert_eq!(fixed.next.load(Ordering::Acquire), cur);
    }

    /// G4: launches on several threads at once, each committing or failing: committed places
    /// never meet, and the failed ones leave nothing behind.
    #[test]
    fn concurrent_launches_keep_only_committed_places() {
        let (fixed, block) = (Form::new(0, FIXED_CAP), Form::new(BLOCK_FIRST, BLOCK_CAP));
        let committed = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for t in 0..4u32 {
                let (fixed, block, committed) = (&fixed, &block, &committed);
                s.spawn(move || {
                    for i in 0..200u32 {
                        let mut r = reservation(fixed, BASES[0], block);
                        // multiples of 8 at alignment 8: no padding, so what is held is what was committed
                        let size = 8 * (1 + (t + i) % 4);
                        let places = [(r.place(size, 8).unwrap(), size), (TlsSlot::Block(r.place_block(2 * size, 8).unwrap()), 2 * size)];
                        if i % 10 == t {
                            r.commit();
                            committed.lock().unwrap().extend(places);
                        }
                    }
                });
            }
        });
        let committed = committed.into_inner().unwrap();
        assert_eq!(committed.len(), 4 * 20 * 2);
        let held = |fixed_form: bool| committed.iter().filter(|p| matches!(p.0, TlsSlot::Fixed(_)) == fixed_form).map(|p| p.1).sum::<u32>();
        assert_eq!((fixed.in_use(), block.in_use()), (held(true), held(false)), "only the committed places are held");
        check_slots(&committed, BASES[0], &fixed, &block);
    }
}
