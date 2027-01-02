//! The host runtime around program threads: thread-local blocks, watchdog, fork, calls into JIT code, compile jobs.

use super::*;
use super::aot_opt::Work as O3Work;

// ------------------------------------------------------------ thread-local blocks

/// Size of each thread's thread-local block (virtual; pages are touched on use).
pub(super) const TLS_CAP: usize = 1 << 20;

/// Offset of the first thread-local variable: slot 0 is the domain base; slot 1 owns runtime
/// thread registrations and Relax std TLS values, drained before the block is freed;
/// slot 2 separates compiler initializer execution from runtime coverage; slot 3 holds entry marks;
/// slot 4 the code epoch this thread last synchronised at (`TLS_SYNC_EPOCH`).
pub(super) const TLS_COVERAGE_DISABLED: u32 = 16;

/// The code epoch (`os::mem::code_sync_epoch_addr`) this thread last ran an `isb` after reading:
/// the pool thunks' receiver (`x64::AppleEpochReceiver`) skips the `isb` while it is current. Zero
/// (never an epoch) in a new block, so a block's next thread inherits nothing.
pub(super) const TLS_SYNC_EPOCH: u32 = 32;

pub(super) const TLS_FIRST_FREE: u32 = 40;

/// A new thread's thread-local block, all zeros: one a finished thread left, else a new one.
pub(super) fn tls_block_new() -> u64 {
    SPARE_TLS_BLOCKS.take().unwrap_or_else(|| os::mem::alloc_rw(TLS_CAP))
}

/// A thread is done with block `p`: zeroed as far as a thread can have written it, it is kept
/// for the next thread, or unmapped when enough are kept.
pub(super) fn tls_block_done(p: u64) { block_done(p, TLS_USED.load(Ordering::Acquire)); }

fn block_done(p: u64, used: u32) {
    // SAFETY: this is the last use of the block on this thread. The zeroed bytes include
    // TLS_SYNC_EPOCH: no thread inherits another's synchronization.
    unsafe { std::ptr::write_bytes(p as *mut u8, 0, used as usize) };
    if let Some(p) = SPARE_TLS_BLOCKS.keep(p) {
        os::mem::free(p, TLS_CAP);
    }
}

/// Reserves `size` bytes of every thread's thread-local block, bytes no other variable has
/// (TLS_NEXT, TLS_USED); returns their offset.
pub(super) fn tls_block_alloc(size: u32, align: u32) -> u32 { block_alloc(&TLS_NEXT, &TLS_USED, size, align) }

fn block_alloc(next: &AtomicU32, used: &AtomicU32, size: u32, align: u32) -> u32 {
    let a = align.max(1);
    let mut cur = next.load(Ordering::Relaxed);
    let at = loop {
        let at = (cur + a - 1) / a * a;
        if (at + size) as usize > TLS_CAP {
            panic!("thread-local block full");
        }
        match next.compare_exchange(cur, at + size, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => break at,
            Err(c) => cur = c,
        }
    };
    used.fetch_max(at + size, Ordering::Release);
    at
}

// ---- domains with a thread-local layout of their own

/// A prelinked image has its thread-locals at offsets chosen when it was built, from
/// TLS_FIRST_FREE. The first such domain of a run takes them in the block every thread has. One
/// that starts beside it gets an entry here: a layout of its own, and on each thread that enters
/// it a block of its own. [`enter_tls`] installs the block with the domain's base.
struct TlsDomain {
    /// The static block of the domain (0: a free entry).
    base: AtomicU64,
    /// The entry whose layout it uses: its own, or that of the domain its Unit started with.
    layout: AtomicU32,
    /// Counts the claims of this entry: a thread's block of an earlier one holds dead values.
    claim: AtomicU32,
    next: AtomicU32,
    /// As `TLS_USED`: no thread writes a block of this layout beyond it, whatever the claim.
    used: AtomicU32,
    freed: relax_session::sync::Mutex<os::tls::TlsFreed>,
}

impl TlsDomain {
    const fn new() -> Self {
        Self { base: AtomicU64::new(0), layout: AtomicU32::new(0), claim: AtomicU32::new(0), next: AtomicU32::new(TLS_FIRST_FREE),
            used: AtomicU32::new(TLS_FIRST_FREE), freed: relax_session::sync::Mutex::new(os::tls::TlsFreed::new()) }
    }
}

/// Two for each domain the registry has room for (domain.rs `COMPILES`): its unit's and its own.
static TLS_DOMAINS: [TlsDomain; 512] = [const { TlsDomain::new() }; 512];
/// The entries ever used are below it. 0: no domain has a layout of its own, and none is looked up.
static TLS_DOMAINS_END: AtomicU32 = AtomicU32::new(0);
static TLS_DOMAINS_CLAIM: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

/// A domain's hold on its entry. Its Unit keeps it, so it outlives every thread in the domain.
pub(crate) struct TlsLayout(u32);

impl Drop for TlsLayout {
    fn drop(&mut self) { TLS_DOMAINS[self.0 as usize].base.store(0, Ordering::Release); }
}

impl TlsLayout {
    /// A layout of its own for the domain at `base`, which no thread has entered. None: every
    /// entry is taken, or the program's blocks are in a wasm32 window.
    pub(crate) fn claim(base: u64) -> Option<Self> { (!crate::web32::on()).then(|| Self::take(base, None)).flatten() }

    /// The layout this one's Unit has, for another domain that runs its code.
    pub(crate) fn also_for(&self, base: u64) -> Option<Self> {
        Self::take(base, Some(TLS_DOMAINS[self.0 as usize].layout.load(Ordering::Acquire)))
    }

    fn take(base: u64, layout: Option<u32>) -> Option<Self> {
        let _one = TLS_DOMAINS_CLAIM.lock().unwrap_or_else(|e| e.into_inner());
        let (d, at) = TLS_DOMAINS.iter().zip(0..).find(|(d, _)| d.base.load(Ordering::Acquire) == 0)?;
        d.layout.store(layout.unwrap_or(at), Ordering::Relaxed);
        d.next.store(TLS_FIRST_FREE, Ordering::Relaxed);
        d.claim.fetch_add(1, Ordering::Relaxed);
        {
            let mut freed = d.freed.lock().unwrap_or_else(|e| e.into_inner());
            *freed = freed.after_run_end();
        }
        d.base.store(base, Ordering::Release);
        TLS_DOMAINS_END.fetch_max(at + 1, Ordering::Release);
        Some(Self(at))
    }

    fn domain(&self) -> &'static TlsDomain { &TLS_DOMAINS[TLS_DOMAINS[self.0 as usize].layout.load(Ordering::Acquire) as usize] }

    pub(super) fn alloc(&self, size: u32, align: u32) -> u32 {
        let d = self.domain();
        block_alloc(&d.next, &d.used, size, align)
    }

    pub(super) fn arena(&self) -> os::tls::TlsArena<'static> {
        let d = self.domain();
        os::tls::TlsArena::new(&d.next, &d.freed, TLS_FIRST_FREE, TLS_CAP as u32).with_high_water(&d.used)
    }
}

/// The entry whose layout the domain at `base` has. None: that of the block every thread has.
#[inline]
fn tls_layout_of(base: u64) -> Option<u32> {
    let end = TLS_DOMAINS_END.load(Ordering::Acquire) as usize;
    if end == 0 || base == 0 { return None; }
    TLS_DOMAINS[..end].iter().find(|d| d.base.load(Ordering::Acquire) == base).map(|d| d.layout.load(Ordering::Acquire))
}

/// A thread's block of one of [`TLS_DOMAINS`]' layouts.
pub(crate) struct DomainBlock { layout: u32, claim: u32, block: u64 }

/// Puts the calling thread in the domain at `base`: names it in the thread's block, and installs
/// the block that has the domain's thread-locals. Returns the base of the domain it was in, which
/// the caller enters again on its way back.
#[inline]
pub(crate) fn enter_tls(base: u64) -> u64 {
    let block = tls_block();
    // SAFETY: the calling thread's own live block, whose word 0 is the base.
    let previous = unsafe { std::mem::replace(&mut *(block as *mut u64), base) };
    if TLS_DOMAINS_END.load(Ordering::Acquire) != 0 { switch_tls(block, base); }
    previous
}

fn switch_tls(block: u64, base: u64) {
    // SAFETY: as for `enter_tls`; word 1 is null or the thread's record.
    let record = unsafe { *(block as *const u64).add(1) };
    let layout = tls_layout_of(base);
    // (a thread with no record was never in a block but its first)
    if layout.is_none() && record == 0 { return; }
    // SAFETY: the thread's record, which only this thread uses.
    let thread = unsafe { crate::domain_threads::data(block) };
    let to = match layout {
        None => thread.first_block,
        Some(layout) => {
            let d = &TLS_DOMAINS[layout as usize];
            let claim = d.claim.load(Ordering::Acquire);
            match thread.blocks.iter_mut().find(|b| b.layout == layout) {
                Some(b) => {
                    if b.claim != claim {
                        let first = TLS_FIRST_FREE as usize;
                        // SAFETY: the thread's own block, of a domain that is gone with its code.
                        unsafe { std::ptr::write_bytes((b.block as *mut u8).add(first), 0, d.used.load(Ordering::Acquire) as usize - first) };
                        b.claim = claim;
                    }
                    b.block
                }
                None => {
                    let _kept = crate::zone_alloc::kept();
                    let new = tls_block_new();
                    thread.blocks.push(DomainBlock { layout, claim, block: new });
                    new
                }
            }
        }
    };
    if to != block { install_block(block, to); }
}

/// Installs the thread's block `to` for `from`, with the words that are the thread's.
fn install_block(from: u64, to: u64) {
    let _keep = os::proc::KeepLastError::new();
    // SAFETY: two live blocks of the calling thread. The words below TLS_FIRST_FREE are the runtime's.
    unsafe { std::ptr::copy_nonoverlapping(from as *const u8, to as *mut u8, TLS_FIRST_FREE as usize) };
    set_tls_block(to as *mut u8);
}

/// The first block of the thread whose block `block` is: what names the thread in a table.
pub(crate) fn first_block(block: u64) -> u64 {
    if block == 0 { return 0; }
    // SAFETY: the caller's thread's live block; word 1 is null or its record.
    unsafe { if *(block as *const u64).add(1) == 0 { block } else { crate::domain_threads::data(block).first_block } }
}

/// The calling thread's thread-locals are destroyed: it is back in its first block, and those of
/// its domains go to the next thread that needs one.
pub(crate) fn leave_domain_blocks(first: u64, blocks: Vec<DomainBlock>) {
    if blocks.is_empty() { return; }
    let here = tls_block();
    if here != first { install_block(here, first); }
    for b in blocks { block_done(b.block, TLS_DOMAINS[b.layout as usize].used.load(Ordering::Acquire)); }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    // (a block of a thread that stays goes with `fresh_thread`; `claim` and `used` go on, as TLS_USED)
    for d in &TLS_DOMAINS[..TLS_DOMAINS_END.load(Ordering::Acquire) as usize] { d.base.store(0, Ordering::Release); }
    // SAFETY: the caller's.
    unsafe { reset(&TLS_DOMAINS_CLAIM, relax_session::sync::Mutex::new(())) };
}

/// `__relax_test_reset_tls` (std::relax::test): a pooled test worker between two tests. Not an
/// `rt_fn!` (Relax std declares it `extern "C"`, the platform's C ABI).
/// - `phase == 0`: the next test begins: the threads it starts are counted for this worker.
/// - `phase == 2`: nothing; std asks whether this JIT has the hook (a JIT of an older tree
///   than its std has none: std then runs a thread per test).
/// - `phase == 1`: the test is over: its thread-locals are destroyed as at a thread's exit (each
///   destructor inside its own recovery point, domain_threads::finish_caught), and the block
///   and static TLS start again from zeros, as a new thread's (the runtime's words below
///   TLS_FIRST_FREE, the thread's domain registrations and its domain heap stay). Returns bit 0:
///   the worker is not clean (a thread the test started still runs, a destructor panicked, or
///   runtime state of the thread was left behind: an unwind, a guard, an initializer, a watch, a
///   format buffer, or a contained fault poisoned the process) and is retired; bit 1: a
///   thread-local destructor panicked.
pub extern "C" fn relax_test_reset_tls(phase: u32) -> u32 {
    host_boundary("relax_test_reset_tls", || unsafe {
        if phase != 1 {
            if phase == 0 {
                crate::domain_threads::test_worker_begin();
            }
            return 0;
        }
        // (a wasm32 program's block is in its window: such a worker is not reused)
        if crate::web32::on() {
            return 1;
        }
        let words = tls_block() as *const u64;
        let (base, coverage, entered) = (*words, *words.add(2), *words.add(3));
        let (registrations, dtor_panicked) = crate::domain_threads::finish_caught(words as u64);
        // (the worker's first block: those of its domains went with their values)
        let block = tls_block();
        let words = block as *mut u64;
        let used = TLS_USED.load(Ordering::Acquire) as usize;
        let first = TLS_FIRST_FREE as usize;
        if used > first {
            std::ptr::write_bytes((block as *mut u8).add(first), 0, used - first);
        }
        os::tls::static_tls_clear();
        *words = base;
        *words.add(2) = coverage;
        *words.add(3) = entered;
        *words.add(TLS_SYNC_EPOCH as usize / 8) = 0;
        if !registrations.is_empty() {
            let _kept = crate::zone_alloc::kept();
            crate::domain_threads::data(block).registrations = registrations;
        }
        // (finish left the domain heap: the worker's comes back with its domain)
        crate::domain::select(base);
        let live_children = crate::domain_threads::test_worker_end_has_live_children();
        let fmt_left = FMT
            .try_with(|f| {
                let mut v = f.borrow_mut();
                let left = v.len() > 1 || v.iter().any(|s| !s.is_empty());
                if left {
                    let _kept = crate::zone_alloc::kept();
                    v.truncate(1);
                    if let Some(s) = v.first_mut() { s.clear(); }
                }
                left
            })
            .unwrap_or(false);
        let dirty = dtor_panicked
            || live_children
            || fmt_left
            || unwinding()
            || GUARD_DEPTH.try_with(|c| c.get()).unwrap_or(0) != 0
            || CONST_EVAL_DEPTH.try_with(|c| c.get()).unwrap_or(0) != 0
            || FAULT_SAFE.try_with(|c| c.get()).unwrap_or(0) != 0
            || WATCHDOG_EXPIRED.try_with(|c| c.get()).unwrap_or(0) != 0
            || WATCHDOG_STACK.try_with(|s| !s.borrow().is_empty()).unwrap_or(false)
            || POISONED.lock().map_or(true, |g| g.is_some());
        (dirty as u32) | ((dtor_panicked as u32) << 1)
    })
}

/// `__relax_tls_cell` (os/tls.rs, Linux x86-64 and Android): a runtime this process runs under
/// Relax, at any depth, keeps its thread's block pointer in a word of the outermost runtime's
/// (this native one's) thread-local block, which the JIT code it compiles reads with two loads
/// (relax_backend x64::TLS_TWO_LOAD, arm64::TLS_TWO_LOAD). Key 0 takes a word and returns its key
/// (os::tls::cell_key).
/// A runtime under Relax gives the next caller a word an ended run's runtime held, asking the
/// runtime above for one when all are in use. Any other key asks for that word's address on the
/// calling thread (its block made when it has none) and is forwarded up. 0 elsewhere.
pub extern "C" fn relax_tls_cell(key: u64) -> u64 {
    #[cfg(relax)]
    {
        if key == 0 {
            return os::tls::NESTED_WORDS.lock().unwrap_or_else(|e| e.into_inner())
                .take(|| unsafe { os::tls::__relax_tls_cell(0) });
        }
        unsafe { os::tls::__relax_tls_cell(key) }
    }
    #[cfg(all(not(relax), any(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")), target_os = "android")))]
    {
        if key == 0 {
            // (a runtime's code runs in the domain it was started in)
            // SAFETY: the calling thread's block.
            let layout = tls_layout_of(unsafe { *(tls_block() as *const u64) }).map(|at| &TLS_DOMAINS[at as usize]);
            return os::tls::cell_key(layout.map_or_else(|| tls_block_alloc(8, 8), |d| block_alloc(&d.next, &d.used, 8, 8)));
        }
        tls_block() + key as u32 as u64
    }
    #[cfg(all(not(relax), not(any(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")), target_os = "android"))))]
    {
        let _ = key;
        0
    }
}

/// A run ended: a thread that stays (a native worker of the process, a device's callback thread)
/// meets the next run as a new thread ([`fresh_thread`]).
pub(crate) fn thread_locals_end() {
    RUNS_ENDED.fetch_add(1, Ordering::AcqRel);
}

/// A native thread enters the program's code ([`app_call`], `foreign_enter`). The thread-locals it
/// has are the ended run's, whose destructors are gone with its code: the next run's start empty.
#[inline]
pub(crate) fn fresh_thread() {
    let ended = RUNS_ENDED.load(Ordering::Acquire);
    if RUNS_SEEN.with(|s| s.get()) != ended {
        fresh_thread_now(ended);
    }
}

#[cold]
pub(super) fn fresh_thread_now(ended: u32) {
    RUNS_SEEN.with(|s| s.set(ended));
    let b = tls_block_if_any();
    if b != 0 {
        let _keep = os::proc::KeepLastError::new();
        let first = first_block(b);
        // SAFETY: the calling thread's block, which no code of the ended run uses any more.
        unsafe { crate::domain_threads::discard(b) };
        let b = first;
        set_tls_block(std::ptr::null_mut());
        if crate::web32::on() {
            crate::web32::free(b, TLS_CAP);
        } else {
            os::mem::free(b, TLS_CAP);
        }
    }
    os::tls::static_tls_clear();
    // An ended run's runtimes left their block pointers in this thread's outermost block.
    #[cfg(relax)]
    os::tls::NESTED_WORDS.lock().unwrap_or_else(|e| e.into_inner())
        .clear(|key| unsafe { os::tls::__relax_tls_cell(key) });
}

/// This thread is exiting and runs the program's thread-local destructors. They run after the
/// host's own thread-locals are destroyed (glibc runs pthread key destructors after
/// __call_tls_dtors; Windows' guard is one of the host's), so compiler work for this thread (a
/// destructor's lazy compile) must not touch those: it runs on the owner thread (rt_compile).
pub(crate) fn in_thread_exit() -> bool {
    THREAD_EXIT.try_with(|e| e.get()).unwrap_or(true)
}

/// The OS key's destructor: the thread exits. Its program thread-locals are destroyed, then the
/// runtime's own (no program code runs on the thread after that).
pub(super) extern "C" fn tls_exit(p: *mut u8) {
    let _ = THREAD_EXIT.try_with(|e| e.set(true));
    let registrations = drain_tls(p);
    // (the unit of a program's thread may go with the last of them)
    set_thread_unit(std::ptr::null_mut());
    for (base, token) in registrations { crate::domain::thread_finished(base, token); }
    free_runtime_tls();
}

/// Runs the program's thread-local destructors of block `p` and frees it.
#[cfg(target_vendor = "apple")]
pub(super) fn tls_dtor(p: *mut u8) {
    for (base, token) in drain_tls(p) { crate::domain::thread_finished(base, token); }
}

fn drain_tls(p: *mut u8) -> Vec<(u64, u64)> {
    relax_base::test_point!("tls-drain");
    // pthread clears its key before calling us. Reinstall it while Relax std destructors run.
    set_tls_block(p);
    // The thread body has already left its recovery point. Give each JIT
    // destructor its own so a failed lazy call still drains the remaining keys.
    // SAFETY: the installed block and its domain registrations live through the drain.
    let registrations = unsafe {
        if cur_unit().is_null() { crate::domain_threads::finish(p as u64) }
        else { crate::domain_threads::finish_caught(p as u64).0 }
    };
    // (the thread's first block: those of its domains went with their values)
    let p = tls_block() as *mut u8;
    crate::harness::reach::exit(p as u64);
    set_tls_block(std::ptr::null_mut());
    if crate::web32::on() {
        // its shadow stack (web32.rs) goes back with it
        crate::web32::thread_exit(p as u64);
        crate::web32::free(p as u64, TLS_CAP);
    } else {
        tls_block_done(p as u64);
    }
    registrations
}

/// A wasm32 program reads its thread-local block through 32-bit offsets into its window
/// (web32.rs): a thread whose block was made before the program's unit (its native memory, the
/// compile's or the macro world's) gets a window copy once the unit exists, before it runs the
/// program's code -- the unit's own thread (web32::reserve_unit), a `call_jit` into it, a native
/// caller of its exports through the thread's first block request.
pub(crate) fn window_tls_block() {
    if !crate::web32::on() { return; }
    let _keep = os::proc::KeepLastError::new();
    let old = os::tls::get(tls_key()) as u64;
    if old == 0 || crate::web32::in_misc(old) { return; }
    let new = crate::web32::alloc(TLS_CAP);
    // the runtime's words (domain base, thread record, coverage, entry marks, sync epoch); the program's
    // variables start as a new thread's (zero): the old block's are other units', the shadow
    // stack words among them
    unsafe { std::ptr::copy_nonoverlapping(old as *const u8, new as *mut u8, TLS_FIRST_FREE as usize) };
    // (the runtime's thread record moves with the copy: slot 1 points to it)
    crate::harness::reach::moved(old, new);
    // SAFETY: the new block has the old one's words.
    if unsafe { *(new as *const u64).add(1) } != 0 { unsafe { crate::domain_threads::data(new) }.first_block = new; }
    set_tls_block(new as *mut u8);
    // the old block stays mapped (a frame of the compile's code may still hold its address);
    // only the current one is freed at the thread's exit
}

/// A short callback from a long-lived native worker gets a scoped app TLS block. In
/// particular, the live-edit watcher must not keep an old domain registered until it exits.
pub(crate) fn domain_callback<R>(base: u64, token: u64, unit: Option<*mut Unit>, f: impl FnOnce() -> R) -> R {
    let _kept = crate::zone_alloc::kept();
    let previous = tls_block();
    let place = crate::domain::Place::here();
    struct Restore(u64, Vec<u64>, *mut Unit, crate::domain::Place);
    impl Drop for Restore {
        fn drop(&mut self) {
            // Destructors still dispatch in the private unit. Restore the
            // worker before the last registration can destroy that unit.
            let registrations = drain_tls(os::tls::get(tls_key()));
            relax_base::test_point!("callback-leaving");
            CUR_UNIT.with(|c| c.set(self.2));
            set_tls_block(self.0 as *mut u8);
            os::tls::static_tls_swap(&mut self.1);
            // back in the worker's domain and heap, as it was (entering would register the
            // worker there for the rest of its life)
            self.3.put_back();
            for (base, token) in registrations { crate::domain::thread_finished(base, token); }
        }
    }
    set_tls_block(std::ptr::null_mut());
    // the program's thread-locals in static TLS start fresh too (the thread's come back after)
    let mut saved = Vec::new();
    os::tls::static_tls_swap(&mut saved);
    let previous_unit = CUR_UNIT.with(|c| c.replace(unit.unwrap_or_else(|| c.get())));
    let _restore = Restore(previous, saved, previous_unit, place);
    crate::domain::relax_domain_enter(base, token);
    relax_base::test_point!("callback-entered");
    f()
}

rt_fn! {
/// Allocates the calling thread's thread-local block (called by the TlsAddr slow path).
pub(super) fn rt_tls_block() -> u64 {
    let _keep = os::proc::KeepLastError::new();
    ensure_altstack();
    window_tls_block();
    let b = os::tls::get(tls_key());
    if !b.is_null() {
        // Under Relax a callback scope or a new outer block can leave the word JIT code reads
        // empty while the key still has the block. Publish it again or every access takes this path.
        set_tls_block(b);
        return b as u64;
    }
    // the wasm32 program's thread-local blocks are in its window (`&THREAD_LOCAL` is an offset)
    let b = if crate::web32::on() { crate::web32::alloc(TLS_CAP) } else { tls_block_new() };
    // a thread nothing assigned a domain to (one native code started, or the first use of a
    // thread JIT code started before its start put it in its parent's domain): the default
    unsafe { *(b as *mut u64) = crate::domain::default_base() };
    crate::harness::reach::init(b);
    set_tls_block(b as *mut u8);
    if TLS_DOMAINS_END.load(Ordering::Acquire) == 0 { return b; }
    // The default domain may have a layout of its own, and its block then.
    // SAFETY: the thread's own first block, whose word 0 was just written.
    switch_tls(b, unsafe { *(b as *const u64) });
    tls_block_if_any()
}
}

/// What this compiler was built from (build.rs, build_stamp.rs): "fastrust <hash> relax <hash>",
/// content hashes of the makepad crates and of Relax's own crates and std it compiles; "unknown"
/// when built without the build script (the bring-up checker).
pub const PROVENANCE: &str = match option_env!("RELAX_PROVENANCE") {
    Some(s) => s,
    None => "unknown",
};

/// The unit the calling thread's JIT code belongs to: the one its innermost `call_jit_in`
/// entered, else the runtime's (`UNIT`). Thread-local, so another thread's call into another
/// unit never changes it (at thread exit, when the slot is gone: the runtime's).
#[inline]
pub(crate) fn cur_unit() -> *mut Unit {
    let t = CUR_UNIT.try_with(|c| c.get()).unwrap_or(std::ptr::null_mut());
    if t.is_null() { unsafe { UNIT } } else { t }
}

/// The calling thread runs the code of `u` from here on, outside any `call_jit_in` too (null: of the
/// runtime's unit). Something else keeps `u` meanwhile.
pub(crate) fn set_thread_unit(u: *mut Unit) { let _ = CUR_UNIT.try_with(|c| c.set(u)); }

