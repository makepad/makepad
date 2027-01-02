//! Host runtime functions the program calls: formatting, panics, stale-code reports and constant-evaluation fuel.

use super::*;

// ------------------------------------------------------------ host runtime functions

pub(super) fn spec_pad(body: String, spec: u64, numeric: bool) -> String {
    let width = (spec & 0xffff) as usize;
    let align = ((spec >> 33) & 3) as u8;
    let zero = (spec >> 37) & 1 != 0;
    let fill = char::from_u32(((spec >> 48) & 0xffff) as u32).unwrap_or(' ');
    let n = body.chars().count();
    if n >= width {
        return body;
    }
    let pad = width - n;
    if zero && numeric {
        // zeros after sign / 0x prefix
        let (sign, rest) = if body.starts_with('-') || body.starts_with('+') { (body[..1].to_string(), body[1..].to_string()) } else { (String::new(), body.clone()) };
        let (pfx, digits) = if rest.starts_with("0x") || rest.starts_with("0b") || rest.starts_with("0o") { (rest[..2].to_string(), rest[2..].to_string()) } else { (String::new(), rest) };
        return format!("{}{}{}{}", sign, pfx, "0".repeat(pad), digits);
    }
    let fill_s = |k: usize| -> String {
        let mut s = String::new();
        for _ in 0..k {
            s.push(fill);
        }
        s
    };
    let align = if align == 0 { if numeric { 3 } else { 1 } } else { align };
    match align {
        1 => format!("{}{}", body, fill_s(pad)),
        2 => format!("{}{}{}", fill_s(pad / 2), body, fill_s(pad - pad / 2)),
        _ => format!("{}{}", fill_s(pad), body),
    }
}

rt_fn! {
pub(crate) fn rt_fmt_str(p: *const u8, len: u64, spec: u64) {
    let s = unsafe { std::slice::from_raw_parts(p, len as usize) };
    let s = String::from_utf8_lossy(s).into_owned();
    let ty = ((spec >> 40) & 0xff) as u8;
    let body = if ty == b'?' { format!("{:?}", s) } else { s };
    let out = if spec & 0xffff != 0 { spec_pad(body, spec, false) } else { body };
    fmt_append(&out);
}
}

rt_fn! {
pub(super) fn rt_fmt_int(v: u64, kind: u64, spec: u64) {
    let bits = (kind >> 8) as u32;
    let k = kind & 0xff;
    let ty = ((spec >> 40) & 0xff) as u8;
    let alt = (spec >> 36) & 1 != 0;
    let plus = (spec >> 35) & 1 != 0;
    let mask: u64 = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let body = match k {
        3 => (if v != 0 { "true" } else { "false" }).to_string(),
        4 => {
            let c = char::from_u32(v as u32).unwrap_or('?');
            if ty == b'?' {
                format!("{:?}", c)
            } else {
                c.to_string()
            }
        }
        _ => match ty {
            b'x' => {
                if alt {
                    format!("{:#x}", v & mask)
                } else {
                    format!("{:x}", v & mask)
                }
            }
            b'X' => format!("{:X}", v & mask),
            b'b' => format!("{:b}", v & mask),
            b'o' => format!("{:o}", v & mask),
            _ => {
                let s = if k == 1 { format!("{}", v as i64) } else { format!("{}", v) };
                if plus && !s.starts_with('-') {
                    format!("+{}", s)
                } else {
                    s
                }
            }
        },
    };
    let out = spec_pad(body, spec, k == 1 || k == 2);
    fmt_append(&out);
}
}

rt_fn! {
pub(super) fn rt_fmt_float(v: f64, is64: u64, spec: u64) {
    let ty = ((spec >> 40) & 0xff) as u8;
    let has_prec = (spec >> 32) & 1 != 0;
    let prec = ((spec >> 16) & 0xffff) as usize;
    let plus = (spec >> 35) & 1 != 0;
    let body = if is64 != 0 {
        match (ty, has_prec) {
            (b'?', false) => format!("{:?}", v),
            (b'e', _) => format!("{:e}", v),
            (_, true) => format!("{:.*}", prec, v),
            _ => format!("{}", v),
        }
    } else {
        let x = v as f32;
        match (ty, has_prec) {
            (b'?', false) => format!("{:?}", x),
            (b'e', _) => format!("{:e}", x),
            (_, true) => format!("{:.*}", prec, x),
            _ => format!("{}", x),
        }
    };
    let body = if plus && !body.starts_with('-') { format!("+{}", body) } else { body };
    let out = spec_pad(body, spec, true);
    fmt_append(&out);
}
}

pub(super) fn fmt_append(s: &str) {
    FMT.with(|f| {
        let mut v = f.borrow_mut();
        if v.is_empty() {
            v.push(String::new());
        }
        let n = v.len();
        v[n - 1].push_str(s);
    });
}

pub(super) fn fmt_take_top() -> String {
    FMT.with(|f| {
        let mut v = f.borrow_mut();
        if v.is_empty() {
            v.push(String::new());
        }
        let n = v.len();
        std::mem::take(&mut v[n - 1])
    })
}

rt_fn! {
pub(super) fn rt_fmt_push() {
    FMT.with(|f| { let _k = crate::zone_alloc::kept(); f.borrow_mut().push(String::new()) });
}
}

#[repr(C)]
pub struct StrRet {
    pub(super) ptr: *const u8,
    pub(super) len: u64,
}

impl StrRet {
    pub fn new(ptr: u64, len: u64) -> StrRet {
        StrRet { ptr: ptr as *const u8, len }
    }
    pub fn parts(&self) -> (u64, u64) {
        (self.ptr as u64, self.len)
    }
}

