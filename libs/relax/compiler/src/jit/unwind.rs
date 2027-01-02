//! Faults, internal-compiler-error reports, panics and unwinding, parked compile errors and the lazy-compile entry.

use super::*;

/// Frames a fault handler records (raw return addresses, outermost last).
pub(super) const FAULT_FRAMES: usize = 64;

/// A fault the handler contained (async-signal-safe: plain data in a thread-local).
#[derive(Clone, Copy)]
pub(super) struct FaultRec {
    /// 0: none, 2: a fault (leave code 2), 3: a watchdog hang (leave code 3)
    pub(super) pending: u8,
    pub(super) kind: os::fault::Kind,
    pub(super) sig: i32,
    pub(super) pc: u64,
    pub(super) sp: u64,
    pub(super) fp: u64,
    pub(super) addr: u64,
    /// the thread's guard / const-evaluation depth at the fault (the policy reads them later)
    pub(super) guard_depth: u32,
    pub(super) const_eval_depth: u32,
    pub(super) n: usize,
    pub(super) raw: [u64; FAULT_FRAMES],
}

impl FaultRec {
    pub(super) const EMPTY: FaultRec = FaultRec { pending: 0, kind: os::fault::Kind::Other, sig: 0, pc: 0, sp: 0, fp: 0, addr: 0, guard_depth: 0, const_eval_depth: 0, n: 0, raw: [0; FAULT_FRAMES] };
}

/// Host code that may fault where its JIT caller's code would have (the sandbox's checked memory
/// helpers): a fault inside it is contained like one in JIT code. Only for code that holds no lock
/// and leaves no half-made state on any path.
pub(crate) struct FaultSafe;

impl FaultSafe {
    #[inline]
    pub(crate) fn enter() -> FaultSafe {
        FAULT_SAFE.with(|c| c.set(c.get() + 1));
        FaultSafe
    }
}

impl Drop for FaultSafe {
    #[inline]
    fn drop(&mut self) {
        FAULT_SAFE.with(|c| c.set(c.get() - 1));
    }
}

/// The frame-pointer chain from `fp`, bounded to this thread's stack above `lo`: only
/// aligned, strictly rising frame addresses inside it are read, so a corrupt chain ends the walk
/// instead of faulting (signal-safe: no allocation, no lock). Returns the count written.
pub(super) fn walk_fp_bounded(mut fp: u64, lo: u64, out: &mut [u64]) -> usize {
    let (bottom, hi) = STACK_BOUNDS.try_with(|c| c.get()).unwrap_or((0, 0));
    let lo = lo.max(bottom);
    let mut n = 0;
    while n < out.len() {
        if hi == 0 || fp & 7 != 0 || fp < lo || fp.saturating_add(16) > hi {
            break;
        }
        let ret = unsafe { *((fp + 8) as *const u64) };
        out[n] = ret;
        n += 1;
        let next = unsafe { *(fp as *const u64) };
        if next <= fp {
            break;
        }
        fp = next;
    }
    n
}

/// A fault outside JIT code: is its function a leaf JIT code called directly, with nothing of its
/// own on the stack yet (libc memcpy/memset with a bad pointer)? Such a function holds no lock and
/// leaves no state: containing the fault is as safe as in JIT code. x86_64: the return address is
/// still at [sp]. arm64: the link register returns into JIT code and the function made no frame
/// record of its own (a non-leaf stores x30 in its record, so [fp+8] would equal it).
pub(super) fn leaf_of_jit(f: &os::fault::Fault) -> bool {
    let (lo, hi) = STACK_BOUNDS.try_with(|c| c.get()).unwrap_or((0, 0));
    if hi == 0 || f.sp & 7 != 0 || f.sp.saturating_add(8) > hi {
        return false;
    }
    if cfg!(target_arch = "aarch64") {
        // arm64 reads nothing at sp: a leaf that overflowed the stack (memset zeroing its JIT caller's array, its sp
        // in the guard below the stack) is told by the link register too, and a frame record is read only inside
        // the stack. (A frame record it could not have stored there: a non-leaf faulting in its prologue has done
        // nothing yet either.)
        if f.sp < lo && !is_stack_fault(f.addr, f.sp) {
            return false;
        }
        if !in_jit_code(f.lr) {
            return false;
        }
        let own_record = f.fp & 7 == 0 && f.fp >= f.sp.max(lo) && f.fp.saturating_add(16) <= hi && unsafe { *((f.fp + 8) as *const u64) } == f.lr;
        !own_record
    } else {
        f.sp >= lo && in_jit_code(unsafe { *(f.sp as *const u64) })
    }
}

/// A bad indirect jump can lose the frame chain. These are candidate JIT return addresses,
/// nearest the interrupted sp first; bounded by the recorded stack and the report's frame count.
pub(super) fn scan_jit_stack(f: &os::fault::Fault, out: &mut [u64]) -> usize {
    let (lo, hi) = STACK_BOUNDS.try_with(|c| c.get()).unwrap_or((0, 0));
    if f.sp < lo || f.sp >= hi || f.sp & 7 != 0 { return 0; }
    let mut n = 0;
    if !out.is_empty() && in_jit_code(f.lr.wrapping_sub(1)) {
        out[n] = f.lr;
        n += 1;
    }
    let mut p = f.sp;
    while n < out.len() && p.saturating_add(8) <= hi {
        let ret = unsafe { (p as *const u64).read() };
        if in_jit_code(ret.wrapping_sub(1)) {
            out[n] = ret;
            n += 1;
        }
        p += 8;
    }
    n
}

/// A fault report line built on the stack (fault handlers: no allocation, no lock).
pub(super) struct RawLine {
    pub(super) buf: [u8; 1024],
    pub(super) n: usize,
}