/// The runtime's unit (`UNIT`), whichever unit's code the calling thread runs.
#[inline]
pub(crate) fn runtime_unit() -> *mut Unit {
    unsafe { UNIT }
}

/// Makes `u` the runtime's unit unless that would put an auxiliary unit (the macro world) in
/// place of a program's.
pub(super) unsafe fn adopt_runtime_unit(u: *mut Unit) {
    if (*u).aux {
        let mut aux = AUX_UNITS.lock().unwrap_or_else(|e| e.into_inner());
        let addr = u as usize;
        if !aux.contains(&addr) {
            let _k = crate::zone_alloc::kept();
            aux.push(addr);
            AUX_UNITS_ANY.store(true, Ordering::Release);
        }
    }
    // Program threads read UNIT unsynchronized, and a constructor's may run already: a unit that
    // is the runtime's is not written again.
    let now = UNIT;
    if now != u && (now.is_null() || !(*u).aux || (*now).aux) {
        UNIT = u;
    }
    if !(*u).aux {
        APP_ENTER.store((*u).enter, Ordering::Release);
    }
    // SAFETY: image_boundary is a boundary's function, and the unit it reads is there now.
    #[cfg(relax_unwind)]
    unsafe { super::image_unwind::__mkp_set_unwind_boundary(image_boundary) }
}

pub(super) struct WatchdogCall {
    pub(super) token: u64,
    pub(super) target: u64,
    pub(super) deadline: Option<std::time::Instant>,
    pub(super) deadline_ms: u64,
    /// a test's watch (`watchdog_stall`): it expires when the test made no progress for a while
    pub(super) stall: Option<Stall>,
    pub(super) parent: Option<std::sync::Arc<WatchdogCall>>,
    pub(super) hit: AtomicBool,
}

impl WatchdogCall {
    /// When the call expires: its deadline, or a stall window after its last progress
    /// (lock-free: the fault handler asks too).
    pub(super) fn expiry(&self) -> Option<std::time::Instant> {
        match &self.stall {
            Some(s) => {
                let last = s.moved.iter().map(|m| m.load(Ordering::Relaxed)).max().unwrap_or(0);
                s.start.checked_add(std::time::Duration::from_nanos(last)).and_then(|t| t.checked_add(s.window))
            }
            None => self.deadline,
        }
    }
}

pub(crate) const PROGRESS_JIT: usize = 0;

pub(crate) const PROGRESS_PROC: usize = 1;

#[inline]
pub(crate) fn note_progress(k: usize) {
    TEST_PROGRESS[k].fetch_add(1, Ordering::Relaxed);
}

/// How often `k` progressed in this process (`note_progress`): a first frame's watch reads it too.
pub(crate) fn progress_count(k: usize) -> u64 {
    TEST_PROGRESS[k].load(Ordering::Relaxed)
}

/// A test's watch: it expires `window` after the last progress the watchdog's worker saw, however
/// long the test runs while it progresses. Progress is the TEST_PROGRESS counts and, on Linux, the
/// bytes the test's thread read or wrote (its /proc io rchar + wchar). A thread that only runs,
/// sleeps, polls or waits on a lock (a sleep-poll loop, a spin on a flag, a deadlock) moves none
/// of them; an expired watch unwinds it in JIT code (the kick) or at its wait (watchdog_at_wait).
pub(super) struct Stall {
    pub(super) window: std::time::Duration,
    pub(super) start: std::time::Instant,
    /// per signal (PROGRESS_JIT, PROGRESS_PROC, the thread's bytes): the count last seen (u64::MAX:
    /// not read yet), and when it last moved, in ns after `start` (the worker writes both)
    pub(super) seen: [AtomicU64; 3],
    pub(super) moved: [AtomicU64; 3],
    /// Linux: the test thread's /proc/<pid>/task/<tid>/io, and when the worker reads it next
    pub(super) io: Option<String>,
    pub(super) io_next: AtomicU64,
}

/// How often the worker reads a test thread's /proc io (a file read per watched test).
pub(super) const STALL_IO_EVERY_NS: u64 = 100_000_000;

impl Stall {
    pub(super) fn new(window_ms: u64) -> Stall {
        #[cfg(target_os = "linux")]
        let io = std::fs::read_link("/proc/thread-self").ok().map(|p| format!("/proc/{}/io", p.display()));
        #[cfg(not(target_os = "linux"))]
        let io = None;
        Stall {
            window: std::time::Duration::from_millis(window_ms),
            start: std::time::Instant::now(),
            seen: [AtomicU64::new(TEST_PROGRESS[0].load(Ordering::Relaxed)), AtomicU64::new(TEST_PROGRESS[1].load(Ordering::Relaxed)), AtomicU64::new(u64::MAX)],
            moved: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            io,
            io_next: AtomicU64::new(0),
        }
    }

    /// The worker's look: a signal that moved since its last look is the test's latest progress.
    pub(super) fn observe(&self, now: std::time::Instant) {
        let at = now.saturating_duration_since(self.start).as_nanos() as u64;
        for k in [PROGRESS_JIT, PROGRESS_PROC] {
            let v = TEST_PROGRESS[k].load(Ordering::Relaxed);
            if self.seen[k].swap(v, Ordering::Relaxed) != v {
                self.moved[k].store(at, Ordering::Relaxed);
            }
        }
        if let Some(path) = &self.io {
            if at >= self.io_next.load(Ordering::Relaxed) {
                self.io_next.store(at + STALL_IO_EVERY_NS, Ordering::Relaxed);
                if let Some(v) = crate::zone_alloc::kept_with(|| thread_io_bytes(path)) {
                    let was = self.seen[2].swap(v, Ordering::Relaxed);
                    if was != u64::MAX && was != v {
                        self.moved[2].store(at, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    /// The hang's message: what stopped advancing, and for how long.
    pub(super) fn describe(&self) -> String {
        let now = self.start.elapsed().as_nanos() as u64;
        let ago = |k: usize| now.saturating_sub(self.moved[k].load(Ordering::Relaxed)) as f64 / 1e9;
        let mut s = format!(
            "watchdog: the test made no progress for {:.1} s (no compile finished or build installed for {:.1} s, no process spawned and no thread started or ended for {:.1} s",
            self.window.as_secs_f64(), ago(PROGRESS_JIT), ago(PROGRESS_PROC));
        if self.io.is_some() {
            s += &format!(", nothing read or written on its thread for {:.1} s", ago(2));
        }
        s.push(')');
        s
    }
}

/// The bytes a thread read and wrote (`rchar` + `wchar` of its /proc io), or None once it is gone.
pub(super) fn thread_io_bytes(path: &str) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)).and_then(|v| v.trim().parse::<u64>().ok());
    Some(field("rchar:")?.wrapping_add(field("wchar:")?))
}

/// The message of the watch that expired on this thread: a test's stall, or a call's deadline.
pub(super) fn watchdog_message() -> String {
    let token = WATCHDOG_EXPIRED.with(|t| t.get());
    let message = WATCHDOG_STACK.with(|s| s.borrow().iter().find(|c| c.token == token).map(|c| {
        match &c.stall {
            Some(stall) => stall.describe(),
            None => format!("watchdog: the call did not return within {} ms", c.deadline_ms),
        }
    }));
    message.unwrap_or_else(|| "watchdog: the call did not return in time".to_string())
}

/// The main thread's longest wait for a unit call after the first present (ms), and what the
/// owner thread was serving when it began: a frame hitch (printed with the run summary).
pub fn main_post_present_wait() -> (f64, String) {
    (owner::MAIN_WAIT_MAX.load(Ordering::Relaxed) as f64 / 1e6, format!("behind {} work", owner::main_wait_behind()))
}

/// O3 drops by reason (on the owner thread).
pub(super) unsafe fn drop_why(up: *mut Unit, why: &'static str) {
    crate::boot_stats::O3_SUPERSEDED.fetch_add(1, Ordering::Relaxed);
    crate::zone_alloc::kept_with(|| *(&mut *up).stats.tier1_drop_why.entry(why).or_insert(0) += 1);
}

/// A recursive #[relax(O3)] build whose inlined bodies grew its stack frame past this is not
/// recorded in the disk cache (a warm launch would install it at the first call, before a deep
/// recursion has run, and multiply its frame by the depth: makepad_script_compute::lower::expr:
/// 68 KB per level overflowed a 2 MB kernel worker). A body's own locals always fit
/// (aot_opt::frame_fits).
pub(super) const TIER1_CACHE_FRAME_MAX: u32 = 16 * 1024;

/// A caught panic's message, and whether its payload is one of the preemption/bail payloads
/// (control flow: the build gave way, nothing went wrong).
pub(crate) fn panic_payload(p: &(dyn std::any::Any + Send)) -> (String, bool) {
    if let Some(s) = p.downcast_ref::<&str>() {
        return (s.to_string(), false);
    }
    if let Some(s) = p.downcast_ref::<String>() {
        return (s.clone(), false);
    }
    if let Some(e) = p.downcast_ref::<crate::infer::diagnostics::FatalError>() {
        return (format!("fatal error: {}", e.0), false);
    }
    if let Some(b) = p.downcast_ref::<crate::preempt::PublishBail>() {
        return (format!("publish bail ({}, {} slots)", b.what, b.slots.len()), true);
    }
    let bail = if p.is::<aot_opt::UpgradeBail>() {
        "O3 upgrade bail"
    } else if p.is::<crate::preempt::Preempted>() {
        "preempted"
    } else if p.is::<crate::preempt::OwnerBusy>() {
        "owner busy"
    } else if p.is::<crate::preempt::NeedsLoad>() {
        "needs load"
    } else if p.is::<crate::preempt::NeedsUnit>() {
        "needs the unit"
    } else {
        return ("panic".to_string(), false);
    };
    (bail.to_string(), true)
}

/// An O3 candidate's optimize_tree panicked (off the owner): counted, printed once per slot
/// (bails only counted), and handed on as a failed build.
pub(super) fn optimize_tree_panicked(up: *mut Unit, id: u32, p: Box<dyn std::any::Any + Send>) -> Deferred {
    if p.is::<aot_opt::UpgradeBail>() || is_off_owner_statics_panic(&*p) {
        std::panic::resume_unwind(p);
    }
    let (msg, bail) = panic_payload(&*p);
    O3_OPT_PANICS[bail as usize].fetch_add(1, Ordering::Relaxed);
    if !bail && O3_OPT_PANICKED.lock().unwrap().insert(id) {
        crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_PANIC, 0, 0, 0);
        let name = owner::publish(|| unsafe { let u = &*up; if (id as usize) < u.fns.len() { u.fns[id as usize].name().to_string() } else { String::new() } });
        eprintln!("relax: O3 optimisation of slot {} ({}) panicked: {} -- O3 dropped for it", id, name, msg);
    }
    (id, Err(format!("optimize_tree panicked: {}", msg)))
}

/// fork() in a program run by Relax: the child has only the forking thread, and may go on
/// running JIT code (a lazy compile in the child). The loader hands programs its own `fork`
/// (loader_symbol): before the fork every compile job finishes or waits at its start, and the
/// owner thread parks between two requests (owner::fork_prepare); the parent lets both go on;
/// the child has no owner thread and no workers: its one thread runs every request itself,
/// pipelining off, the in-flight back ends (gone with their threads) forgotten.
///
/// Only the program's plain forks do this. A fork for an exec never compiles in the child and
/// pauses nothing: the program's (Relax std's Command with pre_exec closures, forkexec.rs) and
/// the loader's own native code's (a build script's Command on Android, where std forks instead
/// of posix_spawn; a provided crate starting a process). A process-wide
/// pthread_atfork did, and deadlocked: a domain loader holds its compile job while it waits for
/// its build-script threads, and a script thread's fork waited for that job (Pixel WM: every
/// app not yet running hung at 'compiling: build scripts' on a cold cache).
#[cfg(unix)]
pub(super) extern "C" fn relax_fork() -> i32 {
    // An exec child has no compiler workers to pause; with no program handlers it forks directly.
    // Its child is an exec child too and never enters the compiler.
    if crate::forkexec::exec_child() && !crate::domain_res::atfork_may_have_handlers() {
        return os::thread::fork();
    }
    let handlers = crate::domain_res::atfork_prepare();
    fork_prepare();
    let pid = os::thread::fork();
    let err = os::proc::last_error();
    if pid == 0 {
        fork_child();
        crate::domain_res::atfork_child(&handlers);
    } else {
        fork_parent();
        crate::domain_res::atfork_parent(&handlers);
        crate::domain_res::note_child(pid);
    }
    os::proc::set_last_error(err);
    pid
}

#[cfg(unix)]
pub(crate) fn fork_prepare() {
    pause_compile_jobs("fork", false);
    owner::fork_prepare();
    // (every code writer paused: the child's copy of the W^X code views is consistent)
    #[cfg(any(target_os = "linux", target_os = "android"))]
    os::mem::fork_prepare();
    fork_locks::prepare();
    crate::harness::reach::fork_prepare();
}

#[cfg(unix)]
pub(crate) fn fork_parent() {
    crate::harness::reach::fork_release();
    crate::vfs::fork_parent();
    fork_locks::release();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    os::mem::fork_parent();
    owner::fork_parent();
    resume_compile_jobs(false);
}

#[cfg(unix)]
pub(crate) fn fork_child() {
    relax_session::sync::fork_child();
    crate::zone_alloc::close_for_fork_child();
    crate::harness::reach::fork_release();
    crate::vfs::fork_child();
    fork_locks::release();
    crate::domain_res::fork_child();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    os::mem::fork_child();
    owner::fork_child();
    PIPELINE.store(false, Ordering::SeqCst);
    SPEC_STOP.store(true, Ordering::SeqCst);
    // no lock in the child (another thread may have held it at the fork, for good): nothing
    // takes from the queue in this child: the other pool threads did not survive the fork
    unsafe {
        if !cur_unit().is_null() {
            for f in (&mut *cur_unit()).fns.iter_mut() {
                f.set_inflight(false, Ordering::Release);
            }
        }
    }
    // the child has no workers: nothing waits at the job gate, no job is running elsewhere, and
    // nothing is queued for them
    queue::fork_child();
    TIER_STOP.store(true, Ordering::SeqCst);
    BG_ACTIVE.store(JOB_DEPTH.with(|d| (d.get() > 0) as u32), Ordering::SeqCst);
    BG_DRAINED.store(false, Ordering::SeqCst);
    BG_PAUSE.store(false, Ordering::SeqCst);
    BG_PAUSER.store(0, Ordering::SeqCst);
    end_pause_turn();
}

/// Most functions a bounded `__relax_precompile` builds (a pre_exec closure reaching a large
/// library stops there; the rest compiles in the parent on first use, and a forked child that
/// reaches it ends with its name: forkexec.rs).
pub(super) const FORK_PRECOMPILE_MAX: usize = 4096;

/// `__relax_precompile(roots, len, exhaustive)`: builds the functions at the `len` addresses at
/// `roots` (each one's code, thunk or lazy stub) and every function their code calls or takes the
/// address of, transitively. Returns how many were built. Relax std's fork_exec asks before its
/// fork, bounded by FORK_PRECOMPILE_MAX (a forked child runs only code built before the fork:
/// forkexec.rs), and its builds stay on the calling thread: no worker may start or wake there.
/// The test harness asks with `exhaustive` for the whole graph of its selected tests before any
/// of them starts (`precompile_all`).
/// # Safety
/// `roots` points to `len` addresses that stay alive for the call.
pub(crate) unsafe extern "C" fn relax_precompile(roots: *const usize, len: usize, exhaustive: bool) -> u64 {
    let at = roots as usize;
    crate::jit::host_boundary("relax_precompile", move || {
        let _keep = os::proc::KeepLastError::new();
        let up = cur_unit();
        if up.is_null() || at == 0 || len == 0 {
            return 0;
        }
        #[cfg(unix)]
        if crate::forkexec::exec_child() {
            return 0;
        }
        ensure_altstack();
        let addrs = unsafe { std::slice::from_raw_parts(at as *const usize, len) };
        let roots: Vec<u32> = owner::publish(|| unsafe {
            let u = &*up;
            addrs
                .iter()
                .filter_map(|&a| {
                    let a = a as u64;
                    u.find_fn(a).or_else(|| (0..2).find_map(|k| u.slots.find(k, a).map(|x| x.0))).filter(|&id| (id as usize) < u.fns.len())
                })
                .collect()
        });
        if exhaustive { unsafe { precompile_all(up, &roots) } } else { precompile_from(&roots, false) }
    })
}

/// Everything slots `roots` of `up` reach, built before it runs on the compiler's workers: at O3
/// where the unit has an O3 backend, else as lazy calls build it. With one worker and no O3, and on
/// the owner (which the workers need), one by one on the calling thread. Returns how many were
/// built or linked from the cache; 0: all had code. A body whose build panics stays lazy, so only
/// its callers fail.
///
/// # Safety
/// `up` is a live unit, or null.
pub(crate) unsafe fn precompile_all(up: *mut Unit, roots: &[u32]) -> u64 {
    if up.is_null() {
        return 0;
    }
    let (o3, workers) = if owner::is_owner() { (false, 1) } else {
        owner::publish(|| {
            let u = &*up;
            (u.tier1.is_some(), u.session.runtime.parse_jobs.min(makepad_cpu_budget::cores() as usize).max(1))
        })
    };
    let (built, failed) = if o3 {
        // (the reports of a walk that fails still say what it built)
        let built = AtomicU64::new(0);
        let failed = precompile_o3_parallel(up, roots, workers, &|| false, &|p| {
            built.fetch_max(p.compiled_o3 + p.compiled_fallback + p.linked_from_cache, Ordering::Relaxed);
        }).err();
        (built.into_inner(), failed)
    } else if workers > 1 {
        let (fresh, linked, failed) = precompile_parallel_from(up, roots, workers, false, &|_, _| {});
        ((fresh + linked) as u64, failed)
    } else {
        return precompile_in(up, roots, true);
    };
    match failed {
        // The O3 walk ends at the first body whose build panics: the others still get their code.
        Some(why) if !crate::preempt::is_stopped() => {
            eprintln!("relax: {why}; building the rest one by one");
            built + precompile_in(up, roots, true)
        }
        // (or the program is ending: nothing more is built)
        _ => built,
    }
}

/// `relax_precompile` from the slots `roots`: up to FORK_PRECOMPILE_MAX functions, or with
/// `exhaustive` all they reach. Each round follows code references and the function pointers
/// in referenced data and static initializers in one owner request. Its uncompiled frontier
/// builds on the calling thread, then the next round reads what those builds reference.
pub(crate) fn precompile_from(roots: &[u32], exhaustive: bool) -> u64 {
    unsafe { precompile_in(cur_unit(), roots, exhaustive) }
}

/// `precompile_from` in unit `up`. With `exhaustive` a body whose build panics stays lazy (its call
/// reports the failure: rt_compile_in) and the walk goes on.
unsafe fn precompile_in(up: *mut Unit, roots: &[u32], exhaustive: bool) -> u64 {
    if up.is_null() {
        return 0;
    }
    let mut walk = ReachWalk::new(roots, exhaustive);
    let mut built = 0u64;
    loop {
        // SAFETY: the caller's unit is live for this walk.
        let (frontier, _) = unsafe { walk.round(up, ReachEdges::Lowered) };
        if frontier.is_empty() {
            break;
        }
        for &id in &frontier {
            if !exhaustive {
                unsafe { compile_slot(up, id) };
                built += 1;
                continue;
            }
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { compile_slot(up, id) })) {
                Ok(_) => built += 1,
                // the request this runs in is made again as a whole
                Err(p) if owner::is_owner() && crate::preempt::is_cancelled(&*p) => std::panic::resume_unwind(p),
                // the program is ending: nothing more is built
                Err(_) if crate::preempt::is_stopped() => return built,
                Err(p) => eprintln!("relax: {}; left to its first call", precompile_error("precompile", id, &*p)),
            }
        }
        walk.revisit(frontier);
    }
    built
}

/// What `precompile_o3_from` did with the slots its roots reach.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrecompileO3Report {
    /// Slots the walk reached (each once).
    pub visited: u64,
    /// Reached with code already installed, including an exemplar shared by shape.
    pub already_compiled: u64,
    /// Linked from the disk cache: no front end, no code generation.
    pub linked_from_cache: u64,
    /// Built by the O3 backend first (and recorded in the disk cache).
    pub compiled_o3: u64,
    /// Slots excluded from O3 or whose build was refused, compiled as a lazy call would.
    pub compiled_fallback: u64,
}

/// Live progress snapshot delivered by [`precompile_o3_parallel`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrecompileO3Progress {
    pub done: u64,
    pub total: u64,
    pub already_compiled: u64,
    pub linked_from_cache: u64,
    pub compiled_o3: u64,
    pub compiled_fallback: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CacheTry {
    AlreadyCompiled,
    LinkedFromCache,
    Miss,
}

/// Try installed and cached code before a fresh build. An O3 first build bypasses
/// compile_slot_locked, so give it the same opportunity to reuse an exemplar.
unsafe fn try_link_cached_slot(up: *mut Unit, id: u32, o3: bool, class: owner::Class) -> CacheTry {
    let _z = crate::zone_alloc::compiler();
    let _job = compile_job();
    let _signals = compiling(id);
    let _innermost = CompileInnermost::set(true);
    ensure_sufficient_stack(|| {
        owner::call(class, || {
            let _edits = crate::cache::LinkEditGuard::enter();
            // Singleton frontiers participate in the same walk as the batches.
            let mut turn = (o3 && (*up).defer_link_edges).then(|| LinkTurn::new(up));
            link_on_owner(up, id, o3, None, turn.as_mut())
        })
    })
}

unsafe fn link_on_owner(up: *mut Unit, id: u32, o3: bool, checked: Option<crate::cache::CheckedLink<'_, '_>>, turn: Option<&mut LinkTurn>) -> CacheTry {
    let u = &*up;
    if (id as usize) < u.fns.len() && u.fns[id as usize].is_compiled() {
        return CacheTry::AlreadyCompiled;
    }
    if u.cache.is_some() && ready_code_checked(up, id, checked, turn).is_some() && (&*up).fns[id as usize].is_compiled() {
        return CacheTry::LinkedFromCache;
    }
    flush_link_code();
    let u = &*up;
    if o3 && u.tier1.is_some() && slot_o3_eligible(u, id) && spcs_alias(up, id).is_some() {
        return CacheTry::AlreadyCompiled;
    }
    // Settle on the miss, before the worker starts its build. The walk
    // counters only advance after publication and can lag another turn.
    if o3 { (&mut *up).finish_link_walk(); }
    CacheTry::Miss
}

/// One worker's part of a warm frontier. Reuse decode tables and buffers
/// while the owner's immutable mapping and definition pins remain current.
#[derive(Default)]
struct LinkBatch {
    worker: crate::cache::LinkWorker,
    scratch: Vec<Vec<u8>>,
    inputs: Vec<Option<crate::cache::LinkRead>>,
    results: Vec<BatchHit>,
}

#[derive(Clone, Copy)]
struct BatchHit {
    result: CacheTry,
    needs_build: bool,
}

fn prewarm_yield(start: u64) -> bool {
    owner::main_waiting() || owner::program_waiting() || wall_ns().saturating_sub(start) >= SEED_BATCH_NS
}

impl LinkBatch {
    unsafe fn link(&mut self, up: *mut Unit, ids: &[u32], upgrades: Option<O3Work>, can_run: &dyn Fn() -> bool) -> usize {
        let _z = crate::zone_alloc::compiler();
        let _job = compile_job();
        let _signals = compiling(ids[0]);
        let _innermost = CompileInnermost::set(true);
        self.results.clear();
        ensure_sufficient_stack(|| {
            loop {
                let _ = owner::call_within(owner::Class::Background, 10, || {
                    let _edits = crate::cache::LinkEditGuard::enter();
                    let start = wall_ns();
                    for &id in ids {
                        if prewarm_yield(start) { break; }
                        self.inputs.push(crate::cache::LinkRead::prepare(&mut *up, id));
                    }
                });
                if !self.inputs.is_empty() { break; }
                if !can_run() { return; }
            }
            let n = self.inputs.len();
            if self.scratch.len() < n { self.scratch.resize_with(n, Vec::new); }
            let mut rows: Vec<_> = {
                // A settle rebuild can replace the program and interner. Release
                // the front before any owner call, including a paused batch.
                let _front = front_read("link batch");
                self.inputs.iter().zip(&mut self.scratch)
                    .map(|(input, buf)| input.as_ref()?.check(&*up, &mut self.worker, buf)).collect()
            };
            // Reuse the checked suffix across short owner turns. Return the
            // pins and job guard before waiting out a pause.
            while self.results.len() < n && can_run() {
                let i = self.results.len();
                let _ = owner::call_within(owner::Class::Background, 10, || {
                    let _edits = crate::cache::LinkEditGuard::enter();
                    let start = wall_ns();
                    let mut turn = LinkTurn::new(up);
                    for (&id, checked) in ids[i..].iter().zip(&mut rows[i..]) {
                        if prewarm_yield(start) { break; }
                        let result = link_on_owner(up, id, true, checked.take(), Some(&mut turn));
                        // Check while we still own the slot. A complete O3 hit
                        // needs no second owner request to reject a tier-up.
                        let needs_build = result == CacheTry::Miss
                            || upgrades.is_some_and(|work| aot_opt::candidate(&*up, id, work) != Some(false));
                        self.results.push(BatchHit { result, needs_build });
                    }
                });
            }
        });
        self.inputs.clear();
        self.results.len()
    }
}