/// The address of a runtime entry by name (sandbox.rs wraps some of them).
pub fn rt_entry(name: &str) -> u64 {
    match name {
        "fmt_str" => rt_fmt_str as *const () as u64,
        "fmt_pop" => rt_fmt_pop as *const () as u64,
        "catch_panic" => rt_catch_panic as *const () as u64,
        _ => 0,
    }
}

/// Bytes per thunk (sandbox.rs lays out its own thunk table).
pub fn thunk_size() -> usize {
    THUNK_SIZE
}

/// Sets this thread's block in the OS key (what JIT code reads) and in the runtime's copy.
pub(super) fn set_tls_block(b: *mut u8) {
    os::tls::set(tls_key(), b);
    TLS_BLOCK_COPY.with(|c| c.set(b as u64));
}

/// This thread's thread-local block (allocated on first use).
#[inline]
pub fn tls_block() -> u64 {
    let b = TLS_BLOCK_COPY.try_with(|c| c.get()).unwrap_or(0);
    if b != 0 {
        return b;
    }
    rt_tls_block()
}

/// This thread's thread-local block, 0 when it has none (it never ran JIT code): nothing is
/// allocated.
pub fn tls_block_if_any() -> u64 {
    let b = TLS_BLOCK_COPY.try_with(|c| c.get()).unwrap_or(0);
    if b != 0 {
        return b;
    }
    let _keep = os::proc::KeepLastError::new();
    os::tls::get(tls_key()) as u64
}

rt_fn! {
pub(crate) fn rt_fmt_pop() -> StrRet {
    let s = FMT.with(|f| {
        let mut v = f.borrow_mut();
        let s = v.pop().unwrap_or_default();
        if v.is_empty() {
            v.push(String::new());
        }
        s
    });
    FMT_POPPED.with(|p| {
        *p.borrow_mut() = s;
        let b = p.borrow();
        StrRet { ptr: b.as_ptr(), len: b.len() as u64 }
    })
}
}

rt_fn! {
pub(super) fn rt_fmt_print(stream: u64) {
    let s = fmt_take_top();
    use std::io::Write;
    if stream == 2 {
        let _ = std::io::stderr().write_all(s.as_bytes());
    } else {
        let _ = std::io::stdout().write_all(s.as_bytes());
    }
}
}

rt_fn! {
pub(crate) leaf fn rt_str_eq(p1: *const u8, l1: u64, p2: *const u8, l2: u64) -> u64 {
    if l1 != l2 {
        return 0;
    }
    let a = unsafe { std::slice::from_raw_parts(p1, l1 as usize) };
    let b = unsafe { std::slice::from_raw_parts(p2, l2 as usize) };
    (a == b) as u64
}
}

rt_fn! {
pub(super) leaf fn rt_fmod(a: f64, b: f64) -> f64 {
    a % b
}
}

rt_fn! {
pub(super) leaf fn rt_fmodf(a: f32, b: f32) -> f32 {
    a % b
}
}

/// The frames of a stop as lookup PCs (`PanicInfo::frames`): the top one is `pc` itself
/// when it is the faulting/interrupted instruction (`pc_is_ret` false) and every return
/// address is taken minus one, as unwinders do -- a call that never returns can be the
/// last instruction of its function, and its return address is then the next function.
pub(crate) fn collect_frames(rbp: u64, pc: u64, pc_is_ret: bool) -> Vec<u64> {
    // the chain is read only inside this thread's stack (from here up): a corrupt frame pointer
    // ends the walk instead of faulting
    let here = &rbp as *const u64 as u64;
    if STACK_BOUNDS.try_with(|c| c.get().1).unwrap_or(0) == 0 {
        let _ = STACK_BOUNDS.try_with(|c| c.set(os::fault::stack_bounds_of_self()));
    }
    let mut raw = [0u64; FAULT_FRAMES + 16];
    let n = walk_fp_bounded(rbp, here.min(rbp), &mut raw);
    frames_from_raw(pc, pc_is_ret, &raw[..n])
}

/// `collect_frames` over return addresses already read (a fault handler's record): JIT frames,
/// and the C frames above a stop inside C code up to the JIT code that called it.
/// A stale access's frames (stale.rs): the pc, then the JIT return addresses of the raw walk.
pub(crate) fn stale_frames(pc: u64, raw: &[u64]) -> Vec<u64> {
    frames_from_raw(pc, false, raw)
}

/// A stale access's crash report (stale.rs; off the faulting thread: the owner is asked with a
/// deadline, since the faulting thread may be the owner itself).
pub(crate) fn stale_report(message: &str, frames: &[u64], addr: u64) -> String {
    if cur_unit().is_null() {
        return String::from("{}");
    }
    let info = PanicInfo { kind: "stale access".to_string(), message: message.to_string(), site: u64::MAX, frames: frames.to_vec(), fault_addr: addr, location: String::new() };
    let unit_here = cur_unit() as usize; // the calling thread's unit (the closure runs on the owner)
    owner::call_within(owner::Class::Job, 2000, || unsafe { (&*(unit_here as *mut Unit)).report(&info) }).unwrap_or_else(|| format!("{{\"message\":\"(the owner did not answer: raw frames {:x?})\"}}", frames))
}

