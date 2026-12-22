//! Injected Rust probes (DESIGN.md §10a): an agent's Rust fn runs at a hook point of a running
//! program. The probe is the agent's own text, compiled as a new private child module of the
//! hooked fn's module (modules.rs load_in_module: front, type check, compile): the module's
//! private items, its `use`s and `crate::` paths are the probe's, as for any child module with
//! `use super::*`; it is not spliced into anything. Its `probe` fn takes the hooked fn's
//! parameters (same order, types modulo lifetimes; a non-Copy by-value parameter is declared
//! `ManuallyDrop<T>`: the same ABI and no drop),
//! so the instrumented build of the hooked slot calls it with the slot's own parameter values.
//! The call is guarded (a disabled probe is skipped) and an invoke whose unwind edge disables
//! the probe and continues: a panicking probe never unwinds into the program.
//!
//! In the probe, `std::relax::probe::{emit, count, hist, sample, pause}` record for that probe.

use super::{json_str, now_ms, patches::Instruments, short};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Relaxed, SeqCst}};
use std::sync::Arc;
use relax_session::sync::Mutex;

include!("../rt_abi.rs");

#[derive(Default)]
pub struct Hist {
    pub n: u64,
    pub min: f64,
    pub max: f64,
    pub sum: f64,
    /// log2 buckets of |x| (index 0: |x| < 1)
    pub buckets: [u64; 32],
}

#[derive(Default)]
pub struct Aggregates {
    pub counts: HashMap<String, u64>,
    pub hists: HashMap<String, Hist>,
    /// key -> (seen, kept values)
    pub samples: HashMap<String, (u64, Vec<String>)>,
    pub emitted: u64,
    pub emit_dropped: u64,
    /// the latest emits, oldest first: (ms, the emit's line in the probe, the value's Debug form)
    pub recent: std::collections::VecDeque<(u64, u32, String)>,
    /// emits in the current second (rate limit) and that second
    pub emit_window: (u64, u64),
}

pub struct Probe {
    pub id: u32,
    pub hook: String,
    /// the slots it is hooked into (empty: removed)
    pub slots: Mutex<Vec<u32>>,
    pub on: AtomicBool,
    pub hits: AtomicU64,
    /// ns spent in the probe over the timed hits (1 in 64)
    pub ns: AtomicU64,
    pub timed: AtomicU64,
    pub failed: Mutex<Option<String>>,
    pub agg: Mutex<Aggregates>,
    /// the probe's `emit(..)` calls: (line, the names of the emitted expression's elements)
    pub emits: Vec<(u32, Vec<String>)>,
}

/// How many emitted values a probe keeps for `probe read`.
pub const RECENT: usize = 256;

pub static NEXT: AtomicU64 = AtomicU64::new(1);

/// Allocate a probe in the same table its instrumented code will index.
/// The caller captures the lease before entering the compiler owner.
pub fn register(u: &crate::jit::Unit, lease: Option<crate::domain::DomainId>, id: u32, hook: &str, emits: Vec<(u32, Vec<String>)>) -> (Arc<Probe>, u64) {
    let _kept = crate::zone_alloc::kept();
    let p = Arc::new(Probe {
        id,
        hook: hook.to_string(),
        slots: Mutex::new(Vec::new()),
        on: AtomicBool::new(true),
        hits: AtomicU64::new(0),
        ns: AtomicU64::new(0),
        timed: AtomicU64::new(0),
        failed: Mutex::new(None),
        agg: Mutex::new(Aggregates::default()),
        emits,
    });
    let state = Instruments::get(u, lease);
    let mut ps = state.probes.lock().unwrap_or_else(|e| e.into_inner());
    ps.push(p.clone());
    (p, ps.len() as u64 - 1)
}

fn with_table<T>(f: impl FnOnce(&Instruments) -> T) -> Option<T> {
    let up = crate::jit::current_unit();
    // SAFETY: the running program, or a registered private domain thread,
    // keeps the selected unit alive for this call.
    let u = unsafe { up.as_ref() }?;
    Some(f(u.instruments.get()?))
}