pub(crate) fn slot_o3_eligible(u: &Unit, id: u32) -> bool {
    if (id as usize) >= u.fns.len() {
        return false;
    }
    let key = u.fns[id as usize].key();
    match *key {
        FnKey::Inst(d, _) => !matches!(u.prog.def(d).kind, crate::program::DefKind::ForeignFn),
        FnKey::Closure(..) => true,
        // The same generated bodies O3 can inline are valid roots. An unnamed
        // image slot, unlike a constructor or drop plan, has no body to lower.
        FnKey::Shim(_) | FnKey::Glue(..) => is_synthetic_inline_key(key),
        FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => false,
    }
}

// An unverified-mode twin must keep its own lowering, key and calls to
// other twins. Only native tier-up knows how to track those dependencies.
// Never offer this path to the portable cache producer or alias selection.
fn native_first_o3(u: &mut Unit, id: u32, work: O3Work) -> bool {
    if slot_o3_eligible(u, id) { return work.wants(u, id); }
    if id as usize >= u.fns.len() { return false; }
    let FnKey::Plain(base) = *u.fns[id as usize].key() else { return false };
    if !slot_o3_eligible(u, base) || !matches!(*u.fns[base as usize].key(), FnKey::Inst(..) | FnKey::Closure(..))
        || u.fns[id as usize].is_compiled() || u.fns[base as usize].meta().build_err.is_some()
        || u.fns[base as usize].patch_gen() != 0 || u.fns[id as usize].patch_gen() != 0
        || u.forward_of(base).is_some() || u.superseded(base)
        || PATCH_OPEN.load(Ordering::SeqCst) || RELOADING.load(Ordering::Acquire) != 0
        || !crate::reload::observations_verified() { return false; }
    if CHECK_FIRST.load(Ordering::Relaxed) {
        let Some(owner) = u.borrowck_owner_slot(base) else { return false };
        if !u.check_first_events(owner).is_empty() { return false; }
    }
    matches!(u.verdict_state(base), Verdict::Clean | Verdict::Unverifiable(_))
        && matches!(u.verdict_state(id), Verdict::Unverifiable(_)) && u.o3_allowed(id)
}

/// A root may require CTFE or another operation that cannot run in a
/// publish. Only preparation and the snapshot need an unrestricted owner
/// call. The worker keeps the job pin and builds the code.
unsafe fn compile_prepared_o3(up: *mut Unit, id: u32, class: owner::Class, work: O3Work) -> Option<u64> {
    let ready = owner::call(class, || {
        let _inputs = O3Inputs::enter(1);
        native_first_o3(&mut *up, id, work) && build_rir_mode(up, id, RirMode::Normal).is_ok()
    });
    if !ready { return None; }
    let _inputs = O3Inputs::owner_take(class);
    compile_first_o3(up, id)
}

unsafe fn compile_o3_ahead(up: *mut Unit, id: u32) -> Option<u64> {
    if (&*up).tier1.is_none() { return None; }
    let _z = crate::zone_alloc::compiler();
    let _job = compile_job();
    let _signals = compiling(id);
    let _innermost = CompileInnermost::set(true);
    let built = ensure_sufficient_stack(|| compile_prepared_o3(up, id, owner::Class::Program, O3Work::Walk));
    crate::zone_alloc::compiler_hand_back_idle();
    built
}

/// What the JIT is at now, for a log of work that takes long: the request the owner serves and
/// those that wait for it, the compile jobs running and the reads of the front.
pub fn describe_work() -> String {
    let now = wall_ns();
    let reads: Vec<_> = super::front_holders::snapshot().into_iter()
        .map(|(thread, at, since)| format!("{} at {at} for {} ms", crate::os::thread::name(thread), now.saturating_sub(since) / 1_000_000)).collect();
    format!("the owner serves {} for {} ms; waiting [{}]; jobs: {}; front reads [{}]", owner::serving_detail(), owner::serving_ns() / 1_000_000,
        owner::queued_detail(), super::job_rows::describe(), reads.join(", "))
}

/// A prewarm worker has its share of the available snapshot workers.
pub(super) unsafe fn compile_first_o3_worker(up: *mut Unit, id: u32, width: usize) -> Option<u64> {
    let _inputs = O3Inputs::enter(width);
    compile_first_o3(up, id)
}

/// Off-owner parallel O3 build of slot `id` as its first code (`O3_FIRST`): prefronting, O3
/// optimization, inlining, register allocation, and machine code generation run on the calling
/// worker thread in parallel with other workers, taking the owner only for brief snapshot and
/// install publishes. An initializer can require a second, unrestricted take.
unsafe fn compile_o3_ahead_off_owner(up: *mut Unit, id: u32, width: usize, class: owner::Class, work: O3Work) -> Option<u64> {
    if (&*up).tier1.is_none() {
        return None;
    }
    let eligible = owner::publish(|| {
        let u = &*up;
        if (id as usize) < u.fns.len() && matches!(*u.fns[id as usize].key(), FnKey::Plain(_)) { return None; }
        if slot_o3_eligible(u, id) { work.try_wants(u, id) } else { Some(false) }
    }).unwrap_or_else(|| owner::call(class, || native_first_o3(&mut *up, id, work)));
    if !eligible {
        return None;
    }
    let _z = crate::zone_alloc::compiler();
    let _job = compile_job();
    let _signals = compiling(id);
    let _innermost = CompileInnermost::set(true);
    let off_owner = ensure_sufficient_stack(|| compile_first_o3_worker(up, id, width));
    if off_owner.is_some() {
        crate::zone_alloc::compiler_hand_back_idle();
        return off_owner;
    }
    // A worker or lazy caller may have installed the slot in the meantime.
    let already = owner::publish(|| (id as usize) < (&*up).fns.len() && (&*up).fns[id as usize].is_compiled());
    if already {
        crate::zone_alloc::compiler_hand_back_idle();
        return None;
    }
    let built = ensure_sufficient_stack(|| compile_prepared_o3(up, id, class, work));
    crate::zone_alloc::compiler_hand_back_idle();
    built
}

/// Compiles everything slots `roots` of unit `up` reach, ahead of any call, at O3: the walk of
/// `precompile_from` (calls, fn-address and code references, the function pointers in reached
/// data and static initializers), with `exhaustive` all of it, else up to FORK_PRECOMPILE_MAX
/// slots. Each slot without code is, in this order: linked from the disk cache (its code an
/// earlier run built, O3 included: nothing is built); else built by the O3 backend
/// (recorded in the cache, so the next run links it); else, when O3 does not
/// build it, compiled as a lazy call would (compile_slot). No lazy stub remains on what the
/// roots reach.
///
/// # Safety
/// `up` is a live unit; called off the owner thread (each step is an owner request).
pub unsafe fn precompile_o3_from(up: *mut Unit, roots: &[u32], exhaustive: bool) -> PrecompileO3Report {
    let mut report = PrecompileO3Report::default();
    if up.is_null() {
        return report;
    }
    let mut walk = ReachWalk::new(roots, exhaustive);
    loop {
        let (frontier, already) = walk.round(up, ReachEdges::InstalledO3);
        report.already_compiled += already;
        if frontier.is_empty() {
            break;
        }
        for &id in &frontier {
            match try_link_cached_slot(up, id, true, owner::Class::Program) {
                CacheTry::AlreadyCompiled => report.already_compiled += 1,
                CacheTry::LinkedFromCache => report.linked_from_cache += 1,
                CacheTry::Miss if compile_o3_ahead(up, id).is_some() => report.compiled_o3 += 1,
                CacheTry::Miss => {
                    compile_slot(up, id);
                    report.compiled_fallback += 1;
                }
            }
        }
        walk.revisit(frontier);
    }
    report.visited = walk.visited as u64;
    report
}

/// A walk sees every installed version of a slot, including older bodies still
/// reachable through data. Link their index entries in address order so an
/// append needs only the new rows, even if a walk gives the owner back often.
#[derive(Default)]
struct BodyStarts {
    offsets: Vec<(usize, usize)>,
    next: Vec<usize>,
    last_install: u32,
    skipped: Option<u32>,
}

impl BodyStarts {
    fn extend(&mut self, slots: usize, code: &CodeTables, background: bool) -> bool {
        if self.offsets.len() == slots && self.next.len() == code.index.len() { return true; }
        // Installs only insert. A new code window below the prefix shifts
        // its last installation, even when two bodies have equal starts.
        if !self.next.is_empty() && code.installs.get(self.next.len() - 1).map(|p| p.0) != Some(self.last_install)
            || self.skipped.is_some_and(|id| (id as usize) < slots) || self.offsets.len() > slots
        {
            self.offsets.clear();
            self.next.clear();
            self.skipped = None;
        }
        // Bound even the first read in a resident unit with many apps.
        let batch = if background { 1024 } else { usize::MAX };
        let count = self.offsets.len().saturating_add(batch).min(slots);
        self.offsets.resize(count, (usize::MAX, usize::MAX));
        if count < slots { return false; }
        let end = self.next.len().saturating_add(batch).min(code.index.len());
        for i in self.next.len()..end {
            if background && (owner::main_waiting() || owner::program_waiting()) { break; }
            self.next.push(usize::MAX);
            let id = code.index[i].2;
            if let Some((head, tail)) = self.offsets.get_mut(id as usize) {
                if *tail == usize::MAX { *head = i; } else { self.next[*tail] = i; }
                *tail = i;
            } else {
                self.skipped = Some(self.skipped.unwrap_or(id).min(id));
            }
        }
        if !self.next.is_empty() { self.last_install = code.installs[self.next.len() - 1].0; }
        self.next.len() == code.index.len()
    }

    fn get<'a>(&'a self, code: &'a CodeTables, id: u32) -> impl Iterator<Item = u64> + 'a {
        let mut i = self.offsets[id as usize].0;
        std::iter::from_fn(move || {
            if i == usize::MAX { return None; }
            let at = code.index[i].0;
            i = self.next[i];
            Some(at)
        })
    }
}

/// The walk of `precompile_o3_from` and `precompile_parallel_from`, a round at a time: each
/// round reads what the slots reached so far reference (calls,
/// fn-address and code references, the function pointers in reached data and static
/// initializers) and gives back the reached slots without code (the frontier); the caller
/// builds them, then hands them back (`revisit`) so the next round reads what their builds
/// reference.
struct ReachWalk {
    bodies: BodyStarts,
    limit: usize,
    todo: Vec<(u32, bool)>,
    frontier: Vec<u32>,
    seen: Vec<bool>,
    visited: usize,
    seen_data: crate::fxhash::HashSet<u32>,
    seen_statics: crate::fxhash::HashSet<u32>,
    seen_static_syms: crate::fxhash::HashSet<u32>,
}

#[derive(Clone, Copy)]
enum ReachEdges {
    Lowered,
    InstalledO3,
    Prewarm,
}

impl ReachWalk {
    fn new(roots: &[u32], exhaustive: bool) -> Self {
        ReachWalk {
            bodies: BodyStarts::default(),
            limit: if exhaustive { usize::MAX } else { FORK_PRECOMPILE_MAX },
            todo: roots.iter().map(|&id| (id, false)).collect(),
            frontier: Vec::new(),
            seen: Vec::new(),
            visited: 0,
            seen_data: Default::default(),
            seen_statics: Default::default(),
            seen_static_syms: Default::default(),
        }
    }

    /// One owner request returns the slots needing work and the count already covered.
    /// An empty frontier ends the walk.
    unsafe fn round(&mut self, up: *mut Unit, edges: ReachEdges) -> (Vec<u32>, u64) {
        self.round_with(up, edges, None).unwrap()
    }

    /// Prewarm gives the owner back within a round. Keep both sets of child
    /// edges across turns until the last initializer of their parent is read.
    unsafe fn round_with(&mut self, up: *mut Unit, edges: ReachEdges, ready: Option<&dyn Fn() -> Result<(), String>>)
        -> Result<(Vec<u32>, u64), String> {
        if self.todo.is_empty() || self.visited >= self.limit {
            if let Some(ready) = ready { ready()?; }
            return Ok((Vec::new(), 0));
        }
        let mut already = 0u64;
        let ReachWalk { bodies, limit, todo, frontier, seen, visited, seen_data, seen_statics, seen_static_syms } = self;
        let limit = *limit;
        let background = ready.is_some();
        let mut unbound = Vec::new();
        enum Advance { Yield, Statics, Unread(u32), Done }
        let mut next = Vec::new();
        let mut data = Vec::new();
        let mut advance = |statics: &mut Vec<u32>, through_data: &mut Vec<u32>, take: &mut dyn FnMut() -> bool, known: Option<(u32, bool)>| {
            let u = &*up;
            let slots = u.fns.len();
            loop {
                // Drain data before statics, preserving discovery order even
                // when one body names a graph spanning several owner turns.
                if !crate::syms::visit_objects(u, &mut data, through_data, true, seen_data, take) { return Advance::Yield; }
                if !statics.is_empty() { return Advance::Statics; }
                if !take() { return Advance::Yield; }
                if seen.len() != slots { seen.resize(slots, false); }
                // Keep direct callees on top of a bounded fork's stack, including
                // when we resume with the previous body's initializer thunks.
                todo.extend(through_data.drain(..).chain(next.drain(..))
                    .filter(|&c| seen.get(c as usize) == Some(&false)).map(|c| (c, false)));
                let Some((id, revisit)) = todo.pop() else { break };
                if *visited >= limit {
                    break;
                }
                let Some(mark) = seen.get_mut(id as usize) else { continue };
                if !revisit && *mark { continue; }
                let f = &u.fns[id as usize];
                let o3 = f.is_o3(Ordering::Relaxed) || f.is_o3_baseline(Ordering::Acquire);
                // Code below O3 may be that for good. A signature nobody read yet takes the walk
                // out of this publish, before the slot counts as visited.
                let cold = if o3 || matches!(edges, ReachEdges::Lowered) || !revisit && !f.is_compiled() { Some(false) }
                    else { try_skip_cold_o3(u, id).or(known.filter(|k| k.0 == id).map(|k| k.1)) };
                let Some(cold) = cold else {
                    todo.push((id, revisit));
                    return Advance::Unread(id);
                };
                if !revisit {
                    *mark = true;
                    *visited += 1;
                }
                if matches!(*f.key(), FnKey::Ctfe(_)) {
                    continue;
                }
                if !revisit && (!f.is_compiled()
                    || matches!(edges, ReachEdges::Prewarm) && aot_opt::candidate(u, id, O3Work::Walk).unwrap_or(!cold))
                {
                    if background && u.needs_pool_binding(id) { unbound.push(id); }
                    frontier.push(id);
                    continue;
                }
                if !revisit {
                    already += 1;
                }
                // O3 and its cold O1 fallbacks still have pre-inline call lists.
                // Follow the installed code just as we do when relinking it.
                // Keep all versions, and fall back if any lacks references.
                let installed = !matches!(edges, ReachEdges::Lowered) && (o3 || cold);
                let mut missing = false;
                {
                    let code = u.code.read().unwrap_or_else(|e| e.into_inner());
                    // A new app in a resident unit can have only uncompiled
                    // roots. Skip indexing every other app until the first read.
                    if !bodies.extend(slots, &code, background) {
                        todo.push((id, true)); // already counted, no edges read
                        return Advance::Yield;
                    }
                    if !installed {
                        next.extend(f.meta().calls.iter().chain(f.meta().rir_refs.iter()).copied());
                    }
                    let use_slots = next.is_empty();
                    let mut collect = |at| {
                        // Prewarm must also ship the standalone body of each
                        // copied callee, even if its call disappeared entirely.
                        if matches!(edges, ReachEdges::Prewarm) {
                            next.extend(code.inlined_at(at).unwrap_or_default().iter().filter_map(|c| c.as_slot()));
                        }
                        if let Some(refs) = code.refs_at(at) {
                            if use_slots {
                                next.extend_from_slice(refs.slots());
                            }
                            data.extend_from_slice(refs.data());
                            statics.extend_from_slice(refs.statics());
                        } else {
                            missing = true;
                        }
                    };
                    // Redirects can have references at the entry without an indexed body.
                    collect(f.code);
                    for at in bodies.get(&code, id) {
                        if at != f.code {
                            collect(at);
                        }
                    }
                }
                if installed && missing {
                    next.extend(f.meta().calls.iter().chain(f.meta().rir_refs.iter()).copied());
                }
                // An alias keeps its own lazy stub in f.code. Its callable
                // target and that target's references live on the physical slot.
                if let Some(phys) = f.alias_of() { next.push(phys); }
                statics.retain(|d| seen_statics.insert(*d));
            }
            Advance::Done
        };
        // A preplaced static or a child in its captured image can still need
        // a type or layout query. Leave the publish for that walk.
        let mut statics = Vec::new();
        let mut at = 0;
        let mut pending = Vec::new();
        let mut through_data = Vec::new();
        let mut known: Option<(u32, bool)> = None;
        let mut turn = || {
            let start = if background { wall_ns() } else { 0 };
            let mut left = PRECOMPILE_PARALLEL_BATCH;
            let mut take = || {
                if !background { return true; }
                if left == 0 || prewarm_yield(start) { return false; }
                left -= 1;
                true
            };
            loop {
                match owner::publish(|| advance(&mut statics, &mut through_data, &mut take, known)) {
                    Advance::Done => return true,
                    Advance::Yield => return false,
                    // (kept: a signature CodeDB does not have stays unread)
                    Advance::Unread(id) => { known = Some((id, skip_cold_o3(&*up, id))); continue; }
                    Advance::Statics => {}
                }
                while let Some(&d) = statics.get(at) {
                    if pending.is_empty() {
                        if !take() { return false; }
                        pending.extend(crate::syms::initializer_root(&*up, DefId(d), None));
                    }
                    if !crate::syms::visit_initializer(&*up, &mut pending, true, &mut through_data, seen_static_syms, None, &mut take) {
                        return false;
                    }
                    at += 1;
                }
                statics.clear();
                at = 0;
            }
        };
        if let Some(ready) = ready {
            loop {
                ready()?;
                if owner::call_within(owner::Class::Background, 10, &mut turn) == Some(true) { break; }
            }
            // Descendants can be unnamed even when the roots came from
            // prewarm_slots. Select their source on this worker before builds.
            for ids in unbound.chunks(Unit::POOL_BIND_BATCH) {
                Unit::materialize_pool_slots(up, owner::Class::Background, ids, ready)?;
            }
        } else {
            owner::call(owner::Class::Program, turn);
        }
        Ok((std::mem::take(frontier), already))
    }

    /// The built frontier back on the walk: the next round reads what its builds reference.
    fn revisit(&mut self, mut frontier: Vec<u32>) {
        self.todo.extend(frontier.drain(..).map(|id| (id, true)));
        self.frontier = frontier;
    }
}

/// Progress reports of `precompile_parallel_from`: one per this many finished slots (and one at
/// the end of each round).
pub(super) const PRECOMPILE_PARALLEL_BATCH: u32 = 16;
/// The bodies a desktop worker builds before it hands its scratch and its arena chunks back.
const RECLAIM_BODIES: usize = if cfg!(feature = "makepados") { 256 } else { 2048 };

/// The bodies a desktop wave takes with `headroom` bytes to spare.
fn wave_bodies(headroom: u64, workers: usize) -> usize {
    // With room for a full journal batch, avoid draining half a
    // checkpoint's worth of work and restarting the entire team.
    // Each wave ends in a barrier, so a machine that can hold them takes few.
    match headroom >> 30 {
        16.. => 262_144,
        8.. => workers.saturating_mul(4096).min(65_536),
        _ => workers.saturating_mul(2048).min(65_536),
    }
}

fn precompile_error(pass: &str, id: impl Into<Option<u32>>, payload: &(dyn std::any::Any + Send)) -> String {
    let (reason, bail) = panic_payload(payload);
    let status = if bail { "interrupted" } else { "panicked" };
    let of = id.into().map_or(String::new(), |id| format!(" of slot {id}"));
    format!("{pass}{of} {status}: {reason}")
}

/// Builds everything slots `roots` of unit `up` reach, ahead of any call, on `workers` threads,
/// the calling one among them (so a round ends also when no other starts):
/// the walk of `precompile_o3_from` (exhaustive), a round at a time, each round's frontier split
/// over the workers. A slot without code is linked from the attached disk cache when it has it
/// (nothing is built); else, with `o3`, built by the O3 backend first; else compiled as a lazy
/// call compiles it (`compile_slot`: the front on the owner, the optimiser and code generation
/// on the worker's own thread, the install a short publish on the owner). So the workers' back
/// ends run in parallel while fronts and installs keep the one owner order every lazy call
/// already uses: no new lock order. With `o3` each O3 build runs whole on the owner, so it only
/// overlaps with the other workers' back ends. With `workers <= 1` everything runs on the
/// calling thread, in the order `precompile_o3_from` takes.
///
/// `on_batch(done, total)` runs on the calling thread only, every PRECOMPILE_PARALLEL_BATCH
/// finished slots and at the end of each round: `done` never decreases and never passes
/// `total`, the slots without code found so far (it grows as rounds find more); the last call
/// has `done == total`. Every install counts in `boot_stats` as any install does.
///
/// Returns the slots built this run, the slots linked from the disk cache, and the first build
/// that panicked (its slot stays lazy; the others are built). Once the process is ending no
/// further slot is taken: the rest stay lazy, and the last report has `done < total`.
///
/// # Safety
/// `up` is a live unit; called off the owner thread (each step is an owner request).
pub unsafe fn precompile_parallel_from(
    up: *mut Unit,
    roots: &[u32],
    workers: usize,
    o3: bool,
    on_batch: &dyn Fn(u32, u32),
) -> (usize, usize, Option<String>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Built {
        Already,
        Linked,
        Fresh,
    }
    /// One frontier slot, on whichever thread takes it.
    unsafe fn build_one(up: *mut Unit, id: u32, o3: bool, parallel_o3: bool) -> Built {
        match try_link_cached_slot(up, id, o3, owner::Class::Program) {
            CacheTry::AlreadyCompiled => Built::Already,
            CacheTry::LinkedFromCache => Built::Linked,
            CacheTry::Miss => {
                if o3 {
                    let built = if parallel_o3 {
                        compile_o3_ahead_off_owner(up, id, 1, owner::Class::Program, O3Work::Walk)
                    } else {
                        compile_o3_ahead(up, id)
                    };
                    if built.is_some() {
                        return Built::Fresh;
                    }
                    if owner::publish(|| (id as usize) < (&*up).fns.len() && (&*up).fns[id as usize].is_compiled()) {
                        return Built::Already;
                    }
                }
                compile_slot(up, id);
                Built::Fresh
            }
        }
    }
    struct SharedUnit(*mut Unit);
    // The workers only make owner requests and the lazy-compile calls every program thread
    // makes on the unit; the calling thread waits for them before it returns.
    unsafe impl Sync for SharedUnit {}
    unsafe impl Send for SharedUnit {}

    if up.is_null() {
        return (0, 0, None);
    }
    let workers = workers.max(1);
    let (mut fresh, mut linked) = (0usize, 0usize);
    let (mut done, mut total) = (0u32, 0u32);
    let mut first_err: Option<String> = None;
    let mut walk = ReachWalk::new(roots, true);
    while !crate::preempt::is_stopped() {
        let edges = if o3 { ReachEdges::InstalledO3 } else { ReachEdges::Lowered };
        let (frontier, _already) = walk.round(up, edges);
        if frontier.is_empty() {
            break;
        }
        total += frontier.len() as u32;
        let mut tally = |built: Result<Built, String>| {
            match built {
                Ok(Built::Fresh) => fresh += 1,
                Ok(Built::Linked) => linked += 1,
                Ok(Built::Already) => {}
                Err(why) => { first_err.get_or_insert(why); }
            }
            done += 1;
            if done % PRECOMPILE_PARALLEL_BATCH == 0 {
                on_batch(done, total);
            }
        };
        let threads = workers.min(frontier.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let shared = SharedUnit(up);
        // builds the next slot of the round; None: all are taken, or the process is ending
        let build_next = || {
            if crate::preempt::is_stopped() {
                return None;
            }
            let &id = frontier.get(next.fetch_add(1, Ordering::Relaxed))?;
            let shared = &shared;
            Some(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { build_one(shared.0, id, o3, threads > 1) }))
                .map_err(|p| precompile_error("precompile", id, &*p)))
        };
        let (tx, rx) = std::sync::mpsc::channel();
        crate::pool::scope(|scope| {
            for _ in 1..threads {
                let (build_next, tx) = (&build_next, tx.clone());
                scope.spawn(move || {
                    while let Some(built) = build_next() {
                        let _ = tx.send(built);
                    }
                });
            }
            // Never waits for a result: a worker the OS refused runs only as the scope ends.
            while let Some(built) = build_next() {
                tally(built);
                rx.try_iter().for_each(&mut tally);
            }
        });
        rx.try_iter().for_each(&mut tally);
        if done % PRECOMPILE_PARALLEL_BATCH != 0 {
            on_batch(done, total);
        }
        walk.revisit(frontier);
    }
    (fresh, linked, first_err)
}