/// A stale access into invalidated code (stale.rs, invalid.rs): how the thread got there and who
/// stored the address it used -- the return address of a frame live at the invalidation, a direct
/// call linked to it, a thunk head racing the slot word's update, a slot word, a vtable entry or a
/// raw fn pointer value -- with the code versions involved. `sp_top` / `sp_below`: the words at
/// [sp] and [sp - 8] at the fault (x86-64), `lr`: the link register (arm64). Second: the return
/// address into the caller when the thread was entering the code (a frame the walk misses).
pub(crate) fn stale_code_how(pc: u64, sp_top: u64, sp_below: u64, lr: u64) -> (String, Option<u64>) {
    if cur_unit().is_null() {
        return ("(no unit)".to_string(), None);
    }
    let up = cur_unit() as usize;
    owner::call_within(owner::Class::Job, 2000, move || unsafe { stale_how_in(&*(up as *const Unit), pc, sp_top, sp_below, lr) })
        .unwrap_or_else(|| (format!("(the owner did not answer: pc {:#x}, [sp] {:#x}, [sp-8] {:#x}, lr {:#x})", pc, sp_top, sp_below, lr), None))
}

/// "fn `f` v3 (O1 patch gen 2) at 0x..+0x24", or what else the address is.
pub(super) fn describe_code(u: &Unit, pc: u64) -> Option<String> {
    let mut r = crate::inspect::codever::Resolver::new();
    let c = crate::inspect::codever::describe_pc(u, &mut r, pc)?;
    let version = crate::invalid::why_at(c.start, |w| w.installs.iter().find(|i| i.at == c.start).map(|i| i.version)).flatten();
    let v = version.map(|v| format!(" v{}", v)).unwrap_or_default();
    let gen = if c.gen > 0 { format!(" gen {}", c.gen) } else { String::new() };
    let dead = if crate::stale::lookup(c.start).is_some() { ", invalidated" } else { "" };
    Some(format!("fn `{}`{} ({} {}, {}{}{}) {:#x}+{:#x} at {}", short_name(&u.display_name(c.slot)), v, c.kind.tier_name(), c.kind.origin_name(), c.state, gen, dead, c.start, pc - c.start, c.at))
}

pub(super) enum CallKind {
    Direct(u64),
    Indirect,
    Unknown,
}

/// The call instruction ending at return address `ret`.
pub(super) fn call_before(ret: u64) -> CallKind {
    if !in_jit_code(ret.wrapping_sub(8)) || crate::stale::overlaps(ret.wrapping_sub(8), ret) {
        return CallKind::Unknown;
    }
    #[cfg(target_arch = "aarch64")]
    {
        let i = unsafe { std::ptr::read_volatile((ret - 4) as *const u32) };
        if i & 0xfc00_0000 == 0x9400_0000 {
            let imm = (((i & 0x03ff_ffff) << 6) as i32 >> 6) as i64 * 4;
            return CallKind::Direct((ret - 4).wrapping_add(imm as u64));
        }
        if i & 0xffff_fc1f == 0xd63f_0000 {
            return CallKind::Indirect;
        }
        CallKind::Unknown
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let b = |k: u64| unsafe { std::ptr::read_volatile((ret - k) as *const u8) };
        if b(5) == 0xe8 {
            let rel = unsafe { std::ptr::read_unaligned((ret - 4) as *const i32) } as i64;
            return CallKind::Direct(ret.wrapping_add(rel as u64));
        }
        // FF /2: call r/m64 (register, [reg+disp8], [rip/reg+disp32], with or without REX)
        if [2u64, 3, 4, 6, 7].iter().any(|&k| b(k) == 0xff && (b(k - 1) >> 3) & 7 == 2) {
            return CallKind::Indirect;
        }
        CallKind::Unknown
    }
}

/// Where the program keeps the address `pc` as a value: slot table words, vtable entries.
pub(super) fn stored_where(u: &Unit, pc: u64) -> Vec<String> {
    let mut out = Vec::new();
    for id in 0..u.fns.len() as u32 {
        if slot_word(u, id) == pc {
            out.push(format!("slot `{}`'s table word", short_name(&u.display_name(id))));
        }
    }
    for ((t, d), at) in u.vtables.snapshot() {
        // (vtables are read-only data objects: words up to the data area's end only)
        for k in (0..40u64).take_while(|k| at >= u.ro_base && at + 8 * k + 8 <= u.data_end) {
            let w = unsafe { std::ptr::read_volatile((at + 8 * k) as *const u64) };
            if w == pc {
                out.push(format!("vtable of `{}` as `{}` (word {})", crate::typeck::ty_to_string(false, &u.prog, &u.tcx, t), crate::typeck::ty_to_string(false, &u.prog, &u.tcx, d), k));
            }
        }
    }
    out
}