impl RawLine {
    pub(super) fn new() -> RawLine {
        RawLine { buf: [0; 1024], n: 0 }
    }
    pub(super) fn put(&mut self, b: &[u8]) -> &mut RawLine {
        let k = b.len().min(self.buf.len() - self.n);
        self.buf[self.n..self.n + k].copy_from_slice(&b[..k]);
        self.n += k;
        self
    }
    pub(super) fn hex(&mut self, v: u64) -> &mut RawLine {
        let mut h = [0u8; 18];
        h[0] = b'0';
        h[1] = b'x';
        let digits = (16 - (v.leading_zeros() as usize / 4)).max(1);
        for i in 0..digits {
            let d = ((v >> (4 * (digits - 1 - i))) & 15) as u8;
            h[2 + i] = if d < 10 { b'0' + d } else { b'a' + d - 10 };
        }
        self.put(&h[..2 + digits])
    }
    pub(super) fn dec(&mut self, v: u64) -> &mut RawLine {
        let mut d = [0u8; 20];
        let mut i = d.len();
        let mut v = v;
        loop {
            i -= 1;
            d[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.put(&d[i..])
    }
    /// The pc map and the identity registry are owner data. In a signal
    /// handler we can list candidates from the protected code table alone.
    fn inline_idents(&mut self, inlined: &[Callee]) {
        let mut first = true;
        for (lin, id) in inlined.iter().filter_map(|c| c.as_ident()) {
            if self.buf.len() - self.n < b", inline candidates: ident#126:16777215 ...\n".len() {
                self.put(b" ...");
                break;
            }
            if first {
                self.put(b", inline candidates:");
                first = false;
            }
            self.put(b" ident#").dec(lin as u64).put(b":").dec(id as u64);
        }
    }

    pub(super) fn flush(&mut self) {
        self.put(b"\n");
        os::fault::raw_stderr(&self.buf[..self.n]);
        self.n = 0;
    }
}

#[test]
fn raw_inline_ids_use_only_the_frame_buffer() {
    let mut line = RawLine::new();
    let last = Callee::try_from_ident(126, 0x00ff_ffff).unwrap();
    let mixed = [Callee::from_slot(3), Callee::try_from_ident(0, 0).unwrap(), Callee::NO_SLOT, last];
    line.inline_idents(&mixed);
    assert_eq!(&line.buf[..line.n], b", inline candidates: ident#0:0 ident#126:16777215");
    line.inline_idents(&[last; 128]);
    assert!(line.n < line.buf.len() && line.buf[..line.n].ends_with(b" ..."));
}

/// A watchdog's interrupt in JIT code between a wait's enter and leave: back at the recovery point
/// the thread has its chunks again (the monitor leaves them alone) and waits for nothing.
#[test]
fn a_hang_inside_an_announced_wait_ends_it() {
    use crate::zone_alloc::domain::{densify_all, enter, symbol, DomainHeap};
    isolated_test!(a_hang_inside_an_announced_wait_ends_it);
    crate::borrowck::lazy::disable_gandalf();
    let source = r#"#![no_std]
        extern "C" { fn __relax_wait_enter(kind: u32, addr: usize, holder: usize); }
        pub fn hang(entered: *mut usize) { unsafe { __relax_wait_enter(8, 0, 0); *entered = 1; } loop {} }
    "#;
    let (mut u, ids) = crate::jit::tests::unit_of("hang_in_wait", source, &["hang"], false);
    let (up, entry) = (&mut *u as *mut Unit, u.entry(ids[0]));
    let heap = unsafe { DomainHeap::new(None, (0, 0)) }.unwrap();
    // SAFETY: the entries `symbol` names have these signatures; each block is freed once, with its layout
    unsafe {
        UNIT = up;
        let alloc: extern "C" fn(usize, usize) -> *mut u8 = std::mem::transmute(symbol(b"relax_alloc").unwrap());
        let dealloc: extern "C" fn(*mut u8, usize, usize) = std::mem::transmute(symbol(b"relax_dealloc").unwrap());
        enter(&*heap);
        let mut blocks: Vec<usize> = (0..6000).map(|_| alloc(200, 8) as usize).collect();
        let freed = blocks.split_off(3000);
        let mut entered: usize = 0;
        watchdog(50);
        let hung = call_jit_nested(up, entry, &mut entered as *mut usize as u64);
        watchdog_done();
        assert_eq!(entered, 1, "the hang reached the announced wait before the watchdog fired");
        assert_eq!(hung.err().map(|p| p.kind).as_deref(), Some("hang"));
        std::thread::spawn(move || {
            freed.into_iter().for_each(|p| dealloc(p as *mut u8, 200, 8));
            densify_all(0);
        })
        .join()
        .unwrap();
        let pending = heap.states()[27];
        assert!(pending >= 3000 * 200, "the monitor left the frees to the running owner: {pending}");
        assert!(crate::waits::of(crate::waits::me()).is_none(), "the thread waits for nothing");
        blocks.into_iter().for_each(|p| dealloc(p as *mut u8, 200, 8));
        enter(std::ptr::null());
    }
}

/// Names address `a` into `l` from a fault handler: JIT code (its fn, slot, the code version's
/// tier, origin, number and install time, the offset; a slot's thunk / lazy stub), the unit's
/// areas, the compiler or burst arena, the faulting thread's stack, else the host image and
/// symbol (dladdr: the process is ending, and the raw line with every number was written
/// before). No allocation; the code tables only through try_read (the faulting thread may hold
/// them).
pub(super) unsafe fn raw_name(l: &mut RawLine, a: u64, sp: u64) {
    if a == 0 {
        l.put(b"null");
        return;
    }
    if !cur_unit().is_null() {
        let u = &*cur_unit();
        if in_jit_code(a) {
            let Ok(t) = u.code.try_read() else {
                l.put(b"JIT code (code tables busy)");
                return;
            };
            if let Some((start, len, id)) = t.entry_at(a) {
                let k = t.kind_of(start);
                l.put(b"JIT ");
                if (id as usize) < u.fns.len() {
                    let name = u.fns[id as usize].name().as_bytes();
                    l.put(&name[..name.len().min(300)]);
                }
                l.put(b" +").hex(a - start).put(b" (slot ").dec(id as u64).put(b", ").put(k.tier_name().as_bytes()).put(b" ").put(k.origin_name().as_bytes());
                if t.slot_at(a) != Some(id) {
                    l.put(b", replaced body");
                }
                // which of the slot's bodies, and when it went in (CodeTables::code_label's words)
                if let Some((v, of, ms)) = t.version_of(start) {
                    let frac = (ms % 1000) as u64;
                    l.put(b", v").dec(v as u64).put(b" of ").dec(of as u64).put(b", tiered at t=").dec((ms / 1000) as u64).put(b".");
                    l.put(if frac < 10 { &b"00"[..] } else if frac < 100 { &b"0"[..] } else { &b""[..] }).dec(frac).put(b" s");
                }
                l.put(b", code ").hex(start).put(b"+").hex(len as u64).put(b")");
                if let Some(inlined) = t.inlined_at(start) { l.inline_idents(inlined); }
                return;
            }
            if let Some(id) = t.entry_pad_at(a).filter(|&id| (id as usize) < u.fns.len()) {
                let name = u.fns[id as usize].name().as_bytes();
                l.put(b"JIT entry pad of slot ").dec(id as u64).put(b" ").put(&name[..name.len().min(300)]);
                return;
            }
            drop(t);
            for (kind, what) in [(0usize, &b"JIT thunk of slot "[..]), (1, &b"JIT lazy stub of slot "[..])] {
                if let Some((id, off)) = u.slots.find(kind, a).filter(|(id, _)| (*id as usize) < u.fns.len()) {
                    let name = u.fns[id as usize].name().as_bytes();
                    l.put(what).dec(id as u64).put(b" ").put(&name[..name.len().min(300)]).put(b" +").hex(off);
                    return;
                }
            }
            if let Some((id, start, marked)) = u.entry_thunk_at(a).filter(|e| (e.0 as usize) < u.fns.len()) {
                let name = u.fns[id as usize].name().as_bytes();
                l.put(if marked { &b"JIT entry mark of slot "[..] } else { &b"JIT entry thunk of slot "[..] }).dec(id as u64).put(b" ").put(&name[..name.len().min(300)]).put(b" +").hex(a - start);
                return;
            }
            l.put(b"JIT code memory, no fn body (glue)");
            return;
        }
        #[cfg(target_vendor = "apple")]
        if let Some([exec, ro, rw, syms, end]) = unit_areas() {
            for (lo, hi, what) in [(exec, ro, &b"the unit's code reservation"[..]), (ro, rw, b"the unit's read-only data"), (rw, syms, b"the unit's statics"), (syms, end, b"the unit's symbol table")] {
                if a >= lo && a < hi {
                    l.put(what).put(b" +").hex(a - lo);
                    return;
                }
            }
        }
    }
    if crate::zone_alloc::compiler_owns(a as *const u8) {
        l.put(b"the compiler arena");
        return;
    }
    if crate::zone_alloc::burst_owns(a as *const u8) {
        l.put(b"the burst (scratch) arena");
        return;
    }
    let (lo, hi) = STACK_BOUNDS.try_with(|c| c.get()).unwrap_or((0, 0));
    if hi != 0 && a >= lo && a < hi {
        l.put(b"this thread's stack");
        if a < sp {
            l.put(b" below sp");
        }
        return;
    }
    match os::proc::image_at_raw(a) {
        Some((image, base, sym, sym_at)) => {
            l.put(b"host ");
            if !sym.is_empty() {
                l.put(&sym[..sym.len().min(300)]).put(b"+").hex(a - sym_at).put(b" ");
            }
            l.put(b"(").put(image).put(b"+").hex(a - base).put(b")");
        }
        None => {
            l.put(b"no image (heap or unmapped)");
        }
    }
}

/// A fault that ends the process (or a nested one), from the fault handler with no allocation:
/// The fault's numbers reach stderr before stack reads, then candidate return addresses and
/// their names (raw_name: the JIT fn and its code version, glue, unit areas, host symbols).
pub(super) fn raw_report(f: &os::fault::Fault, what: &str) {
    let mut raw = [0u64; 16];
    // Print the header before touching the interrupted stack or naming any address.
    raw_fault_line(f, what, &[], false);
    let scanned = !in_jit_code(f.pc);
    let k = if scanned { scan_jit_stack(f, &mut raw) } else { walk_fp_bounded(f.fp, f.sp, &mut raw) };
    raw_report_frames(f, &raw[..k], scanned);
    // In host code the scan finds the JIT frames only; the native callers are what names the fault.
    if scanned {
        let mut native = [0u64; 16];
        let n = walk_fp_bounded(f.fp, f.sp, &mut native);
        let mut l = RawLine::new();
        for r in &native[..n] {
            l.put(b"relax:   called by ");
            unsafe { raw_name(&mut l, r.wrapping_sub(1), f.sp) };
            l.flush();
        }
    }
}

pub(super) fn raw_fault_line(f: &os::fault::Fault, what: &str, raw: &[u64], scanned: bool) {
    let mut l = RawLine::new();
    l.put(b"relax: ").put(what.as_bytes());
    if cfg!(windows) { l.put(b" (exception ").hex(f.sig as u32 as u64); }
    else { l.put(b" (signal ").dec(f.sig as u64); }
    l.put(b") on thread ").hex(os::thread::current());
    l.put(b" pc ").hex(f.pc).put(b" addr ").hex(f.addr).put(b" sp ").hex(f.sp).put(b" fp ").hex(f.fp).put(b" lr ").hex(f.lr).put(b" frames");
    if scanned { l.put(b" (stack scan, candidates)"); }
    for r in raw {
        l.put(b" ").hex(*r);
    }
    l.flush();
}

/// Also used after recovery: the interrupted stack has already been unwound there.
pub(super) fn raw_report_frames(f: &os::fault::Fault, raw: &[u64], scanned: bool) {
    let mut l = RawLine::new();
    l.put(b"relax:   frames");
    if scanned { l.put(b" (stack scan, candidates)"); }
    for r in &raw[..raw.len().min(16)] { l.put(b" ").hex(*r); }
    l.flush();
    unsafe {
        let kind: &[u8] = match f.kind {
            os::fault::Kind::Segv | os::fault::Kind::Bus if is_stack_fault(f.addr, f.sp) => b"stack overflow",
            os::fault::Kind::Segv => b"segfault",
            os::fault::Kind::Bus => b"bus error",
            os::fault::Kind::Ill => b"illegal instruction",
            os::fault::Kind::Fpe => b"arithmetic fault",
            os::fault::Kind::Trap => b"trap",
            _ => b"signal",
        };
        l.put(b"relax:   ").put(kind).put(b" at pc in ");
        raw_name(&mut l, f.pc, f.sp);
        l.flush();
        if f.addr != f.pc {
            l.put(b"relax:   address ").hex(f.addr).put(b" in ");
            raw_name(&mut l, f.addr, f.sp);
            l.flush();
        }
        if f.lr != 0 {
            l.put(b"relax:   lr in ");
            raw_name(&mut l, f.lr, f.sp);
            l.flush();
        }
        for (i, r) in raw.iter().enumerate() {
            l.put(b"relax:   frame ").dec(i as u64).put(b" ").hex(*r).put(b" in ");
            raw_name(&mut l, r.wrapping_sub(1), f.sp);
            l.flush();
        }
    }
}

/// The watchdog's signal reached a thread with no kick counted for it, and the program has no
/// handler of its own for it: the process ends by its default action. Said first, with what the
/// kick count knows (os::thread::kick_counts), and the program's disposition (signal context).
#[cfg(unix)]
pub(crate) fn raw_not_a_kick(sig: i32) {
    let (pending, freed, ended, on_the_way) = os::thread::kick_counts();
    let mut name = [0u8; 64];
    let n = os::thread::own_name(&mut name);
    let mut l = RawLine::new();
    l.put(b"relax: signal ").dec(sig as u64).put(b", the JIT's kick signal, reached thread `").put(&name[..n.min(64)]).put(b"` (").hex(os::thread::current()).put(b") with no kick counted for it: the process ends by it. Kicks counted on threads now ").dec(pending);
    l.put(b", entries given back with kicks counted ").dec(freed).put(b", kicks counted on threads that ended ").dec(ended).put(b", kicks sent and not taken ").dec(on_the_way);
    l.flush();
    raw_no_handler(sig);
}

/// os/fault.rs `fatal_signal`'s report (from a signal handler: no allocation, no lock): the
/// signal, the thread and what it was doing, the stack the fault came on and its room (`alt`: the
/// thread's signal stack), the frames.
/// Why a fault the host passes on finds no program handler behind the host's: what the program
/// set for the signal (none, or its handler and how many changes the entry saw) against what the
/// kernel and the host's chain hold.
#[cfg(unix)]
pub(super) fn raw_no_handler(sig: i32) {
    let (h, domain, changes) = os::progsig::program_disposition(sig);
    let kernel = os::progsig::kernel_handler(sig);
    let mut l = RawLine::new();
    l.put(b"relax:   signal ").dec(sig as u64).put(b": ");
    // a relax that is itself another relax's program (relax-compiler's tests under the JIT): its
    // sigaction is that relax's emulation, so "the kernel" below is its own entry there
    if cfg!(relax) {
        l.put(b"(this relax runs as a program under another relax: what it calls the kernel's is its entry in that relax's emulation) ");
    }
    if h == 0 {
        l.put(b"the program set no handler");
    } else {
        l.put(b"the program's handler ").hex(h as u64).put(b" (domain ").hex(domain).put(b")");
    }
    l.put(b", its entry changed ").dec(changes as u64).put(b" time(s); the kernel runs ");
    if kernel == os::fault::host_handler() {
        l.put(b"this relax's handler ");
    }
    l.hex(kernel as u64);
    l.put(b", this relax's chain holds ").hex(os::fault::chained_handler(sig) as u64).put(b" (its trampoline is ").hex(os::progsig::trampoline_addr() as u64).put(b")");
    l.flush();
}

#[cfg(unix)]
pub(crate) fn raw_fatal_signal(f: &os::fault::Fault, why: &str, alt: (u64, u64)) {
    let mut l = RawLine::new();
    l.put(b"relax: fatal signal ").dec(f.sig as u64).put(b" on thread ").hex(os::thread::current());
    let mut name = [0u8; 64];
    let n = os::thread::own_name(&mut name);
    if n > 0 {
        l.put(b" `").put(&name[..n]).put(b"`");
    }
    l.put(b" pc ").hex(f.pc).put(b" addr ").hex(f.addr).put(b" sp ").hex(f.sp).put(b": ").put(why.as_bytes());
    l.flush();
    l.put(b"relax:   ");
    match os::progsig::thread_class() {
        Some((0, _)) => {
            l.put(b"a program thread, outside any compile");
        }
        Some((depth, slot)) => {
            l.put(b"a program thread at compile depth ").dec(depth as u64).put(b", in the compile of slot ").dec(slot as u64);
            let u = cur_unit();
            let fns = if u.is_null() { None } else { Some(unsafe { &(*u).fns }) };
            if let Some(fns) = fns.filter(|fns| (slot as usize) < fns.len()) {
                let fname = fns[slot as usize].name().as_bytes();
                l.put(b" `").put(&fname[..fname.len().min(300)]).put(b"`");
            }
        }
        None if owner::is_owner() => {
            l.put(b"the compiler's owner (a host thread)");
        }
        None => {
            l.put(b"a thread with no program state (the host's, or one a native library started)");
        }
    }
    l.flush();
    l.put(b"relax:   the fault came on ");
    let sp = f.sp;
    if alt.1 != 0 && sp >= alt.0 && sp < alt.1 {
        l.put(b"the signal stack, ").dec(sp - alt.0).put(b" bytes left");
    } else if alt.1 != 0 && sp < alt.0 && alt.0 - sp <= 1 << 16 {
        l.put(b"the signal stack's guard, ").dec(alt.0 - sp).put(b" bytes below it (an overflow)");
    } else {
        match crate::stack::stack_of(sp as usize) {
            Some((what, left)) => {
                l.put(what.as_bytes()).put(b", ").dec(left as u64).put(b" bytes left");
            }
            None => {
                l.put(b"a stack the JIT did not make or read");
            }
        }
    }
    l.flush();
    let mut raw = [0u64; 16];
    let k = walk_fp_bounded(f.fp, f.sp, &mut raw);
    raw_report_frames(f, &raw[..k], false);
}

/// Our fault handlers back on top if a library of the program replaced them (it stays chained
/// for signals that are not faults in JIT code). macOS; elsewhere nothing yet.
pub fn reassert_signals() {
    os::fault::reassert();
}

/// The calling thread moved to or from a program stack (relax_base::stack::on_program_stack):
/// the stack bounds cached per thread (fault reports, frame walks, heap samples) are read again.
pub(crate) fn program_stack_changed() {
    let _ = STACK_BOUNDS.try_with(|c| if c.get().1 != 0 { c.set(os::fault::stack_bounds_of_self()) });
    crate::inspect::heap::stack_changed();
}

/// Gives the calling thread its fault stack (once), so a stack overflow in JIT code on a thread
/// the program started is still reported. Called on the thread's first lazy compile /
/// thread-local block and from the fault handler.
pub(crate) fn ensure_altstack() {
    // (none once the thread's thread-locals are gone: its exit)
    if ALTSTACK.try_with(|a| a.0.get() != 0 || { a.0.set(1); false }).unwrap_or(true) {
        return;
    }
    STACK_BOUNDS.with(|c| c.set(os::fault::stack_bounds_of_self()));
    // (the stack check's bounds too: read here, not first inside a signal handler)
    crate::stack::note_thread_stack();
    let sp = os::fault::this_thread();
    let _ = ALTSTACK.try_with(|a| a.0.set(sp.max(1)));
}

pub(super) struct AltStack(pub(super) std::cell::Cell<u64>);

impl Drop for AltStack {
    fn drop(&mut self) {
        // (no kick reaches the thread from here)
        #[cfg(unix)]
        os::thread::kicks_done();
        let sp = self.0.get();
        if sp > 1 {
            os::fault::this_thread_done(sp);
        }
    }
}

/// A build on this thread: the panic hook stays silent for its panics (this thread only).
pub(super) struct IceScope;

impl IceScope {
    pub(super) fn enter() -> IceScope {
        let _ = ICE_SCOPE.try_with(|c| c.set(c.get() + 1));
        IceScope
    }
}

impl Drop for IceScope {
    fn drop(&mut self) {
        let _ = ICE_SCOPE.try_with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// " (at src/file.rs:line)" of the last panic caught inside the compiler, once.
/// A fatal message raised without a source position (a constant that exhausts static memory)
/// gets the position of the item being evaluated, as every other diagnostic carries one.
pub(super) fn positioned_fatal(u: &Unit, id: u32, msg: &str) -> String {
    if msg.starts_with("E0080: tried to allocate") {
        if let FnKey::Inst(d, _) = u.fns[id as usize].key() {
            let def = u.prog.def(*d);
            let lo = u.prog.files[def.file as usize].ast.item(def.item).lo;
            u.tcx.dcx.report(relax_types::next_solver::fulfill::ObligationCause { span: lo, body_id: *d }, msg.to_string());
        }
    }
    msg.to_string()
}

/// A build of slot `id` that failed inside the compiler (`ice`: its internal error). A run checks a
/// body before it runs but not the items around it, so an impl rustc rejects -- E0046 (a trait that
/// gained a required item before its impl in another crate did), E0053 (a signature), E0119 (an
/// overlap), E0277 (an unmet supertrait) -- makes the build fail where it resolves through that impl.
/// Before the internal error is reported, the item checks of the crates the build is of (its fn's
/// crate and those of the types in its arguments, not the sysroot: check.rs item_errors) run: their
/// errors are the build's compile error, as a body's errors are. With none, `ice` stands. Only a
/// failed build pays for it.
#[cold]
pub(super) unsafe fn build_failure(up: *mut Unit, id: u32, ice: String) -> String {
    use std::collections::HashSet;

    fn type_crates(u: &Unit, ty: TyId, seen: &mut HashSet<TyId>, crates: &mut Vec<u32>) {
        if !seen.insert(ty) { return; }
        let tys = &u.tcx.tys;
        let args = match *tys.kind(ty) {
            TyKind::Adt(d, args, _) | TyKind::FnDef(d, args, _) => {
                crates.push(u.prog.def(d).krate);
                args
            }
            TyKind::Dyn(principal, args, bindings, _, _, _, autos) => {
                if principal != crate::program::NO_DEF && !tys.list(autos).contains(&principal) {
                    crates.push(u.prog.def(principal).krate);
                }
                for &(_, value, _) in tys.list(bindings) { type_crates(u, value, seen, crates); }
                args
            }
            TyKind::Tuple(args) => args,
            TyKind::Ref(_, t, _) | TyKind::Ptr(_, t) | TyKind::Slice(t) | TyKind::Array(t, _) => {
                return type_crates(u, t, seen, crates);
            }
            TyKind::FnPtr(params, ret, _, _) => {
                type_crates(u, ret, seen, crates);
                params
            }
            TyKind::Alias(_, alias) => alias.args,
            _ => return,
        };
        for &t in tys.list(args) { type_crates(u, t, seen, crates); }
    }

    let u = &*up;
    let errors = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut crates = Vec::new();
        let mut slots = HashSet::new();
        let mut slot = id;
        while (slot as usize) < u.fns.len() && slots.insert(slot) {
            let args: &[TyId] = match u.fns[slot as usize].key() {
                FnKey::Inst(d, args) => {
                    crates.push(u.prog.def(*d).krate);
                    args
                }
                FnKey::Shim(shim) => &shim.args,
                FnKey::Glue(GLUE_UNNAMED, _) => break,
                FnKey::Glue(_, ty) => std::slice::from_ref(ty),
                FnKey::Closure(file, _, parent) => {
                    crates.extend(u.prog.file_crate.get(*file as usize).copied());
                    slot = *parent;
                    continue;
                }
                FnKey::Sandbox(base) | FnKey::Plain(base) | FnKey::Ctfe(base) => {
                    slot = *base;
                    continue;
                }
            };
            let mut seen = HashSet::new();
            for &ty in args { type_crates(u, ty, &mut seen, &mut crates); }
            break;
        }
        crates.sort_unstable();
        crates.dedup();
        crates.retain(|&k| !crate::check::std_crate(&u.prog, k));
        if crates.is_empty() { return Vec::new(); }
        crate::check::item_errors(&u.prog, &u.tcx, &crates)
    }));
    match errors {
        Ok(errors) if !errors.is_empty() => errors.join("\n"),
        _ => ice,
    }
}

pub fn take_ice_location() -> String {
    ICE_LOC.try_with(|c| std::mem::take(&mut *c.borrow_mut())).unwrap_or_default()
}

/// Where the panic a build caught happened: the owner's record of a request's panic
/// (take_ice_location), else this thread's last panic position (lifeline, recorded by the hook
/// inside an IceScope too); "" when neither has one.
pub(super) fn ice_location() -> String {
    let loc = take_ice_location();
    if !loc.is_empty() { return loc; }
    let at = crate::lifeline::panic_at();
    if at.is_empty() { String::new() } else { format!(" (at {at})") }
}

/// A fault at or just below the stack pointer: the stack's guard page was hit (frames
/// over a page probe their pages in order, so the guard is always touched first).
pub(super) fn is_stack_fault(fault: u64, sp: u64) -> bool {
    fault < sp.wrapping_add(4096) && fault.wrapping_add(1 << 20) >= sp
}

/// RELAX_ABORT_HOLD (os/fault.rs, tests/abort_heap's held case): every lock an abort's
/// report of unit `up` could wait for, taken and kept while `then` runs, as a thread stuck in a
/// corrupt heap would keep them.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(crate) fn hold_report_locks(up: *mut Unit, then: impl FnOnce()) {
    let u = unsafe { &*up };
    let _frames = FRAMES.lock().unwrap_or_else(|e| e.into_inner());
    let _poisoned = POISONED.lock().unwrap_or_else(|e| e.into_inner());
    let _sites = u.sites.lock().unwrap_or_else(|e| e.into_inner());
    let _code = u.code.write().unwrap_or_else(|e| e.into_inner());
    then();
}

/// The poisoned-state note, when a fault was contained earlier.
pub fn poisoned_note() -> Option<String> {
    POISONED.lock().ok().and_then(|g| g.clone())
}

/// A hardware fault in JIT code with a recovery point, at the recovery point after the handler
/// contained it (normal context; `guard_depth` / `const_eval_depth` as they were at the fault).
/// Returns true when the process must end: the report is printed and the caller ends the
/// process by the fault's signal (os::fault::die_by: exit status 128 + signal, as a rustc
/// build's would). Otherwise
/// the fault is contained (the caller resumes at the recovery point) and the process is marked
/// poisoned.
pub(crate) unsafe fn fault_policy(label: &str, info: &PanicInfo, guard_depth: u32, const_eval_depth: u32) -> bool {
    let u = &*cur_unit();
    let tname = os::thread::name(os::thread::current());
    let at = owner::call(owner::Class::Job, || info.frames.first().and_then(|f| u.pc_to_src(*f).map(|(id, loc)| (id, loc, u.code.read().unwrap_or_else(|e| e.into_inner()).code_label(*f)))).map(|(id, loc, code)| format!("{} ({}; {})", u.display_name(id), loc, code)).unwrap_or_else(|| { let pc = info.frames.first().copied().unwrap_or(0); match crate::inspect::symbols::host_symbol(pc) { Some((name, image, 0)) => format!("{:#x} (host {}, {})", pc, name, image), Some((name, image, off)) => format!("{:#x} (host {}+{:#x}, {})", pc, name, off, image), None => format!("{:#x}", pc) } }));
    // a fault while a constant is evaluated in a check (a null or dangling dereference, a stack
    // overflow from unbounded recursion, an abort): the evaluation fails, which rustc reports
    // as E0080 (the interpreter rejects the same accesses); the initializer's caller reports it.
    // In `makepad run` it can only be a miscompile (or a generated const): the crash report stays
    if const_eval_depth > 0 && u.prog.session.options.const_fuel {
        return false;
    }
    // a guarded run-time module call (std::relax::guard): the fault is contained to the call
    // and reported; the caller marks the module failed
    if guard_depth > 0 {
        eprintln!("relax: {} ({}, address {:#x}) inside a guarded module call on thread '{}' at {}: contained, the call returns an error", info.kind, label, info.fault_addr, tname, at);
        return false;
    }
    // a confined build script's run (sandbox/script.rs): its own fault ends it as a crash ends a
    // script; any other is Relax's, with the report
    if let Some((script, note)) = owner::call(owner::Class::Job, || crate::sandbox::script::fault_note(u, info)) {
        eprintln!("{note}");
        if script {
            return true;
        }
    }
    crate::harness::live::fault(cur_unit(), info);
    // (a fault in an app domain is that domain's crash: the others go on)
    if FAULTS_FATAL.load(Ordering::Relaxed) && !crate::domain::in_app_domain() {
        let r = owner::call(owner::Class::Job, || u.report(info));
        eprintln!("relax: {} ({}, address {:#x}) in program code on thread '{}' at {}: the process ends (the fault may be the program's or a Relax miscompile; a crash report follows)\n  report: {}", info.kind, label, info.fault_addr, tname, at, r);
        return true;
    }
    let note = crate::zone_alloc::kept_with(|| format!("state may be corrupt after a {} at {:#x} on thread '{}' in {} (the frames it unwound ran no cleanups); restart recommended", info.kind, info.fault_addr, tname, at));
    eprintln!("relax: POISONED: {}", note);
    // the instructions around the fault in the live process (asm at= shows the slot's installed body)
    if let Some(pc) = info.frames.first().copied() {
        let t = u.code.read().unwrap_or_else(|e| e.into_inner());
        if let (Some(slot), Some((start, _, _))) = (t.slot_at(pc), t.entry_at(pc)) {
            eprintln!("  code: {tool} inspect {} asm @{} at={}  (the faulting instruction and its neighbours)", std::process::id(), slot, pc - start, tool = crate::tool_name());
        }
    }
    if let Ok(mut g) = POISONED.lock() {
        if g.is_none() {
            *g = Some(note);
        }
    }
    false
}