/// Probes still attached to slots in this unit. Drop the table lock before
/// the caller formats reports or waits for the compiler.
pub fn installed() -> Vec<Arc<Probe>> {
    with_table(|s| s.probes.lock().unwrap_or_else(|e| e.into_inner()).iter()
        .filter(|p| !p.slots.lock().unwrap_or_else(|e| e.into_inner()).is_empty()).cloned().collect()).unwrap_or_default()
}

thread_local! {
    /// Unit identity, probe index in that unit, and timed start (0: untimed).
    static CURRENT: std::cell::Cell<(usize, usize, u64)> = const { std::cell::Cell::new((0, usize::MAX, 0)) };
}

/// Is a probe running on this thread? (its panics are the probe's, handled at its landing)
pub fn in_probe() -> bool {
    CURRENT.try_with(|c| c.get().0 != 0 && c.get().0 == crate::jit::current_unit() as usize).unwrap_or(false)
}

fn probe_at(i: u64) -> Option<Arc<Probe>> {
    with_table(|s| s.probes.lock().unwrap_or_else(|e| e.into_inner()).get(i as usize).cloned())?
}

fn current() -> Option<Arc<Probe>> {
    if !in_probe() { return None; }
    probe_at(CURRENT.try_with(|c| c.get().1).ok()? as u64)
}

rt_fn! {
/// Before the probe call: 1 run it (this thread now runs probe `i`), 0 skip (disabled).
fn rt_probe_enter(i: u64) -> u64 {
    let Some(p) = probe_at(i) else { return 0 };
    if !p.on.load(Relaxed) {
        return 0;
    }
    let n = p.hits.fetch_add(1, Relaxed);
    let t = if n % 64 == 0 { crate::clock::wall_ns().max(1) } else { 0 };
    let _ = CURRENT.try_with(|c| c.set((crate::jit::current_unit() as usize, i as usize, t)));
    1
}
}

rt_fn! {
fn rt_probe_leave() {
    let Ok((unit, i, t)) = CURRENT.try_with(|c| c.replace((0, usize::MAX, 0))) else { return };
    if t != 0 && unit == crate::jit::current_unit() as usize {
        if let Some(p) = probe_at(i as u64) {
            p.ns.fetch_add(crate::clock::wall_ns().saturating_sub(t), Relaxed);
            p.timed.fetch_add(1, Relaxed);
        }
    }
}
}

rt_fn! {
/// The probe's unwind landing: the probe panicked. It is disabled, the panic ends here and the
/// hooked fn goes on.
fn rt_probe_failed(i: u64) {
    let _ = CURRENT.try_with(|c| c.set((0, usize::MAX, 0)));
    let msg = crate::jit::take_panic_message().unwrap_or_else(|| "panic".into());
    crate::jit::abandon_unwind();
    if let Some(p) = probe_at(i) {
        p.on.store(false, SeqCst);
        *p.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
        let _ = with_table(|state| state.emit(&format!("P{}|failed", p.id), &format!("\"probe\":\"P{}\",\"failed\":{},\"note\":\"the probe is disabled; the program went on\"", p.id, json_str(&short(&msg, 300)))));
    }
}
}

// ------------------------------------------------------------------ probe:: entries (Relax std)

pub fn text<'a>(p: *const u8, n: usize) -> &'a str {
    unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(p, n)) }
}

pub extern "C" fn relax_probe_emit(at: u32, t: *const u8, n: usize) {
    let _k = crate::zone_alloc::kept();
    let Some(p) = current() else { return };
    let line = short(text(t, n), 1000);
    let send = {
        let mut a = p.agg.lock().unwrap_or_else(|e| e.into_inner());
        if a.recent.len() >= RECENT {
            a.recent.pop_front();
        }
        a.recent.push_back((now_ms(), at, line.clone()));
        let sec = now_ms() / 1000;
        if a.emit_window.1 != sec {
            a.emit_window = (0, sec);
        }
        a.emit_window.0 += 1;
        if a.emit_window.0 > 20 {
            a.emit_dropped += 1;
            false
        } else {
            a.emitted += 1;
            true
        }
    };
    if send {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Relaxed);
        let _ = with_table(|state| state.emit(&format!("P{}|{}", p.id, seq), &format!("\"probe\":\"P{}\",\"value\":{}{}", p.id, json_str(&line), named_fields(&p, at, &line))));
    }
}