pub(super) unsafe fn stale_how_in(u: &Unit, pc: u64, sp_top: u64, sp_below: u64, lr: u64) -> (String, Option<u64>) {
    let here = describe_code(u, pc).unwrap_or_else(|| format!("{:#x} (no code body recorded there)", pc));
    // the slot word's history: what the slot runs now, and when this version went in
    let mut history = String::new();
    if let Some((start, _, id)) = u.code.read().unwrap_or_else(|e| e.into_inner()).entry_at(pc) {
        let f = &u.fns[id as usize];
        let rec = crate::invalid::why_at(start, |w| (w.installs.iter().find(|i| i.at == start).copied(), w.by_gen, w.group));
        if let Some((ins, by, g)) = rec {
            let age = ins.map(|i| format!("installed {} ms before as v{}", crate::clock::wall_ns().saturating_sub(i.t_ns) / 1_000_000, i.version)).unwrap_or_default();
            history = format!("; slot `{}`: this code ({:?}) {}, invalidated by {}; the slot now runs v{} at {:#x}", short_name(&u.display_name(id)), g, age, if by > 0 { format!("patch gen {}", by) } else { "the module's unload".to_string() }, f.version, slot_word(u, id));
        }
    }
    let returned = if cfg!(target_arch = "aarch64") { lr == pc } else { sp_below == pc };
    if returned {
        return (format!("RETURNED into {}: a return address pushed by this version's own call while it was current (its frame was on the stack when the code was invalidated; the callee returned into it){}", here, history), None);
    }
    let start = u.code.read().unwrap_or_else(|e| e.into_inner()).entry_at(pc).map(|e| e.0);
    let ret = if cfg!(target_arch = "aarch64") { lr } else { sp_top };
    let caller = describe_code(u, ret.wrapping_sub(1));
    if start != Some(pc) {
        return (format!("JUMPED into the middle of {} (not a call or a return){}", here, history), None);
    }
    let Some(caller) = caller else {
        return (format!("ENTERED {} from {:#x} (not JIT code: a host callback or a stored fn pointer called by host code){}", here, ret, history), Some(ret));
    };
    let how = match call_before(ret) {
        CallKind::Direct(t) if t == pc => format!("CALLED DIRECTLY by {}: that code was linked to this version's address when it was built (the caller's code version stored it)", caller),
        CallKind::Direct(t) => match u.slots.find(0, t) {
            Some((slot, _)) if slot_word(u, slot) == pc => format!("CALLED through slot `{}`'s thunk by {}: the slot still names this code (a fn pointer the program kept is the slot's thunk; its code was invalidated and nothing replaced it)", short_name(&u.display_name(slot)), caller),
            Some((slot, _)) => format!("CALLED through slot `{}`'s thunk by {}: the thunk head still jumped to this version (a call racing the slot word's update; the word is now {:#x})", short_name(&u.display_name(slot)), caller, slot_word(u, slot)),
            None if u.code.read().unwrap_or_else(|e| e.into_inner()).entry_pad_at(t).is_some() => format!("CALLED through this version's entry pad by {}: a call racing the slot word's update", caller),
            None if u.veneers.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(_, &v)| v == t) => format!("CALLED through a veneer at {:#x} by {}: the veneer was placed for this version's address", t, caller),
            None => format!("CALLED by {} through {:#x}", caller, t),
        },
        CallKind::Indirect => {
            let w = stored_where(u, pc);
            if w.is_empty() {
                format!("CALLED INDIRECTLY by {} through a fn pointer value that no slot word or vtable holds: a raw code address the program kept (a closure's or a copied vtable entry, a host callback)", caller)
            } else {
                format!("CALLED INDIRECTLY by {} (a fn pointer value: a slot's thunk jumps through its table word); this code's address is stored in: {} -- the slot still names invalidated code", caller, w.join(", "))
            }
        }
        CallKind::Unknown => format!("ENTERED from {} (the instruction before the return address is no call)", caller),
    };
    (format!("{} -> {}{}", how, here, history), Some(ret))
}

pub(super) fn frames_from_raw(pc: u64, pc_is_ret: bool, raw: &[u64]) -> Vec<u64> {
    frames_from_raw_in(cur_unit(), pc, pc_is_ret, raw, None)
}

/// The return addresses of the calling thread's frame chain from `fp` (signal-safe: no
/// allocation, no lock, no thread-local with a destructor), for `frames_from_raw_in` on another
/// thread: os/fault.rs's abort report.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(crate) fn raw_frames_here(fp: u64, out: &mut [u64]) -> usize {
    if STACK_BOUNDS.try_with(|c| c.get().1).unwrap_or(0) == 0 {
        return walk_fp_checked(fp, out);
    }
    let here = &fp as *const u64 as u64;
    walk_fp_bounded(fp, here.min(fp), out)
}

/// `walk_fp_bounded` of a thread that never recorded its stack bounds (asking for them here is not
/// safe: glibc's pthread_getattr_np allocates, in the heap an abort may have found corrupt): only
/// aligned, strictly rising frame addresses, each read checked. Signal-safe.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(crate) fn walk_fp_checked(mut fp: u64, out: &mut [u64]) -> usize {
    let mut n = 0;
    while n < out.len() && fp != 0 && fp & 7 == 0 {
        let (Some(next), Some(ret)) = (os::fault::read_word_checked(fp), os::fault::read_word_checked(fp + 8)) else {
            break;
        };
        out[n] = ret;
        n += 1;
        if next <= fp {
            break;
        }
        fp = next;
    }
    n
}

/// `frames_from_raw` of the thread whose unit is `up`, on any thread. `skipped` (an abort's
/// report, Unit::report_nowait): the code table's lock is tried, not waited for; held, every
/// frame is kept and `skipped` says so.
pub(crate) fn frames_from_raw_in(up: *mut Unit, pc: u64, pc_is_ret: bool, raw: &[u64], skipped: Option<&mut Vec<&'static str>>) -> Vec<u64> {
    use std::sync::TryLockError;
    let mut frames = vec![pc.wrapping_sub(pc_is_ret as u64)];
    if up.is_null() {
        return frames;
    }
    let u = unsafe { &*up };
    let tried = match skipped {
        None => None,
        Some(sk) => match u.code.try_read() {
            Ok(t) => Some(t),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => {
                sk.push("frames: code table lock held, C frames kept");
                frames.extend(raw.iter().map(|r| r.wrapping_sub(1)));
                return frames;
            }
        },
    };
    let is_jit = |pc: u64| match &tried {
        Some(t) => t.slot_at(pc).is_some(),
        None => u.find_fn(pc).is_some(),
    };
    // a stop inside C code (a libc abort/trap): its frames (frame pointers are kept on both
    // targets) are skipped up to the JIT code that called it
    let mut in_c = !is_jit(frames[0]);
    let mut c_frames = 0;
    for r in raw {
        let ra = r.wrapping_sub(1);
        if !is_jit(ra) {
            c_frames += 1;
            if !in_c || c_frames > 16 {
                break;
            }
            continue;
        }
        in_c = false;
        frames.push(ra);
    }
    frames
}