pub(super) unsafe fn fatal_report(f: &os::fault::Fault) -> ! {
    // first the signal-safe lines: the full report below allocates and is a unit call
    raw_report(f, "fault in JIT code on a thread without a recovery point (or at the recovery entry)");
    let frames = collect_frames(f.fp, f.pc, false);
    let kind = if is_stack_fault(f.addr, f.sp) { "stack overflow" } else { "fault" };
    let info = PanicInfo { kind: kind.to_string(), message: format!("{} at {:#x}", f.label(), f.addr), site: u64::MAX, frames, fault_addr: f.addr, location: String::new() };
    crate::inspect::flightrec::fault_dump(&format!("{} {}", kind, info.message));
    let unit_here = cur_unit() as usize; // the calling thread's unit (the closure runs on the owner)
    let r = owner::call(owner::Class::Job, || (&*(unit_here as *mut Unit)).report(&info));
    eprintln!("relax: fault on a thread without a recovery point, aborting\n  report: {}", r);
    std::process::abort()
}

/// This thread's recovery context (stable address for the thread's lifetime).
pub(super) fn ctx_ptr() -> *mut u64 {
    CTX.with(|c| c.get() as *mut u64)
}

/// What `leave` returns when the run ended under the thread (`end_on_fault`).
pub(super) const LEAVE_RUN_ENDED: u64 = 4;

/// The kind of the `PanicInfo` a `call_jit` returns with when the run ended under it: no failure,
/// nothing to report, the thread is on its way out.
pub(crate) const RUN_ENDED_KIND: &str = "run ended";