pub extern "C" fn relax_probe_count(k: *const u8, n: usize) {
    let Some(p) = current() else { return };
    let _k = crate::zone_alloc::kept();
    *p.agg.lock().unwrap_or_else(|e| e.into_inner()).counts.entry(text(k, n).to_string()).or_default() += 1;
}

pub extern "C" fn relax_probe_hist(k: *const u8, n: usize, x: f64) {
    let _k = crate::zone_alloc::kept();
    let Some(p) = current() else { return };
    let mut a = p.agg.lock().unwrap_or_else(|e| e.into_inner());
    let h = a.hists.entry(text(k, n).to_string()).or_default();
    if h.n == 0 || x < h.min {
        h.min = x;
    }
    if h.n == 0 || x > h.max {
        h.max = x;
    }
    h.n += 1;
    h.sum += x;
    let b = if x.abs() < 1.0 { 0 } else { (x.abs().log2() as usize + 1).min(31) };
    h.buckets[b] += 1;
}

pub extern "C" fn relax_probe_sample(k: *const u8, n: usize, t: *const u8, tn: usize, keep: usize) {
    let _k = crate::zone_alloc::kept();
    let Some(p) = current() else { return };
    let mut a = p.agg.lock().unwrap_or_else(|e| e.into_inner());
    let e = a.samples.entry(text(k, n).to_string()).or_default();
    e.0 += 1;
    let keep = keep.clamp(1, 256);
    let v = short(text(t, tn), 300);
    if e.1.len() < keep {
        e.1.push(v);
    } else {
        // reservoir: replace with probability keep / seen
        let r = (e.0.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 11) % e.0;
        if (r as usize) < keep {
            e.1[r as usize] = v;
        }
    }
}

pub extern "C" fn relax_probe_pause() {
    let _kept = crate::zone_alloc::kept();
    let Some(p) = current() else { return };
    let saved = CURRENT.try_with(|c| c.get()).unwrap_or((0, usize::MAX, 0));
    let extra = with_table(|s| s.lease).flatten().map(|id| format!(",\"domain\":{id}")).unwrap_or_default();
    super::instrument::park_here(u64::MAX, &format!("P{}", p.id), &format!("probe::pause in P{} at {}", p.id, p.hook), &extra);
    let _ = CURRENT.try_with(|c| c.set(saved));
}

// ------------------------------------------------------------------ emitted values, named