/// Reports a panic and leaves to the recovery point; with the register block of a panic
/// trampoline (`regs`) and its frame's sp, the frames' cleanup pads run on the way (unwind_walk).
#[allow(clippy::too_many_arguments)]
pub(super) fn raise_with(kind: &str, message: String, site: u64, fault: u64, rbp: u64, ret: u64, regs: *const u64, sp: u64) -> ! {
    let frames = collect_frames(rbp, ret, true);
    let location = PANIC_LOC.with(|l| std::mem::take(&mut *l.borrow_mut()));
    let info = PanicInfo { kind: kind.to_string(), message, site, frames, fault_addr: fault, location };
    if unsafe { *ctx_ptr() } == 0 {
        // no recovery point on this thread (a thread JIT code started, or a C callback on
        // a foreign thread): report and abort, as panic=abort does
        // (rustc: a panic escaping a function that cannot unwind -- an `extern "C"` thread
        // start routine, a C callback -- aborts with "panic in a function that cannot
        // unwind": core/src/panicking.rs panic_cannot_unwind, mir_transform
        // abort_unwinding_calls.rs). The message goes first, then the report.
        let unit_here = cur_unit() as usize; // the calling thread's unit (the closure runs on the owner)
        let r = owner::call(owner::Class::Job, || unsafe { (&*(unit_here as *mut Unit)).report(&info) });
        eprintln!("relax: {} on a thread without a recovery point: {}\n  panic in a function that cannot unwind, aborting\n  report: {}", kind, info.message, r);
        std::process::abort();
    }
    // makepad inspect: a watched run parks the panic here, stack intact, until a client decides
    // (a resume_unwind continues a panic inspect already parked: no second park). Not in the
    // proc-macro world: a macro's panic (a confined macro's refused call among them) is its
    // expansion's error, reported where it is expanded, and no live edit resumes it
    let in_macro_world = { let u = cur_unit(); !u.is_null() && unsafe { (*u).aux } };
    let rethrow = RETHROW.with(|c| c.replace(false));
    if !in_macro_world && !rethrow {
        crate::inspect::events::on_panic(&info, regs);
    } else if !in_macro_world {
        // std's resume_unwind starts a fresh unwind, which searches for its catch anew: a panic the
        // program caught without parking and now rethrows parks if this unwind leaves the program
        // (said where it began; its frames are the rethrow's, the ones below unwound already)
        if let Some(began) = crate::inspect::events::rethrow_of_caught(&info.message) {
            let mut at = info.clone();
            if !began.is_empty() {
                at.location = began;
            }
            crate::inspect::events::on_panic(&at, regs);
        }
    }
    // the run ended meanwhile (a parked panic resumed as a restart, or another thread's end): its
    // frames' cleanups are code of the ended run, which never runs again, and their unwind
    // trailers are gone with it. The thread leaves the run from here, holding nothing.
    if crate::domain::current_is_ending() {
        CLEANING.with(|c| c.set(0));
        UNWINDING.with(|c| c.set(false));
        unsafe { leave_ended_run() }
    }
    PANIC.with(|p| *p.borrow_mut() = Some(info));
    FMT.with(|f| {
        let mut v = f.borrow_mut();
        v.clear();
        v.push(String::new());
    });
    if !regs.is_null() {
        unsafe { unwind_walk(regs, sp) }
    }
    CLEANING.with(|c| c.set(0));
    UNWINDING.with(|c| c.set(false));
    unsafe {
        let leave: rt_fn_ty!(fn(*mut u64, u64) -> !) = std::mem::transmute((&*cur_unit()).leave as usize);
        leave(ctx_ptr(), 1)
    }
}

/// The text of a native panic payload: its message, or what a control payload means.
pub(crate) fn payload_text(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        return s.to_string();
    }
    if let Some(s) = p.downcast_ref::<String>() {
        return s.clone();
    }
    if let Some(b) = p.downcast_ref::<crate::preempt::PublishBail>() {
        return format!("a publish to the compiler's owner bailed (rule I-PUB: {} for slots {:?})", b.what, b.slots);
    }
    if p.is::<crate::preempt::OwnerBusy>() {
        return "the compiler's owner was busy with an earlier request (OwnerBusy)".to_string();
    }
    if p.is::<crate::preempt::Preempted>() {
        return "the work was preempted (Preempted)".to_string();
    }
    if p.is::<crate::preempt::NeedsLoad>() {
        return "a build needs a module the lazy selection skipped (NeedsLoad)".to_string();
    }
    if p.is::<crate::preempt::NeedsUnit>() {
        return "lowering ahead needs the unit lock (NeedsUnit)".to_string();
    }
    if p.is::<owner::ExitParked>() {
        return "the process is ending (ExitParked)".to_string();
    }
    "(a panic payload of another type)".to_string()
}

/// An owner request transfers its original panic position to the requester.
/// Read it here, before a further call to the owner can replace it.
pub(crate) fn panic_diagnostic(p: &(dyn std::any::Any + Send)) -> String {
    format!("{}{}", payload_text(p), ice_location())
}