/// The native frames runs' ends abandoned so far, by name, and how many times.
pub(crate) fn abandoned_frames() -> Vec<(String, u32)> {
    ABANDONED_FRAMES.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The run ended under this thread (back at a recovery point, in normal context): names any native
/// frame the fault's walk found among the ones left behind. The return into the entry glue is none:
/// the glue is code of the ended run (`Unit::end_code`) that keeps running. `app_call`: the frames
/// next to the glue are its own, on the way to the callback (`app_call_body` and the caller's
/// thunk, frames of their own where a build makes no tail calls of them: relax issue 180).
pub(super) fn note_abandoned_frames(app_call: bool) {
    let (raw, mut n, glue) = END_WALK.with(|w| unsafe { let w = &mut *w.get(); let v = (w.0, w.1, w.2); w.1 = 0; w.2 = false; v });
    if glue {
        n -= 1;
    }
    // (code that the ended run shares with others is its own here)
    let of_run = |ret: u64| crate::stale::in_ended_run(ret) || slab_load::in_resident_code(ret);
    while app_call && n > 0 && !of_run(raw[n - 1]) {
        n -= 1;
    }
    // (the names outlive this thread's domain and its heap, also while they are made)
    let _k = crate::zone_alloc::kept();
    for (i, &ret) in raw[..n].iter().enumerate() {
        if of_run(ret) || (i == 0 && delivery_not_begun(ret)) {
            continue;
        }
        let name = match os::proc::image_at_raw(ret) {
            Some((_, base, sym, _)) => format!("{} (image+{:#x})", String::from_utf8_lossy(sym), ret - base),
            None => format!("{ret:#x}"),
        };
        let mut a = ABANDONED_FRAMES.lock().unwrap_or_else(|e| e.into_inner());
        match a.iter_mut().find(|x| x.0 == name) {
            Some(x) => x.1 += 1,
            None => a.push((name, 1)),
        }
    }
}

/// Where a fault stopped is the first instruction of the signal trampoline: the kernel delivered
/// the fault on top of a delivery it had only set up. Darwin delivers the lowest-numbered pending
/// signal first, so a run's end kick (SIGEMT, 7) that is pending as the fetch of the ended code
/// faults (SIGBUS, 10) is set up first, and the SIGBUS comes in at its trampoline's entry. That
/// delivery has run nothing and holds nothing: no frame is left there. (Linux takes the
/// synchronous signal first.)
#[cfg(target_vendor = "apple")]
pub(super) fn delivery_not_begun(pc: u64) -> bool {
    matches!(os::proc::image_at_raw(pc), Some((_, _, sym, start)) if start == pc && sym == b"_sigtramp")
}

#[cfg(not(target_vendor = "apple"))]
pub(super) fn delivery_not_begun(_pc: u64) -> bool {
    false
}

rt_fn! {
pub(super) leaf fn app_call_body(call: *mut (unsafe extern "C" fn(*mut u8), *mut u8)) {
    unsafe { ((*call).0)((*call).1) }
}
}

/// The threads that came in through `app_call`, for a run's end to reach a wait they are in.
pub(super) struct AppCaller {
    /// its `os::thread::kick` handle; 0: a free place
    pub(super) thread: AtomicU64,
    pub(super) waiting: std::sync::atomic::AtomicUsize,
    /// In a call: the domain block it is in + 1 (0: not in a call).
    pub(super) in_call: AtomicU64,
}

pub(super) struct AppCallerPlace(pub(super) std::cell::Cell<*const AppCaller>);

impl Drop for AppCallerPlace {
    fn drop(&mut self) {
        let place = self.0.get();
        if !place.is_null() {
            let _g = APP_CALLERS_KICK.lock().unwrap_or_else(|e| e.into_inner());
            unsafe { &*place }.thread.store(0, Ordering::Release);
        }
    }
}

/// The calling thread's place (null: the table is full, a run's end will not reach its waits).
pub(super) fn app_caller() -> *const AppCaller {
    APP_CALLER.try_with(|p| {
        if p.0.get().is_null() {
            let me = os::thread::current();
            if let Some(c) = APP_CALLERS.iter().find(|c| c.thread.compare_exchange(0, me, Ordering::AcqRel, Ordering::Relaxed).is_ok()) {
                c.waiting.store(os::thread::waiting_cell(), Ordering::Release);
                p.0.set(c);
            }
        }
        p.0.get()
    }).unwrap_or(std::ptr::null())
}

/// Whether a thread is in an `app_call` in the domain whose block is `base`.
pub(crate) fn has_app_caller(base: u64) -> bool {
    APP_CALLERS.iter().any(|c| c.in_call.load(Ordering::Acquire) == base + 1)
}

/// A run's end: kicks the threads in an `app_call`.
pub(crate) fn kick_app_callers() {
    let me = os::thread::current();
    let _g = APP_CALLERS_KICK.lock().unwrap_or_else(|e| e.into_inner());
    for c in APP_CALLERS.iter() {
        let at = c.in_call.load(Ordering::Acquire);
        let t = c.thread.load(Ordering::Acquire);
        if at != 0 && t != 0 && t != me {
            os::thread::end_kick(t, c.waiting.load(Ordering::Acquire));
        }
    }
}

/// Native code calls JIT code through this, whatever thread it is on (`relax_api::app_call`).
/// `thunk(data)` runs under a recovery point of its own: false when the run ended under it, and all
/// the caller's frames go on from here with what they hold. On a thread in no domain the call is
/// the run's app's: its statics, its heap (a thread a scope put in a domain stays in that one).
/// Dispatch within the domain takes no lock and allocates nothing. A panic in the callback is
/// the abort of any `extern "C"` callback.
pub fn app_call(thunk: unsafe extern "C" fn(*mut u8), data: *mut u8) -> bool {
    app_call_scoped(None, thunk, data)
}

/// With an explicit scope, call in the block owner's domain. Dispatch on a thread already in
/// that domain takes no lock and allocates nothing. Switching domains takes the arenas' chunk
/// locks briefly on entry and return, as a cross-domain free does. A new JIT thread also needs
/// its initial TLS block. Without an explicit scope, use `app_call`'s run-domain rule.
pub(crate) fn app_call_scoped(scope: Option<u64>, thunk: unsafe extern "C" fn(*mut u8), data: *mut u8) -> bool {
    let enter = APP_ENTER.load(Ordering::Acquire);
    let _kept = crate::zone_alloc::kept();
    if scope.is_none() { fresh_thread(); }
    unsafe {
        if enter == 0 {
            if scope.is_some() { return false; }
            thunk(data);
            return true;
        }
        let scoped = if let Some(scope) = scope {
            let Some(saved) = crate::domain::enter_foreign_scope(scope, true) else { return false };
            saved
        } else {
            let b = tls_block_if_any();
            let here = if b == 0 { 0 } else { *(b as *const u64) };
            let none = here == 0 || here == crate::domain::default_base();
            crate::domain::foreign_enter(if none { crate::domain::run_scope() } else { 0 })
        };
        let ok = recovered_call(enter, thunk, data);
        crate::domain::foreign_leave(scoped);
        ok
    }
}

/// `thunk(data)` through the program's `enter` under a recovery point of its own, in the domain the
/// thread is in: false when the run ended under it (`app_call`, `guarded`).
pub(super) unsafe fn recovered_call(enter: u64, thunk: unsafe extern "C" fn(*mut u8), data: *mut u8) -> bool {
    let e = END_CTX.with(|c| c.get() as *mut u64);
    let saved = [*e, *e.add(1)];
    let over = APP_CALL_OVER.with(|o| o.replace(*ctx_ptr()));
    let place = app_caller();
    let was = if place.is_null() { 0 } else { (*place).in_call.swap(*(tls_block() as *const u64) + 1, Ordering::AcqRel) };
    let mut call = (thunk, data);
    // the thread's fault-safe depth, as call_jit_inner keeps it: a fault this recovery point
    // takes (end_on_fault: the run ending, a stale window) resumes here past any guard's drop,
    // and the native frames below go on (a leaked depth would contain their host faults)
    let safe_depth = FAULT_SAFE.try_with(|c| c.get()).unwrap_or(0);
    let image = ImageState::here();
    let enter: rt_fn_ty!(fn(u64, u64, *mut u64) -> u64) = std::mem::transmute(enter as usize);
    let r = enter(app_call_body as *const () as usize as u64, &mut call as *mut _ as u64, e);
    let _ = FAULT_SAFE.try_with(|c| c.set(safe_depth));
    if r != 0 { image.put_back(); }
    if !place.is_null() {
        (*place).in_call.store(was, Ordering::Release);
    }
    APP_CALL_OVER.with(|o| o.set(over));
    *e = saved[0];
    *e.add(1) = saved[1];
    if r == LEAVE_RUN_ENDED {
        note_abandoned_frames(true);
    }
    r != LEAVE_RUN_ENDED
}

/// `f`, host code that calls into the program (an inspect query, a service's open or close, a
/// domain's wake), under a recovery point of its own, as [`app_call`]: None when the run ended under
/// it (a run's end kicks its wait, and it leaves the ended code) or had ended when it came. Without
/// one, such a call stayed in the ended code for good with what its host frames held: an inspect
/// request's run gate, and the restart never finished (an inspect `text` asked as an aichat
/// restarted in place, 11-08). It runs in the domain the caller put the thread in
/// (`domain_callback`): `app_call`'s own entry would meet the thread as new again after a run's end
/// and free the block that domain_callback made for the call (the process died at a second
/// relaunch, 11-09).
pub(crate) fn guarded<R, F: FnOnce() -> R>(f: F) -> Option<R> {
    struct Call<F, R> {
        f: Option<F>,
        r: Option<R>,
    }
    unsafe extern "C" fn thunk<R, F: FnOnce() -> R>(p: *mut u8) {
        // SAFETY: `p` is the `Call` below, alive for the whole `app_call`
        let call = unsafe { &mut *(p as *mut Call<F, R>) };
        if let Some(f) = call.f.take() {
            call.r = Some(f());
        }
    }
    let mut call = Call { f: Some(f), r: None };
    let enter = APP_ENTER.load(Ordering::Acquire);
    // (JIT code and the runtime it calls run in the kept phase)
    let _kept = crate::zone_alloc::kept();
    let p = &mut call as *mut Call<F, R> as *mut u8;
    // SAFETY: `p` lives across the call; `enter` is a program's entry glue (or none yet)
    let ok = unsafe {
        if enter == 0 {
            thunk::<R, F>(p);
            true
        } else {
            recovered_call(enter, thunk::<R, F>, p)
        }
    };
    if ok { call.r } else { None }
}

/// Runs a program thread's body `f(arg)`, Relax's ABI, under the thread's last recovery point. It
/// comes back when the body returned or the run ended under the thread (true): its JIT frames are
/// gone either way and it can leave through the native frames around it.
pub(crate) fn run_thread_body(enter: u64, f: u64, arg: u64) -> bool {
    let e = END_CTX.with(|c| c.get() as *mut u64);
    let image = ImageState::here();
    let r = unsafe {
        let enter: rt_fn_ty!(fn(u64, u64, *mut u64) -> u64) = std::mem::transmute(enter as usize);
        let r = enter(f, arg, e);
        *e = 0;
        *e.add(1) = 0;
        // the body's frames are gone: no fault-safe guard of theirs is open (a fault this point
        // took resumed here past its drop)
        let _ = FAULT_SAFE.try_with(|c| c.set(0));
        r
    };
    if r != 0 { image.put_back(); }
    let ended = r == LEAVE_RUN_ENDED;
    if ended {
        note_abandoned_frames(false);
    }
    ended
}

pub(super) fn keep_leave(glue: &[u8], leave: usize) {
    if ENDED_LEAVE.load(Ordering::Acquire) != 0 {
        return;
    }
    const SIZE: usize = 1 << 16;
    let base = os::mem::reserve(SIZE, 0);
    os::mem::commit(base, SIZE);
    unsafe { os::mem::write_code(base, glue) };
    if ENDED_LEAVE.compare_exchange(0, base + leave as u64, Ordering::AcqRel, Ordering::Relaxed).is_err() {
        os::mem::release(base, SIZE, 0);
    }
}

/// A fetch from the code of a run that ended, on this thread: it leaves for its nearest recovery
/// point through `ENDED_LEAVE`. No report, no policy, nothing of the program runs. A thread
/// with none (native code called into the ended run) stays here for good: no frame of a caller this
/// runtime does not know can be left, and the host must stop such a caller before a run ends. Its
/// stack stays intact, the run's end names it as a thread that called in.
pub(super) unsafe fn end_on_fault(f: &os::fault::Fault) -> os::fault::Action {
    let ctx = ctx_ptr();
    let target = if *ctx != 0 && *ctx != APP_CALL_OVER.with(|o| o.get()) { ctx } else { END_CTX.with(|c| c.get() as *mut u64) };
    if *target == 0 {
        crate::domain::note_called_into_ended_run(f.pc);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    let limit = *target;
    let _ = END_WALK.try_with(|w| {
        let w = &mut *w.get();
        // (where it stopped, when that is native code: a fault in a native call)
        w.0[0] = f.pc;
        let (mut fp, mut n) = (f.fp, 1);
        while n < w.0.len() && fp & 7 == 0 && fp >= f.sp && fp.checked_add(16).is_some_and(|e| e <= limit) {
            w.0[n] = *((fp + 8) as *const u64);
            n += 1;
            let next = *(fp as *const u64);
            if next <= fp {
                break;
            }
            fp = next;
        }
        w.1 = n;
        // `enter` keeps its frame record ENTER_FRAME above the recovery point it saves
        w.2 = n > 1 && fp == limit + x64::ENTER_FRAME as u64;
    });
    os::fault::Action::Resume { pc: ENDED_LEAVE.load(Ordering::Acquire), a0: target as u64, a1: LEAVE_RUN_ENDED }
}

/// A kick of a thread whose run ended (`Unit::end_code`) while other units still run the code it
/// shares with them, which therefore goes on executing. Without this a wait there that goes on after
/// EINTR keeps the thread for good. In that code it leaves as from a fault. A native call it is in
/// finishes first, as ever: its way back there is turned into the ended code, and it leaves by that fault.
/// Only a word that is such a way back is written: one of a whole walk from the frame that runs up to
/// the entry, by the frame records, or where native code keeps none (x86_64) by its unwind tables. Any
/// other word may be the callee's data, whatever its value. A stack that tells nothing now (a
/// prologue, tables being written) is asked again by the next kick.
/// Signal context: it reads and writes the thread's own stack alone, and waits for nothing.
unsafe fn leave_shared_code(f: &os::fault::Fault) -> Option<os::fault::Action> {
    let u = cur_unit();
    if u.is_null() || !(*u).code_ended.load(Ordering::Acquire) || !crate::domain::current_is_ending() { return None; }
    let ctx = ctx_ptr();
    let target = if *ctx != 0 && *ctx != APP_CALL_OVER.with(|o| o.get()) { ctx } else { END_CTX.with(|c| c.get() as *mut u64) };
    let limit = *target;
    let (lo, hi) = STACK_BOUNDS.try_with(|c| c.get()).unwrap_or((0, 0));
    if limit == 0 || limit > hi || f.sp < lo || f.sp > limit { return None; }
    let shared = |ret: u64| slab_load::in_resident_code(ret.wrapping_sub(1));
    // An arm64 system call stub has its way back in the link register alone, and holds nothing.
    // (the instruction before is on the page that runs)
    let stub = || cfg!(target_arch = "aarch64") && shared(f.lr) && f.pc & 3 == 0 && f.pc & 0xfff != 0
        && *((f.pc - 4) as *const u32) & 0xffe0_001f == 0xd400_0001;
    if slab_load::in_resident_code(f.pc) || stub() { return Some(end_on_fault(f)); }
    // (an arm64 function keeps its caller's record wherever it likes in its own frame, and makes one)
    if !NATIVE_TABLES {
        turn_recorded_ways_back(f.sp, f.fp, limit, (*u).glue_end, shared);
        return None;
    }
    let tables = match (*u).code.try_read() {
        Ok(t) => t,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    let distance = |ret| tables.slab_frame_distance(ret);
    turn_walked_ways_back(Frame { pc: f.pc, sp: f.sp, fp: f.fp }, limit, (*u).glue_end, shared, |at, top| caller_frame(at, top, f.sp, limit, &distance));
    None
}

/// Native code has unwind tables that a signal handler can step by, and keeps no frame records.
const NATIVE_TABLES: bool = cfg!(all(target_arch = "x86_64", any(target_os = "linux", windows)));

/// Makes the ways back into `shared` code that the stack [sp, limit) of a thread holds lead to `to`:
/// in the frame records from `fp` on, if they go all the way up to the entry's.
///
/// # Safety
/// The words are the calling thread's stack, or one that nothing else uses.
unsafe fn turn_recorded_ways_back(sp: u64, fp: u64, limit: u64, to: u64, shared: impl Fn(u64) -> bool) {
    // `enter` has its own record there, below which every frame of this entry is
    let entry = limit + x64::ENTER_FRAME as u64;
    let mut at = fp;
    while at != entry {
        if at & 7 != 0 || at < sp || at.checked_add(16).is_none_or(|e| e > limit) { return; }
        let next = *(at as *const u64);
        if next <= at { return; }
        at = next;
    }
    let mut at = fp;
    while at != entry {
        let ret = (at + 8) as *mut u64;
        if shared(*ret) { *ret = to; }
        at = *(at as *const u64);
    }
}

/// A frame of a walk: where it runs, or where its call comes back to, and its stack and frame
/// pointers there.
#[derive(Clone, Copy)]
struct Frame { pc: u64, sp: u64, fp: u64 }

/// As [`turn_recorded_ways_back`], from the frame `from` that runs, by `caller` (true: the frame it is
/// given is that one): each way back is the word right below the stack pointer of the frame it
/// leads to. Nothing is written unless every step up to the entry's own frame is there.
///
/// # Safety
/// As there, and `caller` steps within that stack.
unsafe fn turn_walked_ways_back(from: Frame, limit: u64, to: u64, shared: impl Fn(u64) -> bool, caller: impl Fn(Frame, bool) -> Option<Frame>) {
    // where `enter` is at its call
    let entry = (limit, limit + x64::ENTER_FRAME as u64);
    let walk = |turn: bool| {
        let (mut at, mut top) = (from, true);
        while (at.sp, at.fp) != entry {
            let Some(next) = caller(at, top).filter(|n| n.sp & 7 == 0 && n.sp > at.sp && n.sp <= limit) else { return false };
            let way = (next.sp - 8) as *mut u64;
            if next.sp - 8 < from.sp || *way != next.pc { return false; }
            if turn && shared(next.pc) { *way = to; }
            (at, top) = (next, false);
        }
        true
    };
    if walk(false) { walk(true); }
}

/// The frame that `at` returns to: of JIT code by its record, where `distance` (of a slab's frame, by
/// its return address) agrees, of native code by its module's unwind tables. None: not proven. It
/// reads the stack [lo, limit) alone, and allocates and locks nothing.
///
/// # Safety
/// The span is the calling thread's stack.
#[cfg(all(target_arch = "x86_64", any(target_os = "linux", windows)))]
unsafe fn caller_frame(at: Frame, top: bool, lo: u64, limit: u64, distance: &dyn Fn(u64) -> Option<u64>) -> Option<Frame> {
    use crate::inspect::{cfi, threads::host_jit_code};
    let read = |p: u64| (p & 7 == 0 && p >= lo && p.checked_add(8).is_some_and(|e| e <= limit)).then(|| unsafe { *(p as *const u64) });
    let look = if top { at.pc } else { at.pc.wrapping_sub(1) };
    if in_jit_code(look) || host_jit_code(look) {
        if !top && distance(at.pc).is_some_and(|d| at.sp.checked_add(d) != Some(at.fp)) { return None; }
        return Some(Frame { pc: read(at.fp.checked_add(8)?)?, sp: at.fp.checked_add(16)?, fp: read(at.fp)? });
    }
    // (0 would be a frame pointer that is not known, which the step then looks for)
    let mut r = cfi::Regs { rip: at.pc, rsp: at.sp, rbp: at.fp.max(1), ..Default::default() };
    (cfi::step(&mut r, top, &read) == cfi::Step::Done).then_some(Frame { pc: r.rip, sp: r.rsp, fp: r.rbp })
}

#[cfg(not(all(target_arch = "x86_64", any(target_os = "linux", windows))))]
unsafe fn caller_frame(_at: Frame, _top: bool, _lo: u64, _limit: u64, _distance: &dyn Fn(u64) -> Option<u64>) -> Option<Frame> { None }

/// The calling thread of a run that is ending, in a host call with nothing of the host's held: it
/// leaves the run from here, as [`end_on_fault`] has a thread do that faulted.
///
/// # Safety
/// Every native frame of the thread above its way out is cut off.
pub(crate) unsafe fn leave_ended_run() -> ! {
    // (a panic that the thread was in ends with the run)
    CLEANING.with(|c| c.set(0));
    UNWINDING.with(|c| c.set(false));
    let ctx = ctx_ptr();
    let target = if *ctx != 0 && *ctx != APP_CALL_OVER.with(|o| o.get()) { ctx } else { END_CTX.with(|c| c.get() as *mut u64) };
    if *target == 0 {
        crate::domain::note_called_into_ended_run(0);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    let leave: extern "C" fn(u64, u64) -> ! = std::mem::transmute(ENDED_LEAVE.load(Ordering::Acquire) as usize);
    leave(target as u64, LEAVE_RUN_ENDED)
}

pub(crate) fn has_end_ctx() -> bool {
    END_CTX.with(|c| unsafe { *(c.get() as *const u64) != 0 })
}

#[derive(Clone)]
pub struct PanicInfo {
    pub kind: String,
    pub message: String,
    pub site: u64,
    pub frames: Vec<u64>,
    pub fault_addr: u64,
    /// "file:line:col" when the panic did not come from a compiler-known site
    pub location: String,
}

// ---------------------------------------------------------------- unwinding
//
// A panic unwinds the JIT frames between it and the thread's recovery point (catch_unwind,
// the thread's start, `makepad test`'s per-test entry), running each frame's cleanup pad as
// rustc does (drops of the live locals and temporaries: MIR cleanup blocks, the Itanium
// unwinder's two phases folded into one walk, as panic=unwind with no catch filter needs).
// The walk starts from the register block the panic trampoline stored (frame pointer, return
// address, callee-saved registers); for each frame the code's unwind trailer
// (rir::unwind_info_words) names its landing stub for the call it is in, or where its
// prologue saved the caller's callee-saved registers. A landing stub runs with the frame's
// fp, sp and callee-saved registers restored; its pad ends in Term::Resume, which comes back
// here (rt_resume_unwind) and walks on from that frame. Past the last JIT frame the stack is
// cut back to the recovery point as before.

#[cfg(target_arch = "aarch64")]
pub(crate) const REG_WORDS: usize = 36;

#[cfg(not(target_arch = "aarch64"))]
pub(crate) const REG_WORDS: usize = 13;

/// Index of caller-saved register `r` in the register block (as the call it was stored at
/// began: arm64 x0..x15; x86_64 rdi, rsi, rdx, rcx, r8, r9).
#[cfg(target_arch = "aarch64")]
pub(crate) fn call_reg_slot(r: u32) -> Option<usize> {
    (r < 16).then_some(20 + r as usize)
}

#[cfg(not(target_arch = "aarch64"))]
pub(crate) fn call_reg_slot(r: u32) -> Option<usize> {
    match r {
        7 => Some(7),
        6 => Some(8),
        2 => Some(9),
        1 => Some(10),
        8 => Some(11),
        9 => Some(12),
        _ => None,
    }
}

/// Index of callee-saved register `r` (a trailer entry) in the register block.
#[cfg(target_arch = "aarch64")]
pub(crate) fn reg_slot(r: u32) -> Option<usize> {
    match r {
        19..=28 => Some(2 + (r - 19) as usize),
        0x108..=0x10f => Some(12 + (r - 0x108) as usize),
        _ => None,
    }
}

#[cfg(not(target_arch = "aarch64"))]
pub(crate) fn reg_slot(r: u32) -> Option<usize> {
    match r {
        3 => Some(2),
        12..=15 => Some(3 + (r - 12) as usize),
        _ => None,
    }
}

/// A panic from JIT code (panic trampoline): the report as `raise` makes it, then the frames'
/// cleanup pads run on the way to the recovery point.
pub(super) fn raise_unwinding(kind: &str, message: String, site: u64, regs: *const u64) -> ! {
    raise_unwinding_from(kind, message, site, regs, regs as u64 + BLOCK_CALLER_SP)
}

/// `raise_unwinding` for a register block that is not where its trampoline put it: `sp` is its
/// frame's.
fn raise_unwinding_from(kind: &str, message: String, site: u64, regs: *const u64, sp: u64) -> ! {
    let (rbp, ret) = unsafe { (*regs, *regs.add(1)) };
    let ctx = unsafe { *ctx_ptr() };
    if ctx != 0 && CLEANING.with(|c| c.get()) == ctx && CLEANING_TWIN.with(|c| c.get()) {
        // a sandboxed module's cleanup panicked: a panic of its own, or a stop (its fuel ran out
        // there, its shadow stack overflowed). rustc aborts the process there, and a module must
        // not end its host: the module's call ends instead. The walk is cut at the module's
        // edge: its frames' remaining cleanups are skipped, as the abort skips them, and the
        // host's frames unwind as for any panic of the module's.
        CLEANING.with(|c| c.set(0));
        CUT.with(|c| c.set(true));
        UNWINDING.with(|c| c.set(true));
        raise_with(kind, format!("{message} (in a sandboxed module's cleanup: its remaining cleanups were skipped)"), site, 0, rbp, ret, regs, sp)
    }
    if ctx != 0 && CLEANING.with(|c| c.get()) == ctx {
        let frames = collect_frames(rbp, ret, true);
        let location = PANIC_LOC.with(|l| std::mem::take(&mut *l.borrow_mut()));
        let info = PanicInfo { kind: kind.to_string(), message, site, frames, fault_addr: 0, location };
        let unit_here = cur_unit() as usize; // the calling thread's unit (the closure runs on the owner)
        let r = owner::call(owner::Class::Job, || unsafe { (&*(unit_here as *mut Unit)).report(&info) });
        eprintln!("relax: panic in a destructor during cleanup: {}\n  thread caused non-unwinding panic. aborting.\n  report: {}", info.message, r);
        std::process::abort();
    }
    UNWINDING.with(|c| c.set(true));
    raise_with(kind, message, site, 0, rbp, ret, regs, sp)
}

rt_fn! {
/// Term::Resume (through the panic trampoline): the frame's cleanup pad is done; unwinding
/// goes on with its caller.
#[allow(clippy::too_many_arguments)]
pub(super) fn rt_resume_unwind(_a0: u64, _a1: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, regs: *const u64, _a7: u64) {
    CLEANING.with(|c| c.set(0));
    unsafe { unwind_walk(regs, regs as u64 + BLOCK_CALLER_SP) }
}
}

/// The sp of the frame a panic trampoline's register block describes, at its call: the block's
/// address plus this (arm64: the block is below the caller's sp; x86-64: below the return
/// address the call pushed, and the frame's sp is above that).
#[cfg(target_arch = "aarch64")]
pub(super) const BLOCK_CALLER_SP: u64 = 288;

#[cfg(not(target_arch = "aarch64"))]
pub(super) const BLOCK_CALLER_SP: u64 = 13 * 8 + 8;

/// Walks the JIT frames from the register block `regs` (copied: it lives in the trampoline's
/// stack area, which a landing cuts away) of the frame with `sp` at its call to the first frame
/// whose current call has a landing stub, and continues there. Past the last JIT frame: a frame of native code between
/// it and the recovery point (rustc's code that called a JIT callback, through a provided
/// crate's op) unwinds as rustc's panics do, raised there (native_raise); else the walk leaves
/// to the recovery point.
pub(super) unsafe fn unwind_walk(regs: *const u64, mut sp: u64) -> ! {
    // (a lazy compile that failed inside a wait panics there: the pads below are program code)
    crate::inspect::wait_abandoned();
    let mut r = [0u64; REG_WORDS];
    std::ptr::copy_nonoverlapping(regs, r.as_mut_ptr(), REG_WORDS);
    let u = &*cur_unit();
    let tables = u.code.read().unwrap_or_else(|e| e.into_inner());
    let mut target: Option<(u64, u64, u64)> = None;
    let mut native = None;
    // a walk cut at a module's edge (raise_unwinding): twins' frames are walked past up to the
    // first frame of host code
    let mut cut = CUT.with(|c| c.replace(false));
    let mut twin_landing = false;
    for _ in 0..100_000 {
        let (fp, ret) = (r[0], r[1]);
        // the threaded interpreter's call boundary: a frame with a landing that hands the unwind
        // to the interpreter (it runs the interpreted frames' cleanups, then resumes here)
        let boundary = relax_codegen::interp::unwind_boundary(ret);
        let pc = ret.wrapping_sub(1);
        let entry = tables.entry_at(pc);
        if boundary.is_none() && entry.is_none() {
            // native code called the frame below (its frame pointer register is that code's own:
            // rustc keeps none on x86-64). Below the recovery point (`enter` saved the sp of its
            // own call, so its frame is not), its frames are between the panic and the point
            // that catches it.
            if cfg!(unix) && ret != 0 && sp < *ctx_ptr() && in_loader_image(ret) {
                native = Some(sp);
            }
            break;
        }
        if fp == 0 || fp & 7 != 0 {
            break;
        }
        if let Some((land_pc, sp_below)) = boundary {
            target = Some((fp, fp - sp_below, land_pc));
            break;
        }
        let Some((start, _, _)) = entry else { break };
        let base = tables.function_base(start, pc);
        let image_info;
        let info = match tables.unwind_at(base) {
            Some(i) => i,
            // Every pool body and split part owns its unwind, and a slab's body has a row in its
            // slab. A missing entry must never send a pool panic through the v1 decoder.
            None => match tables.slab_frame_at(pc).or_else(|| if u.immutable_dispatch() { None } else { tables.image_unwind_at(base) }) {
                Some(i) => {
                    image_info = i;
                    &image_info
                }
                None => break,
            },
        };
        let off = (ret - base) as u32;
        let twin = tables.is_twin(start);
        cut &= twin;
        // a twin's landing is walked past when the walk is cut, or when the module's call has
        // spent its fuel: the cleanup's first block would stop it again, a panic in its cleanup
        if !(twin && (cut || crate::sandbox::fuel_spent())) {
            if let Some(&(_, stub)) = info.pads.iter().find(|p| p.0 == off) {
                target = Some((fp, fp - info.sp_off as u64, base + stub as u64));
                twin_landing = twin;
                break;
            }
        }
        // this frame has no cleanup here: the caller's callee-saved registers come back from
        // where the prologue saved them, then the caller's frame
        for (k, reg) in info.saved.iter().enumerate() {
            if let Some(i) = reg_slot(*reg) {
                r[i] = *((fp - 8 * (k as u64 + 1)) as *const u64);
            }
        }
        r[1] = *((fp + 8) as *const u64);
        r[0] = *(fp as *const u64);
        // the frame record leads the frame: the caller's sp at the call is above it
        sp = fp + 16;
    }
    let land = u.rt.land;
    drop(tables);
    if let Some(sp) = native {
        // the native frame's own frame record below its sp (the JIT callee's, which is there
        // already, or the trampoline's block, copied): native_raise's frame looks called from it
        *((sp - 16) as *mut u64) = r[0];
        *((sp - 8) as *mut u64) = r[1];
        CLEANING.with(|c| c.set(0));
        LAND_REGS.with(|b| std::ptr::copy_nonoverlapping(r.as_ptr(), b.get() as *mut u64, REG_WORDS));
        let p = LAND_REGS.with(|b| b.get() as *mut u64 as u64);
        let f: rt_fn_ty!(fn(u64, u64, u64, u64) -> !) = std::mem::transmute(land as usize);
        f(p, sp - 16, sp - 16, native_raise_stub())
    }
    match target {
        Some((fp, sp, pc)) => {
            CLEANING.with(|c| c.set(*ctx_ptr()));
            CLEANING_TWIN.with(|c| c.set(twin_landing));
            // the block outlives this frame: land() reads it after sp moved up past it, so it
            // goes in a thread-local
            LAND_REGS.with(|b| {
                let p = b.get() as *mut u64;
                std::ptr::copy_nonoverlapping(r.as_ptr(), p, REG_WORDS);
            });
            let p = LAND_REGS.with(|b| b.get() as *mut u64 as u64);
            let f: rt_fn_ty!(fn(u64, u64, u64, u64) -> !) = std::mem::transmute(land as usize);
            f(p, fp, sp, pc)
        }
        None => {
            CLEANING.with(|c| c.set(0));
            UNWINDING.with(|c| c.set(false));
            let leave: rt_fn_ty!(fn(*mut u64, u64) -> !) = std::mem::transmute((&*cur_unit()).leave as usize);
            leave(ctx_ptr(), 1)
        }
    }
}

// The native raise (unix: Windows unwinds by SEH tables, which this stub has none of; there the
// walk leaves to the recovery point past native frames). `land` enters the stub with sp at the
// frame record [fp, return address] of the native frame the walk stopped at, and that frame's
// callee-saved registers restored: by its unwind info the stub was called from there, so
// rustc's unwinder goes on in that frame as if the JIT callee it called had panicked. A Relax-built
// resident's unwinder has no entry for the stub and asks image_boundary, which names that frame.
#[cfg(all(unix, target_arch = "x86_64"))]
std::arch::global_asm!(
    ".text",
    ".p2align 4",
    concat!(".globl ", native_raise_sym!()),
    concat!(native_raise_sym!(), ":"),
    ".cfi_startproc",
    // DWARF registers: 6 rbp, 7 rsp, 16 the return address
    ".cfi_def_cfa 7, 16",
    ".cfi_offset 6, -16",
    ".cfi_offset 16, -8",
    "  mov rbp, rsp",
    ".cfi_def_cfa_register 6",
    "  call {raise}",
    "  ud2",
    ".cfi_endproc",
    raise = sym native_raise,
);

#[cfg(all(unix, target_arch = "aarch64"))]
std::arch::global_asm!(
    ".text",
    ".p2align 2",
    concat!(".globl ", native_raise_sym!()),
    concat!(native_raise_sym!(), ":"),
    ".cfi_startproc",
    // DWARF registers: 29 fp, 30 lr (the return address), 31 sp
    ".cfi_def_cfa 31, 16",
    ".cfi_offset 29, -16",
    ".cfi_offset 30, -8",
    "  mov x29, sp",
    ".cfi_def_cfa 29, 16",
    "  bl {raise}",
    "  brk #1",
    ".cfi_endproc",
    raise = sym native_raise,
);

#[cfg(unix)]
extern "C" {
    pub(super) fn relax_native_raise_stub();
}

/// What a Relax-built resident's unwinder does with a panic at a frame outside the image. Behind
/// the native raise's stub it goes on in the image frame that called the JIT code. In JIT code, a
/// panic of the image's own got past the entry that code called (each one catches, host_boundary
/// and relax_api's shims): it goes on as a panic of the calling JIT code. Anywhere else it ends the
/// process, without the owner thread, which can be waiting for this one.
#[cfg(relax_unwind)]
pub(super) unsafe extern "C-unwind" fn image_boundary(regs: *const super::image_unwind::Registers) -> ! {
    // SAFETY: the unwinder's block outlives this copy.
    let regs = unsafe { *regs };
    // SAFETY: the unwinder gave these registers.
    if let Some(caller) = unsafe { regs.past_raise_stub(native_raise_stub()) } {
        // SAFETY: that frame is suspended in its call of the JIT code whose panic this is.
        unsafe { super::image_unwind::__mkp_unwind_from(&caller) }
    }
    let jit_frame = |pc: u64| {
        let unit = cur_unit();
        if unit.is_null() { return false; }
        // (the interpreter's call boundary is code of the image)
        relax_codegen::interp::unwind_boundary(pc).is_some() || !in_loader_image(pc) && {
            // SAFETY: a unit the thread runs code of stays.
            let tables = unsafe { &(*unit).code }.read().unwrap_or_else(|e| e.into_inner());
            tables.entry_at(pc.wrapping_sub(1)).is_some()
        }
    };
    // SAFETY: it reads the calling thread's own word.
    if !regs.in_jit_call(unsafe { *ctx_ptr() }, jit_frame) {
        super::image_unwind::abort("panic reached a frame that cannot unwind");
    }
    let block: [u64; REG_WORDS] = regs.block();
    let message = "a panic of the runtime reached the code that called it";
    // (on MakepadOS std always asks the runtime: rt.rs watch_unwinds)
    #[cfg(not(makepad_os))]
    super::host_calls::note_unwind(message);
    raise_unwinding_from("panic", message.to_string(), u64::MAX, block.as_ptr(), regs.sp)
}

/// What a recovery point puts back after `leave` cut the frames above it away: the state of a
/// Relax-built resident's unwinder (nothing in a rustc-built process, whose unwinder keeps none),
/// and the end of a program wait those frames were in. Every caller of `enter` does it first.
#[derive(Clone, Copy)]
pub(super) struct ImageState {
    #[cfg(relax_unwind)]
    state: super::image_unwind::UnwindState,
}

impl ImageState {
    #[inline(always)]
    pub(super) fn here() -> Self {
        Self {
            // SAFETY: it reads the calling thread's own state.
            #[cfg(relax_unwind)]
            state: unsafe { super::image_unwind::__mkp_unwind_state() },
        }
    }

    #[inline(always)]
    pub(super) fn put_back(self) {
        crate::inspect::wait_abandoned();
        // SAFETY: the panics since `here` ended at this recovery point.
        #[cfg(relax_unwind)]
        unsafe { super::image_unwind::__mkp_set_unwind_state(self.state) }
    }
}

/// Is `pc` code of this binary (rustc's: the runtime and the provided crates)? JIT code enters it
/// only through an op's shim or a runtime entry, each of which catches, so a native unwind raised
/// in it ends in a catch before it reaches JIT code. A C library's frames have no such catch:
/// rustc's unwinder would find no handler past them and abort, so the walk leaves past those to
/// the recovery point.
pub(super) fn in_loader_image(pc: u64) -> bool {
    let own = os::proc::image_at_raw(native_raise_stub()).map(|i| i.1);
    own.is_some() && os::proc::image_at_raw(pc).map(|i| i.1) == own
}

/// The native raise's entry (unwind_walk).
#[cfg(unix)]
pub(super) fn native_raise_stub() -> u64 {
    relax_native_raise_stub as *const () as usize as u64
}

#[cfg(not(unix))]
pub(super) fn native_raise_stub() -> u64 {
    unreachable!("the walk raises no native panic here")
}

/// This thread's panic of JIT code goes on through the native frames below its recovery point
/// as rustc's resume_unwind does (no hook): their cleanups run, and a provided op's shim hands
/// it back to the JIT code that called the op (relax_api::caught: 2, the bridge's
/// Term::Resume). The panic's payload stays on std's side; a catch_unwind of rustc's that ends
/// it ends it there too (caller_panic_ended).
#[cfg(unix)]
pub(super) extern "C-unwind" fn native_raise() -> ! {
    let p: Box<dyn std::any::Any + Send> = {
        let _kept = crate::zone_alloc::kept();
        Box::new(relax_api::CallerPanic { end: Some(caller_panic_ended) })
    };
    std::panic::resume_unwind(p)
}

/// relax_api::CallerPanic's end: a catch_unwind of rustc's caught this thread's panic of
/// JIT code (native_raise). The thread no longer unwinds, and std's side drops the payload it
/// kept for a catch of its own.
#[cfg(unix)]
pub(super) extern "C" fn caller_panic_ended() {
    abandon_unwind();
    let end = unsafe { (*cur_unit()).payload_end.load(Ordering::Acquire) };
    // std registers it with its panic hook, which records every payload
    if end != 0 {
        let end: extern "C" fn() = unsafe { std::mem::transmute(end) };
        end();
    }
}

/// std's end of a panic that a catch of the native side ended (caller_panic_ended).
pub(super) extern "C" fn relax_set_payload_end(end: extern "C" fn()) {
    unsafe { (*cur_unit()).payload_end.store(end as usize, Ordering::Release) };
}

/// makepad inspect's restart / return: a frame's unwind landing ended the panic -- this thread
/// is no longer unwinding and its panic is dropped.
/// The message of the panic unwinding on this thread now (makepad inspect: a probe's panic).
pub(crate) fn take_panic_message() -> Option<String> {
    PANIC.with(|p| p.borrow().as_ref().map(|i| i.message.clone()))
}

pub(crate) fn abandon_unwind() {
    CLEANING.with(|c| c.set(0));
    CUT.with(|c| c.set(false));
    UNWINDING.with(|c| c.set(false));
    PANIC.with(|p| *p.borrow_mut() = None);
}

rt_fn! {
/// std::thread::panicking(): this thread is unwinding (from the panic until the recovery point)
pub(super) fn rt_panicking() -> u64 {
    UNWINDING.with(|c| c.get()) as u64
}
}

rt_fn! {
/// std::panic::resume_unwind: the panic that follows continues one already reported (and
/// parked, under inspect). Like rustc's resume_unwind it starts no new report: the unwind
/// goes on to the next catch.
pub(super) fn rt_rethrow() {
    RETHROW.with(|c| c.set(true));
}
}

/// This thread is unwinding a panic of JIT code (rt_panicking's answer, for the runtime).
pub(crate) fn unwinding() -> bool {
    UNWINDING.try_with(|c| c.get()).unwrap_or(false)
}

/// Sets the program's argv (argv[0] first) before it starts; default: this process's args.
pub fn set_program_args(args: Vec<Vec<u8>>) {
    if let Ok(mut a) = PROGRAM_ARGS.lock() {
        // the program's argv outlives the compiler heap: rebuilt in the kept phase
        *a = crate::zone_alloc::kept_with(|| args.iter().map(|v| v.clone()).collect());
    }
}

#[repr(C)]
pub struct ArgsRet {
    pub(crate) argc: u64,
    pub(crate) argv: u64,
}

rt_fn! {
/// (argc, argv) as C sees them. Domain-owned argv lives with the domain and drops on teardown;
/// process-level argv is built once under key 0.
pub(super) fn rt_args() -> ArgsRet {
    // a domain started by `domain::start` has its own argv; any other thread the process's
    let base = crate::domain::current();
    if let Some((argc, argv)) = crate::domain::c_args_of(base) {
        return ArgsRet { argc: argc as u64, argv: argv as u64 };
    }
    let mut tab = ARGV.lock().unwrap_or_else(|e| e.into_inner());
    let (argc, argv) = match tab.iter().find(|x| x.0 == 0) {
        Some(x) => (x.1, x.2),
        None => {
            let mut v = PROGRAM_ARGS.lock().map(|a| a.clone()).unwrap_or_default();
            if v.is_empty() {
                v = os::proc::args_bytes();
            }
            let mut ptrs: Vec<*const u8> = Vec::new();
            for a in &v {
                let mut b = a.clone();
                b.push(0);
                ptrs.push(Box::leak(b.into_boxed_slice()).as_ptr());
            }
            let n = ptrs.len();
            ptrs.push(std::ptr::null());
            let argv = Box::leak(ptrs.into_boxed_slice()).as_ptr() as usize;
            tab.push((0, n, argv));
            (n, argv)
        }
    };
    ArgsRet { argc: argc as u64, argv: argv as u64 }
}
}

/// What a lazy compile hands its call when the slot did not compile and the call parks
/// (PARK_COMPILE_ERRORS); never a code address.
pub(super) const PARK_AT_ERROR: u64 = u64::MAX;

/// `f` with PARK_SLOT = `id` (owner thread; nested requests the owner serves meanwhile set theirs).
pub(super) fn park_slot<R>(id: u32, f: impl FnOnce() -> R) -> R {
    if !PARK_COMPILE_ERRORS.load(std::sync::atomic::Ordering::Relaxed) { return f(); }
    let prev = PARK_SLOT.with(|s| s.replace(id));
    struct Restore(u32);
    impl Drop for Restore { fn drop(&mut self) { let _ = PARK_SLOT.try_with(|s| s.set(self.0)); } }
    let _r = Restore(prev);
    f()
}

/// A program thread's call of slot `slot` whose compile failed (PARK_AT_ERROR): the thread parks
/// at the call (inspect events.rs park_compile_error) until a live edit makes the slot compile --
/// then the call goes on into that code, with the arguments it was made with -- or the user
/// stops the run. Its domain stopping lets it fail as the error's panic (its cleanup runs).
#[cold]
#[inline(never)]
pub(super) fn park_compile_error(up: usize, slot: u32) -> u64 {
    let (message, location, ice) = owner::call(owner::Class::Program, || unsafe {
        let u = &*(up as *mut Unit);
        let f = &u.fns[slot as usize];
        let e = f.meta().build_err.as_deref().unwrap_or("its build failed");
        // (an internal error's position may need the very tables that failed)
        let ice = e.starts_with("internal compiler error");
        let location = match f.key() {
            FnKey::Inst(d, _) if !ice => {
                let def = u.prog.def(*d);
                u.pos_str(def.file, u.prog.files[def.file as usize].ast.item(def.item).lo)
            }
            _ => String::new(),
        };
        (format!("compile error in {}: {}", f.name(), e.lines().next().unwrap_or("")), location, ice)
    });
    if ice { return compile_ice(up, &message); }
    let mut frames = [0u64; crate::inspect::heap::DEPTH];
    let n = crate::inspect::heap::capture_host(&mut frames) as usize;
    let rebuild = || match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { compile_slot(up as *mut Unit, slot) })) {
        Ok(a) if a != PARK_AT_ERROR => Some(a),
        _ => None,
    };
    match crate::inspect::events::park_compile_error(&message, &location, &frames[..n], rebuild) {
        crate::inspect::events::CompileParked::Fixed(a) => a,
        crate::inspect::events::CompileParked::Stop => {
            eprintln!("relax: stopped at a call of code that did not compile ({})", message);
            crate::os::proc::exit(101)
        }
        crate::inspect::events::CompileParked::Unwind => owner::call(owner::Class::Program, || unsafe {
            let u = &mut *(up as *mut Unit);
            let (code, relocs) = error_stub(u, &message);
            u.emit_or_redirect(&code, &relocs, "error stub").unwrap_or_else(|e| panic!("{}; and its error stub was not emitted: {}", message, e))
        }),
    }
}

/// A program thread's call of a slot whose compile hit an internal compiler error: no error of
/// the program, so no edit of it resumes the call. After live edits the update failed in this
/// call: in an app the person runs it is recorded and the call parks for the person, the window
/// and the app's state kept, until they restart or stop it (reload.rs update_failed_at_call); a
/// live test session's tests restart at once (reload.rs recover_compile_ice). Otherwise (no edit
/// ran, a recovery failed or runs already: the replacement's own error, reported as the JIT's)
/// the call fails as the error's panic.
#[cold]
#[inline(never)]
pub(super) fn compile_ice(up: usize, message: &str) -> u64 {
    eprintln!("relax: {message} -- Relax bug, report it");
    ice_at_call(message);
    owner::call(owner::Class::Program, || unsafe {
        let u = &mut *(up as *mut Unit);
        let (code, relocs) = error_stub(u, message);
        u.emit_or_redirect(&code, &relocs, "error stub").unwrap_or_else(|e| panic!("{}; and its error stub was not emitted: {}", message, e))
    })
}

/// compile_ice's recovery, on the program thread that met the internal compiler error `message`.
/// Returns when no next run takes over: the call then fails as the error's panic. True when the
/// error was reported as the JIT's failure (a restarted run's, before or after its restore): no
/// panic of the program, so nothing parks it as one.
pub(crate) fn ice_at_call(message: &str) -> bool {
    let on_main = os::thread::current() == MAIN_TID.load(Ordering::Relaxed);
    // the live update failed in this call of an app the person runs: it parks for them, and the
    // app is never restarted by itself (it was: a landing restarted the person's app in place)
    if crate::reload::update_failed_at_call(message) {
        let mut frames = [0u64; crate::inspect::heap::DEPTH];
        let n = crate::inspect::heap::capture_host(&mut frames) as usize;
        let why = format!("The live update failed in this call: {message} -- a Relax bug, report it. Restart starts the app again with the update");
        let ends = match crate::inspect::events::park_update_failed(&why, &frames[..n]) {
            crate::inspect::events::UpdateParked::Restart => match crate::reload::restart_run(&why) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("relax: the restart after a failed update did not start: {e}");
                    crate::hot_failure::restart_failed(&e);
                    false
                }
            },
            crate::inspect::events::UpdateParked::Stop => {
                eprintln!("relax: stopped at a call the live update could not build ({message})");
                crate::os::proc::exit(101)
            }
            crate::inspect::events::UpdateParked::Ending => true,
        };
        // the call ends with this run (or, the restart did not start, fails as the error's panic)
        if ends { crate::run_end::leave(); }
        return false;
    }
    // (a recovery this process asked for already: its restart is this call's end too)
    let restarting = crate::reload::recover_compile_ice(message, on_main) || crate::reload::unit_suspect(cur_unit()).is_some() && crate::hot_failure::recovering();
    if restarting {
        // the app's main thread cannot take the restart at its next event from inside this call:
        // the run restarts now, with the state the app last left, if any
        if on_main {
            if let Err(e) = crate::reload::restart_run(message) { crate::hot_failure::restart_failed(&e); }
        }
        // the call ends with this run (or, the restart failed, fails as the error's panic)
        while crate::hot_failure::recovering() {
            if crate::domain::current_is_ending() {
                crate::run_end::leave();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        false
    } else if crate::hot_failure::restart_failed(message) {
        // the warm restart's own process failed the same way before its restore completed: the
        // JIT error devhub reports
        true
    } else {
        // past its restore: still the JIT's, never the program's
        crate::hot_failure::replacement_jit_failed(message)
    }
}

/// Whether a panic's message is an error stub's for a build that hit an internal compiler error
/// (install_error's, compile_failed_stub's): no error of the program.
pub(crate) fn is_ice_stub_message(message: &str) -> bool {
    message.starts_with("internal compiler error compiling ") || message.starts_with("compile error in ") && message.contains(": internal compiler error")
}

pub(super) fn fatal_compile_error(p: &PanicInfo, report: &str) {
    // an internal compiler error in a restarted run is the JIT's, reported as its restart's failure
    // (ice_at_call): no error of the program's that rustc rejects, so no end of the run as one
    if is_ice_stub_message(&p.message) && crate::hot_failure::replacement() {
        return;
    }
    if COMPILE_ERRORS_FATAL.load(std::sync::atomic::Ordering::Relaxed) && p.message.starts_with("compile error in ") {
        eprintln!("relax: {} -- the program cannot run past it (rustc rejects it)\n  report: {}", p.message, report);
        // an app domain's compile error is that domain's crash (its thread ends next); the others go on
        if crate::domain::crash_current(&p.message) {
            return;
        }
        // the program's exit (os::proc::exit), not the C library's: its exit handlers include a
        // native library's (a GPU driver's teardown), which would run under the program's other
        // threads still inside that library (a restarted app's GPU work, a segfault in the driver)
        crate::os::proc::exit(101);
    }
}

rt_fn! {
pub(crate) fn rt_thread_run(entry: u64, arg: u64) -> u64 {
    ensure_altstack();
    note_progress(PROGRESS_PROC);
    struct Ended;
    impl Drop for Ended {
        fn drop(&mut self) {
            note_progress(PROGRESS_PROC);
        }
    }
    let _ended = Ended;
    let u = if AUX_UNITS_ANY.load(Ordering::Acquire) {
        let domain = crate::domain::current();
        // (before the list's lock: this takes the registry's)
        let owner = crate::domain::unit_of(domain);
        let aux = AUX_UNITS.lock().unwrap_or_else(|e| e.into_inner());
        aux.iter()
            .copied()
            .find(|&p| unsafe { (&*(p as *mut Unit)).runs_entry(entry, domain, owner) })
            .map_or_else(cur_unit, |p| p as *mut Unit)
    } else {
        cur_unit()
    };
    // runs on the calling thread, in the domain it is in
    match unsafe { call_jit_in(u, crate::domain::current(), entry, arg) } {
        Ok(_) => 0,
        // `process::exit` on a thread of an app domain: it ended the domain (domain.rs), this thread ends quietly
        Err(p) if p.kind == crate::domain::EXIT_KIND => 0,
        // The run ended: on to the next recovery point, out to the thread's start. (The code this
        // would return to may be shared with other runs, and go on.)
        Err(p) if p.kind == RUN_ENDED_KIND => {
            drop((p, _ended));
            // SAFETY: nothing of this frame is held, and JIT code of the ended run called it.
            unsafe { leave_ended_run() }
        }
        Err(p) => {
            let r = owner::call(owner::Class::Job, || unsafe { (&*u).report(&p) });
            fatal_compile_error(&p, &r);
            eprintln!("relax: thread {}: {}\n  report: {}", p.kind, p.message, r);
            1
        }
    }
}
}

/// What a recovery point (rt_catch_panic) does with a panic that unwinds to it.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Catch {
    /// std's own boundary (a thread's start, the test harness): the panic ends what runs there
    Ends,
    /// std's catch_unwind: the panic goes back to the program
    Program,
    /// the catch_unwind of a retry boundary (makepad's event dispatch, relax_retry_enter): it
    /// catches only to run the unit again when the one deciding asks, and rethrows otherwise
    Retry,
}

/// A recovery point on its rt_catch_panic frame, linked to the enclosing point.
pub(super) struct Recovery {
    pub(super) prev: *const Recovery,
    pub(super) catch: Catch,
}

impl Drop for Recovery {
    fn drop(&mut self) {
        // Restoring the saved head after the call also unlinks any inner frames a leave skipped.
        let _ = RECOVERY.try_with(|head| head.set(self.prev));
    }
}

/// Whether a panic raised on this thread now goes back to the program, which handles it: the
/// recovery point it unwinds to, the innermost, is a catch_unwind of the program's. Real std's
/// unwinder decides the same in its search phase: the first frame above the panic with a catch
/// takes it (here every catch is a recovery point, and cleanup pads on the way catch nothing),
/// and a resume_unwind searches anew. A panic leaves the program when std's own boundary takes it
/// (a thread's start, the test harness), none does (a program's main, a callback the host runs),
/// or a retry boundary does (it rethrows unless asked to retry).
pub(crate) fn panic_caught_here() -> bool {
    RECOVERY.try_with(|head| {
        let p = head.get();
        // The enclosing rt_catch_panic frame keeps this record alive during the nested call.
        !p.is_null() && unsafe { (*p).catch == Catch::Program }
    }).unwrap_or(false)
}

/// The panic whose cleanup calls catch_unwind: a panic caught there ends on its own, and this one
/// goes on from the cleanup (its report, and thread::panicking(), which stays true meanwhile).
struct OuterPanic {
    info: Option<PanicInfo>,
    cleaning: u64,
    twin: bool,
}

impl OuterPanic {
    fn take() -> Option<OuterPanic> {
        unwinding().then(|| OuterPanic {
            info: PANIC.with(|p| p.borrow_mut().take()),
            cleaning: CLEANING.with(|c| c.get()),
            twin: CLEANING_TWIN.with(|c| c.get()),
        })
    }
    fn put_back(self) {
        PANIC.with(|p| *p.borrow_mut() = self.info);
        CLEANING.with(|c| c.set(self.cleaning));
        CLEANING_TWIN.with(|c| c.set(self.twin));
        UNWINDING.with(|c| c.set(true));
    }
}

rt_fn! {
/// core::intrinsics_rt::catch_panic: `f(data)` under a recovery point (std::panic::
/// catch_unwind, std::thread's start routine). The panic message itself was printed by
/// std's hook; the report adds where it happened. `caught` (a bool) is set by std's
/// catch_unwind: the panic goes back to the program, which handles it, and no report follows
/// std's message (rustc prints only that). A panic that ends a thread or a test (std's own
/// boundaries pass false) keeps its `report:` line, which a log's readers (land_gate.sh's
/// test_failures, jit_misses) count.
pub(crate) fn rt_catch_panic(f: u64, data: u64, caught: u64) -> u64 {
    ensure_altstack();
    // a bool argument: its low byte
    let caught = caught as u8 != 0;
    let u = cur_unit();
    let retry = crate::inspect::events::take_retry_next();
    let catch = match (caught, retry) {
        (false, _) => Catch::Ends,
        (true, false) => Catch::Program,
        (true, true) => Catch::Retry,
    };
    let outer = OuterPanic::take();
    let r = {
        let prev = RECOVERY.try_with(|head| head.get()).unwrap_or(std::ptr::null());
        let recovery = Recovery { prev, catch };
        let _ = RECOVERY.try_with(|head| head.set(&recovery));
        unsafe { call_jit_nested(u, f, data) }
    };
    let caught = match r {
        Ok(_) => 0,
        // `process::exit` in an app domain (domain.rs exit_current) is no panic: catch_unwind
        // does not stop it, it leaves for the next recovery point out to the thread's start
        // (the exiting thread of a rustc build never comes back either)
        Err(p) if p.kind == crate::domain::EXIT_KIND => leave_thread(crate::domain::EXIT_KIND, p.message),
        // A failed compiler cannot run the program's payload hook. Pass
        // the original error through nested catches to the host intact.
        Err(p) if p.kind == HYDRATE_FAILED_KIND => {
            if unsafe { *ctx_ptr() } == 0 { leave_thread(HYDRATE_FAILED_KIND, p.message); }
            PANIC.with(|slot| *slot.borrow_mut() = Some(p));
            leave_pending_panic()
        }
        // the run ended: as in `rt_thread_run`
        Err(p) if p.kind == RUN_ENDED_KIND => {
            drop((p, outer));
            // SAFETY: as there.
            unsafe { leave_ended_run() }
        }
        Err(p) => {
            // A panic of the program's that the program catches (catch_unwind, the harness of a
            // `#[should_panic]` test) is the program's to handle: std's hook printed its message, as
            // rustc's does, and nothing more is said. A compile error, a fault or a hang the JIT
            // contained is no panic of the program's: its report follows, caught or not.
            let program_panic = p.kind == "panic" && !p.message.starts_with("compile error in ") && !is_ice_stub_message(&p.message);
            // A compile error's report comes once a process: each test that calls the body fails
            // with std's one-line message, and the error itself was printed when its stub went in.
            let compile_error = p.kind == "panic" && p.message.starts_with("compile error in ");
            // A panic a loaded module (std::relax::Module) catches keeps its report (tagged as
            // caught): a module's std has no hook to print its message (relax_std_default_hook),
            // so this line is the only trace it leaves. (A proc macro's says nothing, as rustc's.)
            if caught && program_panic && crate::sandbox::in_loaded_module() {
                let r = owner::call(owner::Class::Job, || unsafe { (&*u).report(&p) });
                eprintln!("  report (caught): {}", r);
            } else if !(caught && program_panic) && (!compile_error || crate::run::first_report(1, &p.message)) {
                let r = owner::call(owner::Class::Job, || unsafe { (&*u).report(&p) });
                fatal_compile_error(&p, &r);
                // std's hook already printed the panic message (as rustc's does); add where
                eprintln!("  report: {}", r);
            } else if compile_error && COMPILE_ERRORS_FATAL.load(Ordering::Relaxed) {
                // (its report printed once already: the run still ends at it)
                fatal_compile_error(&p, "(above)");
            }
            // A contained hang or fault has no std payload. A null file asks std to record
            // the message without running the user hook or replacing an existing payload.
            let hook = unsafe { (*u).panic_hook.load(Ordering::Acquire) };
            if hook != 0 {
                let hook: RuntimePanicHook = unsafe { std::mem::transmute(hook) };
                hook(p.message.as_ptr(), p.message.len(), std::ptr::null(), 0, 0, 0, false);
            }
            1
        }
    };
    if let Some(outer) = outer {
        outer.put_back();
    }
    caught
}
}

rt_fn! {
/// The lazy entry's host call: `up` is the unit whose stub the call reached (unit.rs binds
/// each unit's lazy entry to it).
pub(super) fn rt_compile(slot: u64, up: u64) -> u64 {
    // the program may read errno / GetLastError right after the call this compile interrupts
    // (a stub sits between a failing OS call and the fn that reads its error): the compiler's
    // own OS calls must not change it
    let _keep = os::proc::KeepLastError::new();
    // a forked child on its way to exec never compiles (forkexec.rs): it ends, naming the fn
    #[cfg(unix)]
    if crate::forkexec::exec_child() {
        crate::forkexec::child_reached_unbuilt(slot as u32);
    }
    ensure_altstack();
    // a destructor of the program's thread-locals, first called at thread exit: this thread's
    // compiler thread-locals are gone, so the whole build runs on the owner (only the request
    // touches this thread's state, through try_with)
    // the unit whose stub called (another thread, or this one, may be in another unit's code)
    rt_compile_in(up as usize, slot)
}
}

rt_fn! {
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
/// No-codegen mode's lazy entry (static_glue.rs): `g` is the global slot of the precompiled
/// pools; the window it is in names the unit and the unit's own slot.
pub(super) fn rt_compile_global(g: u64) -> u64 {
    // a forked child on its way to exec never compiles, as rt_compile (forkexec.rs): the build
    // waits for the owner thread, which the child does not have, and the window lookup takes a
    // lock -- the child names the global slot, the parent maps it (nc_unit_slot)
    if crate::forkexec::exec_child() {
        crate::forkexec::child_reached_unbuilt_global(g as u32);
    }
    let (up, off) = nc_window_of(g as u32);
    rt_compile_in(up, g - off as u64)
}
}

/// rt_compile for the unit at `up`.
pub(super) fn rt_compile_in(up: usize, slot: u64) -> u64 {
    let _keep = os::proc::KeepLastError::new();
    #[cfg(test)]
    let _ = LAZY_COMPILE_HOOK.try_with(|hook| {
        if let Some((_, capture)) = hook.get().filter(|(id, _)| u64::from(*id) == slot) {
            hook.set(None);
            capture();
        }
    });
    // A strict callback must never enter a linker, owner request or wait,
    // even on an unexpected lazy edge. A pooled child arms no realtime closure (its unit is
    // not the realtime program): its audio thread links on demand rather than failing.
    let u = unsafe { &*(up as *const Unit) };
    if u.hydrate.pool_bridge().is_some() && !u.aux && (pool_demand::armed_thread()
        || RT_PINNED.load(Ordering::Acquire) != 0 && realtime_thread_entry()) {
        RT_LAZY.fetch_add(1, Ordering::Relaxed);
        return u.hydrate_fail_stub;
    }
    // JIT code made a lazy call inside a compile with no call_jit_in between: only an interruption
    // (a signal handler the trampoline did not run) gets there, and it would wait for itself
    if CompileInnermost::get() {
        compile_reentered(slot as u32);
    }
    // a thread a native library started becomes a program thread at its first lazy call
    if !owner::is_owner() {
        adopt_thread();
    }
    // a signal for a program handler waits for this call's compile (os/progsig.rs); a thread
    // parked at a compile error takes them again (an outside SIGABRT ends a parked JIT)
    let signals = compiling(slot as u32);
    // the run ended: nothing to build, the stub's jump to this address ends the thread
    unsafe {
        if (&*(up as *mut Unit)).code_ended.load(Ordering::Acquire) {
            return (&*(up as *mut Unit)).glue_end;
        }
    }
    if !u.hydrate.is_ready() && u.hydrate.pool_bridge().is_some() {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            pool_before_front(up as *mut Unit, slot as u32)
        }));
        match result {
            Ok(Some(at)) => {
                if at != u.hydrate_fail_stub && at != u.glue_end {
                    u.fns[slot as usize].set_first_by_call(true, Ordering::Release);
                }
                return at;
            }
            Ok(None) => {}
            Err(p) => {
                let message = format!("pool demand for slot {slot} panicked: {}", panic_diagnostic(&*p));
                eprintln!("relax: {message}");
                u.hydrate.mark_failed(message);
                return u.failed_hydration_target();
            }
        }
    } else if !u.hydrate.is_ready() {
        let owner = owner::is_owner();
        let tid = MAIN_TID.load(Ordering::Relaxed);
        let main = !owner && tid != 0 && current_thread_id() == tid;
        if owner || u.hydrate.wait_for_demand(super::HydrateDemand::Slot(slot as u32), main, || {
            u.code_ended.load(Ordering::Acquire) || owner::exit_active() || crate::run_threads::ending()
        }).is_err() {
            return u.failed_hydration_target();
        }
    }
    let first = u.fns[slot as usize].first_code_ns.load(Ordering::Acquire) == 0;
    let note_call = |a| {
        if first && a != PARK_AT_ERROR {
            let u = unsafe { &*(up as *const Unit) };
            let f = &u.fns[slot as usize];
            // Error stubs never set first_code_ns; only a successful first compile counts.
            if f.first_code_ns.load(Ordering::Acquire) != 0
                && !f.swap_first_by_call(true, Ordering::Release) && u.immutable_dispatch()
                && !u.hydrate.pool_bridge().is_some_and(|b| b.installed(slot as u32).is_some()) {
                // A post-attach pool hit already has a durable receipt.
                // Pair the call sequence with the idle bit of a sleeping
                // writer. The program never waits for a publication.
                u.pool_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(writer) = u.pool_writer.get() { writer.wake_one(); }
            }
        }
        a
    };
    if in_thread_exit() && !owner::is_owner() {
        // The owner compiles for this thread, and a clear of the cache needs the owner to end: the
        // wait for one is here, before the request (as in `compile_slot_on_stack_inner`).
        let Some(_cache) = crate::cache::clear_gate().work(|| u.pool_call_stopped()) else {
            return u.failed_hydration_target();
        };
        // A prepared image can serve destructors after an attach too.
        // Elect the flight on the caller, before entering the owner.
        if let Some(at) = unsafe { pool_demand::demand_post_attach(up as *mut Unit, slot as u32) } {
            return note_call(at);
        }
        if u.needs_pool_binding(slot as u32) {
            // During exit the owner serves the exiting thread and its helper,
            // but neither can join a worker that needs its own Program turn.
            if u.pool_call_stopped() {
                return u.failed_hydration_target();
            }
            // Host TLS may already be gone on this thread. Select on a
            // persistent compiler worker before submitting the build.
            let bound = crate::pool::scope(|s| s.spawn(move || {
                // A refused task runs inline. Neither this thread nor
                // the owner can select CodeDB inputs during teardown.
                if in_thread_exit() { return Err("no compiler worker available for CodeDB selection".into()); }
                // SAFETY: the scope joins before the destructor leaves the live Unit.
                unsafe { Unit::demand_pool_slot(up as *mut Unit, slot as u32) }
            }).join());
            if let Err(why) = bound.unwrap_or_else(|p| Err(panic_diagnostic(&*p))) {
                eprintln!("relax: cannot bind pool slot {slot} during thread exit: {why}");
                return u.failed_hydration_target();
            }
        }
        return note_call(owner::call(owner::Class::Program, || unsafe { compile_slot(up as *mut Unit, slot as u32) }));
    }
    let _frame = crate::inspect::timeline::CompileMark::begin();
    // a compile that fails with a native panic must not unwind into the JIT frames that called
    // (rt_abi.rs): work the owner cancelled is compiled again; a failure gives this call a stub
    // that panics in JIT code with the payload (its frames unwind as any panic does), and the
    // slot stays lazy, so the next call compiles again
    let mut cancelled = 0u32;
    loop {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let _exec_call = profile_path().map(|_| crate::exec_profile::call(up, slot as u32));
            if profile_path().is_some() { (&*(up as *mut Unit)).exec_event(slot as u32, "call"); }
            test_hot_compile_panic(up as *mut Unit, slot as u32);
            compile_slot(up as *mut Unit, slot as u32)
        }));
        match r {
            Ok(PARK_AT_ERROR) => {
                drop(signals);
                return park_compile_error(up, slot as u32);
            }
            Ok(a) => {
                return note_call(a);
            }
            Err(p) if crate::preempt::is_cancelled(&*p) && cancelled < COMPILE_CANCEL_RETRIES => cancelled += 1,
            Err(p) => return compile_failed_stub(up, slot as u32, &*p),
        }
    }
}