/// Multi-core full-O3 cache pre-warming from `roots` across Relax's persistent compiler pool.
///
/// Exhaustively walks everything reachable from `roots` round by round. Each uncompiled slot is:
/// 1. linked from the attached disk cache (no compilation), else
/// 2. compiled at O3 off the owner thread in parallel across up to `workers` pool workers (recording
///    its O3 entry into the disk cache), else
/// 3. compiled via `compile_slot` if O3 is unavailable or refuses the body.
///
/// With resident baseline O3 enabled, the walk also attempts to upgrade lower-tier
/// bodies already running or just linked from the cache. Guarded slots stay on their
/// current code.
///
/// Workers cooperatively pause between slots whenever `should_pause()` returns `true` (for example,
/// while UI frames or foreground demand compiles are active) without dropping work or blocking the
/// UI thread. Returns `(PrecompileO3Report, reached_slots)` where `reached_slots` contains every
/// slot visited in walk order (suitable for [`record_slots_manifest_and_flush`]).
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn precompile_o3_parallel(
    up: *mut Unit,
    roots: &[u32],
    workers: usize,
    should_pause: &(dyn Fn() -> bool + Sync),
    on_progress: &(dyn Fn(PrecompileO3Progress) + Sync),
) -> Result<(PrecompileO3Report, Vec<u32>), String> {
    try_precompile_o3_parallel(up, roots, workers, &|| Ok(should_pause()), on_progress)
}

/// Like [`precompile_o3_parallel`], but a resource guard can end the walk
/// with an error. Never publish an incomplete walk as an app manifest.
///
/// # Safety
/// `up` is a live unit. Call off the owner thread.
pub unsafe fn try_precompile_o3_parallel(
    up: *mut Unit,
    roots: &[u32],
    workers: usize,
    should_pause: &(dyn Fn() -> Result<bool, &'static str> + Sync),
    on_progress: &(dyn Fn(PrecompileO3Progress) + Sync),
) -> Result<(PrecompileO3Report, Vec<u32>), String> {
    compile_o3_set(up, PrecompileSet::Reachable(roots), workers, should_pause, on_progress, None)
}

/// One worker scheduler for installed prewarming and unlinked desktop images.
/// The latter follows object relocations in place of installed code references.
pub(crate) unsafe fn try_precompile_o3_parallel_into(
    up: *mut Unit,
    roots: &[u32],
    workers: usize,
    should_pause: &(dyn Fn() -> Result<bool, &'static str> + Sync),
    on_progress: &(dyn Fn(PrecompileO3Progress) + Sync),
    target: Option<&cache_target::DesktopWalk<'_>>,
) -> Result<(PrecompileO3Report, Vec<u32>), String> {
    compile_o3_set(up, PrecompileSet::Reachable(roots), workers, should_pause, on_progress, target)
}

/// Attempt only the bodies selected by the pool's election. Dependencies
/// remain available for inlining without becoming new prewarm requests.
///
/// # Safety
/// Call off-owner with the Unit pinned. Supply resolved callable slots from
/// the live recorder, with their bindings materialized.
pub unsafe fn prewarm_selected_o3(
    up: *mut Unit,
    slots: Vec<u32>,
    workers: usize,
    should_pause: &(dyn Fn() -> Result<bool, &'static str> + Sync),
) -> Result<PrecompileO3Report, String> {
    compile_o3_set(up, PrecompileSet::Selected(slots), workers, should_pause, &|_| {}, None).map(|(report, _)| report)
}

enum PrecompileSet<'a> {
    Reachable(&'a [u32]),
    Selected(Vec<u32>),
}

unsafe fn compile_o3_set(
    up: *mut Unit,
    set: PrecompileSet<'_>,
    workers: usize,
    should_pause: &(dyn Fn() -> Result<bool, &'static str> + Sync),
    on_progress: &(dyn Fn(PrecompileO3Progress) + Sync),
    target: Option<&cache_target::DesktopWalk<'_>>,
) -> Result<(PrecompileO3Report, Vec<u32>), String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Outcome {
        Already,
        Linked,
        O3,
        Fallback,
    }
    unsafe fn build_slot(up: *mut Unit, id: u32, width: Option<usize>, upgrades: Option<UpgradeLimits>,
        work: O3Work, linked: Option<CacheTry>) -> Outcome {
        let outcome = match linked.unwrap_or_else(|| try_link_cached_slot(up, id, true, owner::Class::Background)) {
            CacheTry::AlreadyCompiled => Outcome::Already,
            CacheTry::LinkedFromCache => Outcome::Linked,
            CacheTry::Miss => {
                // With one worker the coordinator itself is the O3 worker.
                if compile_o3_ahead_off_owner(up, id, width.unwrap_or(1), owner::Class::Background, work).is_some() {
                    return Outcome::O3;
                }
                let open = |u: &Unit| (id as usize) < u.fns.len() && !u.fns[id as usize].is_compiled();
                let cold = owner::publish(|| {
                    let u = &*up;
                    if !open(u) { return Some(None); }
                    // An unbound pool slot still needs its worker to select CodeDB inputs.
                    if width.is_none() || u.needs_pool_binding(id)
                        || relax_backend::stats::opt_off(&u.prog.session.options, "-o3coldowner") { return Some(Some(false)); }
                    work.try_wants(u, id).map(|wants| Some(!wants))
                }).unwrap_or_else(|| owner::call(owner::Class::Background, || {
                    let u = &*up;
                    open(u).then(|| !work.wants(u, id))
                }));
                let Some(cold) = cold else { return Outcome::Already };
                // A cold precompile is not a foreground demand. Finish it on
                // the owner without scheduling another split front and back.
                if cold {
                    owner::call(owner::Class::Background, || compile_slot(up, id));
                } else {
                    compile_slot(up, id);
                }
                Outcome::Fallback
            }
        };
        if upgrades.is_some_and(|limits| aot_opt::upgrade_for_prewarm(up, id, limits, work)) {
            Outcome::O3
        } else {
            outcome
        }
    }
    struct SharedUnit(*mut Unit);
    // SAFETY: workers only interact with `Unit` through owner requests and the thread-safe JIT API,
    // and `pool::scope` joins every worker before returning.
    unsafe impl Sync for SharedUnit {}
    unsafe impl Send for SharedUnit {}

    if up.is_null() {
        return Ok((PrecompileO3Report::default(), Vec::new()));
    }
    let workers = workers.max(1);
    let done = AtomicU64::new(0);
    let total = AtomicU64::new(0);
    let already_compiled = AtomicU64::new(0);
    let linked_from_cache = AtomicU64::new(0);
    let compiled_o3 = AtomicU64::new(0);
    let compiled_fallback = AtomicU64::new(0);
    let first_err: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let aborted = std::sync::atomic::AtomicBool::new(false);
    let interrupted = std::sync::atomic::AtomicBool::new(false);
    let can_run = || {
        if aborted.load(Ordering::Acquire) { return false; }
        let state = if crate::preempt::is_stopped() { Err("precompile stopped") } else { should_pause() };
        match state {
            Ok(paused) => !paused,
            Err(reason) => {
                interrupted.store(true, Ordering::Release);
                aborted.store(true, Ordering::Release);
                first_err.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(|| reason.to_string());
                false
            }
        }
    };
    let ready = || loop {
        if can_run() { return true; }
        if aborted.load(Ordering::Acquire) { return false; }
        job_sleep(std::time::Duration::from_millis(10));
    };
    let snapshot = || PrecompileO3Progress {
        done: done.load(Ordering::Acquire),
        total: total.load(Ordering::Acquire),
        already_compiled: already_compiled.load(Ordering::Acquire),
        linked_from_cache: linked_from_cache.load(Ordering::Acquire),
        compiled_o3: compiled_o3.load(Ordering::Acquire),
        compiled_fallback: compiled_fallback.load(Ordering::Acquire),
    };
    let record_outcome = |o: Outcome| {
        match o {
            Outcome::Already => { already_compiled.fetch_add(1, Ordering::Relaxed); }
            Outcome::Linked => { linked_from_cache.fetch_add(1, Ordering::Relaxed); }
            Outcome::O3 => { compiled_o3.fetch_add(1, Ordering::Relaxed); }
            Outcome::Fallback => { compiled_fallback.fetch_add(1, Ordering::Relaxed); }
        }
        let d = done.fetch_add(1, Ordering::AcqRel) + 1;
        if d % u64::from(PRECOMPILE_PARALLEL_BATCH) == 0 {
            on_progress(snapshot());
        }
    };

    let work = match set { PrecompileSet::Selected(_) => O3Work::Selected, PrecompileSet::Reachable(_) => O3Work::Walk };
    let upgrades = aot_opt::upgrade_limits();
    // (`stored`: the app's store keeps what the walk makes; elsewhere the startup image does)
    let (warm, stored, slots) = if target.is_some() { (false, false, 0) } else { owner::publish(|| {
        let u = &mut *up;
        let warm = crate::cache::LinkRead::available(u);
        u.defer_link_edges = warm && u.patched_slots == 0;
        (warm, u.cache.as_ref().is_some_and(|c| c.writes_store()), u.fns.len())
    }) };
    let fail = |why: String| {
        aborted.store(true, Ordering::Release);
        first_err.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(why);
    };
    let run_desktop = |target: &cache_target::DesktopWalk<'_>, frontier: Vec<u32>, remaining: usize,
        outputs: &mut Vec<crate::cache::pool_record::UnlinkedOutput>| {
        let jobs = target.jobs(frontier, workers, remaining);
        // A narrow start fans out inside the round: workers without a job yet wait for its edges.
        let threads = workers.min(jobs.capacity());
        // Output positions stay fixed as the walk appends to this round.
        // Only hand the packer the positions the walk actually assigned.
        let first = outputs.len();
        outputs.resize_with(first + jobs.capacity(), Default::default);
        let shared = SharedUnit(up);
        crate::pool::scope(|scope| {
            let outputs = &outputs[..];
            for _ in 0..threads {
                let (jobs, shared, total, ready) = (&jobs, &shared, &total, &ready);
                scope.spawn(move || {
                    let _unpacked = cache_target::KeepUnpacked::enter();
                    let mut keys = crate::cache::GateWorker::default();
                    let mut batch = 0;
                    while let Some((job, _turn)) = jobs.take(ready) {
                        let id = job.body();
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                            if let Some(o3) = ensure_sufficient_stack(|| target.build(shared.0, jobs, job, outputs, first, total, &mut keys))? {
                                record_outcome(if o3 { Outcome::O3 } else { Outcome::Fallback });
                                batch += 1;
                                // Keep a single large check from pinning scratch for the whole wave.
                                if batch == RECLAIM_BODIES {
                                    relax_types::tcx::trim_thread_scratch();
                                    crate::zone_alloc::compiler_hand_back();
                                    batch = 0;
                                }
                            }
                            Ok(())
                        }));
                        if let Err(why) = result.unwrap_or_else(|p| Err(precompile_error("precompile_o3", id, &*p))) {
                            fail(why);
                            break;
                        }
                    }
                    relax_types::tcx::trim_thread_scratch();
                });
            }
        });
        owner::publish(|| target.publish_calls(&mut *up));
        let (mut slots, hits) = jobs.into_slots();
        outputs.truncate(first + slots.len());
        linked_from_cache.fetch_add(hits.len() as u64, Ordering::Relaxed);
        done.fetch_add(hits.len() as u64, Ordering::AcqRel);
        slots.extend(hits);
        on_progress(snapshot());
        slots
    };
    let run = |frontier: &[u32]| {
        total.fetch_add(frontier.len() as u64, Ordering::Release);
        if stored {
            let mut ids = frontier;
            while !ids.is_empty() {
                if !ready() { return; }
                let _ = owner::call_within(owner::Class::Background, 10, || {
                    if owner::main_waiting() || owner::program_waiting() { return; }
                    let (batch, rest) = ids.split_at(ids.len().min(PRECOMPILE_PARALLEL_BATCH as usize));
                    owner::publish(|| note_walked(&*up, batch));
                    ids = rest;
                });
            }
        }
        if workers == 1 {
            for &id in frontier {
                if !ready() { break; }
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_slot(up, id, None, upgrades, work, None))) {
                    Ok(o) => record_outcome(o),
                    Err(p) => {
                        first_err.lock().unwrap_or_else(|e| e.into_inner())
                            .get_or_insert_with(|| precompile_error("precompile_o3", id, &*p));
                        record_outcome(Outcome::Already);
                    }
                }
            }
        } else {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let shared = SharedUnit(up);
            let threads = workers.min(frontier.len());
            // Spend spare workers within a narrow round. A wide round already
            // has one independent O3 build for each available worker.
            let width = workers / threads;
            let step = if warm { frontier.len().div_ceil(threads).min(PRECOMPILE_PARALLEL_BATCH as usize) } else { 1 };
            crate::pool::scope(|scope| {
                for _ in 0..threads {
                    let (next, shared) = (&next, &shared);
                    scope.spawn(move || {
                        let mut batch = LinkBatch::default();
                        while ready() {
                            let mut i = next.fetch_add(step, Ordering::Relaxed);
                            let end = (i + step).min(frontier.len());
                            if i >= end { break; }
                            while i < end {
                                let mut id = frontier[i];
                                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                                    let count = if step == 1 { 1 } else { batch.link(shared.0, &frontier[i..end], upgrades.map(|_| work), &can_run) };
                                    for k in 0..count {
                                        id = frontier[i];
                                        let hit = batch.results.get(k).copied();
                                        if hit.is_some_and(|h| h.needs_build) && !ready() { return Ok(()); }
                                        let upgrade = upgrades.filter(|_| hit.is_none_or(|h| h.needs_build));
                                        record_outcome(build_slot(shared.0, id, Some(width), upgrade, work, hit.map(|h| h.result)));
                                        i += 1;
                                    }
                                    Ok(())
                                }));
                                if let Err(why) = result.unwrap_or_else(|p| Err(precompile_error("precompile_o3", id, &*p))) {
                                    fail(why);
                                    return;
                                }
                                if i < end && !ready() { return; }
                            }
                        }
                    });
                }
            });
        }
        on_progress(snapshot());
    };
    // This is a reclaim interval, never a limit on reachability. Small
    // frontiers share a wave. Join every consumer before retiring its memos.
    // A wide desktop build needs enough independent work to cover the
    // longest optimizations before the packer joins the wave.
    // Keep at least one reclaim per stream journal checkpoint.
    let wave = if cfg!(feature = "makepados") { 2048 } else {
        wave_bodies(target.map_or(0, |_| super::aot_opt::precompile_headroom()), workers)
    };
    #[cfg(test)]
    let wave = if target.is_some_and(|t| t.one_body_waves()) { 1 } else { wave };
    let mut reclaimed = 0;
    let mut outputs = Vec::new();
    let (visited, reached_order) = match set {
        PrecompileSet::Selected(mut ids) => {
            // Different families can resolve to the same installed body.
            // Keep the election order, with space proportional to this burst.
            let mut seen = crate::fxhash::HashSet::default();
            ids.retain(|&id| seen.insert(id));
            if ids.iter().any(|&id| id as usize >= slots) {
                *first_err.lock().unwrap_or_else(|e| e.into_inner()) = Some("invalid prewarm slot".into());
            } else if !ids.is_empty() {
                run(&ids);
            }
            (ids.len() as u64, Vec::new())
        }
        PrecompileSet::Reachable(roots) => {
            let edges = if upgrades.is_some() { ReachEdges::Prewarm } else { ReachEdges::InstalledO3 };
            let mut reached_order: Vec<u32> = Vec::new();
            let mut walk = ReachWalk::new(roots, true);
            if target.is_none() && !roots.is_empty() { walk.seen.resize(slots, false); }
            let check = || if ready() { Ok(()) } else { Err("precompile stopped".to_string()) };
            let mut initial = roots;
            loop {
                let (frontier, already) = if let Some(target) = target {
                    if !ready() { break; }
                    let remaining = wave - (reached_order.len() - reclaimed);
                    let (ids, hits, pending) = owner::call(owner::Class::Program, || target.next(&mut *up, initial, remaining))?;
                    initial = &[];
                    let reused = hits.len() as u64;
                    reached_order.extend(hits);
                    total.store((reached_order.len() + pending + ids.len()) as u64, Ordering::Release);
                    if reused != 0 {
                        linked_from_cache.fetch_add(reused, Ordering::Relaxed);
                        done.fetch_add(reused, Ordering::AcqRel);
                        if ids.is_empty() {
                            if reached_order.len() - reclaimed == wave {
                                target.pack_wave(up, &reached_order[reclaimed..], &mut outputs, false)?;
                                reclaimed = reached_order.len();
                            }
                            on_progress(snapshot());
                            continue;
                        }
                    }
                    (ids, 0)
                } else {
                    match walk.round_with(up, edges, Some(&check)) {
                        Ok(round) => round,
                        Err(error) => {
                            first_err.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(error);
                            break;
                        }
                    }
                };
                if already > 0 {
                    already_compiled.fetch_add(already, Ordering::Relaxed);
                    total.fetch_add(already, Ordering::Relaxed);
                    done.fetch_add(already, Ordering::AcqRel);
                }
                if frontier.is_empty() {
                    break;
                }
                if let Some(target) = target {
                    let remaining = wave - (reached_order.len() - reclaimed);
                    reached_order.extend(run_desktop(target, frontier, remaining, &mut outputs));
                    if reached_order.len() - reclaimed >= wave && !aborted.load(Ordering::Acquire) {
                        target.pack_wave(up, &reached_order[reclaimed..], &mut outputs, false)?;
                        reclaimed = reached_order.len();
                    }
                } else {
                    reached_order.extend_from_slice(&frontier);
                    run(&frontier);
                    walk.revisit(frontier);
                }
            }
            if target.is_some() {
                (reached_order.len() as u64, reached_order)
            } else {
                // Frontier slots are unique. Emit the already installed roots first,
                // then the remaining visited slots in table order without another set.
                let visited = walk.visited as u64;
                for &id in &reached_order { walk.seen[id as usize] = false; }
                for &id in roots {
                    if let Some(mark) = walk.seen.get_mut(id as usize) {
                        if std::mem::take(mark) { reached_order.push(id); }
                    }
                }
                reached_order.extend(walk.seen.into_iter().enumerate().filter_map(|(id, hit)| hit.then_some(id as u32)));
                (visited, reached_order)
            }
        }
    };
    if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
        if let Some(target) = target {
            if interrupted.load(Ordering::Acquire) {
                if let Err(why) = target.checkpoint(&*up, &mut outputs) {
                    return Err(format!("{err} ({why})"));
                }
            }
        } else { owner::call(owner::Class::Background, || (&mut *up).finish_link_walk()); }
        return Err(err);
    }
    if let Some(target) = target {
        target.pack_wave(up, &reached_order[reclaimed..], &mut outputs, true)?;
    }
    let final_snap = snapshot();
    on_progress(final_snap);
    let report = PrecompileO3Report {
        visited,
        already_compiled: final_snap.already_compiled,
        linked_from_cache: final_snap.linked_from_cache,
        compiled_o3: final_snap.compiled_o3,
        compiled_fallback: final_snap.compiled_fallback,
    };
    if warm {
        // The boot unit is registered before code runs. Run teardown voids
        // owner posts before taking it. A tiered runtime also unregisters on
        // the owner at drop. Never post a pointer to a borrowed unit.
        let runtime = owner::call(owner::Class::Background, || {
            debug_assert!(link_code_flushed());
            let u = &mut *up;
            u.defer_link_edges = false;
            if u.linked_copies.is_empty() && u.linked_kept.is_empty() { return None; }
            let boot = crate::run::running_unit() == up;
            if !u.aux && (boot || UNIT == up && u.tier1.is_some()) {
                Some((boot, up as usize, u.code_ended.clone()))
            } else {
                u.fold_linked_copies();
                None
            }
        });
        if let Some((boot, addr, generation)) = runtime {
            owner::post_queued(owner::Class::Background, move || {
                // SAFETY: the owner serializes runtime retirement. Slot numbers
                // and even the unit address may be reused by the next run.
                let current = if boot { crate::run::running_unit() } else { UNIT };
                if current as usize == addr && std::sync::Arc::ptr_eq(&(*current).code_ended, &generation) {
                    (&mut *current).fold_linked_copies();
                }
            });
        }
    }
    Ok((report, reached_order))
}

/// A thread-local of the runtime that program code reaches (format buffers, the panic being
/// raised). Program code runs during thread exit -- its thread-locals' destructors (tls_exit),
/// after the host's own thread-locals are destroyed -- so std must never destroy these: the
/// value has no destructor (none is registered), and tls_exit frees it once the thread's last
/// program code has run.
pub(super) struct ExitCell<T>(pub(super) std::cell::RefCell<std::mem::ManuallyDrop<T>>);

impl<T> ExitCell<T> {
    pub(super) const fn new(v: T) -> Self {
        ExitCell(std::cell::RefCell::new(std::mem::ManuallyDrop::new(v)))
    }
    pub(super) fn borrow(&self) -> std::cell::Ref<'_, T> {
        std::cell::Ref::map(self.0.borrow(), |v| &**v)
    }
    pub(super) fn borrow_mut(&self) -> std::cell::RefMut<'_, T> {
        std::cell::RefMut::map(self.0.borrow_mut(), |v| &mut **v)
    }
}

impl<T: Default> ExitCell<T> {
    /// Frees the value (a default, which owns nothing, takes its place: a later use still works).
    pub(super) fn free(&self) {
        if let Ok(mut v) = self.0.try_borrow_mut() {
            drop(std::mem::take(&mut **v));
        }
    }
}

/// Frees this thread's runtime thread-locals (tls_exit: no program code runs on it any more).
pub(super) fn free_runtime_tls() {
    let _ = FMT.try_with(|c| c.free());
    let _ = FMT_POPPED.try_with(|c| c.free());
    let _ = PANIC.try_with(|c| c.free());
    let _ = PANIC_LOC.try_with(|c| c.free());
}

/// Names `u` the runtime's unit without calling into it: code entered through an address the
/// host handed out (an exported function called from a thread of the host's, not through
/// `call_jit`) compiles its lazy stubs against it.
pub unsafe fn set_runtime_unit(u: *mut Unit) {
    if !u.is_null() && !(*u).aux { (*u).watch_code_window(); }
    adopt_runtime_unit(u);
}

/// Android: the address of a C-ABI function as a value is a stub in the host library
/// (os::proc::trampoline): system libraries check indirect calls against the code they know
/// (CFI: libaaudio crashed in __cfi_slowpath on a JIT address), and JIT memory is not any library's.
#[cfg(target_os = "android")]
pub(super) fn c_callable_hook(ctx: usize, id: u32, thunk: u64) -> u64 {
    let u = unsafe { &*(ctx as *const Unit) };
    let c_abi = (id as usize) < u.fns.len()
        && match u.fns[id as usize].key() {
            FnKey::Inst(d, _) => u.tcx.fn_abi(&u.prog, *d).map_or(false, |abi| abi != crate::types::Abi::Rust),
            _ => false,
        };
    if c_abi { os::proc::trampoline(thunk) } else { thunk }
}

/// Calls JIT code `entry(arg)` under a fresh recovery context. No Rust borrow of the
/// unit may be alive across this call; `u` becomes the runtime's unit pointer.
pub unsafe fn call_jit(u: *mut Unit, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    flush_link_code();
    debug_assert!(link_code_flushed());
    // the unit's own domain (its compile domain: statics laid out, initializers run)
    call_jit_in(u, (&*u).syms.dom0(), entry, arg)
}

/// `call_jit` for a constant or static initializer the compiler runs on its own thread: the
/// thread is in the unit's domain for the call only (call_jit_with_domain).
pub(super) unsafe fn call_jit_initializer(u: *mut Unit, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    call_jit_with_domain(u, (&*u).syms.dom0(), entry, arg, true)
}

/// A recovery point inside running JIT code (core::intrinsics_rt::catch_panic: std's
/// catch_unwind, every script VM call): `entry(arg)` runs in the unit, domain and heap phase of
/// the code around it, which an entry through `call_jit_in` set up and noted (owner diagnostics,
/// sampler) already; only the recovery context is new. A panic or fault that ends here unwound
/// past the restores of the nested calls it crossed (`call_jit_in` into another unit or domain):
/// their unit and domain are put back from what this point saw.
pub(crate) unsafe fn call_jit_nested(u: *mut Unit, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    let _kept = crate::zone_alloc::kept();
    // RELAX_PROFILE's sampler counts the thread's entries: one native code made (a callback
    // thread) has no enclosing entry
    let sampled = (&*u).tier1.is_some();
    if sampled {
        sampler_enter((&*u).exec_base, (&*u).exec_size);
    }
    let here = crate::domain::Place::here();
    let r = call_jit_inner(u, entry, arg);
    if r.is_err() {
        here.put_back();
        let _ = CUR_UNIT.try_with(|c| c.set(u));
    }
    if sampled {
        sampler_leave();
    }
    r
}

/// `call_jit` in the domain whose static block is at `domain` (domain.rs): the code runs on the
/// calling thread, whose domain comes back after the call.
pub unsafe fn call_jit_in(u: *mut Unit, domain: u64, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    call_jit_with_domain(u, domain, entry, arg, false)
}