/// Runs the body of a native entry JIT code calls (rt_fn!, and the `extern "C"` hooks std::relax
/// and the runtime glue call) so that a native panic never unwinds into the JIT frames above it:
/// rt_boundary_panic.
#[inline(always)]
pub(crate) fn host_boundary<R>(entry: &'static str, f: impl FnOnce() -> R) -> R {
    // (JIT code a provided crate's op called directly, as a trait method: the runtime is the process's)
    let _kept = crate::zone_alloc::kept();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(p) => rt_boundary_panic(entry, p),
    }
}

/// A native panic reached a runtime entry JIT code called (rt_fn!, rt_abi.rs). It must not unwind
/// on: the JIT frames above have no native unwind tables, so the unwinder's search fails at them
/// ("failed to initiate panic, error 5") and aborts, and the owner's silent hook printed nothing.
/// It is printed here with its payload and continues as a Relax panic of the calling JIT code: to
/// that code's recovery point (its catch_unwind, its thread's start); without one, an abort with
/// the message (raise_with).
#[cold]
#[inline(never)]
pub(crate) fn rt_boundary_panic(entry: &str, p: Box<dyn std::any::Any + Send>) -> ! {
    // this thread's own panic of JIT code, raised in native code below the JIT code that called
    // this entry (unwind_walk's native raise of a callback the entry ran): it leaves to the
    // recovery point, as when it was raised
    let p = match p.downcast::<relax_api::CallerPanic>() {
        Ok(mut c) => {
            c.end = None;
            drop(c);
            leave_pending_panic()
        }
        Err(p) => p,
    };
    let message = format!("internal error in the JIT runtime entry `{}`: {}", entry, panic_diagnostic(&*p));
    eprintln!("relax: {}", message);
    crate::inspect::flightrec::event("rt.boundary", &message, 0, 0);
    drop(p);
    let fp = own_frame_pointer!();
    let ret = if fp == 0 { 0 } else { unsafe { *((fp + 8) as *const u64) } };
    raise_with("panic", message, 0, 0, fp, ret, std::ptr::null(), 0)
}

pub(crate) const LONG_RUNNING_CONST_EVAL: &str = "constant evaluation is taking a long time";

/// The panic kind of that stop (a distinct kind, not a message).
pub(crate) const LONG_RUNNING_KIND: &str = "long_running_const_eval";

/// One step of the constant being evaluated on this thread (a constant-evaluation twin's call or
/// loop back edge, ctfe_twin.rs): at the limit, the evaluation ends as `long_running_const_eval`.
pub(crate) fn const_fuel_tick() {
    if !in_const_eval() { return; }
    let Ok((n, limit)) = CONST_FUEL.try_with(|c| { let (n, l, o) = c.get(); c.set((n + 1, l, o)); (n + 1, l) }) else { return };
    if n == limit {
        leave_thread(LONG_RUNNING_KIND, LONG_RUNNING_CONST_EVAL.to_string());
    }
}

/// A promoted's evaluation inside the constant's begins (`begin`) or ends (lower.rs
/// promoted_call): rustc evaluates a promoted as a constant of its own, with its own steps and
/// the same limit; the constant's steps go on after it.
pub(crate) fn const_fuel_promoted(begin: bool) {
    if !in_const_eval() { return; }
    let _ = CONST_FUEL.try_with(|c| { let (n, l, o) = c.get(); c.set(if begin { (0, l, n) } else { (o, l, 0) }); });
}

/// The check-mode interpreter's verdict on a constant (Unit::check_initializer).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InterpVerdict {
    /// it reported an error or the deny-level lint: no value, as rustc stops there
    Rejected,
    /// it evaluated the constant: the native run has no step limit
    Accepted,
    /// none (no check, a generic constant, outside its subset): the native step limit decides
    None,
}

/// One evaluation's own counter: the enclosing evaluation's is saved and comes back.
pub(super) struct ConstEvalScope { pub(super) saved_fuel: (u64, u64, u64), pub(super) saved_coverage: Option<(*mut u64, u64)> }

impl ConstEvalScope {
    /// `limited`: the step limit applies at a deny level of the lint. Not when the check-mode
    /// interpreter evaluated the constant: its count is rustc's, the native one only follows it.
    pub(super) fn enter(prog: &Program, d: DefId, limited: bool) -> ConstEvalScope {
        use relax_types::const_eval::interp::{LINT_TERMINATOR_LIMIT, TINY_LINT_TERMINATOR_LIMIT};
        let level = relax_types::lint::level(prog, d, &relax_types::lint::LONG_RUNNING_CONST_EVAL);
        let at = if prog.session.options.tiny_const_eval_limit { TINY_LINT_TERMINATOR_LIMIT } else { LINT_TERMINATOR_LIMIT };
        let limit = if limited && level >= relax_types::lint::Level::Deny { at } else { u64::MAX };
        let saved_fuel = CONST_FUEL.try_with(|c| c.replace((0, limit, 0))).unwrap_or((0, u64::MAX, 0));
        let _ = CONST_EVAL_DEPTH.try_with(|g| g.set(g.get() + 1));
        let saved_coverage = crate::coverage::on().then(|| unsafe {
            let mask = (rt_tls_block() + TLS_COVERAGE_DISABLED as u64) as *mut u64;
            let previous = *mask;
            *mask = u64::MAX;
            (mask, previous)
        });
        ConstEvalScope { saved_fuel, saved_coverage }
    }
}

impl Drop for ConstEvalScope {
    fn drop(&mut self) {
        if let Some((mask, previous)) = self.saved_coverage { unsafe { *mask = previous; } }
        let _ = CONST_EVAL_DEPTH.try_with(|g| g.set(g.get().saturating_sub(1)));
        let _ = CONST_FUEL.try_with(|c| c.set(self.saved_fuel));
    }
}