/// Cancelled compiles of one lazy call (a preemption, the owner busy with an earlier request) are
/// redone this many times before the call gets a failure stub: a count, not a clock.
pub(super) const COMPILE_CANCEL_RETRIES: u32 = 1000;

/// The code a lazy call of `slot` runs when its compile failed with native panic `p`: a stub that
/// panics with the payload in JIT code (not installed: the next call compiles again). Printed with
/// the fn's name here, since the owner's panic hook is silent.
#[cold]
#[inline(never)]
pub(super) fn compile_failed_stub(up: usize, slot: u32, p: &(dyn std::any::Any + Send)) -> u64 {
    let text = panic_diagnostic(p);
    owner::call(owner::Class::Program, || unsafe {
        let u = &mut *(up as *mut Unit);
        let name = if (slot as usize) < u.fns.len() { u.display_name(slot).into_owned() } else { format!("slot {}", slot) };
        let message = format!("internal compiler error compiling `{}` (slot {}) on its first call: {}", name, slot, text);
        eprintln!("relax: {}", message);
        crate::inspect::flightrec::event("compile.ice", &message, slot as u64, 0);
        let (code, relocs) = error_stub(u, &message);
        u.emit_or_redirect(&code, &relocs, "error stub").unwrap_or_else(|e| panic!("{}; and its error stub was not emitted: {}", message, e))
    })
}