pub(super) unsafe fn call_jit_with_domain(u: *mut Unit, domain: u64, entry: u64, arg: u64, initializer: bool) -> Result<u64, PanicInfo> {
    // the innermost host activity of the thread is this call, not a compile around it
    let _innermost = CompileInnermost::set(false);
    // JIT code and the runtime helpers it calls allocate in the program's heap (zone_alloc.rs)
    let _kept = crate::zone_alloc::kept();
    // the calling thread's unit for this call; the previous one comes back after it (a proc-macro
    // call into the macro world's unit must not leave this thread's lazy stubs pointing there,
    // and never another thread's: CUR_UNIT is the thread's own)
    owner::pure_note(owner::PURE_BG_JIT);
    owner::forbid_in_publish("jit", u32::MAX);
    let prev = CUR_UNIT.try_with(|c| c.replace(u)).unwrap_or(std::ptr::null_mut());
    adopt_runtime_unit(u);
    window_tls_block();
    let sampled = (&*u).tier1.is_some();
    if sampled {
        sampler_enter((&*u).exec_base, (&*u).exec_size);
    }
    // a nested call (into another unit's world) leaves the thread's domain as it found it. A call
    // in the domain the thread is in does not enter it again (that re-registers the thread and
    // re-selects the same heap under the registry lock). A call that returned put back whatever
    // it switched; after a panic or fault the domain is checked, not assumed: it unwound past the
    // restores of the nested calls it crossed. Putting the domain back only selects it: the
    // thread was registered there when it entered, so a restore adds no registration. A constant
    // or static initializer (`call_jit_initializer`) borrows the compiler's thread: it registers
    // it only for the call and retires that registration after (domain::enter_initializer), so a
    // proc-macro return or a failed call leaves no stale thread in the domain.
    let place = crate::domain::Place::here();
    let here = crate::domain::current();
    let r = if initializer {
        let _scope = crate::domain::enter_initializer(domain, here);
        call_jit_inner(u, entry, arg)
    } else {
        let switch = domain != here;
        if switch { crate::domain::enter(domain); }
        let r = call_jit_inner(u, entry, arg);
        if switch || r.is_err() { place.put_back(); }
        r
    };
    if sampled {
        sampler_leave();
    }
    let _ = CUR_UNIT.try_with(|c| c.set(prev));
    r
}

pub(super) unsafe fn call_jit_inner(u: *mut Unit, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    // Static and CTFE initializers, including those reached recursively
    // through linked data, enter here without passing through call_jit.
    flush_link_code();
    debug_assert!(link_code_flushed());
    let ctx = ctx_ptr();
    let saved_ctx = [*ctx, *ctx.add(1)];
    // the thread's fault-safe depth at this recovery point: a fault contained inside FaultSafe
    // code (or a panic or hang that leaves through it) resumes here past the guard's drop, so the
    // depth is put back below; left raised, every later host-code fault on the thread would be
    // contained (JITSAFE fix 7)
    let safe_depth = FAULT_SAFE.try_with(|c| c.get()).unwrap_or(0);
    let image = ImageState::here();
    let enter: rt_fn_ty!(fn(u64, u64, *mut u64) -> u64) = std::mem::transmute((&*u).enter as usize);
    // Hosted under the JIT, `catch_unwind` is the outer runtime's recovery point: only its return
    // puts the thread's outer recovery context back. A panic of the code `enter` runs leaves
    // through `Unit::leave`, past its runtime entry's `host_boundary`, so that context stays on
    // frames the jump cut away and the next panic of this crate's own code lands there (pc 0).
    // This recovery point returns normally after any such jump, which puts the context back.
    #[cfg(relax)]
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| enter(entry, arg, ctx))).unwrap_or_else(|p| std::panic::resume_unwind(p));
    #[cfg(not(relax))]
    let r = enter(entry, arg, ctx);
    *ctx = saved_ctx[0];
    *ctx.add(1) = saved_ctx[1];
    let _ = FAULT_SAFE.try_with(|c| c.set(safe_depth));
    if r != 0 { image.put_back(); }
    if r == LEAVE_RUN_ENDED {
        note_abandoned_frames(false);
        return Err(PanicInfo { kind: RUN_ENDED_KIND.to_string(), message: String::new(), site: u64::MAX, frames: Vec::new(), fault_addr: 0, location: String::new() });
    }
    if r != 0 {
        // a fault or watchdog hang the handler contained: its report and policy run here
        materialize_fault();
    }
    if r == 0 {
        Ok(0)
    } else {
        let p = PANIC.with(|p| p.borrow_mut().take());
        Err(p.unwrap_or(PanicInfo { kind: "unknown".to_string(), message: String::new(), site: u64::MAX, frames: Vec::new(), fault_addr: 0, location: String::new() }))
    }
}

/// A call's deadline: the call is unwound as a hang `ms` after it started (0: none).
pub fn watchdog(ms: u64) -> u64 {
    watch(ms, None)
}

/// A test's watch: the test is unwound as a hang once it made no progress for `ms` (Stall),
/// however long it runs while it progresses (0: none).
pub fn watchdog_stall(ms: u64) -> u64 {
    watch(0, if ms == 0 { None } else { Some(crate::zone_alloc::kept_with(|| Stall::new(ms))) })
}

/// One worker serves all deadlines and stall watches, including enclosing guards on the same
/// thread. No thread creation per guard, and no polling instructions in compiled code.
pub(super) fn watch(deadline_ms: u64, stall: Option<Stall>) -> u64 {
    let deadline = if deadline_ms == 0 { None } else { std::time::Instant::now().checked_add(std::time::Duration::from_millis(deadline_ms)) };
    WATCHDOG_START.call_once(|| {
        { let _k = crate::zone_alloc::kept();
        let _ = crate::run_threads::spawn("run-watchdog", || {
            crate::run_threads::on_end(|| WATCHDOG_WAKE.notify_all());
            let mut calls = WATCHDOG_CALLS.lock().unwrap_or_else(|e| e.into_inner());
            while !crate::run_threads::ending() {
                if calls.is_empty() {
                    calls = WATCHDOG_WAKE.wait(calls).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let now = std::time::Instant::now();
                for call in calls.iter() {
                    if let Some(s) = &call.stall {
                        s.observe(now);
                    }
                    if call.expiry().is_some_and(|d| now >= d) && !call.hit.load(Ordering::Acquire) {
                        os::thread::kick(call.target);
                    }
                }
                calls = WATCHDOG_WAKE.wait_timeout(calls, std::time::Duration::from_millis(5)).unwrap_or_else(|e| e.into_inner()).0;
            }
        });
        }
    });
    let call = crate::zone_alloc::kept_with(|| std::sync::Arc::new(WatchdogCall {
        token: WATCHDOG_ID.fetch_add(1, Ordering::Relaxed),
        target: os::thread::current(),
        deadline,
        deadline_ms,
        stall,
        parent: WATCHDOG_STACK.with(|s| s.borrow().last().cloned()),
        hit: AtomicBool::new(false),
    }));
    let token = call.token;
    WATCHDOG_STACK.with(|s| s.borrow_mut().push(call.clone()));
    WATCHDOG_CURRENT.with(|c| c.set(std::sync::Arc::as_ptr(&call)));
    if call.deadline.is_some() || call.stall.is_some() {
        crate::zone_alloc::kept_with(|| WATCHDOG_CALLS.lock().unwrap_or_else(|e| e.into_inner()).push(call));
        WATCHDOG_WAKE.notify_one();
    }
    token
}

pub(super) fn watchdog_remove(token: u64) {
    WATCHDOG_STACK.with(|s| {
        let mut stack = s.borrow_mut();
        if stack.last().is_some_and(|c| c.token == token) {
            WATCHDOG_CURRENT.with(|c| c.set(if stack.len() > 1 { std::sync::Arc::as_ptr(&stack[stack.len() - 2]) } else { std::ptr::null() }));
            stack.pop();
        }
    });
    WATCHDOG_CALLS.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| c.token != token);
    WATCHDOG_EXPIRED.with(|t| { if t.get() == token { t.set(0); } });
}

pub fn watchdog_done() {
    if let Some(token) = WATCHDOG_STACK.with(|s| s.borrow().last().map(|c| c.token)) {
        watchdog_remove(token);
    }
}

/// Attribute methods and closures to their declaration module, not their callers.
pub(super) fn exec_metadata(prog: &Program, d: DefId, name: String) -> relax_codegen::exec_census::Metadata {
    let def = prog.def(d);
    let module = &prog.mods[prog.mods[def.scope as usize].normal as usize];
    relax_codegen::exec_census::Metadata {
        name,
        krate: prog.syms.str(prog.crates[def.krate as usize].name).to_owned(),
        module: prog.def_path(module.def),
        initializer: match def.kind { DefKind::Static => "static-initializer", DefKind::Const | DefKind::AssocConst => "const-initializer", _ => "" },
    }
}

/// Diagnostic metadata is read only in a unit call (the slot table is the owner's).
pub(super) unsafe fn cost_name(up: *mut Unit, id: u32) {
    if !relax_codegen::fncost::enabled() && !relax_codegen::warm::enabled() { return; }
    let f = &(&*up).fns[id as usize];
    relax_codegen::fncost::name(id, &f.name());
    if relax_codegen::warm::enabled() { relax_codegen::warm::name(id, &crate::syms::stable_fn_name(&*up, id)); }
    if let FnKey::Inst(d, args) = f.key() {
        relax_codegen::fncost::instance(id, d.0, &args.iter().map(|t| t.0).collect::<Vec<_>>());
    }
}

#[cfg(test)]
pub(crate) fn test_retiring_pool_slot(u: &mut Unit, slot: u32) {
    if u.hydrate.is_ready() { assert!(u.needs_pool_binding(slot)); }
    let up = u as *mut Unit as usize;
    let ended = u.code_ended.clone();
    let end = u.glue_end;
    let worker = std::thread::spawn(move || {
        THREAD_EXIT.with(|v| v.set(true));
        let at = rt_compile_in(up, u64::from(slot));
        THREAD_EXIT.with(|v| v.set(false));
        at
    });
    let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while !worker.is_finished() && owner::queued_in(owner::Class::Program) == 0
        && std::time::Instant::now() < until { std::thread::yield_now(); }
    let queued = owner::queued_in(owner::Class::Program);
    ended.store(true, Ordering::Release);
    owner::end_exit();
    assert_eq!(worker.join().unwrap(), end);
    assert_eq!(queued, 1);
}

/// Some(target) completes a cold call, including failure or shutdown.
/// Only Ready may hand it back to the ordinary front.
pub(super) unsafe fn pool_before_front(up: *mut Unit, id: u32) -> Option<u64> {
    let gate = (&*up).hydrate.clone();
    if gate.is_ready() || gate.pool_bridge().is_none() { return None; }
    // A pooled child has no front to wait for: its call links here or fails.
    if (&*up).pooled_child() {
        return Some(pool_demand::child_demand(up, id).unwrap_or_else(|| (&*up).failed_hydration_target()));
    }
    if let Some(at) = pool_demand::demand(up, id) { return Some(at); }
    let cancel = pool_demand::cancellation(&gate);
    let stopped = || (&*up).pool_stopped() || owner::exit_active() || crate::run_threads::ending()
        || cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire));
    let tid = MAIN_TID.load(Ordering::Relaxed);
    if pool_demand::may_wait() && gate.wait_for_demand(HydrateDemand::Slot(id),
        tid != 0 && current_thread_id() == tid, stopped).is_ok() { return None; }
    Some((&*up).failed_hydration_target())
}

/// Compiles one slot (type check, lower, optimise, codegen) and installs it. Called
/// from the lazy stub on first call, and directly for eager compilation and patches.
pub unsafe fn compile_slot(up: *mut Unit, id: u32) -> u64 {
    let _z = crate::zone_alloc::compiler();
    let _job = compile_job();
    // Pin the cycle from the readiness check through the last owner turn,
    // including waits where JobIdle temporarily releases the job budget.
    // SAFETY: the calling run pins this unit and its gate through compile_slot.
    let gate = &(*up).hydrate;
    let _cycle = gate.pool_bridge().map(|_| gate.cycle());
    // a signal for a program handler that comes meanwhile waits for the compile's end (os/progsig.rs)
    let _signals = compiling(id);
    // JIT code that runs inside a compile comes through call_jit_in; a lazy call from anything
    // else is an interruption (rt_compile_in)
    let _innermost = CompileInnermost::set(true);
    test_signal_in_compile(up, id);
    let code = ensure_sufficient_stack(|| {
        test_stack_in_compile(up, id);
        compile_slot_on_stack(up, id)
    });
    // a program thread compiles in bursts: its chunks go back between them (frees from other
    // threads into them are taken then; at most twice a second)
    crate::zone_alloc::compiler_hand_back_idle();
    code
}

/// Successful first calls through the compiler, including speculative builds
/// consumed by a lazy call. A mapped pre-front link needs no new receipt.
///
/// # Safety
/// Keep the unit pinned for this read.
pub unsafe fn pool_call_count(up: *const Unit) -> u64 {
    // SAFETY: this counter remains in the pinned unit across front changes.
    unsafe { (*up).pool_calls.load(Ordering::Acquire) }
}

/// Sleep until a new lazy call or the next maintenance turn. A call
/// before registration is visible to the check after setting the idle bit.
/// Spurious wakes are allowed. The caller rechecks the count and budget.
///
/// # Safety
/// Keep the unit pinned and call only from its single cache writer.
pub unsafe fn wait_for_pool_call(up: *const Unit, seen: u64, timeout: std::time::Duration) {
    // SAFETY: both fields stay in the pinned allocation across attachment.
    let (writer, calls) = unsafe { (&(*up).pool_writer, &(*up).pool_calls) };
    let writer = writer.get_or_init(|| {
        let _kept = crate::zone_alloc::kept();
        let writer = Box::new(crate::lockfree::Sleepers::new());
        writer.register(0);
        writer
    });
    // Also publish the registration to a producer whose increment
    // follows the check. Earlier increments are visible to the check.
    writer.sleep_timeout(0, timeout, || calls.fetch_add(0, Ordering::SeqCst) != seen);
}

/// First compiles the program asked for (lazy stubs hit, not speculation): what the settle waits on.
pub fn demand_compiled() -> u64 {
    COMPILED_FNS.load(Ordering::Relaxed).saturating_sub(SPEC_FNS.load(Ordering::Relaxed))
}

/// Display-only snapshot. Never wait for a compiler or call the owner thread to draw
/// progress: a busy queue is reported as busy and sampled again on the next tick.
#[cfg(unix)]
pub(crate) fn compile_progress() -> (Option<usize>, u64) {
    (Some(queue::counts()[..queue::CHECK].iter().sum()), STARTUP_COMPILES.load(Ordering::Relaxed))
}

/// Installation precedes releasing O3 reader pins. Wake reclamation at both boundaries,
/// including failed builds, so the last job cannot leave its inputs held until another build.
pub fn reclaim_generation() -> u64 {
    COMPILED_FNS.load(Ordering::Relaxed) + TIER1_INSTALLS.load(Ordering::Relaxed)
        + TIER1_FINISHED.load(Ordering::Relaxed) + BUILD_GEN.load(Ordering::Relaxed)
}

/// A compile job in progress (outermost guard per thread counts).
pub struct JobGuard;

/// Starts a compile job: waits while an allocator swap is in progress.
pub fn compile_job() -> JobGuard {
    let g = job_gate();
    // the outermost job of the thread is a `compile` span of the timeline / prof stream
    if JOB_DEPTH.with(|d| d.get()) == 1 && crate::inspect::timeline::recording() && !JOB_SPAN.with(|s| s.replace(true)) {
        crate::inspect::timeline::push(crate::inspect::timeline::Kind::SpanBegin, "compile", 0, 0);
    }
    g
}

pub(super) fn job_gate() -> JobGuard {
    if JOB_DEPTH.with(|d| {
        let n = d.get();
        d.set(n + 1);
        n
    }) > 0
    {
        return JobGuard;
    }
    loop {
        BG_ACTIVE.fetch_add(1, Ordering::SeqCst);
        // the thread that paused the jobs compiles what it calls itself (its own allocator swap
        // or fork code after the risky moment): it does not wait for its own resume; the owner
        // never waits here (while paused it serves only the pauser's requests: owner.rs pick)
        if !BG_PAUSE.load(Ordering::SeqCst) || BG_PAUSER.load(Ordering::SeqCst) == me() || owner::is_owner() {
            job_rows::counted(true);
            return JobGuard;
        }
        BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
        let _budget = crate::pool::suspend();
        // A job never starts while an allocator swap is in progress, however long the swap
        // takes: it would allocate from the zone the swap is re-registering (a wall-clock
        // escape here turned a slow machine into a crash). The thread that began the swap
        // passes above (a callback into its own swap code), so the swap can finish. The loop
        // counts the job again and re-checks: a pause that began meanwhile holds it too.
        let _w = crate::waits::begin(crate::waits::Kind::Futex, &BG_CV as *const _ as u64, 0, "job gate");
        let mut g = BG_MX.lock().unwrap_or_else(|e| e.into_inner());
        while BG_PAUSE.load(Ordering::SeqCst) {
            g = BG_CV.wait_timeout(g, std::time::Duration::from_millis(50)).map(|x| x.0).unwrap_or_else(|e| e.into_inner().0);
        }
    }
}

/// A thread waiting for its work on the owner (owner::call) is not a running compile job
/// meanwhile: an allocator swap or a fork waits for the running ones, and the owner serves the
/// pauser.
pub(crate) struct JobIdle(pub(super) bool);

impl JobIdle {
    pub(crate) fn enter() -> JobIdle {
        // The thread counts once, for its outermost job, and is lifted for the wait at any depth
        // (once: a wait inside a wait is lifted already). Lifted at depth 1 only, a job inside a
        // job -- a check ahead's wait for a helper under a speculative build, a lazy compile
        // under a compile -- stayed counted while it waited, and a pause waited for it while it
        // waited for what the pause held back (an owner request: only the pauser's are served).
        let held = JOB_DEPTH.try_with(|d| d.get() > 0).unwrap_or(false) && JOB_LIFTED.try_with(|l| !l.replace(true)).unwrap_or(false);
        if held {
            job_rows::counted(false);
            BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
        }
        JobIdle(held)
    }
}

impl Drop for JobIdle {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        // A job that began goes on while a pause only drains: what it holds (a function's
        // in-flight mark) may be what the owner waits for, and the pause waits for the owner
        // (the allocator swap hung for good on that, 10-31). Only a pause that has drained holds it.
        loop {
            BG_ACTIVE.fetch_add(1, Ordering::SeqCst);
            if !BG_DRAINED.load(Ordering::SeqCst) || BG_PAUSER.load(Ordering::SeqCst) == me() || owner::is_owner() {
                let _ = JOB_LIFTED.try_with(|l| l.set(false));
                job_rows::counted(true);
                return;
            }
            BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
            let _budget = crate::pool::suspend();
            let mut g = BG_MX.lock().unwrap_or_else(|e| e.into_inner());
            while BG_DRAINED.load(Ordering::SeqCst) {
                g = BG_CV.wait_timeout(g, std::time::Duration::from_millis(50)).map(|x| x.0).unwrap_or_else(|e| e.into_inner().0);
            }
        }
    }
}

/// A compile job's sleep that waits for no owner request (a poll): the job is not running meanwhile
/// (JobIdle), so an allocator swap or a fork never waits for it -- what the poll waits for may be
/// held up by that very swap (a job polling for quiet compiles, while the jobs the swap parked keep
/// their startup-compile counts, waited for the swap's whole length: the swap for it, forever).
pub(crate) fn job_sleep(d: std::time::Duration) {
    let _budget = crate::pool::suspend();
    let _idle = JobIdle::enter();
    std::thread::sleep(d);
}

/// The thread compile jobs are paused for (an allocator swap, a fork), 0: none.
pub(crate) fn paused_for() -> u64 {
    // Only the pauser's requests are served while the jobs are paused, for as long as the pause
    // lasts: serving others after a time limit ran compile work inside the swap.
    if BG_PAUSE.load(Ordering::SeqCst) { BG_PAUSER.load(Ordering::SeqCst) } else { 0 }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        let outer = JOB_DEPTH.with(|d| {
            let n = d.get() - 1;
            d.set(n);
            n == 0
        });
        if outer {
            job_rows::counted(false);
            BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
            if JOB_SPAN.with(|s| s.replace(false)) {
                crate::inspect::timeline::push(crate::inspect::timeline::Kind::SpanEnd, "compile", 0, 0);
            }
        }
    }
}