/// A constant's initializer is being evaluated on this thread (run_init_code).
pub(crate) fn in_const_eval() -> bool {
    CONST_EVAL_DEPTH.try_with(|g| g.get()).unwrap_or(0) > 0 && unsafe { *ctx_ptr() } != 0
}

/// A constant's evaluation inside a `makepad check`: its failures are diagnostics.
pub(crate) fn in_checked_const_eval() -> bool {
    in_const_eval() && unsafe { !cur_unit().is_null() && (&*cur_unit()).prog.session.options.const_fuel }
}

/// Ends the run of the calling thread's `call_jit_in` with the panic recorded for it already
/// (PANIC): a panic that reached the edge of a function that cannot unwind, in a constant's
/// evaluation, fails the evaluation (rustc's interpreter has no unwinding ABI to abort at).
pub(crate) fn leave_pending_panic() -> ! {
    CLEANING.with(|c| c.set(0));
    UNWINDING.with(|c| c.set(false));
    unsafe {
        let leave: rt_fn_ty!(fn(*mut u64, u64) -> !) = std::mem::transmute((&*cur_unit()).leave as usize);
        leave(ctx_ptr(), 1)
    }
}

/// Ends the run of the calling thread's `call_jit_in` without a panic report: it returns
/// `Err(PanicInfo { kind, message })` to its caller (a domain's `process::exit`, domain.rs). The
/// frames in between run no cleanups. A program thread with no `call_jit_in` left goes to its last
/// point (`run_thread_body`). A thread with neither (native code called into JIT code) cannot
/// leave: it parks for good.
pub(crate) fn leave_thread(kind: &str, message: String) -> ! {
    // The host reads the record after the program's heap is gone. No guard on the way out drops: the
    // recovery point is in this phase too.
    let _kept = crate::zone_alloc::kept();
    let mut ctx = ctx_ptr();
    if unsafe { *ctx } == 0 {
        ctx = END_CTX.with(|c| c.get() as *mut u64);
    }
    if unsafe { *ctx } == 0 {
        loop {
            std::thread::park();
        }
    }
    let info = PanicInfo { kind: kind.to_string(), message, site: u64::MAX, frames: Vec::new(), fault_addr: 0, location: String::new() };
    PANIC.with(|p| *p.borrow_mut() = Some(info));
    CLEANING.with(|c| c.set(0));
    UNWINDING.with(|c| c.set(false));
    unsafe {
        let leave: rt_fn_ty!(fn(*mut u64, u64) -> !) = std::mem::transmute((&*cur_unit()).leave as usize);
        leave(ctx, 1)
    }
}

// Panic entries are reached through `panic_tramp`, which passes the JIT caller's frame
// (frame pointer, return address) as arguments 6 and 7 (x6/x7 on arm64, the first two
// stack arguments on x86-64), so entries keep up to six arguments of their own.

pub(super) const HYDRATE_FAILED_KIND: &str = "hydration failed";

rt_fn! {
#[allow(clippy::too_many_arguments)]
pub(super) fn rt_hydrate_failed(_a0: u64, _a1: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, regs: *const u64, _a7: u64) {
    let ctx = unsafe { *ctx_ptr() };
    let end = has_end_ctx();
    let u = unsafe { &*cur_unit() };
    // what stops a lazy call's wait for the restore (pool_before_front: the app quit, the
    // run's code ended, the exit began), or the thread's domain ending
    let shutdown = u.pool_stopped() || crate::domain::current_is_ending();
    let failure = u.hydrate.failure_message();
    let stranded = ctx == 0 && !end;
    // A native call with no recovery point cannot return through a missing
    // function. Thread-local destructors have their own point in tls_dtor.
    let leave = shutdown || stranded && failure.is_some();
    let msg = failure.unwrap_or_else(|| {
        if shutdown { "hydration unavailable during shutdown".into() }
        else if owner::is_owner() { "hydration unavailable on compiler owner thread".into() }
        else { "cannot resolve lazy pool slot".into() }
    });
    // Host TLS may already be destroyed. Leave the destructor without a stack walk.
    if in_thread_exit() && ctx != 0 { leave_thread(HYDRATE_FAILED_KIND, msg); }
    if leave {
        if stranded {
            eprintln!("relax: a thread with no way back stops in code it cannot get ({HYDRATE_FAILED_KIND}: {msg})");
        }
        drop(msg);
        CLEANING.with(|c| c.set(0));
        UNWINDING.with(|c| c.set(false));
        unsafe { leave_ended_run() }
    }
    if ctx == 0 {
        if end { leave_thread(HYDRATE_FAILED_KIND, msg); }
        eprintln!("relax: {msg}");
        std::process::abort();
    }
    let frames = if regs.is_null() { Vec::new() } else { unsafe { collect_frames(*regs, *regs.add(1), true) } };
    let location = PANIC_LOC.with(|l| std::mem::take(&mut *l.borrow_mut()));
    // Neither a cleanup pad nor std's panic hook can safely make another
    // lazy call through a failed front. Return to the host recovery point.
    let info = PanicInfo { kind: HYDRATE_FAILED_KIND.into(), message: msg, site: u64::MAX, frames, fault_addr: 0, location };
    PANIC.with(|p| *p.borrow_mut() = Some(info));
    FMT.with(|f| { let mut v = f.borrow_mut(); v.clear(); v.push(String::new()); });
    leave_pending_panic()
}
}

rt_fn! {
#[allow(clippy::too_many_arguments)]
pub(super) fn rt_panic_site(site: u64, _a1: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, regs: *const u64, _a7: u64) {
    raise_runtime_panic(fmt_take_top(), site, true, regs)
}
}