#[cfg(not(target_arch = "aarch64"))]
rt_fn! {
    /// The hang watchdog's interrupt, run on the interrupted thread through HANG_TRAMP: the same
    /// decision as a watchdog signal; when it acts, the call unwinds to its recovery point
    /// (leave(ctx, 3)), else the thread continues where it was (return 0).
    pub(super) fn rt_hang(regs: *const u64) -> u64 {
        let r = unsafe { std::slice::from_raw_parts(regs, 17) };
        let f = os::fault::Fault { kind: os::fault::Kind::Watchdog, sig: 0, pc: r[16], sp: regs as u64 + 136, fp: r[10], addr: 0, lr: 0 };
        match on_fault(&f, &os::fault::Hooks { prepare: &|| {}, chained: false, debug: &|| {} }) {
            os::fault::Action::Resume { pc, a0, a1 } => unsafe {
                let leave: rt_fn_ty!(fn(u64, u64) -> !) = std::mem::transmute(pc as usize);
                leave(a0, a1)
            },
            _ => 0,
        }
    }
}

/// (exec, data, rw, syms, end) bases of the program unit's reservation (diagnostics: inspect memory).
#[cfg(target_vendor = "apple")]
pub(crate) fn unit_areas() -> Option<[u64; 5]> {
    unsafe {
        if cur_unit().is_null() { return None; }
        let u = &*cur_unit();
        Some([u.exec_base, u.ro_base, u.rw_end - UNIT_RW_SIZE, u.syms.dom0(), u.rw_end + (crate::syms::SYM_CAP * 8) as u64])
    }
}