/// The `emit(..)` calls of a probe's source: (line, the names of the emitted value's elements --
/// the elements of a tuple expression `emit((a, b.c))` are `a`, `b.c`; any other expression is
/// one name). Read from the agent's own text (comments and literals skipped), never rewritten.
pub fn emit_exprs(src: &str) -> Vec<(u32, Vec<String>)> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut line) = (0usize, 1u32);
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    while i < b.len() {
        match b[i] {
            b'\n' => line += 1,
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' {
                        i += 1;
                    } else if b[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            b'e' if src[i..].starts_with("emit") && (i == 0 || !ident(b[i - 1])) => {
                let mut j = i + 4;
                while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                    j += 1;
                }
                if b.get(j) == Some(&b'(') {
                    if let Some(end) = close_of(b, j) {
                        let inner = src[j + 1..end].trim();
                        let names = match inner.strip_prefix('(').filter(|_| close_of(inner.as_bytes(), 0) == Some(inner.len() - 1)) {
                            Some(t) => split_top(&t[..t.len() - 1]),
                            None => vec![inner.to_string()],
                        };
                        out.push((line, names.into_iter().map(|n| n.split_whitespace().collect::<Vec<_>>().join(" ")).collect()));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// The index of the bracket closing the one at `open` (string literals skipped).
fn close_of(b: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut k = open;
    while k < b.len() {
        match b[k] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            b'"' => {
                k += 1;
                while k < b.len() && b[k] != b'"' {
                    if b[k] == b'\\' {
                        k += 1;
                    }
                    k += 1;
                }
            }
            _ => {}
        }
        k += 1;
    }
    None
}

/// `a, f(b, c), [d]` as its top-level elements (a trailing comma gives none).
fn split_top(t: &str) -> Vec<String> {
    let b = t.as_bytes();
    let (mut out, mut depth, mut start, mut k) = (Vec::new(), 0i32, 0usize, 0usize);
    while k < b.len() {
        match b[k] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'<' if depth == 0 && k > 0 && b[k - 1] == b':' => depth += 1,
            b'"' => {
                k += 1;
                while k < b.len() && b[k] != b'"' {
                    if b[k] == b'\\' {
                        k += 1;
                    }
                    k += 1;
                }
            }
            b',' if depth == 0 => {
                out.push(t[start..k].trim().to_string());
                start = k + 1;
            }
            _ => {}
        }
        k += 1;
    }
    if !t[start..].trim().is_empty() {
        out.push(t[start..].trim().to_string());
    }
    out
}

/// The emitted value's elements under the emit expression's names: `,"fields":{"dist":"2.12",..}`
/// when the emit at `line` named as many elements as the value has, else an empty string.
pub fn named_fields(p: &Probe, line: u32, value: &str) -> String {
    match fields_of(p, line, value) {
        Some(f) => format!(",\"fields\":{{{}}}", f.iter().map(|(k, v)| format!("{}:{}", json_str(k), json_str(v))).collect::<Vec<_>>().join(",")),
        None => String::new(),
    }
}

// ------------------------------------------------------------------ adding a probe

/// The probe call at the hook (entry: line None) with the hooked fn's own parameters.
pub fn edit(f: &mut relax_backend::rir::Func, u: &crate::jit::Unit, idx: u64, probe_slot: u32, line: Option<(u32, u32)>) -> bool {
    // where: block b before instruction k
    let (b, k) = match line {
        None => (0usize, 0usize),
        Some(l) => {
            let mut at = None;
            'f: for b in 0..f.blocks.len() {
                for k in 0..f.blocks[b].insts.len() {
                    if super::instrument::on_line(u, f.blocks[b].pos[k], l) {
                        at = Some((b, k));
                        break 'f;
                    }
                }
            }
            match at {
                Some(x) => x,
                None => return false,
            }
        }
    };
    let args: Vec<relax_backend::rir::VReg> = f.params.iter().copied().filter(|v| Some(*v) != f.sret).collect();
    place_call(f, u, idx, probe_slot, b, k, args);
    true
}

/// A by-name probe's calls, lowered into the body already (lower.rs ProbePoint): each becomes the
/// guarded invoke.
pub fn wrap_calls(f: &mut relax_backend::rir::Func, u: &crate::jit::Unit, idx: u64, probe_slot: u32) -> bool {
    use relax_backend::rir::{Callee, Inst, Term};
    let mut found = false;
    let mut b = 0;
    while b < f.blocks.len() {
        let at = f.blocks[b].insts.iter().position(|i| matches!(i, Inst::Call(Callee::Fn(s), _, r) if *s == probe_slot && r.is_empty()));
        if let Some(k) = at {
            // a call already made an invoke by an earlier wrap is the last instruction of a block
            // ending in Invoke: skip it
            let last = k + 1 == f.blocks[b].insts.len();
            if !(last && matches!(f.blocks[b].term, Term::Invoke(..))) {
                let Inst::Call(_, args, _) = f.blocks[b].insts.remove(k) else { unreachable!() };
                f.blocks[b].pos.remove(k);
                place_call(f, u, idx, probe_slot, b, k, args);
                found = true;
                continue;
            }
        }
        b += 1;
    }
    found
}

/// In block `b` before instruction `k`: `enter` guard, the probe as an invoke with `args`, `leave`
/// on the normal path, `failed` on the unwind path; both go on with the rest of the block.
fn place_call(f: &mut relax_backend::rir::Func, u: &crate::jit::Unit, idx: u64, probe_slot: u32, b: usize, k: usize, args: Vec<relax_backend::rir::VReg>) {
    use relax_backend::rir::{Callee, Cls, Inst, Term};
    let pos = f.blocks[b].pos.get(k).copied().unwrap_or(f.blocks[b].term_pos);
    let sym = |name: &'static str, a: u64| u.syms.intern(crate::syms::SymKind::Rt(name), a);
    let (enter, leave, failed) = (
        sym("probe_enter", rt_probe_enter as *const () as u64),
        sym("probe_leave", rt_probe_leave as *const () as u64),
        sym("probe_failed", rt_probe_failed as *const () as u64),
    );
    // the rest of block b moves to `rest`
    let rest = f.block();
    let ri = f.blocks[b].insts.split_off(k);
    let rp = f.blocks[b].pos.split_off(k);
    let rt = std::mem::replace(&mut f.blocks[b].term, Term::Unreachable);
    f.blocks[rest as usize].insts = ri;
    f.blocks[rest as usize].pos = rp;
    f.blocks[rest as usize].term = rt;
    f.blocks[rest as usize].term_pos = f.blocks[b].term_pos;
    let call = f.block();
    let after = f.block();
    let pad = f.block();
    let (iv, d) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.blocks[b].insts.push(Inst::Iconst(iv, idx as i64));
    f.blocks[b].insts.push(Inst::Call(Callee::Host(enter), vec![iv], vec![d]));
    f.blocks[b].pos.extend([pos, pos]);
    f.blocks[b].term = Term::Branch(d, call, rest);
    f.blocks[call as usize].insts.push(Inst::Call(Callee::Fn(probe_slot), args, Vec::new()));
    f.blocks[call as usize].pos.push(pos);
    f.blocks[call as usize].term = Term::Invoke(after, pad);
    f.blocks[after as usize].insts.push(Inst::Call(Callee::Host(leave), Vec::new(), Vec::new()));
    f.blocks[after as usize].pos.push(pos);
    f.blocks[after as usize].term = Term::Jump(rest);
    let iv2 = f.vreg(Cls::I);
    f.blocks[pad as usize].insts.push(Inst::Iconst(iv2, idx as i64));
    f.blocks[pad as usize].insts.push(Inst::Call(Callee::Host(failed), vec![iv2], Vec::new()));
    f.blocks[pad as usize].pos.extend([pos, pos]);
    f.blocks[pad as usize].term = Term::Jump(rest);
}

/// The live probes: (id, hook).
pub fn live() -> Vec<(u32, String)> {
    installed().into_iter().filter(|p| p.on.load(Relaxed)).map(|p| (p.id, p.hook.clone())).collect()
}

/// Any live injected probe?
pub fn any() -> bool {
    with_table(|s| s.probes.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|p| p.on.load(Relaxed))).unwrap_or(false)
}

/// The live probes' counters: ("P<n> <hook>", hits, ns estimated from the timed hits) and their
/// `count` keys ("P<n> count <key>", n, 0).
pub fn counters(out: &mut Vec<(String, u64, u64)>) {
    for p in installed().into_iter().filter(|p| p.on.load(Relaxed)) {
        let (hits, ns, timed) = (p.hits.load(Relaxed), p.ns.load(Relaxed), p.timed.load(Relaxed));
        out.push((format!("P{} {}", p.id, p.hook), hits, if timed > 0 { ns * hits / timed } else { 0 }));
        let a = p.agg.lock().unwrap_or_else(|e| e.into_inner());
        for (k, v) in a.counts.iter() {
            out.push((format!("P{} count {}", p.id, k), *v, 0));
        }
    }
}

fn fields_of(p: &Probe, line: u32, value: &str) -> Option<Vec<(String, String)>> {
    let names = &p.emits.iter().find(|e| e.0 == line)?.1;
    let v = value.trim();
    let parts = if names.len() > 1 {
        let inner = v.strip_prefix('(')?.strip_suffix(')')?;
        split_top(inner)
    } else {
        vec![v.to_string()]
    };
    (parts.len() == names.len()).then(|| names.iter().cloned().zip(parts).collect())
}