rt_fn! {
#[allow(clippy::too_many_arguments)]
pub(super) fn rt_panic_bounds(idx: u64, len: u64, site: u64, _a3: u64, _a4: u64, _a5: u64, regs: *const u64, _a7: u64) {
    let msg = format!("index out of bounds: the len is {} but the index is {}", len, idx);
    raise_runtime_panic(msg, site, false, regs)
}
}

pub(super) type RuntimePanicHook = extern "C" fn(*const u8, usize, *const u8, usize, u32, u32, bool);

/// Sets std's hook. 1 if a panic may have begun to unwind without it (`unwind_hook`), else 0.
/// (A std that declares no result ignores it.)
pub(super) extern "C" fn relax_set_panic_hook(hook: RuntimePanicHook) -> u8 {
    let u = unsafe { &*cur_unit() };
    u.panic_hook.store(hook as usize, Ordering::SeqCst);
    u.unwind_seen.load(Ordering::SeqCst) as u8
}

/// std's hook for a panic that is about to unwind. Every runtime entry that starts an unwind asks
/// here first: it marks the unit and then reads the hook, as `relax_set_panic_hook` sets the hook
/// and then reads the mark. So either the panic finds the hook, or std hears of the panic.
fn unwind_hook() -> Option<RuntimePanicHook> {
    let u = unsafe { &*cur_unit() };
    u.unwind_seen.store(true, Ordering::SeqCst);
    let hook = u.panic_hook.load(Ordering::SeqCst);
    (hook != 0 && !in_const_eval()).then(|| unsafe { std::mem::transmute(hook) })
}

/// `unwind_hook` for a panic with no report left to make: a null file asks std only to mark its
/// UNWINDS and keep the message as the payload, if it has none. A loaded module's panic is another
/// std's, and the host's has asked the runtime since it loaded one (std::relax::Module).
pub(super) fn note_unwind(message: &str) {
    if let Some(hook) = unwind_hook().filter(|_| !crate::sandbox::in_loaded_module()) {
        hook(message.as_ptr(), message.len(), std::ptr::null(), 0, 0, 0, false);
    }
}

/// std's default panic hook (std::panic::trampoline) for the calling program, which std's
/// install_core_hook asks for instead of naming it: a sandboxed module's twins reach that fn
/// (catch_unwind), and the hook reaches what the sandbox refuses them (sandbox.rs c_policy answers
/// 0 there). Its lazy entry, found once per unit; 0 for a std without it.
pub(super) extern "C" fn relax_std_default_hook() -> usize {
    let up = cur_unit();
    let have = unsafe { (*up).std_default_hook.load(Ordering::Acquire) };
    if have != 0 {
        return have;
    }
    let e = owner::call(owner::Class::Program, || unsafe {
        let u = &*up;
        let Some(name) = u.prog.syms.get("trampoline") else { return 0 };
        let found = u.prog.defs.iter().enumerate().find(|(i, d)| {
            d.name == name && d.kind == DefKind::Fn && u.prog.def_path(DefId(*i as u32)) == "std::panic::trampoline"
        });
        match found {
            Some((i, _)) => u.entry(u.fn_id(FnKey::Inst(DefId(i as u32), Vec::new()))) as usize,
            None => 0,
        }
    });
    unsafe { (*up).std_default_hook.store(e, Ordering::Release) };
    e
}

/// Runtime checks keep their host calls; std records their payload and runs the hook here.
pub(super) fn raise_runtime_panic(mut message: String, site: u64, use_site_message: bool, regs: *const u64) -> ! {
    // Reclaim any announced wait before allocating or running the program's panic hook.
    crate::inspect::wait_abandoned();
    let (constant, file, line, col) = {
        let _kept = crate::zone_alloc::kept();
        let u = unsafe { &*cur_unit() };
        let sites = u.sites.lock().unwrap_or_else(|e| e.into_inner());
        match sites.get(site as usize) {
            Some(s) => {
                let constant = if use_site_message && !s.msg.is_empty() {
                    Some(*s.static_msg.get_or_init(|| Box::leak(s.msg.clone().into_boxed_str())))
                } else {
                    None
                };
                (constant, s.file_bytes_with_nul, s.line, s.col)
            }
            None => (None, &b"<unknown>\0"[..], 0, 0),
        }
    };
    if let Some(msg) = constant {
        message = msg.to_string();
    }
    if let Some(hook) = unwind_hook() {
        let msg = constant.unwrap_or(&message);
        hook(msg.as_ptr(), msg.len(), file.as_ptr(), file.len(), line, col, constant.is_some());
    }
    raise_unwinding("panic", message, site, regs)
}

rt_fn! {
#[allow(clippy::too_many_arguments)]
pub(crate) fn rt_panic_impl(msg: *const u8, len: u64, file: *const u8, file_len: u64, line: u64, col: u64, regs: *const u64, _a7: u64) {
    crate::inspect::wait_abandoned();
    // a module's text (its twin's call: the pointers masked into its window, the lengths cut to
    // 4096 bytes and the window's end) is read first as fault-safe code, so an unmapped page
    // ends the module's call as its own read would, not the process in the decoding below
    crate::sandbox::touch_module_text(msg as u64, len);
    crate::sandbox::touch_module_text(file as u64, file_len);
    let m = unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(msg, len as usize)).into_owned() };
    let f = unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(file, file_len as usize)).into_owned() };
    note_unwind(&m);
    PANIC_LOC.with(|l| *l.borrow_mut() = format!("{}:{}:{}", f, line as u32, col as u32));
    raise_unwinding("panic", m, u64::MAX, regs)
}
}