/// Is `pc` in the unit's code memory (functions, stubs, glue), or in the code that units share
/// (slab_load.rs)? Lock-free: the bounds are fixed once the unit exists (os::fault's Windows
/// handler asks before anything else).
pub(crate) fn in_jit_code(pc: u64) -> bool {
    unsafe { !cur_unit().is_null() && (pc >= (*cur_unit()).exec_base && pc - (*cur_unit()).exec_base < (*cur_unit()).exec_size || slab_load::in_resident_code(pc)) }
}

/// The frame pointer of the JIT frame whose call returns to `ret`, from its stack pointer there
/// (CodeTables::frame_pointer_at): the step of a stack walk that knows sp and pc only. Never
/// waits on the tables' lock (the thread walked may be the one writing them): a writer that
/// stays past a short spin ends the step, saying so.
pub fn frame_pointer_at(ret: u64, sp: u64) -> Result<u64, &'static str> {
    frame_pointer_at_with(ret, sp, false)
}

pub(crate) fn frame_pointer_at_with(ret: u64, sp: u64, nowait: bool) -> Result<u64, &'static str> {
    let u = cur_unit();
    if u.is_null() {
        return Err("there is no JIT unit");
    }
    for _ in 0..1000 {
        match unsafe { &*u }.code.try_read() {
            Ok(t) => return t.frame_pointer_at(ret, sp),
            Err(std::sync::TryLockError::Poisoned(e)) => return e.into_inner().frame_pointer_at(ret, sp),
            Err(std::sync::TryLockError::WouldBlock) if nowait => break,
            Err(std::sync::TryLockError::WouldBlock) => std::thread::yield_now(),
        }
    }
    Err("the JIT's code tables are being written")
}

/// The name of slot `id` (None: no unit or no such slot; the flight recorder, no lock: names are
/// kept data of an append-only table).
pub(crate) fn slot_name(id: u32) -> Option<String> {
    unsafe {
        if cur_unit().is_null() {
            return None;
        }
        let u = &*cur_unit();
        ((id as usize) < u.fns.len()).then(|| u.fns[id as usize].name().to_string())
    }
}

/// `f` gets slot `id`'s name (nothing when none): no lock, no allocation (a forked child's
/// report, forkexec.rs).
/// (unix-only, as forkexec.rs: Windows has no fork)
#[cfg(unix)]
pub(crate) fn with_slot_name(id: u32, f: &mut dyn FnMut(&[u8])) {
    unsafe {
        if !cur_unit().is_null() && (id as usize) < (&*cur_unit()).fns.len() {
            f((&*cur_unit()).fns[id as usize].name().as_bytes());
        }
    }
}

/// The name of the function whose code holds `pc` ("-" when none; diagnostics, no lock).
pub(crate) fn fn_name_at(pc: u64) -> String {
    unsafe {
        if cur_unit().is_null() {
            return "-".to_string();
        }
        let u = &*cur_unit();
        u.find_fn(pc).map(|id| u.fns[id as usize].name().to_string()).unwrap_or("-".to_string())
    }
}

/// A fault at data address `addr`, pc `pc` that touched code pages a trap fill has (or just had)
/// out of reach: true once they are back, the instruction runs again. False for anything else,
/// and for the same instruction faulting again after it ran again for the same fill (signal
/// context: atomics, a thread-local cell, a spin).
pub(crate) fn transit_retry(addr: u64, pc: u64) -> bool {
    let Some(fill) = crate::invalid::transit_wait(addr, pc) else { return false };
    TRANSIT_RETRIED.try_with(|c| c.replace((pc, fill)) != (pc, fill)).unwrap_or(false)
}

/// A fault or the watchdog's interrupt on this thread (os::fault's handler): what to do with it.
/// The code tables are read under their own leaf lock; reports are unit calls. A watchdog kick
/// on a thread inside the compiler (a unit call) is skipped.
/// Signal context: the containment path allocates nothing, takes no lock and asks no owner (the
/// fault may be inside malloc or under a lock); it records the fault (FAULT_REC) and resumes at
/// the recovery point, where `materialize_fault` applies the policy. Only faults whose pc is in
/// JIT code (or in a leaf JIT code called, or in FaultSafe host code) are contained; any other
/// fault passes to a chained handler or ends the process with a raw report. A fault inside the
/// handler itself is fatal.
pub(crate) fn on_fault(f: &os::fault::Fault, hooks: &os::fault::Hooks) -> os::fault::Action {
    // code pages a trap fill had out of reach (invalid.rs), whoever touched them: a live
    // neighbour's code runs again, a dead range's then traps
    if matches!(f.kind, os::fault::Kind::Segv | os::fault::Kind::Bus) && transit_retry(f.addr, f.pc) {
        return os::fault::Action::Retry;
    }
    if f.kind == os::fault::Kind::Watchdog && owner::is_owner() {
        return os::fault::Action::Ignore;
    }
    if IN_FAULT.try_with(|c| c.replace(true)).unwrap_or(true) {
        // nested: a fault while handling one (a corrupt frame chain, a bug here) -- never resumed
        if f.kind == os::fault::Kind::Watchdog {
            return os::fault::Action::Ignore;
        }
        raw_report(f, "fault inside the fault handler, the process ends");
        return os::fault::Action::Die;
    }
    (hooks.prepare)();
    let a = unsafe { on_fault_locked(f, hooks) };
    let _ = IN_FAULT.try_with(|c| c.set(false));
    a
}