/// Holds new compile jobs at their start and waits for running ones to finish (no time limit),
/// for `what`: an allocator swap, a plain fork (relax_fork), a unit's retirement.
pub(super) fn pause_compile_jobs(what: &str, trace: bool) {
    let t0 = std::time::Instant::now();
    let mine = if JOB_DEPTH.with(|d| d.get()) > 0 { 1 } else { 0 };
    take_pause_turn(mine);
    BG_PAUSER.store(me(), Ordering::SeqCst);
    BG_PAUSE.store(true, Ordering::SeqCst);
    // the jobs running, and the owner's work (unless it is serving the pauser's own request)
    // Every running job must reach its end before the swap goes on: a job that frees memory
    // while the zone is re-registered corrupts the heap. Waiting is the only safe answer, so a
    // long wait is logged (the jobs, what they wait for), never cut short.
    let mut next_log = 5000u128;
    let mut told = false;
    let busy = || BG_ACTIVE.load(Ordering::SeqCst) > mine || owner::busy_for_other(me());
    // the jobs it waits for may need a token
    let _budget = crate::pool::suspend();
    loop {
        #[cfg(test)]
        {
            let mut looks = PAUSE_LOOKS.0.lock().unwrap_or_else(|e| e.into_inner());
            *looks += 1;
            PAUSE_LOOKS.1.notify_all();
        }
        if !busy() {
            // nothing runs: from here a job that comes back from waiting holds too (JobIdle),
            // and one that came back just now is seen by the second look
            BG_DRAINED.store(true, Ordering::SeqCst);
            if !busy() {
                break;
            }
            BG_DRAINED.store(false, Ordering::SeqCst);
            BG_CV.notify_all();
        }
        if t0.elapsed().as_millis() >= next_log {
            next_log += 5000;
            if t0.elapsed().as_secs() >= 30 && !std::mem::replace(&mut told, true) {
                crate::inspect::say_why_hung(&format!("the {} waits", what));
            }
            eprintln!("relax: the {} waits for compile jobs ({:.0} s): jobs active {} ({}), owner busy for another thread {} ({}); queued: {}",
                what, t0.elapsed().as_secs_f64(), BG_ACTIVE.load(Ordering::SeqCst), job_rows::describe(), owner::busy_for_other(me()), owner::serving_note(), owner::queued_detail());
        }
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
    if trace {
        eprintln!("relax: allocator swap: compile jobs parked in {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
    }
}

pub(super) fn resume_compile_jobs(_trace: bool) {
    {
        let _g = BG_MX.lock().unwrap_or_else(|e| e.into_inner());
        BG_DRAINED.store(false, Ordering::SeqCst);
        BG_PAUSE.store(false, Ordering::SeqCst);
        BG_PAUSER.store(0, Ordering::SeqCst);
    }
    BG_CV.notify_all();
    // requests other threads queued during the pause: the owner sleeps until woken (it served
    // only the pauser meanwhile), so a pause that ended without waking it left them queued until
    // some later request came (a domain thread and a test hung on a node with the owner idle)
    owner::resume();
    end_pause_turn();
}

/// phase 0: an allocator swap begins (park compile jobs); 1: it is done (resume). Called by
/// the program on its own thread, outside any compile job of that thread.
pub fn allocator_swap(phase: u32) {
    let trace = std::env::var("RELAX_TRACE").map_or(false, |v| v.split(',').any(|x| x == "startup"));
    if phase == 0 {
        pause_compile_jobs("allocator swap", trace);
        // the compiler leaves the default zone before it becomes the program's new allocator
        crate::zone_alloc::use_own_zone();
        SWAP_T0.store(wall_ns(), Ordering::Relaxed);
    } else {
        resume_compile_jobs(trace);
        if trace {
            let ns = wall_ns().saturating_sub(SWAP_T0.load(Ordering::Relaxed));
            eprintln!("relax: allocator swap: compile jobs resumed after {:.1} ms", ns as f64 / 1e6);
        }
    }
}

pub(super) extern "C" fn relax_allocator_swap(phase: u32) {
    crate::jit::host_boundary("relax_allocator_swap", move || {
        allocator_swap(phase);
    })
}

/// For a compiler this one runs (`makepad test` of relax-compiler): whether `pc` is this runtime's
/// JIT code. That compiler's stack walks (inspect/threads.rs x64_walk) meet this code in every
/// frame of its own, and step it as JIT code (by its frame records).
pub(super) extern "C" fn relax_host_jit_code(pc: u64) -> u32 {
    in_jit_code(pc) as u32
}

/// For a compiler this one runs: the bounds [lo, hi) of this runtime's JIT function or glue holding
/// `pc`, into `out[0..2]` (1), or 0 (none, or the code tables stay locked). That compiler's walk of
/// a thread blocked in a syscall, which gives sp and pc only, finds this code's frame record by the
/// call into these bounds (inspect/cfi.rs rbp_of_its_call). Never waits on the tables' lock: the
/// thread walked may be the one writing them.
pub(super) extern "C" fn relax_host_code_bounds(pc: u64, out: *mut u64) -> u32 {
    let u = cur_unit();
    if u.is_null() {
        return 0;
    }
    for _ in 0..1000 {
        let bounds = match unsafe { &*u }.code.try_read() {
            Ok(t) => t.code_bounds(pc),
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().code_bounds(pc),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::yield_now();
                continue;
            }
        };
        let Some((lo, hi)) = bounds else { return 0 };
        unsafe {
            *out = lo;
            *out.add(1) = hi;
        }
        return 1;
    }
    0
}

/// For a compiler this one runs: the return address of this runtime's program stack switch
/// (relax_base::stack), which that compiler's walks step by the switch record.
pub(super) extern "C" fn relax_host_switch_return_pc() -> u64 {
    crate::stack::switch_return_pc()
}

/// The program's std::process::exit on Windows (Relax std process_windows.rs): the end of the
/// process without the exiting thread's fiber-local destructors (os::proc::exit): ExitProcess ran
/// them into JIT code whose lazy compile waited forever for the unit lock of a thread ExitProcess
/// had already ended (Amp never exited after its window closed).
pub extern "C" fn __relax_exit(code: i32) {
    crate::domain::exit_current(code);
    let code = crate::check::finish_test_deps(code);
    let code = crate::check::finish_app_check(code);
    crate::harness::live::plain_ended(code);
    // a run past a JIT error ends with the JIT error's verdict, not the program's code
    let code = crate::hot_failure::verdict(code).code();
    crate::tui::exit_code(code);
    os::proc::exit(code)
}

#[cfg(unix)]
pub(super) extern "C" fn recorded_exit(code: i32) -> ! {
    // an app domain's exit ends that domain only (domain.rs)
    crate::domain::exit_current(code);
    let code = crate::check::finish_test_deps(code);
    let code = crate::check::finish_app_check(code);
    crate::harness::live::plain_ended(code);
    // a run past a JIT error ends with the JIT error's verdict, not the program's code
    let code = crate::hot_failure::verdict(code).code();
    crate::tui::exit_code(code);
    os::proc::exit(code)
}

/// The `#[global_allocator]` static binary crate `krate` links (rustc_metadata creader
/// inject_allocator_crate: its own, else its dependencies'): None, the default allocator.
pub fn global_allocator_linked_by(prog: &crate::program::Program, krate: u32) -> Option<DefId> {
    (0..prog.defs.len() as u32).map(DefId).find(|&d| {
        let def = prog.def(d);
        def.kind == DefKind::Static && prog.root_sees(krate, def.krate) && prog.item_defs.get(&(def.file, def.item.0)) == Some(&d) && {
            let ast = &prog.files[def.file as usize].ast;
            crate::lang_items::has_attr(prog, def.file, ast.list(ast.item(def.item).attrs), "global_allocator")
        }
    })
}

/// The `#[global_allocator]` static of program `prog`: the one its binary links, the root crate
/// (its main's, or the one test target a `makepad test` process runs out of its package's test
/// graph, run.rs --subject: each target links its own, as each is a binary of its own under
/// cargo). An auxiliary unit's program (`aux`, the proc-macro world) links none: its macros run
/// on the host's allocator, as they run inside rustc.
pub fn global_allocator_static_of(prog: &crate::program::Program, aux: bool) -> Option<DefId> {
    if aux { return None; }
    global_allocator_linked_by(prog, crate::layout::root_crate())
}

/// A job the worker was admitted for a moment ago (its admission was its checkpoint).
pub(super) fn run_job(job: queue::Job) {
    set_worker(true);
    match job {
        queue::Job::O3(entry) => { let _mem = crate::memstat::tag(crate::memstat::Tag::Tier1); run_o3(entry); }
        queue::Job::Promote(ask) => { let _mem = crate::memstat::tag(crate::memstat::Tag::Tier1); hot_promote::run(&ask); }
        queue::Job::Spec(unit, id) => { let _mem = crate::memstat::tag(crate::memstat::Tag::Codegen); run_spec(unit, id); },
        queue::Job::Reach(unit, id, _) => {
            let _mem = crate::memstat::tag(crate::memstat::Tag::Codegen);
            if !run_reach(unit, id) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        queue::Job::Tick => run_tick(),
        queue::Job::Check(batch) => { let _mem = crate::memstat::tag(crate::memstat::Tag::Typeck); crate::check::run_check_slice(batch); }
    }
}

/// `n` jobs of a check's `batch` on the queue (check.rs queued_map).
pub(crate) fn queue_check(batch: &std::sync::Arc<crate::check::CheckBatch>, n: usize) {
    for _ in 0..n { queue::push(queue::Job::Check(batch.clone()), wall_ns()); }
}

/// Something waits for the check beside the program: its jobs run in the waiter's class.
pub(crate) fn promote_checks() {
    queue::promote_checks();
}

pub(super) fn tick_delay() -> std::time::Duration {
    tick_delay_for(W0_IDLING.load(Ordering::Relaxed), || !crate::borrowck::lazy::worker_parked())
}

/// The first O3 worker's next poll. An idle one still polls at TIER1_POLL while the borrow
/// checker has work: a verdict it records wakes nobody, and the sweep that acts on it (the
/// verified rebuild of code that ran unverified) would wait out an idle second.
pub(super) fn tick_delay_for(idle: bool, verdicts_coming: impl FnOnce() -> bool) -> std::time::Duration {
    if idle && !verdicts_coming() { W0_IDLE }
    else { TIER1_POLL }
}

pub(super) fn run_tick() {
    if TIER_UNIT.load(Ordering::Acquire).is_null() && SPEC_UNIT.load(Ordering::Acquire).is_null() {
        W0_IDLING.store(true, Ordering::Relaxed);
        return;
    }
    crate::lifeline::beat();
    crate::inspect::tierlog::drain();
    sweep_verdicts();
    rearm_bailed(TIER_UNIT.load(Ordering::Acquire));
    queue::cleanup_ahead();
    if records_due() { drain_records_bounded(); }
    let now = w0_activity();
    let mut state = TICK_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.0 == now { state.1 = state.1.saturating_add(1); } else { *state = (now, 0); }
    W0_IDLING.store(state.1 >= W0_QUIET, Ordering::Relaxed);
}

pub(super) fn compile_checkpoint() {
    aot_opt::upgrade_checkpoint();
    if !queue::takes_jobs() { return; }
    crate::pool::checkpoint();
}

/// Stops the background compilers (speculative workers, O3) so the owner thread is free
/// for a cache write while the app keeps running: an Android host about to be backgrounded, where
/// the process is killed rather than exited and the write must finish first.
pub fn stop_background_tiers() {
    DRAIN_ANYWAY.store(true, Ordering::SeqCst);
    SPEC_STOP.store(true, Ordering::SeqCst);
    TIER_STOP.store(true, Ordering::SeqCst);
    tier_wake_all();
}

/// The run summary's count of the speculative builds that ended without their code: the takes
/// that gave up, by reason, and the panics.
pub fn spec_drops_summary() -> String {
    let mut parts: Vec<String> = TD_NAMES.iter().zip(SPEC_TAKE_DROPS.iter()).map(|(name, n)| (name, n.load(Ordering::Relaxed))).filter(|(_, n)| *n > 0).map(|(name, n)| format!("take {name} {n}")).collect();
    let panics = SPEC_PANICS.load(Ordering::Relaxed);
    if panics > 0 {
        parts.push(format!("panics {panics}"));
    }
    parts.join(", ")
}

/// The process is ending on this thread: stops the background compilers (speculative workers,
/// O3, preemptible checks); from now on the owner serves only this thread's requests (and its
/// exit helper's): every other thread asking for a compile waits until the process is gone.
pub fn begin_exit() {
    begin_exit_for(owner::current_thread());
}

pub fn begin_exit_for(tid: u64) {
    crate::preempt::stop_all();
    owner::begin_exit_for(tid);
    SPEC_STOP.store(true, Ordering::SeqCst);
    TIER_STOP.store(true, Ordering::SeqCst);
    queue::wake();
    tier_wake_all();
}

/// Takes the pause turn (waits for a pause in progress to end). A thread inside a compile job
/// is not counted as running while it waits: the pause in progress may be waiting for it.
pub(super) fn take_pause_turn(mine: u32) {
    let me = me();
    if PAUSE_HOLDER.compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
        return;
    }
    if mine > 0 {
        job_rows::counted(false);
        BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
    let _budget = crate::pool::suspend();
    while PAUSE_HOLDER.compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
    if mine > 0 {
        BG_ACTIVE.fetch_add(1, Ordering::SeqCst);
        job_rows::counted(true);
    }
}

pub(crate) fn end_pause_turn() {
    PAUSE_HOLDER.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod precompile_parallel_tests {
    use super::*;
    use crate::program::DefKind;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum LazyInput { Function, Closure, Fact, TwoStores, Demand, Inspect, BoundInputs }

    #[test]
    fn a_wave_is_as_wide_as_the_memory_left_allows() {
        for workers in [1, 4, 16, 64] {
            assert_eq!(wave_bodies(0, workers), 2048 * workers.min(32));
            assert_eq!(wave_bodies((8 << 30) - 1, workers), 2048 * workers.min(32));
            assert_eq!(wave_bodies((16 << 30) - 1, workers), 4096 * workers.min(16));
            assert_eq!(wave_bodies(16 << 30, workers), 262_144);
        }
    }

    macro_rules! lazy_callee_test {
        ($name:ident, $input:ident) => {
            #[test]
            fn $name() {
                check_lazy_callee(concat!("jit::runtime::precompile_parallel_tests::", stringify!($name)), LazyInput::$input);
            }
        };
    }

    lazy_callee_test!(lazy_callee_inlined_helper_edit, Function);
    lazy_callee_test!(lazy_callee_inlined_closure_edit, Closure);
    lazy_callee_test!(lazy_callee_fact_only_edit, Fact);
    lazy_callee_test!(lazy_callee_cross_lineage_edit, TwoStores);
    lazy_callee_test!(lazy_callee_materialize_after_fold, Demand);
    lazy_callee_test!(lazy_callee_implicit_slot_and_probe, Inspect);
    lazy_callee_test!(linked_facts_and_deferred_copy_resolve_before_self_filter, BoundInputs);

    fn check_lazy_callee(test: &str, input: LazyInput) {
        use crate::cache::KeyKind;
        use crate::cache::tests::{slot, snapshot_def};
        let two = input == LazyInput::TwoStores;
        let phases: &[&str] = if two { &["first", "second", "warm"] } else { &["first", "warm"] };
        let Some((phase, dir)) = run_o3_cache_phases(test, "RELAX_LAZY_CALLEE_PHASE", "RELAX_LAZY_CALLEE_DIR", phases) else { return };
        crate::borrowck::lazy::disable_gandalf();
        let path = dir.join("app.rs");
        let helper = if input == LazyInput::Closure {
            "#[inline(always)] pub fn leaf() -> u32 { let f = |x: u32| x ^ 11; f(0) }"
        } else {
            "#[inline(always)] pub fn leaf() -> u32 { 11 }"
        };
        if phase == "first" {
            let body = if input == LazyInput::Fact { "11" } else { "helper::leaf()" };
            let prelude = if input == LazyInput::Closure { "" } else { "#![no_std]" };
            std::fs::write(&path, format!("{prelude}
                mod helper;
                pub fn first(out: &mut u32) {{ *out = {body}; }}
                pub fn second(out: &mut u32) {{ *out = helper::leaf() ^ 1; }}")).unwrap();
            std::fs::write(dir.join("helper.rs"), helper).unwrap();
        }
        let mut session = crate::Session::default();
        session.options.live = true;
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let (prog, core, krate) = if input == LazyInput::Closure {
            if std::env::var_os("RELAX_STD").is_none() {
                std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
            }
            crate::load_with_std(&session, path.to_str().unwrap(), "lazy_input", false).unwrap()
        } else {
            let mut prog = Program::new(&session);
            let krate = prog.load_crate("lazy_input", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            (prog, krate, krate)
        };
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated phase owns the unit until all calls and the edit complete.
        unsafe { set_runtime_unit(up); }
        let def = snapshot_def(&u, krate, "leaf");
        let leaf = FnKey::Inst(def, Vec::new());
        if phase != "warm" {
            unsafe { attach_disk_cache(up, dir.join(&phase), krate) }.unwrap();
            let host = owner::call(owner::Class::Program, || {
                let id = slot(&u, krate, &phase);
                if input == LazyInput::Fact {
                    // Seed an answer without any call, copy, or file-level certificate.
                    let dep = u.fn_id(leaf.clone());
                    u.fact_deps.record_nocapture(id, [dep]);
                }
                let (code, pc, relocs) = unsafe { compile_fn(up, id) }.unwrap();
                u.install(id, &code, &relocs, pc, 0).unwrap();
                id
            });
            assert!(unsafe { compile_tier1(up, host) });
            assert!(unsafe { flush_disk_cache(up) }.unwrap() > 0);
            return;
        }

        u.defer_link_edges = true;
        let mut hosts = Vec::new();
        // Each writer created a fresh identity table. Switching the reader also
        // checks that the first table stays pinned when its cache is replaced.
        for &name in &phases[..phases.len() - 1] {
            assert!(unsafe { attach_disk_cache(up, dir.join(name), krate) }.unwrap().code_stores > 0);
            let host = owner::call(owner::Class::Program, || slot(&u, krate, name));
            let mut batch = LinkBatch::default();
            assert_eq!(unsafe { batch.link(up, &[host], None, &|| true) }, 1);
            assert!(batch.results[0].result == CacheTry::LinkedFromCache);
            let f = &u.fns[host as usize];
            assert!(f.is_o3(Ordering::Relaxed));
            assert!(u.code.read().unwrap().refs_at(f.code).unwrap().slots().is_empty(), "unexpected call relocation");
            let inline = u.code.read().unwrap().inlined_at(f.code).unwrap().to_vec();
            let callee = match input {
                LazyInput::Fact => {
                    assert!(inline.is_empty());
                    assert!(u.fact_deps.summary_file_hosts.is_empty());
                    let [fact] = u.direct_nocapture_deps(host) else { panic!("expected one stored nocapture answer") };
                    *fact
                }
                LazyInput::Closure => inline.iter().copied().find(|&c| {
                    matches!(u.callee_bytes(c).and_then(|b| KeyKind::of(*b.first()?)), Some(KeyKind::Closure | KeyKind::ClosureInFile))
                }).expect("the host copied the closure in helper.rs"),
                _ => {
                    let [callee] = inline.as_slice() else { panic!("expected just the helper: {inline:?}") };
                    *callee
                }
            };
            assert!(callee.as_ident().is_some(), "{name}: {callee:?}");
            hosts.push((host, callee, f.version));
        }
        let run = |id| {
            let mut out = 0u32;
            unsafe { call_jit(up, (*up).entry(id), &mut out as *mut u32 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            out
        };
        for (i, &(host, _, _)) in hosts.iter().enumerate() { assert_eq!(run(host), 11 ^ i as u32); }
        let file = u.prog.def(def).file;
        assert_eq!(u.fn_map.get(&leaf), None);
        assert!(u.fns.iter().all(|f| *f.key() != leaf && !matches!(*f.key(), FnKey::Closure(cf, ..) if cf == file)));
        assert!(u.ident_def_index.is_none(), "no index on the warm walk");
        if input == LazyInput::BoundInputs {
            owner::call(owner::Class::Program, || {
                let (host, c, _) = hosts[0];
                let s = u.fn_id(leaf);
                assert!(u.resolve_callee(c).as_ident().is_some());
                u.restore_linked_summary_deps(s, &[c], &[c], &[]);
                u.restore_linked_summary_deps(host, &[c, c], &[c], &[]);
                u.fact_deps.record_nounwind(host, [s]);
                crate::zone_alloc::slots_with(|| u.defer_copy(c, s));
                assert!(!u.has_copies(s));
                assert!(!u.ident_lineages.has_copy(c), "a pending edge has no folded host list");
                assert_eq!(u.materialize_callee(c), Some(s));
                assert!(u.has_copies(s), "binding invalidates the pending marks");
                assert!(u.direct_nounwind_deps(s).is_empty() && u.direct_nocapture_deps(s).is_empty());
                assert_eq!(u.direct_nounwind_deps(host), [Callee::from_slot(s)]);
                assert_eq!(u.direct_nocapture_deps(host), [Callee::from_slot(s)]);
                assert_eq!(u.take_copies(s), [host]);
                assert!(!u.has_copies(s));
            });
            return;
        }
        owner::call(owner::Class::Program, || u.fold_linked_copies());
        for &(host, callee, _) in &hosts {
            if input == LazyInput::Fact { assert!(u.ident_copies_of(callee).is_empty()); }
            else { assert_eq!(u.ident_copies_of(callee), [host]); }
        }
        let (first, c, _) = hosts[0];
        if two {
            let d = hosts[1].1;
            assert_ne!(c.as_ident().unwrap().0, d.as_ident().unwrap().0);
            assert_eq!(u.callee_bytes(c).unwrap(), u.callee_bytes(d).unwrap());
        }
        if input == LazyInput::Inspect {
            owner::call(owner::Class::Program, || {
                let start = u.fns[first as usize].code;
                let (names, n) = crate::inspect::codever::inlined_names(&u, start, 1).unwrap();
                assert_eq!(n, 1);
                assert!(names[0].ends_with("helper::leaf"), "{names:?}");
                assert_eq!(u.fn_map.get(&leaf), None, "looking at a version must leave the callee lazy");
                assert!(u.ident_def_index.is_none());
                let s = u.fn_id(leaf.clone());
                let targets = crate::inspect::instrument::find_targets(&mut u, "helper::leaf", 1);
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].0, s);
                assert_eq!(u.resolve_callee(c).as_slot(), Some(s));
                assert_eq!(u.take_copies(s), [first]);
            });
            return;
        }
        if input == LazyInput::Demand {
            owner::call(owner::Class::Program, || {
                assert!(u.ident_lineages.has_copy(c));
                let s = u.materialize_callee(c).unwrap();
                assert!(!u.ident_lineages.has_copy(c), "the binding consumed the folded list");
                assert_eq!(u.fn_map.get(&leaf), Some(s));
                assert!(u.has_copies(s));
                assert_eq!(u.take_copies(s), [first]);
                assert!(u.ident_copies_of(c).is_empty() && u.take_copies(s).is_empty());
            });
            return;
        }
        let edit = crate::reload::Edit {
            file, path: u.prog.file_paths[file as usize].clone(), src: helper.replace("11", "17").into_bytes(),
        };
        let outcome = unsafe { crate::reload::apply(up, vec![edit]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        assert!(u.ident_def_index.is_some());
        let matches = owner::call(owner::Class::Program, || {
            if input == LazyInput::Closure { u.ident_callees_for(&[], &[file]) }
            else { u.ident_callees_for(&[def], &[]) }
        });
        for (i, &(host, callee, before)) in hosts.iter().enumerate() {
            assert!(matches.contains(&callee), "edited key missing from the index: {callee:?}");
            assert!(u.fns[host as usize].version > before, "the host in app.rs must be rebuilt");
            assert_eq!(run(host), if input == LazyInput::Fact { 11 } else { 17 ^ i as u32 });
        }
    }

    #[test]
    fn upstream_body_and_multi_crate_landings_keep_unrelated_slots() {
        isolated_test!(upstream_body_and_multi_crate_landings_keep_unrelated_slots, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        session.options.live = true;
        session.options.tier1 = true;
        let session = std::sync::Arc::new(session);
        let mut prog = Program::new(&session);
        let leaf = "#![no_std] #[inline(always)] pub fn leaf() -> u32 { 11 } pub fn sibling() -> u32 { 3 }";
        let app = "#![no_std] pub fn caller() -> u32 { dep::leaf() } pub fn other() -> u32 { 5 }";
        for (name, src) in [("dep", leaf), ("app", app)] {
            let path = std::env::temp_dir().join(format!("relax-edit-{name}-{}.rs", std::process::id()));
            std::fs::write(&path, src).unwrap();
            let deps = prog.crates.first().map(|c| vec![(c.name, 0)]).unwrap_or_default();
            prog.load_crate(name, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), deps).unwrap();
            std::fs::remove_file(path).unwrap();
        }
        prog.resolve_imports();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, 0);
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated session owns the unit until both edits finish.
        unsafe { set_runtime_unit(up); }
        let ids = owner::call(owner::Class::Program, || {
            ["leaf", "sibling", "caller", "other"].map(|name| {
                let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
                let id = u.fn_id(FnKey::Inst(d, Vec::new()));
                let (code, pc, relocs) = unsafe { compile_fn(up, id) }.unwrap();
                u.install(id, &code, &relocs, pc, 0).unwrap();
                id
            })
        });
        set_o3_only(true);
        for (n, value) in [(1, "17"), (2, "19")] {
            let before = ids.map(|id| u.fns[id as usize].version);
            let mut edits = Vec::new();
            for (id, text) in [(ids[0], leaf.replace("11", value)), (ids[3], app.replace("5", "6"))].into_iter().take(n) {
                let file = u.fns[id as usize].file;
                edits.push(crate::reload::Edit { file, path: u.prog.file_paths[file as usize].clone(), src: text.into_bytes() });
            }
            let start = std::time::Instant::now();
            let cpu = crate::first_frame::process_cpu_ns();
            let out = unsafe { crate::reload::apply_update(up, edits) };
            let cpu = crate::first_frame::process_cpu_ns().saturating_sub(cpu);
            let wall = start.elapsed().as_nanos();
            eprintln!("landing crates={n} slots={} wall_ns={wall} cpu_ns={cpu} cores={:.3}", out.names.len(), cpu as f64 / wall as f64);
            assert_eq!(out.rung, crate::reload::Rung::Patch, "{:?}", out.lines);
            // The caller embeds the edited leaf. Its copy must change too.
            assert_eq!(out.names.len(), n + 1, "{:?}", out.names);
            let changed = std::array::from_fn::<_, 4, _>(|i| u.fns[ids[i] as usize].version != before[i]);
            assert_eq!(changed, [true, false, true, n == 2]);
        }
        unsafe { clear_runtime_unit_for_test(up); }
    }

    #[test]
    fn linked_facts_and_deferred_copy_edit_rebuild_only_readers() {
        isolated_test!(linked_facts_and_deferred_copy_edit_rebuild_only_readers);
        crate::borrowck::lazy::disable_gandalf();
        let source = "#![no_std]
            pub fn leaf() -> u32 { 11 }
            pub fn unwind() -> u32 { 2 }
            pub fn capture() -> u32 { 3 }
            pub fn copied() -> u32 { 4 }
            pub fn other() -> u32 { 5 }";
        let (mut u, ids) = crate::jit::tests::unit_of("fold_edit", source, &["leaf", "unwind", "capture", "copied", "other"], true);
        let [leaf, unwind, capture, copied, other] = ids[..] else { unreachable!() };
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated session owns its runtime unit through the edit.
        unsafe { set_runtime_unit(up); }
        owner::call(owner::Class::Program, || {
            for &id in &ids {
                let (code, pc, relocs) = unsafe { compile_fn(up, id) }.unwrap();
                u.install(id, &code, &relocs, pc, 0).unwrap();
            }
            u.restore_linked_summary_deps(capture, &[], &[leaf], &[]);
            u.restore_linked_summary_deps(unwind, &[leaf], &[], &[]);
            crate::zone_alloc::slots_with(|| u.defer_copy(leaf.into(), copied));
            assert!(u.fact_deps.summaries.get().is_none() && !u.linked_copies.is_empty());
        });
        let versions = |u: &Unit| [unwind, capture, copied, other].map(|id| u.fns[id as usize].version);
        let before = versions(&u);
        let file = u.fns[leaf as usize].file;
        let edit = crate::reload::Edit {
            file, path: u.prog.file_paths[file as usize].clone(), src: source.replace("11", "17").into_bytes(),
        };
        let outcome = unsafe { crate::reload::apply(up, vec![edit]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        let after = versions(&u);
        for i in 0..3 { assert!(after[i] > before[i], "reader {i} was missed"); }
        assert_eq!(after[3], before[3]);
        assert!(u.linked_copies.is_empty() && !u.has_copies(leaf));
    }

    #[test]
    fn batched_link_edit_rebuilds_exactly_the_inlining_hosts() {
        let Some((phase, dir)) = run_o3_cache_phases(
            "jit::runtime::precompile_parallel_tests::batched_link_edit_rebuilds_exactly_the_inlining_hosts",
            "RELAX_BATCH_EDIT_PHASE", "RELAX_BATCH_EDIT_DIR", &[
                "cold", "serial", "batch", "serial_layout", "batch_layout",
            ],
        ) else { return };
        crate::borrowck::lazy::disable_gandalf();
        let source = "#![no_std]
            mod caller;
            struct Cell { value: u32 }
            #[inline(always)] fn leaf() -> u32 { Cell { value: 11 }.value as u32 }
            pub fn first(out: &mut u32) { *out = leaf(); }
            pub fn other(out: &mut u32) { *out = 5; }
            pub fn second(out: &mut u32) { *out = leaf() ^ 1; }";
        let path = dir.join("app.rs");
        if phase == "cold" {
            std::fs::write(&path, source).unwrap();
            std::fs::write(dir.join("caller.rs"), "pub fn pending(out: &mut u32) { super::first(out); }").unwrap();
        }
        let mut session = crate::Session::default();
        session.options.live = true;
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let mut prog = Program::new(&session);
        let krate = prog.load_crate("batch_edit", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, krate);
        let up = &mut *u as *mut Unit;
        unsafe { set_runtime_unit(up); }
        let cache = dir.join("cache");
        let attach = unsafe { attach_disk_cache(up, cache, krate) }.unwrap();
        let [leaf, first, other, second] = owner::call(owner::Class::Program, || {
            ["leaf", "first", "other", "second"].map(|name| crate::cache::tests::slot(&u, krate, name))
        });
        let order = [second, other, first];
        if phase == "cold" {
            for id in order {
                owner::call(owner::Class::Program, || {
                    let (code, pc, relocs) = unsafe { compile_fn(up, id) }.unwrap();
                    u.install(id, &code, &relocs, pc, 0).unwrap();
                });
                assert!(unsafe { compile_tier1(up, id) });
            }
            assert_eq!(u.copies_of(leaf).as_ref(), [first, second]);
            assert!(unsafe { flush_disk_cache(up) }.unwrap() > 0);
            return;
        }
        assert!(attach.code_stores > 0, "{attach:?}");
        let deferred = phase.starts_with("batch");
        u.defer_link_edges = deferred;
        if !deferred {
            for id in order { assert!(unsafe { try_link_cached_slot(up, id, true, owner::Class::Program) } == CacheTry::LinkedFromCache); }
        } else {
            // The first host links as a nested initializer's call, without a worker probe.
            assert!(owner::call(owner::Class::Program, || unsafe { ready_code_locked(up, second) }).is_some());
            assert!(u.has_copies(leaf) && u.fns[leaf as usize].meta().history.is_none());
            let mut batch = LinkBatch::default();
            let mut rest = &order[1..];
            while !rest.is_empty() {
                let n = unsafe { batch.link(up, rest, None, &|| true) };
                assert!(n > 0 && batch.results.iter().all(|r| r.result == CacheTry::LinkedFromCache));
                rest = &rest[n..];
            }
        }
        assert_eq!(u.stats.tier1_cached, 3);
        assert!(u.has_copies(leaf));
        assert_eq!(u.copies_of(leaf).as_ref(), [first, second]);
        let run = |id| {
            let mut out = 0u32;
            unsafe { call_jit(up, (*up).entry(id), &mut out as *mut u32 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            out
        };
        let hosts = [first, other, second];
        assert_eq!(hosts.map(run), [11, 5, 10]);
        let before = hosts.map(|id| u.fns[id as usize].version);
        let file = u.fns[leaf as usize].file;
        let path = u.prog.file_paths[file as usize].clone();
        // Only a copy of the leaf is live. A layout change must find it without a body edit.
        let layout = phase.ends_with("_layout");
        assert!(!u.fns[leaf as usize].is_compiled() && u.fns[leaf as usize].meta().rir.is_none());
        let src = if layout { source.replace("value: u32", "value: u64") } else { source.replace("value: 11", "value: 17") };
        let edit = |src: String| crate::reload::Edit { file, path: path.clone(), src: src.into_bytes() };
        // Make the replacements call the leaf, so staging removes its last copy.
        u.opt.inline = false;
        assert_eq!(!u.linked_copies.is_empty(), deferred);
        let outcome = unsafe { crate::reload::apply(up, vec![edit(src)]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        assert_eq!(outcome.beyond.layouts, layout);
        assert!(u.linked_copies.is_empty());
        assert!(!u.has_copies(leaf) && u.copies_of(leaf).is_empty());
        let changed = |u: &Unit, before: [u32; 3]| hosts.into_iter().zip(before)
            .filter_map(|(id, v)| (u.fns[id as usize].version != v).then_some(id)).collect::<Vec<_>>();
        assert_eq!(changed(&u, before), [first, second]);
        assert_eq!(hosts.map(run), if layout { [11, 5, 10] } else { [17, 5, 16] });
        if layout { return; }

        // A real patch disables further deferral. Seed one pending edge to exercise undo
        // before a fold. The caller lives outside the file rollback invalidates by version.
        let pending = owner::call(owner::Class::Program, || {
            let id = crate::cache::tests::slot(&u, krate, "pending");
            unsafe { build_rir(up, id) }.unwrap();
            assert!(!u.fns[id as usize].is_compiled() && u.fns[id as usize].meta().rir.is_some());
            if deferred { crate::zone_alloc::slots_with(|| u.defer_copy(first.into(), id)); } else { note_inlined_copy(&mut u, first, id); }
            id
        });
        let before = hosts.map(|id| u.fns[id as usize].version);
        assert_eq!(!u.linked_copies.is_empty(), deferred);
        unsafe { crate::reload::rollback(up, outcome.undo.unwrap(), "test") }.unwrap();
        assert!(u.linked_copies.is_empty());
        assert!(u.fns[pending as usize].meta().rir.is_none());
        assert_eq!(changed(&u, before), [first, second]);
        assert_eq!(hosts.map(run), [11, 5, 10]);

        // The restored code contains the old copies again. The next edit must replace
        // both hosts even when they have no guards to redirect the stale copies.
        assert!(u.has_copies(leaf));
        assert_eq!(u.copies_of(leaf).as_ref(), [first, second]);
        let before = hosts.map(|id| u.fns[id as usize].version);
        let next = edit(source.replace("value: 11", "value: 23"));
        // SAFETY: this phase still owns the unit and the previous transaction has ended.
        let outcome = unsafe { crate::reload::apply(up, vec![next]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        assert_eq!(changed(&u, before), [first, second]);
        assert_eq!(hosts.map(run), [23, 5, 22]);
    }

    #[test]
    fn precompile_errors_retain_typed_reasons() {
        assert_eq!(precompile_error("precompile_o3", 42, &crate::preempt::OwnerBusy),
            "precompile_o3 of slot 42 interrupted: owner busy");
        assert_eq!(precompile_error("precompile", 3, &"bad body"),
            "precompile of slot 3 panicked: bad body");
        assert_eq!(precompile_error("precompile_o3", None, &"bad image"), "precompile_o3 panicked: bad image");
    }

    /// Tree `p` of the fixture: a table of chained leaves (several walk rounds, a wide round
    /// through the table), trait objects, a generic over two impls and a closure. Bit operations
    /// only, so the tree reaches no std code beyond what both trees share.
    fn tree(p: &str) -> String {
        tree_n(p, 24)
    }

    fn tree_n(p: &str, leaves: usize) -> String {
        let mut s = String::new();
        for k in 0..leaves {
            let next = if k + 1 < leaves { format!("{p}_leaf{}(x ^ {k})", k + 1) } else { format!("x ^ {k}") };
            s += &format!("#[inline(never)] fn {p}_leaf{k}(x: u32) -> u32 {{ if x & 4 == 0 {{ {next} }} else {{ (x | 8) ^ {k} }} }}\n");
        }
        s += &format!("trait {p}_Tr {{ fn go(&self, x: u32) -> u32; }}\n");
        for k in 0..3 {
            s += &format!("struct {p}_S{k};\nimpl {p}_Tr for {p}_S{k} {{ #[inline(never)] fn go(&self, x: u32) -> u32 {{ {p}_leaf{}(x) ^ {k} }} }}\n", 7 * k);
        }
        s += &format!("#[inline(never)] fn {p}_gen<T: {p}_Tr>(t: &T, x: u32) -> u32 {{ t.go(x) ^ 0x55 }}\n");
        s += &format!("static {p}_TABLE: [fn(u32) -> u32; {leaves}] = [{}];\n", (0..leaves).map(|k| format!("{p}_leaf{k}")).collect::<Vec<_>>().join(", "));
        s += &format!("static {p}_OBJS: [&(dyn {p}_Tr + Sync); 3] = [&{p}_S0, &{p}_S1, &{p}_S2];\n");
        s += &format!(
            "#[inline(never)] pub fn {p}_root(x: u32) -> u32 {{
    let mut acc = x;
    let mut i = 0;
    while i < {leaves} {{ acc = {p}_TABLE[i](acc) ^ (acc & 0xf0); i += 1; }}
    let mut j = 0;
    while j < 3 {{ acc ^= {p}_OBJS[j].go(acc); j += 1; }}
    acc ^= {p}_gen(&{p}_S0, acc) ^ {p}_gen(&{p}_S2, acc);
    let mix = |y: u32| {p}_leaf3(y) ^ acc;
    mix(acc & 0xff)
}}
pub fn {p}_into(out: *mut u32) {{ unsafe {{ *out = {p}_root(0x1234) }}; }}
"
        );
        s
    }

    #[test]
    fn precompile_reaches_cold_static_thunk_outside_publish() {
        isolated_test!(precompile_reaches_cold_static_thunk_outside_publish);
        let (mut u, ids) = crate::jit::tests::unit_of("prewarm_static", "#![no_std]
            pub fn root() {} fn direct() {} fn target() {}
            static INNER: fn() = target;
            static OUTER: &fn() = &INNER;", &["root", "direct", "target"], false);
        let (root, direct, target) = (ids[0], ids[1], ids[2]);
        owner::call(owner::Class::Program, || {
            // A cache hit preplaces the images without asking for either type.
            let size = u.ptr_bytes() as u64;
            let mut value = u.entry(target);
            for name in ["INNER", "OUTER"] {
                let d = crate::cache::tests::snapshot_def(&u, 0, name);
                let addr = u.rw_data(size, size);
                u.statics.insert(d, addr);
                u.syms.insert_static_span(addr, d, size);
                let sym = u.static_sym_at(addr).unwrap();
                u.syms.initial_data.lock().unwrap().insert(sym.id, u.ptr_word(value));
                value = addr;
            }
            let mut refs = RefList::default();
            refs.sym_ref(u.static_sym_at(value).unwrap().id, &u.syms);
            refs.slot(direct, false);
            let f = &mut u.fns[root as usize];
            f.set_compiled(true);
            f.set_o3(true, Ordering::Relaxed);
            u.code.write().unwrap().attach_snapshot_deps(f.code, refs, None);
        });
        let mut walk = ReachWalk::new(&[root], true);
        // SAFETY: the isolated test owns this unit throughout the walk.
        let (frontier, already) = unsafe { walk.round(&mut *u, ReachEdges::InstalledO3) };
        assert_eq!(already, 1);
        assert_eq!(frontier, [direct, target]);

        // Make the installed root the final item in a turn. Its initializer
        // resumes outside the publish and the direct call still comes first.
        let mut roots = [u32::MAX; PRECOMPILE_PARALLEL_BATCH as usize];
        roots[0] = root;
        for edges in [ReachEdges::InstalledO3, ReachEdges::Prewarm] {
            let mut walk = ReachWalk::new(&roots, true);
            let turns = std::cell::Cell::new(0);
            let ready = || {
                assert!(!owner::is_owner());
                turns.set(turns.get() + 1);
                Ok(())
            };
            // SAFETY: the isolated test still owns the unit.
            let result = unsafe { walk.round_with(&mut *u, edges, Some(&ready)) }.unwrap();
            assert_eq!(result, (frontier.clone(), already));
            assert!(turns.get() >= 2);
            assert_eq!(walk.visited, 3);
        }
    }

    #[test]
    fn prewarm_walk_yields_inside_shared_initializer_graphs() {
        isolated_test!(prewarm_walk_yields_inside_shared_initializer_graphs);
        use crate::syms::{DataKind, SymKind};
        let (mut u, ids) = crate::jit::tests::unit_of("prewarm_graph", "#![no_std]
            pub fn root() {} fn target() {} static BYTES: &u8 = &0;", &["root", "target"], false);
        let (root, target) = (ids[0], ids[1]);
        let depth = 4 * PRECOMPILE_PARALLEL_BATCH;
        owner::call(owner::Class::Program, || {
            // The body and a preplaced static both refer to the same chain.
            let mut addr = u.entry(target);
            let mut sym = u.syms.intern(SymKind::Thunk(target), addr);
            for _ in 0..depth {
                let bytes = u.ptr_word(addr);
                addr = u.data(&bytes, bytes.len() as u64, DataKind::Relocs(vec![(0, sym)]));
                sym = u.data_sym(addr);
            }
            let mut refs = RefList::default();
            refs.sym_ref(sym.id, &u.syms);
            let d = crate::cache::tests::snapshot_def(&u, 0, "BYTES");
            let size = u.ptr_bytes() as u64;
            let base = u.rw_data(size, size);
            u.statics.insert(d, base);
            u.syms.insert_static_span(base, d, size);
            let s = u.static_sym_at(base).unwrap();
            u.syms.initial_data.lock().unwrap().insert(s.id, u.ptr_word(addr));
            refs.sym_ref(s.id, &u.syms);
            let f = &mut u.fns[root as usize];
            f.set_compiled(true);
            f.set_o3(true, Ordering::Relaxed);
            u.code.write().unwrap().attach_snapshot_deps(f.code, refs, None);
        });
        let mut walk = ReachWalk::new(&[root], true);
        let turns = std::cell::Cell::new(0);
        let ready = || { turns.set(turns.get() + 1); Ok(()) };
        // SAFETY: this test owns the pinned unit throughout every turn.
        let result = unsafe { walk.round_with(&mut *u, ReachEdges::InstalledO3, Some(&ready)) }.unwrap();
        assert_eq!(result, (vec![target], 1));
        assert_eq!(walk.seen_data.len(), depth as usize);
        assert_eq!(walk.seen_static_syms.len(), depth as usize + 2);
        assert!(turns.get() >= 2 * depth / PRECOMPILE_PARALLEL_BATCH);
    }

    #[test]
    fn prewarm_walk_yields_to_a_program_waiter_before_visiting_a_slot() {
        isolated_test!(prewarm_walk_yields_to_a_program_waiter_before_visiting_a_slot);
        let (mut u, ids) = crate::jit::tests::unit_of("prewarm_waiter", "#![no_std] pub fn root() {}", &["root"], false);
        let mut walk = ReachWalk::new(&ids, true);
        let queued = std::sync::Arc::new(AtomicBool::new(false));
        let picked = queued.clone();
        *owner::PICKED_TEST.lock().unwrap() = Some((crate::os::thread::current(), Box::new(move || {
            owner::post_queued(owner::Class::Program, || {});
            assert!(owner::program_waiting());
            picked.store(true, Ordering::Release);
        })));
        let ready = || if queued.load(Ordering::Acquire) { Err("paused".to_string()) } else { Ok(()) };
        // SAFETY: no other thread uses this test unit.
        let result = unsafe { walk.round_with(&mut *u, ReachEdges::InstalledO3, Some(&ready)) };
        assert_eq!(result.unwrap_err(), "paused");
        assert_eq!(walk.visited, 0);
        assert_eq!(walk.todo, [(ids[0], false)]);
        let resumed = unsafe { walk.round_with(&mut *u, ReachEdges::InstalledO3, Some(&|| Ok(()))) }.unwrap();
        assert_eq!(resumed, (ids, 0));
    }

    #[test]
    fn precompile_reaches_vtable_thunk_from_made_cell_alone() {
        isolated_test!(precompile_reaches_vtable_thunk_from_made_cell_alone);
        use crate::syms::{DataKind, SymKind};
        let (mut u, ids) = crate::jit::tests::unit_of("prewarm_made",
            "#![no_std] pub fn make() {} pub fn invoke() {} pub fn copied() {}", &["make", "invoke", "copied"], false);
        let (root, target, copied) = (ids[0], ids[1], ids[2]);
        owner::call(owner::Class::Program, || {
            let entry = u.entry(target);
            let thunk = u.syms.intern(SymKind::Thunk(target), entry);
            let mut bytes = [0u8; 32];
            bytes[24..].copy_from_slice(&entry.to_le_bytes());
            let addr = u.data(&bytes, 8, DataKind::Relocs(vec![(24, thunk)]));
            u.syms.set_data_name(addr, format!("{}a::S#00000000:dyn a::T#00000000:-", crate::syms::VTABLE_NAME));
            let vt = u.data_sym(addr);
            let made = u.syms.made_sym(vt);
            let mut refs = RefList::default();
            refs.sym_ref(made.id, &u.syms);
            let f = &mut u.fns[root as usize];
            f.set_compiled(true);
            f.set_o3(true, Ordering::Relaxed);
            u.code.write().unwrap().attach_snapshot_deps(f.code, refs, Some(&[copied]));
            assert!(!u.syms.is_made(vt), "enumerating the dependencies must not run the maker");
        });
        let mut walk = ReachWalk::new(&[root], true);
        // SAFETY: the isolated test owns this unit and only reads the installed references.
        let (frontier, already) = unsafe { walk.round(&mut *u, ReachEdges::InstalledO3) };
        assert_eq!(already, 1);
        assert_eq!(frontier, [target]);
        let mut walk = ReachWalk::new(&[root], true);
        // SAFETY: the isolated test still owns this unchanged unit.
        let (mut frontier, already) = unsafe { walk.round(&mut *u, ReachEdges::Prewarm) };
        assert_eq!(already, 1);
        frontier.sort_unstable();
        assert_eq!(frontier, [target, copied]);
    }

    #[test]
    fn precompile_body_starts_follow_all_versions_across_rounds() {
        let mut bodies = BodyStarts::default();
        let mut code = CodeTables::default();
        for (start, len, id) in [(10, 4, 3), (14, 8, 0), (22, 8, 3), (30, 2, u32::MAX)] {
            code.add(start, len, id, None, None, CodeKind::default(), false);
        }
        assert!(bodies.extend(5, &code, false));
        assert_eq!(bodies.get(&code, 0).collect::<Vec<_>>(), [14]);
        assert!(bodies.get(&code, 1).next().is_none());
        assert_eq!(bodies.get(&code, 3).collect::<Vec<_>>(), [10, 22]);
        assert!(bodies.get(&code, 4).next().is_none());
        code.add(32, 4, 3, None, None, CodeKind::default(), false);
        assert!(bodies.extend(5, &code, false));
        assert_eq!(bodies.get(&code, 3).collect::<Vec<_>>(), [10, 22, 32]);
        code.add(8, 2, 3, None, None, CodeKind::default(), false);
        assert!(bodies.extend(5, &code, false));
        assert_eq!(bodies.get(&code, 3).collect::<Vec<_>>(), [8, 10, 22, 32]);
        let mut code = CodeTables::default();
        code.add(8, 4, 5, None, None, CodeKind::default(), false);
        code.add(10, 4, 3, None, None, CodeKind::default(), false);
        assert!(bodies.extend(6, &code, false));
        assert!(bodies.get(&code, 0).next().is_none());
        assert_eq!(bodies.get(&code, 3).collect::<Vec<_>>(), [10]);
        assert_eq!(bodies.get(&code, 5).collect::<Vec<_>>(), [8]);
    }

    /// The same compile with one worker and with four: the same functions built (and each
    /// installed once more in the boot stats), the same result when run, no deadlock, and
    /// progress that never goes back and ends at its total. The same again when the OS refuses
    /// every worker; and once the process is ending no further slot is built.
    #[test]
    fn precompile_parallel_matches_serial_results() {
        #[cfg(any(target_vendor = "apple", all(target_os = "linux", target_arch = "x86_64")))]
        if !crate::test_child::run_alone_within(module_path!(), "precompile_parallel_matches_serial_results", 90) { return; }
        #[cfg(not(any(target_vendor = "apple", all(target_os = "linux", target_arch = "x86_64"))))]
        isolated_test!(precompile_parallel_matches_serial_results);
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let dir = std::env::temp_dir().join(format!("relax-precompile-parallel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, ["ppa", "ppb", "ppc", "ppd"].map(tree).concat()).unwrap();
        let mut session = crate::Session::default();
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "ppfix", true).unwrap();
        crate::layout::set_root_crate(krate);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };

        let into_slot = |p: &str| {
            owner::call(owner::Class::Program, || unsafe {
                let u = &mut *up;
                let path = format!("ppfix::{p}_into");
                let d = (0..u.prog.defs.len() as u32).map(DefId).find(|d| u.prog.def(*d).kind == DefKind::Fn && u.prog.def_path(*d) == path).unwrap_or_else(|| panic!("no {path}"));
                let id = u.fn_id(FnKey::Inst(d, Vec::new()));
                (id, u.entry(id))
            })
        };
        // the tree's compiled slots by name, its prefix taken out
        let compiled_of = |p: &str| -> std::collections::BTreeSet<String> {
            owner::call(owner::Class::Program, || unsafe {
                let u = &*up;
                u.fns.iter().filter(|f| f.is_compiled() && f.name().contains(&format!("{p}_"))).map(|f| f.name().replace(&format!("{p}_"), "pp_")).collect()
            })
        };
        let installs_of = |p: &str, from: u32| -> usize {
            let names: Vec<String> = owner::call(owner::Class::Program, || unsafe { (&*up).fns.iter().map(|f| f.name().to_string()).collect() });
            (from..crate::boot_stats::installs())
                .filter_map(crate::boot_stats::install)
                .filter(|i| !i.aux && names.get(i.slot as usize).is_some_and(|n| n.contains(&format!("{p}_"))))
                .count()
        };
        let run = |p: &str, workers: usize| {
            let (root, entry) = into_slot(p);
            let before = crate::boot_stats::installs();
            let reports = std::sync::Mutex::new(Vec::<(u32, u32)>::new());
            let built = unsafe { precompile_parallel_from(up, &[root], workers, false, &|done, total| reports.lock().unwrap().push((done, total))) };
            let (fresh, linked, failed) = built;
            assert_eq!(failed, None, "{workers} workers");
            assert_eq!(linked, 0, "{workers} workers: no disk cache is attached");
            let reports = reports.into_inner().unwrap();
            assert!(!reports.is_empty(), "{workers} workers: progress was reported");
            assert!(reports.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 <= w[1].1), "{workers} workers: progress never goes back: {reports:?}");
            assert!(reports.iter().all(|&(d, t)| d <= t), "{workers} workers: done never passes total: {reports:?}");
            let last = *reports.last().unwrap();
            assert_eq!(last.0, last.1, "{workers} workers: the last report is the whole: {reports:?}");
            assert!(fresh as u32 <= last.1, "{workers} workers: built {fresh} of {} found", last.1);
            let installs = installs_of(p, before);
            let mut out = 0u32;
            unsafe { call_jit(up, entry, &mut out as *mut u32 as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
            (compiled_of(p), installs, out)
        };
        let (serial, serial_installs, serial_out) = run("ppa", 1);
        let (parallel, parallel_installs, parallel_out) = run("ppb", 4);
        assert!(serial.iter().any(|n| n.contains("pp_leaf23")) && serial.iter().any(|n| n.contains("pp_gen")), "the walk reached the whole tree: {serial:?}");
        assert_eq!(serial, parallel, "the same functions built");
        assert!(serial_installs >= serial.len(), "every built function of the tree was installed ({serial_installs} installs, {} functions)", serial.len());
        assert_eq!(serial_installs, parallel_installs, "as many installs of the tree's functions");
        assert_eq!(serial_out, parallel_out, "the same result");
        let (refused, refused_installs, refused_out) = relax_base::test_points::without_workers(|| run("ppc", 4));
        assert_eq!((&refused, refused_installs, refused_out), (&serial, serial_installs, serial_out), "no worker started");

        // the process ends at the first report of a full batch
        let (root, _) = into_slot("ppd");
        let last = std::cell::Cell::new((0, 0));
        let (fresh, _, failed) = relax_base::test_points::without_workers(|| unsafe {
            precompile_parallel_from(up, &[root], 4, false, &|done, total| {
                last.set((done, total));
                if done == PRECOMPILE_PARALLEL_BATCH { crate::preempt::stop_all(); }
            })
        });
        let (done, total) = last.get();
        assert!(done == PRECOMPILE_PARALLEL_BATCH && total > done, "nothing is taken after the stop: {done} of {total}");
        assert!(failed.is_none() && fresh > 0 && fresh as u32 <= done, "what was built still counts: {fresh}, {failed:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn run_o3_cache_phases(test_path: &str, phase_env: &str, dir_env: &str, phases: &[&str]) -> Option<(String, std::path::PathBuf)> {
        if let Ok(phase) = std::env::var(phase_env) {
            let dir = std::path::PathBuf::from(std::env::var_os(dir_env).unwrap());
            return Some((phase, dir));
        }
        let dir = std::env::temp_dir().join(format!(
            "relax-o3-prewarm-{}-{}",
            test_path.rsplit("::").next().unwrap_or("test"),
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for phase in phases {
            let output = crate::test_child::output(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", test_path, "--nocapture", "--test-threads=1"])
                    .env(phase_env, phase)
                    .env(dir_env, &dir)
                    .env("MAKEPAD_CPU_CORES", "4")
                    .env("RELAX_SPEC", "0"),
            );
            assert!(
                output.status.success(),
                "{phase}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
        None
    }

    #[test]
    fn precompile_o3_parallel_flushes_and_hits_cache_warm() {
        let Some((phase, dir)) = run_o3_cache_phases(
            "jit::runtime::precompile_parallel_tests::precompile_o3_parallel_flushes_and_hits_cache_warm",
            "RELAX_O3_PREWARM_PHASE",
            "RELAX_O3_PREWARM_DIR",
            &["cold", "warm_link", "warm_prelink"],
        ) else {
            return;
        };
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let src_path = dir.join("lib.rs");
        let cache_dir = dir.join("cache_root");
        if phase == "cold" {
            std::fs::write(&src_path, tree("o3a") + "fn main() { let mut out = 0; o3a_into(&mut out); }").unwrap();
        }
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let (prog, core, krate) = crate::load_with_std(&session, src_path.to_str().unwrap(), "o3warmfix", true).unwrap();
        crate::layout::set_root_crate(krate);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };

        let attach = unsafe { attach_disk_cache(up, cache_dir.clone(), krate) }.unwrap();
        let (root, entry) = owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let d = (0..u.prog.defs.len() as u32)
                .map(DefId)
                .find(|d| u.prog.def(*d).kind == DefKind::Fn && u.prog.def_path(*d) == "o3warmfix::o3a_into")
                .expect("o3a_into");
            let id = u.fn_id(FnKey::Inst(d, Vec::new()));
            (id, u.entry(id))
        });

        let expected = 0x1234u32;
        let run_entry = || {
            let mut out = 0u32;
            unsafe { call_jit(up, entry, &mut out as *mut u32 as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
            out
        };

        match phase.as_str() {
            "cold" => {
                let progress = std::sync::Mutex::new(Vec::<PrecompileO3Progress>::new());
                let main = crate::cache::tests::slot(&u, krate, "main");
                let (report, reached) = unsafe {
                    precompile_o3_parallel(up, &[root, main], 4, &|| false, &|p| progress.lock().unwrap().push(p))
                }
                .unwrap();
                assert!(report.compiled_o3 >= 24, "cold O3 prewarm must compile tree at O3: {report:?}");
                assert_eq!(report.linked_from_cache, 0, "cold cache has zero linked hits: {report:?}");
                let snaps = progress.into_inner().unwrap();
                assert!(!snaps.is_empty(), "progress snapshots reported");
                assert!(snaps.windows(2).all(|w| w[0].done <= w[1].done && w[0].total <= w[1].total), "monotonic progress: {snaps:?}");
                let last = *snaps.last().unwrap();
                assert_eq!(last.done, last.total, "final progress done == total: {last:?}");
                // Reclaim before persistence. Deferred records must still make it into
                // the live store and the startup image.
                unsafe { reclaim_for_prewarm(up); }
                let o3_count = owner::call(owner::Class::Program, || unsafe {
                    assert!((&*up).pending_cache_records.is_empty());
                    (&*up).fns.iter().filter(|f| f.is_compiled() && f.is_o3(Ordering::Relaxed) && f.name().contains("o3a_")).count()
                });
                assert!(o3_count >= 24, "expected O3 compiled functions in tree, got {o3_count}");
                assert!(unsafe { flush_disk_cache(up) }.unwrap() > 0, "persist background O3 before the manifest rewrite");
                let flushed = unsafe { record_slots_manifest_and_flush(up, krate, &reached) }.unwrap();
                assert!(flushed.flushed > 0 && flushed.manifest_slots >= reached.len(), "flushed O3 entries + manifest: {flushed:?}");
                let out = run_entry();
                assert_ne!(out, expected);
                std::fs::write(dir.join("expected.txt"), out.to_string()).unwrap();
                // A later primary rewrite must still see the O3 bodies the first flush drained.
                unsafe { record_startup_and_flush_forced(up, krate, true) }.unwrap();
            }
            "warm_link" => {
                assert!(attach.code_stores > 0 && attach.index_entries > 0, "warm cache stores opened: {attach:?}");
                // Pause after the worker read. The live slot and next walk must
                // be unaffected, and no store stays pinned by the paused batch.
                let mut batch = LinkBatch::default();
                assert_eq!(unsafe { batch.link(up, &[root], None, &|| false) }, 0);
                assert!(batch.inputs.is_empty());
                assert!(!owner::publish(|| unsafe { (&*up).fns[root as usize].is_compiled() }));
                let (report, _) = unsafe {
                    precompile_o3_parallel(up, &[root], 4, &|| false, &|_| {})
                }
                .unwrap();
                assert!(report.linked_from_cache >= 24, "warm precompile must link from cache: {report:?}");
                assert_eq!(report.compiled_o3, 0, "warm precompile must compile zero fresh O3 slots: {report:?}");
                let want: u32 = std::fs::read_to_string(dir.join("expected.txt")).unwrap().trim().parse().unwrap();
                assert_eq!(run_entry(), want, "warm linked O3 output matches cold");
            }
            "warm_prelink" => {
                assert!(attach.manifest_valid, "startup manifest valid on warm boot");
                let pre = unsafe { prelink_crate_startup(up, krate) };
                assert!(pre.image_hit && pre.prelinked_slots >= 24, "prelinked O3 startup image: {pre:?}");
                let mut batch = LinkBatch::default();
                assert_eq!(unsafe { batch.link(up, &[root], Some(O3Work::Walk), &|| true) }, 1);
                assert!(batch.results[0].result == CacheTry::AlreadyCompiled);
                assert!(!batch.results[0].needs_build, "prelinked O3 must skip the tier-up request");
                let (report, _) = unsafe {
                    precompile_o3_parallel(up, &[root], 4, &|| false, &|_| {})
                }
                .unwrap();
                assert_eq!(report.compiled_o3, 0, "prelinked warm launch needs zero O3 recompiles: {report:?}");
                let want: u32 = std::fs::read_to_string(dir.join("expected.txt")).unwrap().trim().parse().unwrap();
                assert_eq!(run_entry(), want, "prelinked O3 output matches cold");
            }
            other => panic!("unexpected phase {other}"),
        }
    }

    #[test]
    fn precompile_o3_reuses_only_equivalent_instances() {
        isolated_test!(precompile_o3_reuses_only_equivalent_instances, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let (mut u, _) = crate::jit::tests::unit_of_session("prewarm_shapes", r#"
            #![no_std]
            pub fn unused<T>(out: &mut u64) { *out = 0x1234; }
            pub fn typed<T>(x: T) -> T { x }
        "#, &[], session);
        let up = &mut *u as *mut Unit;
        // SAFETY: this test process owns the unit throughout both walks and the call.
        unsafe { UNIT = up };
        let [[a, b], [c, d]] = owner::call(owner::Class::Program, || {
            ["unused", "typed"].map(|name| {
                let def = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
                [u.tcx.tys.u8_, u.tcx.tys.u64_].map(|ty| u.fn_id(FnKey::Inst(def, vec![ty])))
            })
        });
        assert_ne!(a, b);
        assert_ne!(c, d);
        let first = unsafe { precompile_o3_from(up, &[a, c], true) };
        assert_eq!(first.compiled_o3, 2, "{first:?}");
        let (second, reached) = unsafe { precompile_o3_parallel(up, &[b, d], 2, &|| false, &|_| {}) }.unwrap();
        assert_eq!(second.compiled_o3, 1, "{second:?}");
        assert_eq!(second.compiled_fallback, 0);
        assert!(reached.contains(&a), "keep the shared body in the manifest");
        let entry = owner::call(owner::Class::Program, || {
            assert_eq!(u.resolve_alias(b), a);
            assert_eq!(u.fns[b as usize].code_len, 0);
            assert_eq!(u.resolve_alias(d), d, "the argument and return layouts differ");
            assert!(u.fns[a as usize].is_o3(Ordering::Acquire));
            u.entry(b)
        });
        let mut value = 0u64;
        unsafe { call_jit(up, entry, &mut value as *mut u64 as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(value, 0x1234);
    }

    #[test]
    fn native_prewarm_preserves_plain_lowering_and_verdict() {
        isolated_test!(native_prewarm_preserves_plain_lowering_and_verdict, cores = 4);
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let (mut u, ids) = crate::jit::tests::unit_of_session("prewarm_plain", r#"
            #![no_std]
            pub fn write(a: &mut u64, b: &mut u64) -> u64 { *a = 1; *b = 2; *a }
            pub fn read(a: &mut u64, b: &mut u64) -> u64 { *a ^ *b }
        "#, &["write", "read"], session);
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated process owns the unit throughout both walks.
        unsafe { UNIT = up };
        CHECK_FIRST.store(true, Ordering::Relaxed);
        let roots = owner::call(owner::Class::Program, || {
            let twins = [u.plain_twin(ids[0]), u.plain_twin(ids[1])];
            for &id in &twins {
                assert!(!slot_o3_eligible(&u, id));
                assert!(native_first_o3(&mut u, id, O3Work::Walk));
            }
            u.fns[ids[0] as usize].meta_mut().patch_gen = 1;
            assert!(!native_first_o3(&mut u, twins[0], O3Work::Walk));
            u.fns[ids[0] as usize].meta_mut().patch_gen = 0;
            twins
        });
        let (report, _) = unsafe { precompile_o3_parallel(up, &roots, 2, &|| false, &|_| {}) }.unwrap();
        assert_eq!(report.compiled_o3, 2, "{report:?}");
        owner::call(owner::Class::Program, || {
            for id in roots {
                let f = &u.fns[id as usize];
                assert!(matches!(u.verdict_state(id), Verdict::Unverifiable(_)));
                assert!(f.is_compiled() && f.alias_of().is_none() && f.is_o3(Ordering::Acquire));
                assert!(f.is_unverified(Ordering::Acquire));
                assert!(f.meta().rir.as_ref().is_some_and(|r| !r.any_marked(relax_backend::rir::NOALIAS)));
            }
        });
    }

    /// A signature nobody read yet runs queries, and another thread can hold one of them. The
    /// publishes of a prewarm leave such a read to an owner call (rule I-PUB).
    #[test]
    fn prewarm_reads_no_signature_in_a_publish() {
        isolated_test!(prewarm_reads_no_signature_in_a_publish, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let (mut u, ids) = crate::jit::tests::unit_of_session("prewarm_unread", r#"
            #![no_std]
            pub fn quick(x: &mut u64) { *x = 7; }
            pub fn stuck(x: &mut u64) -> ! { loop { *x ^= 1; } }
            pub fn walked(x: &mut u64) { *x = 9; }
        "#, &["quick", "stuck", "walked"], session);
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated process owns the unit, and all workers join before it ends.
        unsafe {
            UNIT = up;
            let ready = |id: u32| {
                let FnKey::Inst(d, _) = *(&*up).fns[id as usize].key() else { panic!("no instance") };
                (&*up).tcx.fn_sig_ready(&(&*up).prog, d).is_some()
            };
            for &id in &ids {
                assert!(!ready(id), "the fixture must leave its signatures unread");
                assert_eq!(owner::publish(|| O3Work::Walk.try_wants(&*up, id)), None);
                assert_eq!(owner::publish(|| O3Work::Selected.try_wants(&*up, id)), Some(true));
                assert!(!ready(id), "a publish must not compute a signature");
            }
            // The question itself refuses to run there, whether or not it would have to wait.
            let strict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| owner::publish(|| O3Work::Walk.wants(&*up, ids[1]))));
            assert!(strict.is_err() && !ready(ids[1]));
            let class = owner::Class::Background;
            assert!(compile_o3_ahead_off_owner(up, ids[0], 2, class, O3Work::Walk).is_some());
            assert!(compile_o3_ahead_off_owner(up, ids[1], 2, class, O3Work::Walk).is_none());
            assert_eq!(owner::publish(|| ids[..2].iter().map(|&id| O3Work::Walk.try_wants(&*up, id)).collect::<Vec<_>>()), [Some(true), Some(false)]);
            let (report, _) = precompile_o3_parallel(up, &ids, 4, &|| false, &|_| {}).unwrap();
            assert_eq!((report.compiled_o3, report.compiled_fallback, report.already_compiled), (1, 1, 1), "{report:?}");
        }
    }

    #[test]
    fn prewarm_selected_o3_stops_at_the_elected_bodies() {
        isolated_test!(prewarm_selected_o3_stops_at_the_elected_bodies, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let (mut u, ids) = crate::jit::tests::unit_of_session("prewarm_selected", r#"
            #![no_std]
            #[inline(never)] pub fn later(x: &mut u64) { *x = 77; }
            pub fn root(x: &mut u64) { if *x == 0 { later(x) } }
            #[cold] pub fn other(x: &mut u64) { *x = 42; }
        "#, &["root", "later", "other"], session);
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated test owns the Unit and all workers join before return.
        unsafe {
            UNIT = up;
            let ids_to_build = vec![ids[0], ids[2], ids[0]];
            let stopped = prewarm_selected_o3(up, ids_to_build.clone(), 2, &|| Err("budget"));
            assert_eq!(stopped.unwrap_err(), "budget");
            let report = prewarm_selected_o3(up, ids_to_build, 2, &|| Ok(false)).unwrap();
            assert_eq!((report.visited, report.compiled_o3, report.compiled_fallback), (2, 2, 0));
            owner::call(owner::Class::Program, || {
                assert!(!u.fns[ids[1] as usize].is_compiled());
            });
            let (walk, reached) = precompile_o3_parallel(up, &ids[..1], 1, &|| false, &|_| {}).unwrap();
            assert!(reached.contains(&ids[1]));
            assert_eq!(walk.compiled_o3, 1);
        }
    }

    #[test]
    fn precompile_o3_installs_cold_paths_without_upgrading_them() {
        isolated_test!(precompile_o3_installs_cold_paths_without_upgrading_them, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let (mut u, ids) = crate::jit::tests::unit_of_session("prewarm_cold", r#"
            #![no_std]
            #[cold] #[inline(never)] pub fn fail(x: &mut u64) { *x = 77; }
            pub fn root(x: &mut u64) { if *x == 0 { fail(x) } }
        "#, &["root", "fail"], session);
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated process owns the unit throughout prewarming and entry.
        unsafe { UNIT = up };
        let (report, reached) = unsafe { precompile_o3_parallel(up, &ids[..1], 4, &|| false, &|_| {}) }.unwrap();
        assert_eq!((report.compiled_o3, report.compiled_fallback), (1, 1));
        assert!(reached.contains(&ids[1]));
        let entry = owner::call(owner::Class::Program, || {
            let f = &u.fns[ids[1] as usize];
            assert!(f.is_compiled() && !f.is_o3(Ordering::Acquire));
            assert_eq!(aot_opt::candidate(&u, ids[1], O3Work::Walk), Some(false));
            u.entry(ids[0])
        });
        let before = COMPILED_FNS.load(Ordering::Relaxed);
        let mut x = 0u64;
        unsafe { call_jit(up, entry, &mut x as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(x, 77);
        assert_eq!(COMPILED_FNS.load(Ordering::Relaxed), before);
    }

    #[test]
    fn precompile_o3_builds_generated_bodies() {
        isolated_test!(precompile_o3_builds_generated_bodies, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let (mut u, ids) = crate::jit::tests::unit_of_session("prewarm_generated", r#"
            #![no_std]
            pub struct Wrap(pub u64);
            pub fn write(out: &mut u64) { *out = 0x1234; }
            pub fn wrapped(out: &mut u64) { let ctor: fn(u64) -> Wrap = Wrap; *out = ctor(0x1234).0; }
        "#, &["Wrap", "write", "wrapped"], session);
        let up = &mut *u as *mut Unit;
        // SAFETY: this test process owns the unit throughout the walk and the calls.
        unsafe { UNIT = up };
        let ctor = ids[0];
        let shim = owner::call(owner::Class::Program, || {
            assert!(matches!(*u.fns[ctor as usize].key(), FnKey::Glue(GLUE_CTOR, _)));
            let FnKey::Inst(d, _) = *u.fns[ids[1] as usize].key() else { unreachable!() };
            let empty = u.fn_id(FnKey::Glue(GLUE_UNNAMED, u.tcx.tys.unit));
            assert!(!slot_o3_eligible(&u, empty));
            u.fn_id(FnKey::Shim(ShimInstance { kind: ShimKind::Reify(d, None), args: vec![] }))
        });
        let (report, _) = unsafe { precompile_o3_parallel(up, &[ctor, shim, ids[2]], 2, &|| false, &|_| {}) }.unwrap();
        assert_eq!(report.compiled_fallback, 0, "{report:?}");
        for id in [ctor, shim] {
            owner::call(owner::Class::Program, || {
                let f = &u.fns[id as usize];
                assert!(f.is_compiled() && f.is_o3(Ordering::Acquire), "{}", f.name());
            });
        }
        for id in [ids[2], shim] {
            let entry = owner::call(owner::Class::Program, || u.entry(id));
            let mut value = 0u64;
            unsafe { call_jit(up, entry, &mut value as *mut u64 as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
            assert_eq!(value, 0x1234);
        }
    }

    #[test]
    fn precompile_o3_parallel_pauses_and_matches_serial() {
        isolated_test!(precompile_o3_parallel_pauses_and_matches_serial, cores = 4);
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let dir = std::env::temp_dir().join(format!("relax-o3-pause-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        let inline = "#[inline(always)] fn folded(x: u32) -> u32 { x ^ 42 }
            pub fn folded_into(x: &mut u32) { *x = folded(*x); }
            pub fn alias_into(x: &mut u32) { *x = folded(*x); }";
        std::fs::write(&path, format!("{}{}{}{inline}", tree_n("o3s", 64), tree_n("o3q", 64), tree("o3p"))).unwrap();
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "o3pausefix", true).unwrap();
        crate::layout::set_root_crate(krate);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };

        let slot_of = |p: &str| {
            owner::call(owner::Class::Program, || unsafe {
                let u = &mut *up;
                let target = format!("o3pausefix::{p}_into");
                let d = (0..u.prog.defs.len() as u32)
                    .map(DefId)
                    .find(|d| u.prog.def(*d).kind == DefKind::Fn && u.prog.def_path(*d) == target)
                    .unwrap_or_else(|| panic!("no {target}"));
                let id = u.fn_id(FnKey::Inst(d, Vec::new()));
                (id, u.entry(id))
            })
        };

        let (root, entry) = slot_of("folded");
        let (report, reached) = unsafe { precompile_o3_parallel(up, &[root], 1, &|| false, &|_| {}) }.unwrap();
        assert_eq!(report.compiled_o3, 1);
        assert_eq!(reached, [root], "a fully inlined helper needs no standalone code");
        let before = COMPILED_FNS.load(Ordering::Relaxed);
        let mut x = 1u32;
        unsafe { call_jit(up, entry, &mut x as *mut u32 as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(x, 43);
        assert_eq!(COMPILED_FNS.load(Ordering::Relaxed), before);

        let (alias, _) = slot_of("alias");
        let mut walk = ReachWalk::new(&[alias], true);
        // SAFETY: this isolated unit is live and no worker is using it.
        let (frontier, _) = unsafe { walk.round(up, ReachEdges::InstalledO3) };
        assert_eq!(frontier, [alias]);
        assert!(walk.bodies.offsets.is_empty(), "a cold root needs no scan of resident bodies");
        let allocation = frontier.as_ptr();
        walk.revisit(frontier);
        assert_eq!(walk.frontier.as_ptr(), allocation);
        // SAFETY: the owner attaches two slots with identical bodies and signatures.
        owner::call(owner::Class::Program, || unsafe { (*up).attach_alias(alias, root) });
        let (report, reached) = unsafe { precompile_o3_parallel(up, &[alias], 1, &|| false, &|_| {}) }.unwrap();
        assert_eq!(report.already_compiled, 2);
        assert_eq!(reached, [alias, root]);

        let (root_s, entry_s) = slot_of("o3s");
        let t_serial = std::time::Instant::now();
        let (rep_s, _) = unsafe { precompile_o3_parallel(up, &[root_s], 1, &|| false, &|_| {}) }.unwrap();
        let serial_us = t_serial.elapsed().as_micros();

        let (root_q, entry_q) = slot_of("o3q");
        let t_par = std::time::Instant::now();
        let (rep_q, _) = unsafe { precompile_o3_parallel(up, &[root_q], 4, &|| false, &|_| {}) }.unwrap();
        let parallel_us = t_par.elapsed().as_micros();
        eprintln!(
            "[o3-parallel] 1w={:.2}ms ({} fns) vs 4w={:.2}ms ({} fns) speedup={:.2}x",
            serial_us as f64 / 1000.0,
            rep_s.compiled_o3,
            parallel_us as f64 / 1000.0,
            rep_q.compiled_o3,
            serial_us as f64 / parallel_us.max(1) as f64,
        );

        let (root_p, entry_p) = slot_of("o3p");
        let attempts = AtomicU64::new(0);
        let cancelled = unsafe {
            try_precompile_o3_parallel(up, &[root_p], 4, &|| {
                if attempts.fetch_add(1, Ordering::Relaxed) == 0 { Ok(true) } else { Err("cancelled while paused") }
            }, &|_| {})
        };
        assert_eq!(cancelled.unwrap_err(), "cancelled while paused");
        let paused = std::sync::Arc::new(AtomicBool::new(true));
        let paused_release = paused.clone();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            paused_release.store(false, Ordering::Release);
        });
        let pause_checks = AtomicU64::new(0);
        let (rep_p, _) = unsafe {
            precompile_o3_parallel(
                up,
                &[root_p],
                4,
                &|| {
                    pause_checks.fetch_add(1, Ordering::Relaxed);
                    paused.load(Ordering::Acquire)
                },
                &|_| {},
            )
        }
        .unwrap();
        releaser.join().unwrap();

        assert!(pause_checks.load(Ordering::Relaxed) > 0, "pause predicate was consulted");
        assert!(rep_s.compiled_o3 >= 64 && rep_q.compiled_o3 >= 64, "both compiled O3: serial={rep_s:?} parallel={rep_q:?}");
        assert_eq!(rep_s.compiled_o3, rep_q.compiled_o3, "parallel O3 count matches serial");
        assert!(rep_p.compiled_o3 >= 24, "paused parallel O3 compiled tree: {rep_p:?}");
        let mut out_s = 0u32;
        let mut out_q = 0u32;
        let mut out_p = 0u32;
        unsafe {
            call_jit(up, entry_s, &mut out_s as *mut u32 as u64).unwrap_or_else(|e| panic!("{}", e.message));
            call_jit(up, entry_q, &mut out_q as *mut u32 as u64).unwrap_or_else(|e| panic!("{}", e.message));
            call_jit(up, entry_p, &mut out_p as *mut u32 as u64).unwrap_or_else(|e| panic!("{}", e.message));
        }
        assert_eq!(out_s, out_q, "serial and parallel O3 results match");
        assert_ne!(out_p, 0, "paused parallel O3 executed cleanly");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs `f` while another thread holds the embedded writers' lock, as a flusher does through
    /// its store I/O (seconds on a big flush): a domain's crate registration and prelink go on.
    fn beside_writer<R>(f: impl FnOnce() -> R) -> R {
        let (done, finished) = std::sync::mpsc::channel();
        let (held, holding) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let writer = s.spawn(move || {
                let _io = embedded_writer();
                held.send(()).unwrap();
                finished.recv_timeout(std::time::Duration::from_secs(10)).is_ok()
            });
            holding.recv().unwrap();
            let r = f();
            let _ = done.send(());
            assert!(writer.join().unwrap(), "a domain's start waited for a writer's I/O");
            r
        })
    }

    #[test]
    fn precompile_o3_parallel_dynamic_crate_roundtrip() {
        let Some((phase, dir)) = run_o3_cache_phases(
            "jit::runtime::precompile_parallel_tests::precompile_o3_parallel_dynamic_crate_roundtrip",
            "RELAX_O3_DYN_PHASE",
            "RELAX_O3_DYN_DIR",
            &["cold", "warm"],
        ) else {
            return;
        };
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let base_path = dir.join("base.rs");
        let child_path = dir.join("child.rs");
        let cache_dir = dir.join("cache_root");
        if phase == "cold" {
            std::fs::write(&base_path, "pub fn base_main() -> u32 { 7 }\n").unwrap();
            std::fs::write(&child_path, tree("dynapp")).unwrap();
        }
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.tyck_ahead = false;
        let session = std::sync::Arc::new(session);
        let (prog, core, base_krate) = crate::load_with_std(&session, base_path.to_str().unwrap(), "base_wm", true).unwrap();
        crate::layout::set_root_crate(base_krate);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };

        unsafe { attach_disk_cache(up, cache_dir.clone(), base_krate) }.unwrap();

        // Dynamically load a child app crate into the running unit, then register it in the cache.
        let child_krate = owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let std_count = crate::std_pre_crates(&u.prog.session, u.prog.std_simd, u.prog.std_overflow_checks).len();
            let deps: Vec<_> = (0..std_count)
                .map(|k| (u.prog.syms.str(u.prog.crates[k].name).to_string(), crate::modules::Dep::Existing(k as u32)))
                .collect();
            let cfg = crate::cfg::CfgSet::host(&session, &[]);
            let nc = crate::modules::NewCrate {
                name: "dyn_child".to_string(),
                path: child_path.to_str().unwrap().to_string(),
                edition: 2021,
                cfg,
                deps,
                proc_macro: false,
            };
            crate::modules::add_crates(up, &[nc], true, None).unwrap().crates[0]
        });
        let reg = beside_writer(|| unsafe { crate::cache::register_dynamic_crate(up, child_krate) }).unwrap();
        assert!(reg.crates > child_krate as usize);

        let (root, entry) = owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let d = (0..u.prog.defs.len() as u32)
                .map(DefId)
                .find(|d| u.prog.def(*d).krate == child_krate && u.prog.def(*d).kind == DefKind::Fn && u.prog.name(*d) == "dynapp_into")
                .expect("dynapp_into");
            let id = u.fn_id(FnKey::Inst(d, Vec::new()));
            (id, u.entry(id))
        });

        let run_entry = || {
            let mut out = 0u32;
            unsafe { call_jit(up, entry, &mut out as *mut u32 as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
            out
        };

        if phase == "cold" {
            let (rep, reached) = unsafe { precompile_o3_parallel(up, &[root], 4, &|| false, &|_| {}) }.unwrap();
            assert!(rep.compiled_o3 >= 24 && rep.linked_from_cache == 0, "cold dynamic O3 prewarm: {rep:?}");
            let flushed = unsafe { record_slots_manifest_and_flush(up, child_krate, &reached) }.unwrap();
            assert!(flushed.flushed > 0 && flushed.manifest_slots >= reached.len(), "flushed dynamic child manifest: {flushed:?}");
            let out = run_entry();
            std::fs::write(dir.join("expected.txt"), out.to_string()).unwrap();
        } else {
            let pre = beside_writer(|| unsafe { prelink_crate_startup(up, child_krate) });
            assert!(pre.image_hit && pre.prelinked_slots >= 24, "warm dynamic child prelink hit: {pre:?}");
            let (rep, _) = unsafe { precompile_o3_parallel(up, &[root], 4, &|| false, &|_| {}) }.unwrap();
            assert_eq!(rep.compiled_o3, 0, "warm prelinked dynamic child compiles zero O3 slots: {rep:?}");
            let want: u32 = std::fs::read_to_string(dir.join("expected.txt")).unwrap().trim().parse().unwrap();
            assert_eq!(run_entry(), want, "warm dynamic child matches cold result");
        }
    }
}