pub(super) unsafe fn on_fault_locked(f: &os::fault::Fault, hooks: &os::fault::Hooks) -> os::fault::Action {
    use os::fault::{Action, Kind};
    let (pc, fault) = (f.pc, f.addr);
    if f.kind == Kind::Watchdog {
        if let Some(left) = leave_shared_code(f) { return left; }
        // hang watchdog: only act when JIT code is running and not inside the compiler
        if cur_unit().is_null() || *ctx_ptr() == 0 || !in_jit_code(pc) {
            return Action::Ignore;
        }
        if !take_expired_watch() {
            return Action::Ignore;
        }
        record_fault(f, 3);
        return Action::Resume { pc: (*cur_unit()).leave, a0: ctx_ptr() as u64, a1: 3 };
    }
    // the code of a run that ended: told by the address alone, whichever unit is current now
    if matches!(f.kind, Kind::Segv | Kind::Bus) {
        if crate::stale::in_ended_run(pc) {
            return end_on_fault(f);
        }
    }
    // any other fault on a thread of a run that is ending (a native call it was in, with what it was
    // given): the thread ends here, the frames it leaves are named on the ledger
    if crate::domain::current_is_ending() {
        return end_on_fault(f);
    }
    let jit = in_jit_code(pc);
    let has_unit = !cur_unit().is_null();
    let at_leave = has_unit && (pc == (*cur_unit()).leave || (fault == pc && matches!(f.kind, Kind::Segv | Kind::Bus) && jit));
    let has_ctx = *ctx_ptr() != 0;
    let safe = FAULT_SAFE.try_with(|c| c.get()).unwrap_or(0) > 0;
    // (leaf_of_jit reads the stack: only asked when it decides)
    let leaf = || !jit && !safe && has_unit && has_ctx && leaf_of_jit(f);
    // an access into memory the JIT retired for good (an unloaded module's window, invalidated
    // code: reserved, inaccessible or trap-filled, never reused): a stale pointer, never contained
    // (stale.rs; lock-free lookup of the data address, and of the pc for a jump into retired
    // code; a trap-filled range's trap is an illegal instruction at the pc)
    let stale = match f.kind {
        Kind::Segv | Kind::Bus => crate::stale::lookup(fault).or_else(|| crate::stale::lookup(pc)),
        Kind::Ill => crate::stale::lookup(pc),
        _ => None,
    };
    match containment(jit, at_leave, has_unit, has_ctx, hooks.chained, safe, stale.is_some(), leaf) {
        Containment::Stale => {
            let r = stale.expect("stale range");
            crate::stale::on_fault(f, r, |out| walk_fp_bounded(f.fp, f.sp, out));
            end_on_fault(f)
        }
        Containment::FatalReport => fatal_report(f),
        Containment::PassOn => {
            // not ours: the handler we replaced (a library's), else the default action
            if !hooks.chained {
                raw_report(f, "fault outside JIT code, not contained: the process ends");
                #[cfg(unix)]
                raw_no_handler(f.sig);
                // RELAX_FAULT_REGS (opt-in; allocates): after the raw lines
                (hooks.debug)();
            }
            Action::PassOn
        }
        Containment::Die => {
            raw_report(f, "fault in host code (not JIT code), not contained: the process ends");
            (hooks.debug)();
            Action::Die
        }
        Containment::Contain => {
            (hooks.debug)();
            record_fault(f, 2);
            // resume at `leave(ctx, 2)`; the recovery point reports it (materialize_fault)
            Action::Resume { pc: (*cur_unit()).leave, a0: ctx_ptr() as u64, a1: 2 }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Containment {
    /// JIT code with no recovery point, or a fault at the recovery entry / fetching code: the
    /// full report, then abort
    FatalReport,
    /// not ours (no unit, no recovery point; or a library's chained handler first)
    PassOn,
    /// host code: never contained, the process ends by the signal with a raw report
    Die,
    /// recorded and resumed at the recovery point
    Contain,
    /// an access into retired memory (stale.rs): the thread parks, the app pauses, the user
    /// decides -- whatever code made it and whatever recovery point is there
    Stale,
}

/// Which faults are contained: only those in JIT code, in FaultSafe host code, or in a leaf JIT
/// code called. A fault in other Rust or C code may leave locks held and state half made
/// (a longjmp runs no cleanup): it ends the process (JITSAFE fix 7).
pub(super) fn containment(jit: bool, at_leave: bool, has_unit: bool, has_ctx: bool, chained: bool, safe: bool, stale: bool, leaf: impl FnOnce() -> bool) -> Containment {
    if stale {
        return Containment::Stale;
    }
    if has_unit && (jit && !has_ctx || at_leave) {
        return Containment::FatalReport;
    }
    if !has_unit || !has_ctx {
        return Containment::PassOn;
    }
    // a fault outside JIT code (inside a library the program called) goes to that library's
    // handler first when it installed one, as in a rustc build (Chromium handles its own)
    if chained && !jit && !safe {
        return Containment::PassOn;
    }
    if jit || safe || leaf() {
        Containment::Contain
    } else {
        Containment::Die
    }
}

/// Records fault `f` (leave code `code`) for the recovery point: plain stores into this thread's
/// FAULT_REC and a bounded frame walk (signal-safe).
pub(super) unsafe fn record_fault(f: &os::fault::Fault, code: u8) {
    let _ = FAULT_REC.try_with(|r| {
        let r = &mut *r.get();
        r.pending = code;
        r.kind = f.kind;
        r.sig = f.sig;
        r.pc = f.pc;
        r.sp = f.sp;
        r.fp = f.fp;
        r.addr = f.addr;
        r.guard_depth = GUARD_DEPTH.try_with(|g| g.get()).unwrap_or(0);
        r.const_eval_depth = CONST_EVAL_DEPTH.try_with(|g| g.get()).unwrap_or(0);
        r.n = if in_jit_code(f.pc) { walk_fp_bounded(f.fp, f.sp, &mut r.raw) } else { scan_jit_stack(f, &mut r.raw) };
    });
}

/// Takes this thread's expired watch, if one is due: marks it hit and owning the unwind
/// (WATCHDOG_EXPIRED). Signal-safe: atomics, const thread-locals and the clock.
pub(super) unsafe fn take_expired_watch() -> bool {
    // An enclosing timeout is already moving through inner guard cleanups. A
    // second expired timer must not replace its ownership before it reaches home.
    if WATCHDOG_EXPIRED.with(|t| t.get() != 0) {
        return false;
    }
    // Kicks carry no token on Unix. Validate against this thread's live deadline
    // chain, so a queued signal can never expire a later, still-in-budget call.
    WATCHDOG_CURRENT.with(|current| {
        let mut p = current.get();
        let now = std::time::Instant::now();
        let mut selected: *const WatchdogCall = std::ptr::null();
        while !p.is_null() {
            let call = &*p;
            if call.expiry().is_some_and(|d| now >= d) && !call.hit.load(Ordering::Acquire)
                && (selected.is_null() || call.expiry() < (*selected).expiry()) {
                selected = p;
            }
            p = call.parent.as_ref().map_or(std::ptr::null(), std::sync::Arc::as_ptr);
        }
        if selected.is_null() {
            return false;
        }
        (*selected).hit.store(true, Ordering::Release);
        WATCHDOG_EXPIRED.with(|t| t.set((*selected).token));
        true
    })
}

/// A program wait's end or interruption (relax std's sync/raw.rs futex_wait and sleep, through
/// inspect's wait hooks): a watch that expired while this thread waited unwinds here as a hang.
/// Its kick lands in the wait, outside JIT code, where on_fault_locked ignores it, and ends the
/// wait's system call with EINTR (the watchdog signal has no SA_RESTART): std's futex wait then
/// calls relax_wait_interrupted, and a sleep soon reaches relax_wait_leave. So a test blocked on
/// a lock no one releases, or polling with sleeps for something that never happens, is reported
/// as surely as a spinning one. `leave_wait`: the wait's own leave, when the
/// thread is still inside it (its EINTR, relax_wait_interrupted); it runs only before an unwind.
pub(crate) fn watchdog_at_wait(leave_wait: impl FnOnce()) {
    // (most waits: a thread no watch is armed on; a forked child: no worker keeps its watch current)
    if WATCHDOG_CURRENT.with(|c| c.get().is_null()) || crate::owner::in_fork_child() {
        return;
    }
    unsafe {
        if cur_unit().is_null() || *ctx_ptr() == 0 || !take_expired_watch() {
            return;
        }
        leave_wait();
        record_hang_here();
        let leave: rt_fn_ty!(fn(*mut u64, u64) -> !) = std::mem::transmute((&*cur_unit()).leave as usize);
        leave(ctx_ptr(), 3)
    }
}

/// record_fault of a hang taken at a runtime hook JIT code called: the frames are this thread's
/// chain from here, from the first return address into JIT code on (the JIT frame is the pc).
#[inline(never)]
pub(super) unsafe fn record_hang_here() {
    let fp = own_frame_pointer!();
    let here = &fp as *const u64 as u64;
    let _ = FAULT_REC.try_with(|r| {
        let r = &mut *r.get();
        let n = walk_fp_bounded(fp, here.min(fp), &mut r.raw);
        let first = r.raw[..n].iter().position(|&ret| in_jit_code(ret.wrapping_sub(1))).unwrap_or(n);
        r.pending = 3;
        r.kind = os::fault::Kind::Watchdog;
        r.sig = 0;
        r.pc = if first < n { r.raw[first] } else { 0 };
        r.sp = here;
        r.fp = fp;
        r.addr = 0;
        r.guard_depth = GUARD_DEPTH.try_with(|g| g.get()).unwrap_or(0);
        r.const_eval_depth = CONST_EVAL_DEPTH.try_with(|g| g.get()).unwrap_or(0);
        let from = (first + 1).min(n);
        r.raw.copy_within(from..n, 0);
        r.n = n - from;
    });
}

/// At the recovery point after `leave` (normal context, on the thread's own stack): the fault
/// the handler recorded becomes the PanicInfo, with the policy applied here -- poisoned note,
/// report, or the end of the process by the fault's signal.
pub(super) unsafe fn materialize_fault() {
    use os::fault::Kind;
    let rec = match FAULT_REC.try_with(|r| { let v = *r.get(); (*r.get()).pending = 0; v }) {
        Ok(v) if v.pending != 0 => v,
        _ => return,
    };
    ensure_altstack();
    // Fatal runs need a direct report before symbolication or any owner call can fail.
    let f = os::fault::Fault { kind: rec.kind, sig: rec.sig, pc: rec.pc, sp: rec.sp, fp: rec.fp, addr: rec.addr, lr: 0 };
    if rec.pending != 3 && rec.guard_depth == 0 && !(rec.const_eval_depth > 0 && (&*cur_unit()).prog.session.options.const_fuel)
        && FAULTS_FATAL.load(Ordering::Relaxed) && !crate::domain::in_app_domain() {
        raw_fault_line(&f, "fatal fault in program code: the process ends", &rec.raw[..rec.n.min(16)], !in_jit_code(rec.pc));
        raw_report_frames(&f, &rec.raw[..rec.n], !in_jit_code(rec.pc));
    }
    let frames = frames_from_raw(rec.pc, false, &rec.raw[..rec.n]);
    if rec.pending == 3 {
        PANIC.with(|p| *p.borrow_mut() = Some(PanicInfo { kind: "hang".to_string(), message: watchdog_message(), site: u64::MAX, frames, fault_addr: 0, location: String::new() }));
        return;
    }
    let kind = match rec.kind {
        Kind::Segv | Kind::Bus if is_stack_fault(rec.addr, rec.sp) => "stack overflow",
        Kind::Segv => "segfault",
        Kind::Bus => "bus error",
        Kind::Ill => "illegal instruction",
        Kind::Fpe => "arithmetic fault",
        Kind::Trap => "trap",
        _ => "signal",
    };
    let label = f.label();
    let pinfo = PanicInfo { kind: kind.to_string(), message: format!("{} at {:#x}", label, rec.addr), site: u64::MAX, frames, fault_addr: rec.addr, location: String::new() };
    if fault_policy(&label, &pinfo, rec.guard_depth, rec.const_eval_depth) {
        crate::inspect::flightrec::fault_dump(&format!("{} {}", kind, pinfo.message));
        os::fault::die_by(rec.sig);
    }
    PANIC.with(|p| *p.borrow_mut() = Some(pinfo));
}

/// JIT trampoline in front of a (never returning) host panic function: passes the caller's
/// frame (frame pointer, return address) as arguments 6 and 7 (thread-safe, no globals).
#[cfg(target_arch = "aarch64")]
pub(super) fn panic_tramp(target: u64) -> Vec<u8> {
    x64::panic_tramp(target)
}

#[cfg(not(target_arch = "aarch64"))]
pub(super) fn panic_tramp(target: u64) -> Vec<u8> {
    let mut b = Vec::new();
    // Entered by `call` (rsp = 8 mod 16, [rsp] = the JIT return address). Builds the register
    // block [rbp, return address, rbx, r12, r13, r14, r15, rdi, rsi, rdx, rcx, r8, r9] on the
    // stack and passes its address as argument 7 (SysV: the first stack argument): the target
    // sees [rsp] = a return slot, [rsp+8] = the block, [rsp+16] = 0, with rsp = 8 mod 16 as
    // after a call. Never returns.
    push_reg_block(&mut b);
    // mov r11, rsp
    b.extend_from_slice(&[0x49, 0x89, 0xe3]);
    // push 0 ; push r11 ; push r11
    b.extend_from_slice(&[0x6a, 0x00, 0x41, 0x53, 0x41, 0x53]);
    // mov r11, imm64(target); jmp r11
    b.extend_from_slice(&[0x49, 0xbb]);
    b.extend_from_slice(&target.to_le_bytes());
    b.extend_from_slice(&[0x41, 0xff, 0xe3]);
    b
}

/// `regs_call_tramp`'s frame below its frame record at its call (push 0; push r11)
#[cfg(not(target_arch = "aarch64"))]
pub(super) const REGS_CALL_FRAME: u32 = 16;

#[cfg(target_arch = "aarch64")]
pub(super) const REGS_CALL_FRAME: u32 = x64::REGS_CALL_FRAME;

/// JIT trampoline in front of a host function that returns (makepad inspect's breakpoint):
/// the register block of `panic_tramp`, made the frame record (rbp = its address: [rbp, return
/// address] lead it, so frame walks go on into the JIT caller), passed as argument 7 (the first
/// stack argument; argument 8 = 0); calls `target`, restores rbp and returns to the JIT caller.
#[cfg(not(target_arch = "aarch64"))]
pub(super) fn regs_call_tramp(target: u64) -> Vec<u8> {
    let mut b = Vec::new();
    push_reg_block(&mut b);
    // mov r11, rsp ; mov rbp, r11
    b.extend_from_slice(&[0x49, 0x89, 0xe3, 0x4c, 0x89, 0xdd]);
    // push 0 ; push r11 (rsp = 0 mod 16 here: the target sees 8 mod 16 after the call)
    b.extend_from_slice(&[0x6a, 0x00, 0x41, 0x53]);
    // mov rax, imm64(target) ; call rax
    b.extend_from_slice(&[0x48, 0xb8]);
    b.extend_from_slice(&target.to_le_bytes());
    b.extend_from_slice(&[0xff, 0xd0]);
    // add rsp, 16 ; pop rbp ; add rsp, 96 (the rest of the block) ; ret
    b.extend_from_slice(&[0x48, 0x83, 0xc4, 0x10, 0x5d, 0x48, 0x83, 0xc4, 0x60, 0xc3]);
    b
}

/// Pushes the register block of a trampoline entered by `call`: [rbp, return address, rbx,
/// r12..r15, rdi, rsi, rdx, rcx, r8, r9] from rsp up (13 words; the argument registers: makepad
/// inspect `locals` of a stop's innermost call).
#[cfg(not(target_arch = "aarch64"))]
pub(super) fn push_reg_block(b: &mut Vec<u8>) {
    // mov r10, [rsp]
    b.extend_from_slice(&[0x4c, 0x8b, 0x14, 0x24]);
    // push r9 ; push r8 ; push rcx ; push rdx ; push rsi ; push rdi
    b.extend_from_slice(&[0x41, 0x51, 0x41, 0x50, 0x51, 0x52, 0x56, 0x57]);
    // push r15 ; push r14 ; push r13 ; push r12 ; push rbx ; push r10 ; push rbp
    b.extend_from_slice(&[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x53, 0x41, 0x52, 0x55]);
}

#[cfg(target_arch = "aarch64")]
pub(super) fn regs_call_tramp(target: u64) -> Vec<u8> {
    x64::regs_call_tramp(target)
}

impl Unit {
    /// The address JIT code calls to reach `target` (a returning host fn taking a register
    /// block as argument 6) through `regs_call_tramp`, made once per unit and target; None when
    /// this unit makes no code (prebuilt glue only).
    pub(crate) fn regs_tramp(&self, target: u64) -> Option<u64> {
        if self.prog.session.options.no_codegen {
            return None;
        }
        let me = self as *const Unit as usize;
        let mut m = MADE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(x) = m.iter().find(|x| x.0 == me && x.1 == target) {
            return Some(x.2);
        }
        let at = self.emit_glue(&regs_call_tramp(target), "relax::regs_call_tramp", REGS_CALL_FRAME);
        let _k = crate::zone_alloc::kept();
        m.push((me, target, at));
        Some(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A way back is turned where a frame has it, and no other word that looks like one is written.
    #[test]
    fn only_the_ways_back_of_live_frames_are_turned() {
        const SHARED: std::ops::Range<u64> = 0x1000..0x2000;
        const OWN: u64 = 0x5000;
        const NATIVE: u64 = 0x7000;
        const TO: u64 = 0x9000;
        const LIMIT: u64 = 48;
        let shared = |ret| SHARED.contains(&ret);
        let enter = x64::ENTER_FRAME as u64;
        // Three frames up to the entry's. Their callees' records: [caller's fp, way back].
        let run = |change: &dyn Fn(&mut [u64; 64], u64), turn: &dyn Fn(u64)| {
            let mut words = [0u64; 64];
            let base = words.as_ptr() as u64;
            for (fp, next, ret) in [(46, base + 8 * LIMIT + enter, OWN), (36, base + 8 * 46, 0x1100), (26, base + 8 * 36, OWN)] {
                (words[fp], words[fp + 1]) = (next, ret);
            }
            // a list of ways back, as a backtrace keeps, and a lone one in the native callee's frame
            words[28..32].copy_from_slice(&[0x1100, 0x1200, OWN, 0x1100]);
            words[10] = 0x1200;
            change(&mut words, base);
            let before = words;
            turn(std::hint::black_box(&mut words).as_mut_ptr() as u64);
            (0..64).filter(|&i| before[i] != words[i]).map(|i| (i, words[i])).collect::<Vec<_>>()
        };
        let none = |_: &mut [u64; 64], _| {};
        // By the records: of the whole chain alone.
        // SAFETY: the words are this test's, and the walk stays in them.
        let records = |sp: u64, fp: u64| move |base: u64| unsafe { super::turn_recorded_ways_back(base + 8 * sp, base + 8 * fp, base + 8 * LIMIT, TO, shared) };
        assert_eq!(run(&none, &records(4, 26)), [(37, TO)]);
        assert_eq!(run(&|w, _| w[46] = 0, &records(4, 26)), vec![], "records that do not go up to the entry");
        assert_eq!(run(&|w, b| w[20] = b + 8 * 28, &records(4, 20)), vec![], "a register that native code has for itself");
        // SAFETY: as above. The frame pointer is no address of the stack.
        assert_eq!(run(&none, &|base| unsafe { super::turn_recorded_ways_back(base, !7, base + 8 * LIMIT, TO, shared) }), vec![], "the last address");

        // By steps: a native callee has no record. Its way back is in word 12, and it kept the frame
        // pointer of its caller, whose call left the stack pointer at word 13.
        // SAFETY: as above.
        let steps = |native: Option<u64>| move |base: u64| unsafe {
            let step = |at: Frame, top: bool| {
                assert_eq!(top, at.pc == NATIVE);
                if top { return native.map(|sp| Frame { pc: *((base + 8 * sp - 8) as *const u64), sp: base + 8 * sp, fp: at.fp }); }
                let record = at.fp as *const u64;
                (at.fp >= at.sp && at.fp + 16 <= base + 8 * LIMIT).then(|| Frame { pc: *record.add(1), sp: at.fp + 16, fp: *record })
            };
            super::turn_walked_ways_back(Frame { pc: NATIVE, sp: base + 8 * 4, fp: base + 8 * 26 }, base + 8 * LIMIT, TO, shared, step)
        };
        let called = |w: &mut [u64; 64], _: u64| w[12] = 0x1200;
        assert_eq!(run(&called, &steps(Some(13))), [(12, TO), (37, TO)]);
        assert_eq!(run(&called, &steps(None)), vec![], "a native frame that no table tells of");
        assert_eq!(run(&|w, b| { called(w, b); w[36] = 0; }, &steps(Some(13))), vec![], "a frame that leads nowhere");
        // A function pointer that a frame keeps, where a call from there would have its way back if its
        // frame were the entry's: 0x1300 is in a function whose frame is that far above such a word.
        let distance = |ret: u64| match ret { 0x1300 => 8 * (LIMIT - 41) + enter, _ => unreachable!() };
        let decoy = |w: &mut [u64; 64], b: u64| {
            called(w, b);
            w[40] = 0x1300;
            assert_eq!(b + 8 * 41 + distance(w[40]), b + 8 * LIMIT + enter);
        };
        assert_eq!(run(&decoy, &steps(Some(13))), [(12, TO), (37, TO)], "a saved function pointer");
    }

    /// Run with no harness: nothing but a lock sets std's hook.
    const LOCKS: &str = r#"
#![feature(panic_internals, core_intrinsics)]
use core::panicking::UNWINDS;
use std::sync::{atomic::Ordering, Mutex};
static HELD: Mutex<u64> = Mutex::new(0);
static IN_DROP: Mutex<u64> = Mutex::new(0);
struct LocksInDrop;
impl Drop for LocksInDrop { fn drop(&mut self) { *IN_DROP.lock().unwrap() += 1; } }
pub fn state(io: &mut [u64; 4]) {
    io[0] = UNWINDS.load(Ordering::Relaxed) as u64;
    io[1] = HELD.is_poisoned() as u64;
    io[2] = IN_DROP.is_poisoned() as u64;
}
pub fn lock(io: &mut [u64; 4]) { io[3] = *IN_DROP.lock().unwrap(); }
pub fn divide_unlocked(io: &mut [u64; 4]) { let _d = LocksInDrop; io[3] = 1 / io[3]; }
pub fn divide_held(io: &mut [u64; 4]) { let _g = HELD.lock().unwrap(); io[3] = 1 / io[3]; }
pub fn abort_held(_io: &mut [u64; 4]) { let _g = HELD.lock().unwrap(); unsafe { core::intrinsics_rt::abort() } }
"#;
    const UNKNOWN: u64 = 0;
    const NONE: u64 = 1;
    const SEEN: u64 = 2;

    fn locks() -> (Box<Unit>, u32) {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        crate::borrowck::lazy::disable_gandalf();
        let path = std::env::temp_dir().join(format!("relax-unwind-locks-{}.rs", std::process::id()));
        std::fs::write(&path, LOCKS).unwrap();
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "locks", false).unwrap();
        std::fs::remove_file(path).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        (Unit::new(prog, tcx, core), krate)
    }

    /// Runs the program's fn `name`: its panic's message, or its `io`.
    fn run(u: &mut Unit, krate: u32, name: &str) -> Result<[u64; 4], String> {
        let def = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name).unwrap();
        let up = u as *mut Unit;
        let entry = owner::call(owner::Class::Program, || unsafe { let id = (*up).fn_id(FnKey::Inst(def, vec![])); (*up).entry(id) });
        let mut io = [0; 4];
        // SAFETY: the live unit owns the entry, whose one argument is `io`.
        unsafe { call_jit(up, entry, &mut io as *mut _ as u64) }.map_err(|p| p.message)?;
        Ok(io)
    }

    #[test]
    fn a_panic_before_the_first_lock_leaves_locks_asking() {
        isolated_test!(a_panic_before_the_first_lock_leaves_locks_asking);
        let (mut u, krate) = locks();
        assert_eq!(run(&mut u, krate, "state").unwrap(), [UNKNOWN, 0, 0, 0]);
        assert!(run(&mut u, krate, "divide_unlocked").unwrap_err().contains("divide by zero"));
        assert_eq!(u.panic_hook.load(Ordering::SeqCst), 0, "the panic found no hook");
        // the lock its drop took is not poisoned, and the next one hears of the panic
        assert_eq!(run(&mut u, krate, "lock").unwrap()[3], 1);
        assert_eq!(run(&mut u, krate, "state").unwrap(), [SEEN, 0, 0, 0]);
        assert!(run(&mut u, krate, "divide_held").is_err());
        assert_eq!(run(&mut u, krate, "state").unwrap(), [SEEN, 1, 0, 0]);
    }

    #[test]
    fn a_first_abort_poisons_the_lock_held() {
        isolated_test!(a_first_abort_poisons_the_lock_held);
        let (mut u, krate) = locks();
        run(&mut u, krate, "lock").unwrap();
        assert_eq!(run(&mut u, krate, "state").unwrap(), [NONE, 0, 0, 0]);
        assert_eq!(run(&mut u, krate, "abort_held").unwrap_err(), "abort");
        assert_eq!(run(&mut u, krate, "state").unwrap(), [SEEN, 1, 0, 0]);
    }
}
