//! Instrumented rebuilds, breakpoints and pause (DESIGN.md §10, review decision 6).
//!
//! - `count <fn>`: every slot whose name matches is built again with a call at its entry (and,
//!   with time=1, before each return), installed as one patch group; `rm` rolls the group back
//!   (the replaced code comes back as it was: no recompile, no code growth). Exact call counts,
//!   inclusive time.
//! - `break <fn>|<file>:<line>`: the call is at the fn's entry or the line's first instruction;
//!   a hit parks the thread (its stack intact) and raises a `break` event; `continue` lets it go.
//! - `pause` / `resume`: the program's threads stand still (macOS: Mach suspend; Linux: running
//!   threads hold in the capture signal's handler -- blocked ones are left alone and held once
//!   they run); stacks keep working.
//!
//! While a slot is instrumented, O3 and O2 installs skip it (they would replace the probes);
//! callers that inlined it before do not see the probes.

use super::{json_str, now_ms, short, Out, Req};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Relaxed, SeqCst}};
use relax_session::sync::Mutex;

include!("../rt_abi.rs");

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Count,
    Break,
    /// a panic through the fn can restart it or make it return (DESIGN.md §10b)
    Restart,
}

struct Site {
    kind: Kind,
    slot: u32,
    label: String,
    /// a breakpoint: how its argument words read (the hooked fn's parameters)
    args: std::sync::OnceLock<ArgPlan>,
    /// a restart site: its return values' count when `return` can be offered (all integer-class,
    /// not returned in memory), None when it cannot
    returns: std::sync::OnceLock<Option<usize>>,
    /// the probe group (a site's patch generation; `rm` rolls the generation back)
    group: u32,
    hits: AtomicU64,
    ns: AtomicU64,
    on: AtomicBool,
}

static SITES: Mutex<Vec<std::sync::Arc<Site>>> = Mutex::new(Vec::new());
/// (group id, patch generation, slots, description)
static GROUPS: Mutex<Vec<(u32, u32, Vec<u32>, String)>> = Mutex::new(Vec::new());
static NEXT_GROUP: AtomicU64 = AtomicU64::new(1);

/// Are any counters installed (count groups or injected probes)? Cheap: a frame log asks it
/// at each frame's start.
pub fn any_counters() -> bool {
    !GROUPS.lock().unwrap_or_else(|e| e.into_inner()).is_empty() || super::probes::any()
}

/// Every installed counter: ("<site> <fn>", hits, ns) for count sites, then the probes'.
pub fn counters() -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    {
        let sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
        for (i, s) in sites.iter().enumerate() {
            if s.on.load(Relaxed) && s.kind == Kind::Count {
                out.push((format!("{}{} {}", site_letter(s.kind), i, s.label), s.hits.load(Relaxed), s.ns.load(Relaxed)));
            }
        }
    }
    super::probes::counters(&mut out);
    out
}

/// `probes` snapshots: (seq, wall ns, counters), the newest last (`probes since=<seq>`).
static SNAPS: Mutex<std::collections::VecDeque<(u64, u64, Vec<(String, u64, u64)>)>> = Mutex::new(std::collections::VecDeque::new());
static SNAP_SEQ: AtomicU64 = AtomicU64::new(0);

/// `probes since=<seq>`: each counter's change since snapshot `seq`, per second, and whether it
/// started or stopped moving compared with the interval before `seq`.
fn probes_since(since: u64, now: &[(String, u64, u64)], t: u64, out: &mut Out) {
    let snaps = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(k) = snaps.iter().position(|x| x.0 == since) else {
        out.err(&format!("no probes snapshot {} (kept: the last 32); `probes` starts a new one", since));
        return;
    };
    let (_, t0, base) = &snaps[k];
    let prev = if k > 0 { Some(&snaps[k - 1]) } else { None };
    let secs = (t.saturating_sub(*t0) as f64 / 1e9).max(1e-3);
    let get = |v: &[(String, u64, u64)], key: &str| v.iter().find(|x| x.0 == key).map(|x| (x.1, x.2));
    for (key, hits, ns) in now {
        let (h0, ns0) = get(base, key).unwrap_or((0, 0));
        let delta = hits.saturating_sub(h0);
        let before = prev.and_then(|p| get(&p.2, key).map(|x| h0.saturating_sub(x.0)));
        let change = match (get(base, key).is_some(), before, delta > 0) {
            (false, _, _) => "new",
            (true, Some(0), true) => "started",
            (true, _, true) => "active",
            (true, Some(b), false) if b > 0 => "stopped",
            _ => "idle",
        };
        let time = if ns.saturating_sub(ns0) > 0 { format!(",\"ms\":{:.3}", ns.saturating_sub(ns0) as f64 / 1e6) } else { String::new() };
        out.line(&format!("{{\"counter\":{},\"delta\":{},\"per_s\":{:.1},\"change\":\"{}\"{}}}", json_str(&short(key, 160)), delta, delta as f64 / secs, change, time));
    }
    out.line(&format!("{{\"interval_s\":{:.2}}}", secs));
}

fn site(i: u64) -> Option<std::sync::Arc<Site>> {
    SITES.lock().unwrap_or_else(|e| e.into_inner()).get(i as usize).cloned()
}

thread_local! {
    /// entry times of counted calls in flight on this thread (site, ns)
    static ENTRIES: std::cell::RefCell<Vec<(u64, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
}

rt_fn! {
fn rt_inspect_enter(i: u64) {
    if let Some(s) = site(i) {
        if s.on.load(Relaxed) {
            s.hits.fetch_add(1, Relaxed);
            // a counted fn may run inside a compile (constant evaluation): the thread-local stack
            // is the thread's, never the compiler arena's
            let _k = crate::zone_alloc::kept();
            let _ = ENTRIES.try_with(|e| e.borrow_mut().push((i, crate::clock::wall_ns())));
        }
    }
}
}

rt_fn! {
fn rt_inspect_exit(i: u64) {
    let now = crate::clock::wall_ns();
    let t = ENTRIES.try_with(|e| {
        let mut e = e.borrow_mut();
        // an unwind skipped exits of inner calls: drop them
        while let Some((k, t)) = e.pop() {
            if k == i {
                return Some(t);
            }
        }
        None
    });
    if let (Ok(Some(t)), Some(s)) = (t, site(i)) {
        s.ns.fetch_add(now.saturating_sub(t), Relaxed);
    }
}
}

// ------------------------------------------------------------------ breakpoints

struct Parked {
    id: u64,
    lease: Option<crate::domain::DomainId>,
    site: u64,
    os_id: u64,
    go: AtomicBool,
    /// the breakpoint trampoline's register block at the hit (jit.rs REG_WORDS; empty: none):
    /// `locals break=K<n>` reads the frames' variables from it
    regs: Vec<u64>,
}

/// The parked breakpoint hit of thread `os_id`, if any: its id.
pub fn parked_break_of(os_id: u64) -> Option<u64> {
    let lease = crate::domain::current_lease();
    PARKED.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|p| p.lease == lease && p.os_id == os_id).map(|p| p.id)
}

/// Parked breakpoint hit `id` (the newest with None): (id, thread os id, register block).
pub fn parked_break(id: Option<u64>) -> Option<(u64, u64, Vec<u64>)> {
    let lease = crate::domain::current_lease();
    let list = PARKED.lock().unwrap_or_else(|e| e.into_inner());
    let p = list.iter().filter(|p| p.lease == lease && id.is_none_or(|k| p.id == k)).max_by_key(|p| p.id)?;
    Some((p.id, p.os_id, p.regs.clone()))
}

static PARKED: Mutex<Vec<std::sync::Arc<Parked>>> = Mutex::new(Vec::new());
static GO: relax_session::sync::Condvar = relax_session::sync::Condvar::new();
static PARK_IDS: AtomicU64 = AtomicU64::new(0);

fn continue_hits(hits: &[std::sync::Arc<Parked>], lease: Option<crate::domain::DomainId>, which: &str) -> usize {
    let id = which.trim_start_matches('K').parse::<u64>().ok();
    let mut n = 0;
    for p in hits {
        if p.lease == lease && (which == "all" || Some(p.id) == id) {
            p.go.store(true, SeqCst);
            n += 1;
        }
    }
    n
}

#[test]
fn continue_only_resumes_hits_in_the_selected_lease() {
    let hits = [None, Some(1), Some(2)].map(|lease| std::sync::Arc::new(Parked {
        id: u64::from(lease.unwrap_or(0)), lease, site: 0, os_id: 0, go: AtomicBool::new(false), regs: Vec::new(),
    }));
    assert_eq!(continue_hits(&hits, Some(1), "K2"), 0);
    assert_eq!(continue_hits(&hits, Some(1), "all"), 1);
    assert_eq!(hits.each_ref().map(|p| p.go.load(SeqCst)), [false, true, false]);
    assert_eq!(continue_hits(&hits, None, "all"), 1);
    assert_eq!(hits.each_ref().map(|p| p.go.load(SeqCst)), [true, true, false]);
    assert_eq!(continue_hits(&hits, Some(2), "K2"), 1);
    assert!(hits[2].go.load(SeqCst));
}

/// How the words a breakpoint receives map to the hooked fn's parameters: per parameter its name,
/// its type as source spells it, and how many integer words it takes (0: passed in a float register,
/// not received). `exact` is false when the words did not line up with the types (then only the
/// raw words are shown).
#[derive(Clone, Default)]
struct ArgPlan {
    params: Vec<(String, String, u8, Shape)>,
    exact: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Signed(u8),
    Unsigned(u8),
    Bool,
    Char,
    Str,
    Slice,
    Pointer,
    Other,
}

/// A slot's fn key, through a SPEC-V or constant-evaluation twin to the slot it
/// twins: the twin is the same fn body, so its item, scope and signature are the base's. (Probes
/// and line hooks of unverified code -- most of a relaxed app -- refused "not a fn instance".)
pub fn base_key(u: &crate::jit::Unit, id: u32) -> &crate::jit::FnKey {
    match u.fns[id as usize].key() {
        crate::jit::FnKey::Plain(b) | crate::jit::FnKey::Ctfe(b) => u.fns[*b as usize].key(),
        k => k,
    }
}

/// The parameters of slot `id` (on the owner) and how they map onto `f`'s integer parameter words.
fn arg_plan(u: &crate::jit::Unit, id: u32, f: &relax_backend::rir::Func) -> ArgPlan {
    use crate::types::TyKind;
    let crate::jit::FnKey::Inst(d, gargs) = base_key(u, id) else { return ArgPlan::default() };
    let Some(sig) = u.tcx.fn_sig(&u.prog, *d) else { return ArgPlan::default() };
    let mut names: Vec<String> = Vec::new();
    {
        let def = u.prog.def(*d);
        let file = &u.prog.files[def.file as usize];
        if let crate::ast::ItemKind::Fn(fsig, _, _) = &file.ast.item(def.item).kind {
            if sig.self_kind() != 0 {
                names.push("self".into());
            }
            for p in file.ast.list(file.ast.fn_sig(*fsig).params) {
                names.push(match file.ast.pat(p.pat) {
                    crate::ast::Pat::Ident { name, .. } => file.text(*name).to_string(),
                    _ => "_".into(),
                });
            }
        }
    }
    let mut params = Vec::new();
    let mut words = 0usize;
    for (k, t) in sig.params(&u.tcx.tys).iter().enumerate() {
        let t = u.tcx.tys.erase_regions(u.tcx.tys.subst(*t, gargs));
        let text = crate::typeck::ty_to_string(false, &u.prog, &u.tcx, t);
        let (n, shape) = match u.tcx.tys.kind(t) {
            TyKind::Bool => (1, Shape::Bool),
            TyKind::Char => (1, Shape::Char),
            TyKind::Float(_) => (0, Shape::Other),
            TyKind::Int(p) => {
                let s = format!("{:?}", p).to_lowercase();
                let bits: u8 = s.trim_start_matches(|c| c == 'i' || c == 'u').parse().unwrap_or(64);
                (1, if s.starts_with('i') { Shape::Signed(bits) } else { Shape::Unsigned(bits) })
            }
            TyKind::Ref(_, inner, _) | TyKind::Ptr(_, inner) => match u.tcx.tys.kind(*inner) {
                TyKind::Str => (2, Shape::Str),
                TyKind::Slice(_) | TyKind::Dyn(..) => (2, Shape::Slice),
                _ => (1, Shape::Pointer),
            },
            _ => (1, Shape::Other),
        };
        words += n as usize;
        params.push((names.get(k).cloned().unwrap_or_else(|| format!("arg{}", k)), text, n, shape));
    }
    let int_params = f.params.iter().filter(|v| Some(**v) != f.sret && f.vregs[v.0 as usize] == relax_backend::rir::Cls::I).count();
    ArgPlan { params, exact: int_params == words }
}

/// The breakpoint's argument words, decoded by the plan (scalars, pointers, &str read safely).
fn args_json(plan: &ArgPlan, words: &[u64; 5]) -> String {
    if !plan.exact {
        let w: Vec<String> = words.iter().map(|x| format!("\"{:#x}\"", x)).collect();
        let p: Vec<String> = plan.params.iter().map(|x| json_str(&format!("{}: {}", x.0, x.1))).collect();
        return format!(",\"params\":[{}],\"arg_words\":[{}]", p.join(","), w.join(","));
    }
    let mut out = Vec::new();
    let mut k = 0usize;
    for (name, ty, n, shape) in &plan.params {
        let v = |i: usize| words.get(k + i).copied();
        let shown = match (*n, shape) {
            (0, _) => "(float register)".to_string(),
            _ if k + *n as usize > words.len() => "(not received)".to_string(),
            (_, Shape::Bool) => (v(0).unwrap_or(0) & 1 != 0).to_string(),
            (_, Shape::Char) => char::from_u32(v(0).unwrap_or(0) as u32).map(|c| format!("{:?}", c)).unwrap_or_else(|| "?".into()),
            (_, Shape::Signed(b)) => {
                let x = v(0).unwrap_or(0);
                let sh = 64 - (*b as u32).min(64);
                (((x << sh) as i64) >> sh).to_string()
            }
            (_, Shape::Unsigned(b)) => {
                let x = v(0).unwrap_or(0);
                (if *b >= 64 { x } else { x & ((1u64 << b) - 1) }).to_string()
            }
            (_, Shape::Str) => {
                let (p, len) = (v(0).unwrap_or(0), v(1).unwrap_or(0));
                match super::threads::read_mem(p, len.min(200) as usize) {
                    Some(b) => format!("{:?}{}", String::from_utf8_lossy(&b), if len > 200 { format!(" (+{} bytes)", len - 200) } else { String::new() }),
                    None => format!("<str {:#x} len {}>", p, len),
                }
            }
            (_, Shape::Slice) => format!("<{:#x} len {}>", v(0).unwrap_or(0), v(1).unwrap_or(0)),
            (_, Shape::Pointer) | (_, Shape::Other) => format!("{:#x}", v(0).unwrap_or(0)),
        };
        k += *n as usize;
        out.push(format!("{{\"name\":{},\"type\":{},\"value\":{}}}", json_str(name), json_str(&short(ty, 80)), json_str(&shown)));
    }
    format!(",\"args\":[{}]", out.join(","))
}

rt_fn! {
fn rt_inspect_break(i: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64) {
    break_hit(i, [a0, a1, a2, a3, a4], Vec::new());
}
}

rt_fn! {
/// A breakpoint reached through the register-block trampoline (jit.rs regs_call_tramp).
#[allow(clippy::too_many_arguments)]
fn rt_inspect_break_regs(i: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, regs: *const u64, _a7: u64) {
    let block = if regs.is_null() { Vec::new() } else { unsafe { std::slice::from_raw_parts(regs, crate::jit::REG_WORDS) }.to_vec() };
    break_hit(i, [a0, a1, a2, a3, a4], block);
}
}

fn break_hit(i: u64, a: [u64; 5], regs: Vec<u64>) {
    let Some(s) = site(i) else { return };
    if !s.on.load(Relaxed) {
        return;
    }
    s.hits.fetch_add(1, Relaxed);
    let args = s.args.get().map(|plan| args_json(plan, &a)).unwrap_or_default();
    park_with(i, &format!("B{}", i), &s.label, &args, regs);
}

/// Parks the calling thread as a breakpoint hit (site index `i`, u64::MAX for none) and raises
/// the `break` event; returns once an agent continues it (or after 10 minutes).
pub fn park_here(i: u64, site_tag: &str, label: &str, extra: &str) {
    park_with(i, site_tag, label, extra, Vec::new())
}

fn park_with(i: u64, site_tag: &str, label: &str, extra: &str, regs: Vec<u64>) {
    let _k = crate::zone_alloc::kept();
    let id = PARK_IDS.fetch_add(1, SeqCst) + 1;
    let has_regs = !regs.is_empty();
    let lease = crate::domain::current_lease();
    let p = std::sync::Arc::new(Parked { id, lease, site: i, os_id: super::threads::self_os_id(), go: AtomicBool::new(false), regs });
    let me = crate::os::thread::current();
    let thread = if me == crate::jit::MAIN_TID.load(Relaxed) { "main".to_string() } else { crate::os::thread::name(me) };
    PARKED.lock().unwrap_or_else(|e| e.into_inner()).push(p.clone());
    super::events::emit(
        "break",
        &format!("K{}", id),
        &format!(
            "\"id\":\"K{}\",\"site\":\"{}\",\"at\":{},\"thread\":{},\"tid\":\"{}\"{}{},\"more\":[\"stacks thread={}\",{}\"continue K{}\"]",
            id,
            site_tag,
            json_str(label),
            json_str(&thread),
            super::tid_label(p.os_id),
            extra,
            super::script_stack_field("script_stack", me),
            super::tid_label(p.os_id),
            if has_regs { format!("\"locals break=K{}\",", id) } else { String::new() },
            id
        ),
    );
    let t0 = std::time::Instant::now();
    loop {
        // Check the registry outside PARKED. A single lease may stop while the host runs on.
        let stopping = crate::run_threads::run_ending() || crate::domain::current_is_ending() || lease.is_some_and(crate::domain::cancelled);
        let mut list = PARKED.lock().unwrap_or_else(|e| e.into_inner());
        if p.go.load(SeqCst) || stopping || t0.elapsed().as_secs() >= 600 {
            list.retain(|x| x.id != id);
            break;
        }
        drop(GO.wait_timeout(list, std::time::Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()));
    }
}

// ------------------------------------------------------------------ finding slots

/// A slot a probe can target: it has code, or (`find_all`) it only runs as inlined copies in
/// other slots' code (its instrumented build is its first own code; the inliners are rebuilt to
/// call it).
fn targetable(u: &crate::jit::Unit, id: u32, inlined_too: bool) -> bool {
    let f = &u.fns[id as usize];
    f.is_compiled() || inlined_too && (u.has_copies(id) || f.meta().rir.is_some())
}

/// Slots matching a fn query (exact display name, else a suffix of it, else a substring) that
/// have code -- or only run inlined into other code -- at most `max`; or the slots of `file:line`
/// whose fn spans that line. Run on the owner.
/// Does slot `id`'s fn span `line` of its file? A fn instance by its item, a closure by its
/// own expression, a twin (SPEC-V `[unverified]`, sandbox) by its base's fn: a twin is often the
/// only slot with code (unverified callers run it), so it is the one a line probe must reach.
pub fn fn_spans_line(u: &crate::jit::Unit, id: u32, line: u32) -> bool {
    let mut id = id;
    for _ in 0..8 {
        if id as usize >= u.fns.len() {
            return false;
        }
        let f = &u.fns[id as usize];
        match f.key() {
            crate::jit::FnKey::Plain(b) | crate::jit::FnKey::Sandbox(b) | crate::jit::FnKey::Ctfe(b) if *b != u32::MAX => id = *b,
            crate::jit::FnKey::Closure(file, e, _) => {
                let Some(pf) = u.prog.files.get(*file as usize) else { return false };
                let x = pf.ast.expr(crate::ast::ExprId(*e));
                let (lo, hi) = (pf.line_col(x.lo).0 as u32, pf.line_col(pf.ast.expr_hi(crate::ast::ExprId(*e))).0 as u32);
                return lo <= line && line <= hi;
            }
            crate::jit::FnKey::Inst(..) => return matches!(super::codever::fn_lines(u, id), Some((_, lo, hi)) if lo <= line && line <= hi),
            _ => return false,
        }
    }
    false
}

pub fn find_all(u: &crate::jit::Unit, query: &str, max: usize) -> Vec<(u32, Option<u32>, String)> {
    find_in(u, query, max, true)
}

/// A probe or a tier pin needs a real slot. Bind only the matching
/// identities, including each table's copies of the same instance.
pub fn find_targets(u: &mut crate::jit::Unit, query: &str, max: usize) -> Vec<(u32, Option<u32>, String)> {
    use crate::program::DefKind;
    u.fold_linked_copies();
    if let Some(slot) = query.strip_prefix('S').and_then(|s| s.parse::<u32>().ok()) {
        if let Some(d) = super::codever::slot_def(u, slot) {
            for c in u.ident_callees_for(&[d], &[]) {
                if !u.ident_copies_of(c).is_empty() && u.same_callee(c, crate::jit::Callee::from_slot(slot)) {
                    let _ = u.materialize_callee(c);
                }
            }
            u.fold_linked_copies();
        }
        return find_all(u, query, max);
    }
    let line = query.rsplit_once(':').and_then(|(f, l)| Some((f, l.parse::<u32>().ok()?)));
    let mut defs = Vec::new();
    if let Some((path, at)) = line {
        for (f, name) in u.prog.file_paths.iter().enumerate() {
            if !name.ends_with(path) { continue; }
            for &id in u.prog.defs_in_file(f as u32) {
                let d = crate::program::DefId(id);
                if matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn)
                    && super::codever::def_lines(u, d).is_some_and(|(_, lo, hi)| lo <= at && at <= hi) {
                    defs.push(d);
                }
            }
        }
    } else {
        let mut best = Match::None;
        for d in u.ident_copy_defs() {
            if !matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn) { continue; }
            let hit = name_match(&crate::lower::display_path(&u.prog, d), query);
            if hit == Match::None || hit < best { continue; }
            if hit > best {
                defs.clear();
                best = hit;
            }
            defs.push(d);
        }
    }
    if !defs.is_empty() {
        let wanted = u.ident_callees_for(&defs, &[]);
        let defs: crate::fxhash::HashSet<_> = defs.into_iter().collect();
        let mut instances = crate::fxhash::HashMap::default();
        for c in wanted {
            if u.ident_copies_of(c).is_empty() { continue; }
            let Some(bytes) = u.callee_bytes(c) else { continue };
            if instances.len() >= max && !instances.contains_key(bytes) { continue; }
            let Some((d, closure)) = u.callee_item(c) else { continue };
            if line.is_none() && closure { continue; }
            // The atom index can also mention an unrelated type argument.
            if defs.contains(&d) { instances.entry(bytes).or_insert_with(Vec::new).push(c); }
        }
        let mut selected: Vec<_> = instances.into_values().flatten().collect();
        selected.sort_unstable();
        for c in selected { let _ = u.materialize_callee(c); }
        u.fold_linked_copies();
    }
    find_all(u, query, max)
}

fn find_in(u: &crate::jit::Unit, query: &str, max: usize, inlined_too: bool) -> Vec<(u32, Option<u32>, String)> {
    // `S35`: the fn of slot 35 (the handle answers print next to JIT frames)
    if let Some(id) = query.strip_prefix('S').and_then(|n| n.parse::<u32>().ok()) {
        if (id as usize) < u.fns.len() && targetable(u, id, inlined_too) {
            return vec![(id, None, u.fns[id as usize].name().to_string())];
        }
        return Vec::new();
    }
    if let Some((file, line)) = query.rsplit_once(':').and_then(|(f, l)| l.parse::<u32>().ok().map(|l| (f, l))) {
        let files: Vec<u32> = u.prog.file_paths.iter().enumerate().filter(|(_, p)| p.ends_with(file)).map(|(i, _)| i as u32).collect();
        let mut out = Vec::new();
        for id in 0..u.fns.len() {
            let f = &u.fns[id];
            if !targetable(u, id as u32, inlined_too) || !files.contains(&f.file) {
                continue;
            }
            // the fn whose item spans the line (its RIR, built for the instrumented build when it
            // is gone -- code from the disk cache has none -- places the hook)
            if fn_spans_line(u, id as u32, line) {
                out.push((id as u32, Some(line), f.name().to_string()));
            }
            if out.len() >= max {
                break;
            }
        }
        return out;
    }
    let mut exact = Vec::new();
    let mut tail = Vec::new();
    let mut loose = Vec::new();
    for id in 0..u.fns.len() {
        let id = id as u32;
        // (a restored slot's name stays in the pool until it is bound)
        if !targetable(u, id, inlined_too) || !u.fns[id as usize].is_name_pending(Relaxed) && u.fns[id as usize].name().is_empty() {
            continue;
        }
        let name = u.display_name(id);
        match name_match(&name, query) {
            Match::Exact => exact.push((id, None, name.into_owned())),
            Match::Tail if tail.len() < max => tail.push((id, None, name.into_owned())),
            Match::Loose if loose.len() < max => loose.push((id, None, name.into_owned())),
            _ => {}
        }
        if exact.len() >= max {
            break;
        }
    }
    for v in [exact, tail, loose] {
        if !v.is_empty() {
            return v;
        }
    }
    Vec::new()
}

/// What a fn query that matched nothing could have meant: `; closest: a, b (not called yet)`
/// (empty when nothing is close). Fns are ranked by their last path segment (equal, then edit
/// distance <= 2), then by the segment before it (the type), so `ActorSystem::follower_travel`
/// finds `ActorKit::follower_travel`; a `file:line` query lists the files of that name. Run on
/// the owner.
pub fn closest(u: &crate::jit::Unit, query: &str) -> String {
    let q = query.trim();
    if let Some((file, _)) = q.rsplit_once(':').filter(|(f, l)| !f.ends_with(':') && l.parse::<u32>().is_ok()) {
        let base = file.rsplit('/').next().unwrap_or(file);
        let mut files: Vec<String> = u.prog.file_paths.iter().filter(|p| p.ends_with(base)).map(|p| p.to_string()).collect();
        files.sort_unstable();
        files.dedup();
        if files.iter().any(|p| p.ends_with(file)) {
            return "; the file is loaded but no fn with code spans that line (a fn not called yet has none)".into();
        }
        files.truncate(5);
        return if files.is_empty() { format!("; no loaded file ends with `{}`", base) } else { format!("; files of that name: {}", files.join(", ")) };
    }
    let segs = |s: &str| -> Vec<String> { collapse_qself(s).split("::").map(|x| x.split('<').next().unwrap_or(x).trim().to_string()).filter(|x| !x.is_empty()).collect() };
    let qs = segs(q);
    let Some(q_last) = qs.last().cloned() else { return String::new() };
    let q_ty = if qs.len() >= 2 { qs[qs.len() - 2].clone() } else { String::new() };
    let mut best: Vec<(usize, usize, String, bool)> = Vec::new();
    for (id, f) in u.fns.iter().enumerate() {
        if f.name().is_empty() {
            continue;
        }
        let ns = segs(&f.name());
        let Some(n_last) = ns.last() else { continue };
        let d = if *n_last == q_last { 0 } else { edit_distance(n_last, &q_last) };
        if d > 2 || (d > 0 && q_last.len() < 4) {
            continue;
        }
        let ty = if ns.len() >= 2 { edit_distance(&ns[ns.len() - 2], &q_ty).min(9) } else { 9 };
        if best.iter().any(|b| b.2 == *f.name()) {
            continue;
        }
        best.push((d, ty, f.name().to_string(), targetable(u, id as u32, true)));
    }
    // fns never called have no slot: the program's fn definitions by name (display path only for
    // the few whose name is close)
    for k in 0..u.prog.defs.len() {
        let d = crate::program::DefId(k as u32);
        let def = u.prog.def(d);
        if !matches!(def.kind, crate::program::DefKind::Fn | crate::program::DefKind::AssocFn) {
            continue;
        }
        let n = u.prog.syms.str(def.name);
        let dd = if n == q_last { 0 } else if n.len().abs_diff(q_last.len()) > 2 { 9 } else { edit_distance(n, &q_last) };
        if dd > 2 || (dd > 0 && q_last.len() < 4) {
            continue;
        }
        let path = crate::lower::display_path(&u.prog, d);
        if best.iter().any(|b| b.2 == path) {
            continue;
        }
        let ns = segs(&path);
        let ty = if ns.len() >= 2 { edit_distance(&ns[ns.len() - 2], &q_ty).min(9) } else { 9 };
        best.push((dd, ty, path, false));
        if best.len() > 400 {
            break;
        }
    }
    best.sort_unstable_by(|a, b| (a.0, a.1, !a.3).cmp(&(b.0, b.1, !b.3)).then(a.2.len().cmp(&b.2.len())).then_with(|| a.2.cmp(&b.2)));
    let n = best.len();
    let shown: Vec<String> = best.iter().take(6).map(|(_, _, name, live)| if *live { name.clone() } else { format!("{} (not called yet: no code)", name) }).collect();
    if shown.is_empty() {
        return "; nothing close by name (try a shorter `Type::method`, or `top` for the hot fns)".into();
    }
    format!("; closest: {}{}", shown.join(", "), if n > 6 { format!(" (+{} more)", n - 6) } else { String::new() })
}

fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

#[derive(PartialEq, PartialOrd, Debug)]
pub enum Match {
    None,
    /// a substring of the name
    Loose,
    /// the name's last path segments
    Tail,
    Exact,
}

/// `<A as Trait>` in a slot name (lower.rs display_path's trait-impl form) as `A`: a trait impl's
/// method is also found as `Type::method`.
fn collapse_qself(n: &str) -> String {
    let mut out = String::with_capacity(n.len());
    let mut rest = n;
    while let Some(k) = rest.find('<') {
        out.push_str(&rest[..k]);
        let r = &rest[k + 1..];
        // the matching `>` and the top-level ` as ` inside it
        let (mut depth, mut end, mut as_at) = (0i32, None, None);
        for (i, c) in r.char_indices() {
            match c {
                '<' => depth += 1,
                '>' if depth == 0 => {
                    end = Some(i);
                    break;
                }
                '>' => depth -= 1,
                ' ' if depth == 0 && as_at.is_none() && r[i..].starts_with(" as ") => as_at = Some(i),
                _ => {}
            }
        }
        match (end, as_at) {
            (Some(e), Some(a)) => {
                out.push_str(&r[..a]);
                rest = &r[e + 1..];
            }
            _ => {
                out.push('<');
                rest = r;
            }
        }
    }
    out.push_str(rest);
    out
}

/// How a fn query names slot `name`: the whole path (`ttf_parser::Face::parse`), its last
/// segments (`Face::parse`; `crate::Face::parse` is the same), `<Face as Trait>::method` or
/// `Face::method` for a trait impl's method, else any substring.
pub fn name_match(name: &str, query: &str) -> Match {
    let q = query.trim();
    let q = q.strip_prefix("crate::").or_else(|| q.strip_prefix("::")).unwrap_or(q);
    let crate_rel = query.trim().starts_with("crate::");
    let collapsed = if name.contains(" as ") { Some(collapse_qself(name)) } else { None };
    let forms = std::iter::once(name).chain(collapsed.as_deref());
    let mut best = Match::None;
    for n in forms {
        if !crate_rel && n == q {
            return Match::Exact;
        }
        let tail = n.len() > q.len() && n.ends_with(q) && n[..n.len() - q.len()].ends_with("::");
        let tail = tail || (q.starts_with('<') && n.ends_with(q));
        if crate_rel && tail {
            // `crate::X`: X directly under a crate root
            let prefix = &n[..n.len() - q.len()];
            if prefix.strip_suffix("::").is_some_and(|root| !root.is_empty() && !root.contains("::")) {
                return Match::Exact;
            }
        }
        if tail {
            best = Match::Tail;
        } else if best == Match::None && n.contains(q) {
            best = Match::Loose;
        }
    }
    best
}

/// Whether RIR position `p` is on `line` of `file` (any loaded version of the file's path: an
/// inlined callee of another file has its own line numbers).
pub fn on_line(u: &crate::jit::Unit, p: u64, (file, line): (u32, u32)) -> bool {
    matches!(super::codever::pos_line(u, p), Some((f, l)) if l == line && super::codever::same_file(u, f, file))
}

/// Adds the probe calls to slot `id`'s RIR: `enter` (Some) at the entry or before the first
/// instruction on `line` (file, line), `exit` before every return.
fn edit(f: &mut relax_backend::rir::Func, u: &crate::jit::Unit, site: u64, enter: (&'static str, u64), exit: Option<u64>, line: Option<(u32, u32)>, with_args: bool, hit: &mut bool) {
    use relax_backend::rir::{Callee, Inst, Term};
    let sym = |name: &'static str, addr: u64| u.syms.intern(crate::syms::SymKind::Rt(name), addr);
    let enter_sym = sym(enter.0, enter.1);
    // a breakpoint also receives the fn's first five integer parameter words (zeros past them)
    let words: Vec<relax_backend::rir::VReg> = if with_args {
        f.params.iter().copied().filter(|v| Some(*v) != f.sret && f.vregs[v.0 as usize] == relax_backend::rir::Cls::I).take(5).collect()
    } else {
        Vec::new()
    };
    let call = |f: &mut relax_backend::rir::Func, b: usize, at: usize, s: relax_backend::rir::Sym, pos: u64, words: &[relax_backend::rir::VReg]| {
        let v = f.vreg(relax_backend::rir::Cls::I);
        let mut args = vec![v];
        let mut consts = vec![(v, site as i64)];
        if with_args {
            args.extend_from_slice(words);
            while args.len() < 6 {
                let z = f.vreg(relax_backend::rir::Cls::I);
                consts.push((z, 0));
                args.push(z);
            }
        }
        f.blocks[b].insts.insert(at, Inst::Call(Callee::Host(s), args, Vec::new()));
        f.blocks[b].pos.insert(at, pos);
        for (r, c) in consts.into_iter().rev() {
            f.blocks[b].insts.insert(at, Inst::Iconst(r, c));
            f.blocks[b].pos.insert(at, pos);
        }
    };
    match line {
        None => {
            let pos = f.blocks.first().and_then(|b| b.pos.first().copied()).unwrap_or(0);
            call(f, 0, 0, enter_sym, pos, &words);
            *hit = true;
        }
        Some(l) => {
            'found: for b in 0..f.blocks.len() {
                for k in 0..f.blocks[b].insts.len() {
                    let p = f.blocks[b].pos[k];
                    if on_line(u, p, l) {
                        call(f, b, k, enter_sym, p, &words);
                        *hit = true;
                        break 'found;
                    }
                }
            }
        }
    }
    if let Some(x) = exit {
        let xs = sym("inspect_exit", x);
        for b in 0..f.blocks.len() {
            if matches!(f.blocks[b].term, Term::Ret(_)) {
                let at = f.blocks[b].insts.len();
                let pos = f.blocks[b].term_pos;
                call(f, b, at, xs, pos, &[]);
            }
        }
    }
}

// ------------------------------------------------------------------ restart / return

/// A panic's resume decision for the innermost restartable frame of a slot (set by the parked
/// panic's thread before it unwinds; consumed by that frame's unwind landing).
#[derive(Clone)]
pub struct Pending {
    pub slot: u32,
    /// 1 restart, 2 return
    pub mode: u64,
    pub words: Vec<u64>,
}

thread_local! {
    static PENDING: std::cell::RefCell<Option<Pending>> = const { std::cell::RefCell::new(None) };
}

pub fn set_pending(p: Pending) {
    let _ = PENDING.try_with(|x| *x.borrow_mut() = Some(p));
}

/// After a watched panic with no restartable frame: the innermost program frame (not std / core /
/// alloc) becomes restartable in the background, so the next panic through it offers restart /
/// return.
pub fn auto_restartable(frames: &[u64]) {
    let Some(unit) = super::patches::UnitRef::running() else { return };
    let Some(used) = unit.enter() else { return };
    let u = unsafe { &*used.unit() };
    let slot = frames.iter().filter_map(|&pc| u.find_fn(pc)).find(|&id| {
        let n = u.fns[id as usize].name();
        !(n.starts_with("core::") || n.starts_with("std::") || n.starts_with("alloc::") || n.is_empty())
    });
    let Some(slot) = slot else { return };
    drop(used);
    if SITES.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|s| s.kind == Kind::Restart && s.slot == slot && s.on.load(Relaxed)) {
        return;
    }
    { let _k = crate::zone_alloc::kept();
    let _ = crate::run_threads::spawn("run-inspect-restartable", move || {
        super::heap::exclude_this_thread();
        // (the program may end, and its unit go, before the owner takes this)
        let _ = add_to(&unit, Kind::Restart, Target::Slot(slot), false, false);
    });
    }
}

/// The innermost restartable frame among a panic's frames (lookup pcs): (slot, fn, return words
/// count when return is possible).
pub fn restartable_in(frames: &[u64]) -> Option<(u32, String, Option<usize>)> {
    let up = crate::jit::current_unit();
    if up.is_null() {
        return None;
    }
    let u = unsafe { &*up };
    let sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    for &pc in frames {
        let Some(slot) = u.find_fn(pc) else { continue };
        if let Some(s) = sites.iter().find(|s| s.kind == Kind::Restart && s.slot == slot && s.on.load(Relaxed)) {
            return Some((slot, s.label.clone(), s.returns.get().copied().flatten()));
        }
    }
    None
}

rt_fn! {
/// The unwind landing of a restartable frame: 0 unwind on, 1 restart the fn, 2 return the pending
/// words. A decision taken here ends the unwinding (the panic is over).
fn rt_inspect_unwind_decide(i: u64) -> u64 {
    let Some(s) = site(i) else { return 0 };
    let take = PENDING.try_with(|p| {
        let mut p = p.borrow_mut();
        match p.as_ref() {
            Some(x) if x.slot == s.slot => p.take(),
            _ => None,
        }
    });
    match take {
        Ok(Some(x)) => {
            s.hits.fetch_add(1, Relaxed);
            if x.mode == 2 {
                let _ = RETURN_WORDS.try_with(|w| *w.borrow_mut() = x.words.clone());
            }
            crate::jit::abandon_unwind();
            x.mode
        }
        _ => 0,
    }
}
}

thread_local! {
    static RETURN_WORDS: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

rt_fn! {
/// The k-th word of an agent-supplied return value (0 past the given ones).
fn rt_inspect_return_word(k: u64) -> u64 {
    RETURN_WORDS.try_with(|w| w.borrow().get(k as usize).copied().unwrap_or(0)).unwrap_or(0)
}
}

/// Rebuilds `f` so a panic through it lands in a decision block: unwind on, restart from the
/// entry with the original arguments, or return agent-supplied words. Every call reachable on the
/// normal path becomes an invoke whose unwind edge goes there (existing cleanup pads end there
/// instead of resuming); the arguments are kept in copies made at entry. Returns the return-word
/// count when `return` can be offered.
fn edit_restart(f: &mut relax_backend::rir::Func, u: &crate::jit::Unit, site: u64) -> Option<usize> {
    use relax_backend::rir::{Callee, Cls, Cond, Inst, Term};
    let nb = f.blocks.len();
    // blocks on the normal path (entry, jumps, branches, invoke normal edges)
    let mut normal = vec![false; nb];
    let mut work = vec![0usize];
    while let Some(b) = work.pop() {
        if b >= nb || normal[b] {
            continue;
        }
        normal[b] = true;
        match &f.blocks[b].term {
            Term::Jump(t) => work.push(*t as usize),
            Term::Branch(_, t, e) => {
                work.push(*t as usize);
                work.push(*e as usize);
            }
            Term::Invoke(t, _) => work.push(*t as usize),
            _ => {}
        }
    }
    let pad = f.block();
    // existing cleanup pads end in the decision instead of resuming
    for b in 0..nb {
        if !normal[b] && matches!(f.blocks[b].term, Term::Resume) {
            f.blocks[b].term = Term::Jump(pad);
        }
    }
    // every Relax-ABI call on the normal path that can unwind gets the decision as its unwind edge
    let (land, resume) = (u.rs.land, u.rs.resume);
    for b in 0..nb {
        if !normal[b] {
            continue;
        }
        let mut k = 0;
        let mut cur = b;
        loop {
            let n = f.blocks[cur].insts.len();
            let Some(at) = (k..n).find(|&i| matches!(&f.blocks[cur].insts[i], Inst::Call(Callee::Fn(_) | Callee::Indirect(_), _, _))
                || matches!(&f.blocks[cur].insts[i], Inst::Call(Callee::Host(h), _, _) if *h != land && *h != resume)) else { break };
            let last = at + 1 == n;
            if last && matches!(f.blocks[cur].term, Term::Invoke(..)) {
                break;
            }
            // split after the call: the rest moves to a new block, the call becomes an invoke
            let rest_insts = f.blocks[cur].insts.split_off(at + 1);
            let rest_pos = f.blocks[cur].pos.split_off(at + 1);
            let next = f.block();
            let term = std::mem::replace(&mut f.blocks[cur].term, Term::Invoke(next, pad));
            let term_pos = f.blocks[cur].term_pos;
            f.blocks[next as usize].insts = rest_insts;
            f.blocks[next as usize].pos = rest_pos;
            f.blocks[next as usize].term = term;
            f.blocks[next as usize].term_pos = term_pos;
            cur = next as usize;
            k = 0;
        }
    }
    // entry: argument copies, then the original entry (now a block of its own: block 0 keeps no
    // predecessors)
    let body = f.block();
    let entry_insts = std::mem::take(&mut f.blocks[0].insts);
    let entry_pos = std::mem::take(&mut f.blocks[0].pos);
    let entry_term = std::mem::replace(&mut f.blocks[0].term, Term::Jump(body));
    f.blocks[body as usize].insts = entry_insts;
    f.blocks[body as usize].pos = entry_pos;
    f.blocks[body as usize].term = entry_term;
    f.blocks[body as usize].term_pos = f.blocks[0].term_pos;
    // blocks that jumped to 0 (none should) now reach the body
    let params = f.params.clone();
    let mut saved = Vec::new();
    for p in &params {
        let c = f.vregs[p.0 as usize];
        let v = f.vreg(c);
        saved.push((v, *p));
        f.blocks[0].insts.push(Inst::Mov(v, *p));
        f.blocks[0].pos.push(0);
    }
    // the decision
    let sym = |name: &'static str, addr: u64| u.syms.intern(crate::syms::SymKind::Rt(name), addr);
    let decide = sym("inspect_unwind_decide", rt_inspect_unwind_decide as *const () as u64);
    let sv = f.vreg(Cls::I);
    let d = f.vreg(Cls::I);
    let c1 = f.vreg(Cls::I);
    let c2 = f.vreg(Cls::I);
    let restart = f.block();
    let second = f.block();
    let resume_blk = f.block();
    {
        let b = &mut f.blocks[pad as usize];
        b.insts.push(Inst::Iconst(sv, site as i64));
        b.insts.push(Inst::Call(Callee::Host(decide), vec![sv], vec![d]));
        b.insts.push(Inst::ICmpI(Cond::Eq, false, c1, d, 1));
        b.pos.extend([0, 0, 0]);
        b.term = Term::Branch(c1, restart, second);
    }
    for (v, p) in &saved {
        f.blocks[restart as usize].insts.push(Inst::Mov(*p, *v));
        f.blocks[restart as usize].pos.push(0);
    }
    f.blocks[restart as usize].term = Term::Jump(body);
    f.blocks[resume_blk as usize].term = Term::Resume;
    let returnable = f.sret.is_none() && f.cabi.is_none() && f.rets.iter().all(|c| *c == Cls::I);
    if returnable {
        let ret = f.block();
        f.blocks[second as usize].insts.push(Inst::ICmpI(Cond::Eq, false, c2, d, 2));
        f.blocks[second as usize].pos.push(0);
        f.blocks[second as usize].term = Term::Branch(c2, ret, resume_blk);
        let word = sym("inspect_return_word", rt_inspect_return_word as *const () as u64);
        let mut rv = Vec::new();
        for k in 0..f.rets.len() {
            let kv = f.vreg(Cls::I);
            let r = f.vreg(Cls::I);
            let b = &mut f.blocks[ret as usize];
            b.insts.push(Inst::Iconst(kv, k as i64));
            b.insts.push(Inst::Call(Callee::Host(word), vec![kv], vec![r]));
            b.pos.extend([0, 0]);
            rv.push(r);
        }
        f.blocks[ret as usize].term = Term::Ret(rv);
        Some(f.rets.len())
    } else {
        f.blocks[second as usize].term = Term::Jump(resume_blk);
        None
    }
}

/// `count`'s edit: entry (and with `time`, exit) calls.
pub fn edit_count(f: &mut relax_backend::rir::Func, u: &crate::jit::Unit, site: u64, time: bool) -> bool {
    let mut hit = false;
    edit(f, u, site, ("inspect_enter", rt_inspect_enter as *const () as u64), time.then_some(rt_inspect_exit as *const () as u64), None, false, &mut hit);
    hit
}

/// `break`'s edit: the parking call with the fn's argument words at the entry or a line.
pub fn edit_break(f: &mut relax_backend::rir::Func, u: &crate::jit::Unit, slot: u32, site: u64, line: Option<(u32, u32)>) -> bool {
    if let Some(s) = self::site(site) {
        // kept state (the site outlives the compiler arena); this edit runs inside a compile
        let _ = s.args.set(crate::zone_alloc::kept_with(|| arg_plan(u, slot, f)));
    }
    let mut hit = false;
    // through the register-block trampoline when this unit makes code: `locals` of the hit
    let entry = match u.regs_tramp(rt_inspect_break_regs as *const () as u64) {
        Some(t) => ("inspect_break_regs", t),
        None => ("inspect_break", rt_inspect_break as *const () as u64),
    };
    edit(f, u, site, entry, None, line, true, &mut hit);
    hit
}

/// `restartable`'s edit.
pub fn edit_restart_site(f: &mut relax_backend::rir::Func, u: &crate::jit::Unit, site: u64) -> bool {
    let n = edit_restart(f, u, site);
    if let Some(s) = self::site(site) {
        let _ = s.returns.set(n);
    }
    true
}

/// A new site (its index): kept state whatever the caller's phase (the owner compiles in the
/// compiler arena; the instrumented code reads the site for the rest of the run).
fn register_site(kind: Kind, slot: u32, label: String, group: u32) -> u64 {
    let _k = crate::zone_alloc::kept();
    let label = label.as_str().to_string();
    let mut sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    sites.push(std::sync::Arc::new(Site { kind, slot, label, args: std::sync::OnceLock::new(), returns: std::sync::OnceLock::new(), group, hits: AtomicU64::new(0), ns: AtomicU64::new(0), on: AtomicBool::new(true) }));
    sites.len() as u64 - 1
}

/// A new probe group's record (kept state, like the sites).
fn register_group(group: u32, slots: Vec<u32>, query: &str) {
    let _k = crate::zone_alloc::kept();
    let slots = slots.as_slice().to_vec();
    GROUPS.lock().unwrap_or_else(|e| e.into_inner()).push((group, 0, slots, query.to_string()));
}

/// Installs probes of `kind` for `query` (on the owner, within `ms`): (group, sites).
fn add(kind: Kind, query: &str, time: bool, low: bool) -> Result<(u32, Vec<(u64, String, u32, String)>, Vec<String>), String> {
    let unit = super::patches::UnitRef::running().ok_or("no running unit")?;
    add_to(&unit, kind, Target::Query(query.to_string()), time, low)
}

const UNIT_ENDED: &str = "the program's unit ended";

enum Target {
    Query(String),
    Slot(u32),
}

/// Names the slots an inspect build for `query` touches: its targets, their twins and the slots
/// that hold inlined copies of them. A body restored from the pool runs without an identity, which
/// a rebuild needs, and CodeDB selection runs only off the owner: before the request that patches.
pub fn name_targets(query: &str, max: usize) -> Result<(), String> {
    let unit = super::patches::UnitRef::running().ok_or("no running unit")?;
    name_targets_in(&unit, query, max)
}

fn name_targets_in(unit: &super::patches::UnitRef, query: &str, max: usize) -> Result<(), String> {
    use crate::jit::Unit;
    use crate::owner::Class;
    if crate::owner::is_owner() {
        return Ok(());
    }
    let used = unit.enter().ok_or(UNIT_ENDED)?;
    let up = used.unit();
    // SAFETY: `used` keeps the unit; its slots are read and named only in owner turns.
    let u = unsafe { &*up };
    let gate = u.hydrate.clone();
    let Some(bridge) = gate.pool_bridge() else { return Ok(()) };
    gate.wait_ready_for_compile(false, || u.pool_call_stopped())?;
    let name = |slots: &[u32]| unsafe { Unit::materialize_pool_slots(up, Class::Program, slots, &|| Ok::<_, String>(())) };
    let mut asked = std::collections::HashSet::new();
    // (a named slot shows its lines and its twin, so more slots can turn up)
    loop {
        let (mut targets, mut inliners) = crate::owner::call_within(Class::Program, 10_000, || {
            let u = unsafe { &mut *up };
            let mut found: Vec<(u32, Option<u32>)> = find_targets(u, query, max).into_iter().map(|f| (f.0, f.1)).collect();
            for k in 0..found.len() {
                if let Some(s) = u.plain_twin_of(found[k].0).filter(|&s| !found.iter().any(|f| f.0 == s)) {
                    found.push((s, found[k].1));
                }
            }
            let inliners = super::codever::inliners(u, &found);
            let unnamed = |id: &u32| (*id as usize) < bridge.slot_count() && u.published_slot_key(*id).is_none();
            (found.into_iter().map(|f| f.0).filter(unnamed).collect::<Vec<u32>>(), inliners.into_iter().filter(unnamed).collect::<Vec<u32>>())
        }).ok_or_else(|| format!("the owner did not take the request in 10 s ({})", crate::owner::serving_note()))?;
        targets.retain(|&id| asked.insert(id));
        inliners.retain(|&id| asked.insert(id));
        if targets.is_empty() && inliners.is_empty() {
            return Ok(());
        }
        if !targets.is_empty() {
            name(&targets)?;
        }
        for id in inliners {
            // (one that stays unnamed says so in its own answer row)
            let _ = name(&[id]);
        }
    }
}

/// `add` in `unit`, which may have ended by the time the owner serves it.
fn add_to(unit: &super::patches::UnitRef, kind: Kind, target: Target, time: bool, low: bool) -> Result<(u32, Vec<(u64, String, u32, String)>, Vec<String>), String> {
    let query = match &target {
        Target::Query(q) => q.clone(),
        Target::Slot(id) => format!("slot#{}", id),
    };
    let max = if kind == Kind::Break { 4 } else { 32 };
    match &target {
        Target::Query(q) => name_targets_in(unit, q, max)?,
        Target::Slot(id) => name_targets_in(unit, &format!("S{}", id), max)?,
    }
    let group = NEXT_GROUP.fetch_add(1, SeqCst) as u32;
    let r = crate::owner::call_within(crate::owner::Class::Program, 10_000, move || -> Result<(u32, Vec<(u64, String, u32, String)>, Vec<String>), String> {
        // the sites, groups and patch edits are kept state (the instrumented code calls into them
        // for the rest of the run); patches::rebuild compiles in the compiler phase
        let _kept = crate::zone_alloc::kept();
        let used = unit.enter().ok_or(UNIT_ENDED)?;
        let up = used.unit();
        super::patches::with_low_tier(low, || {
        let u = unsafe { &mut *up };
        let found = match target {
            Target::Query(ref q) => find_targets(u, q, max),
            Target::Slot(id) => vec![(id, None, u.fns[id as usize].name().to_string())],
        };
        if found.is_empty() {
            return Err(format!("no compiled fn or line matches `{}` (a fn not called yet has no code to patch){}", query, closest(u, &query)));
        }
        // a slot and its SPEC-V twin run the same fn (unverified callers call the twin): both are
        // instrumented, into one site each (a twin compiled later joins on its first install)
        let mut found = found;
        for k in 0..found.len() {
            let (id, line, _) = found[k].clone();
            let sib = match *u.fns[id as usize].key() {
                crate::jit::FnKey::Plain(b) => Some(b),
                crate::jit::FnKey::Inst(..) | crate::jit::FnKey::Closure(..) => u.plain_twin_of(id),
                _ => None,
            };
            if let Some(s) = sib.filter(|&s| u.fns[s as usize].is_compiled() && !found.iter().any(|f| f.0 == s)) {
                found.push((s, line, u.fns[s as usize].name().to_string()));
            }
        }
        let mut out = Vec::new();
        let mut failed = None;
        let owner = super::patches::Owner::Group(group);
        for (id, line, name) in found.iter().cloned() {
            let si = register_site(kind, id, match line { Some(l) => format!("{} (line {})", name, l), None => name.clone() }, group);
            let file = super::codever::fn_lines(u, id).map_or(u32::MAX, |x| x.0);
            let e = match kind {
                Kind::Count => super::patches::Edit::Count { site: si, time },
                Kind::Break => super::patches::Edit::Break { site: si, line: line.map(|l| (file, l)) },
                Kind::Restart => super::patches::Edit::Restart { site: si },
            };
            let before = super::codever::snapshot(u, id);
            let r = unsafe { super::patches::add(up, id, owner, e) };
            let u = unsafe { &*up };
            let row = super::codever::patched_row(u, id, &before, &r);
            match r {
                Ok(true) => out.push((si, name, id, row)),
                Ok(false) => out.push((si, format!("{} (line not found in its code)", name), id, row)),
                Err(e) => {
                    let why = format!("{}: not instrumented: {}", name, e);
                    failed.get_or_insert_with(|| why.clone());
                    out.push((si, why, id, row));
                }
            }
        }
        // nothing was built: the request failed, and its sites count nothing
        if let Some(why) = failed.filter(|_| super::patches::owner_slots(unsafe { &*up }, owner).is_empty()) {
            for (si, ..) in &out {
                if let Some(s) = site(*si) {
                    s.on.store(false, Relaxed);
                }
            }
            return Err(why);
        }
        // a restart landing is about the slot's own frames: inlined copies need not change
        let inliners = if kind == Kind::Restart {
            Vec::new()
        } else {
            let t: Vec<(u32, Option<u32>)> = found.iter().map(|x| (x.0, x.1)).collect();
            unsafe { super::codever::cover_inliners(up, owner, &t, false) }
        };
        register_group(group, out.iter().map(|x| x.2).collect(), &query);
        Ok((group, out, inliners))
        })
    });
    r.unwrap_or_else(|| Err(format!("the owner did not take the request in 10 s ({})", crate::owner::serving_note())))
}

/// Removes probe group `group` (all groups with None): the code they replaced comes back; a row
/// per slot says which code is back.
fn remove_rows(group: Option<u32>) -> Result<(usize, Vec<String>), String> {
    let _k = crate::zone_alloc::kept();
    let unit = super::patches::UnitRef::running();
    let groups: Vec<(u32, u32, Vec<u32>, String)> = {
        let mut g = GROUPS.lock().unwrap_or_else(|e| e.into_inner());
        let (take, keep): (Vec<_>, Vec<_>) = g.drain(..).partition(|x| group.map_or(true, |k| k == x.0));
        *g = keep;
        take
    };
    if groups.is_empty() {
        return Err("no such probe group".into());
    }
    for s in SITES.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        if groups.iter().any(|g| g.0 == s.group) {
            s.on.store(false, Relaxed);
        }
    }
    // breakpoints of the group let their threads go
    {
        let list = PARKED.lock().unwrap_or_else(|e| e.into_inner());
        let sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
        for p in list.iter().filter(|p| p.lease.is_none()) {
            if sites.get(p.site as usize).map_or(false, |s| groups.iter().any(|g| g.0 == s.group)) {
                p.go.store(true, SeqCst);
            }
        }
        GO.notify_all();
    }
    let n = groups.len();
    let ids: Vec<u32> = groups.iter().map(|g| g.0).collect();
    let r = crate::owner::call_within(crate::owner::Class::Program, 10_000, move || {
        let _kept = crate::zone_alloc::kept();
        let mut rows = Vec::new();
        // (a unit that ended took its instruments with it)
        let Some(used) = unit.as_ref().and_then(|u| u.enter()) else { return rows };
        let up = used.unit();
        for g in ids {
            let owner = super::patches::Owner::Group(g);
            // SAFETY: `used` keeps the unit.
            let slots = super::patches::owner_slots(unsafe { &*up }, owner);
            unsafe { super::patches::remove_owner(up, owner) };
            let u = unsafe { &*up };
            for (slot, role, _) in slots {
                rows.push(format!("{{\"removed\":\"G{}\",\"slot\":{},\"role\":\"{}\",\"back\":{}}}", g, slot, role, super::codever::installed_json(u, slot)));
            }
        }
        rows
    });
    r.map(|rows| (n, rows)).ok_or_else(|| format!("the owner did not take the request in 10 s ({}); the probes are off but still in the code", crate::owner::serving_note()))
}

/// `ab per=call`: a timed count group on slot `id` (its code rebuilt with entry/exit probes at
/// the tier of the code it replaces): (group, site ids).
pub fn count_slot(id: u32) -> Result<(u32, Vec<u64>), String> {
    let unit = super::patches::UnitRef::running().ok_or("no running unit")?;
    add_to(&unit, Kind::Count, Target::Slot(id), true, false).map(|(g, rows, _)| (g, rows.iter().map(|r| r.0).collect()))
}

/// (hits, inclusive ns) of count sites `sites` together.
pub fn site_totals(sites: &[u64]) -> (u64, u64) {
    sites.iter().filter_map(|&si| site(si)).fold((0, 0), |a, s| (a.0 + s.hits.load(Relaxed), a.1 + s.ns.load(Relaxed)))
}

/// Removes count group `group` (the code it replaced comes back).
pub fn remove_group(group: u32) -> Result<usize, String> {
    remove_rows(Some(group)).map(|r| r.0)
}

#[cfg(test)]
pub fn count_for_test(query: &str) -> Result<(u32, Vec<(u64, String, u32, String)>, Vec<String>), String> {
    add(Kind::Count, query, false, false)
}

/// `auto_restartable`'s request for `slot` of `unit`, as the owner serves it.
#[cfg(test)]
pub(crate) fn restart_for_test(unit: &super::patches::UnitRef, slot: u32) -> Result<(), String> {
    add_to(unit, Kind::Restart, Target::Slot(slot), false, false).map(|_| ())
}

#[cfg(test)]
pub fn site_hits_for_test(si: u64) -> u64 {
    site(si).map_or(0, |s| s.hits.load(Relaxed))
}

#[cfg(test)]
pub fn remove_for_test(group: u32) -> Result<usize, String> {
    remove_rows(Some(group)).map(|r| r.0)
}

// ------------------------------------------------------------------ pause

static PAUSED: AtomicBool = AtomicBool::new(false);

/// Pauses the program's threads (as `pause`; a stale access, stale.rs). Returns how many are held.
pub fn pause_program() -> usize {
    if PAUSED.swap(true, SeqCst) {
        return 0;
    }
    let n = pause_imp::pause(&pause_holds);
    super::mem::mark("pause");
    n
}

/// A layout-changing patch's pause (reload.rs step 6, invalid.rs `report_old_frames`): the program
/// threads are held while the patch installs and their stacks are read. True: this call paused
/// them (`resume_program` ends it); false: they were paused already (by `pause` or a stale
/// access), and stay so.
pub fn pause_for_patch() -> bool {
    if PAUSED.swap(true, SeqCst) {
        return false;
    }
    PATCH_PAUSE.store(true, SeqCst);
    pause_imp::pause(&pause_holds);
    true
}

/// The pause is a patch's (`pause_for_patch`): its install resumes the program in a moment.
static PATCH_PAUSE: AtomicBool = AtomicBool::new(false);

/// A pause for a report or an inspection holds no program thread inside the compiler's front end
/// (a front read: a lazy compile's type check, a check ahead): held there, its read kept every
/// front writer out while the program stayed paused -- an `inspect eval` at a parked stale access
/// failed after 30 s, "the compiler's front end stayed busy (read by makepad at typeck_ahead)".
/// Such a thread runs on and is held once it has left the front end (the pause's sweep). A
/// patch's pause holds every thread, as it reads their stacks before its install. Async-signal-
/// safe (the Linux hold handler asks): two atomic loads. Where a pause holds threads: the Apple
/// and Windows x64 pause, the Linux and Android aarch64 hold handler (inspect/threads.rs);
/// elsewhere a pause holds no thread.
#[cfg(any(target_vendor = "apple", all(windows, target_arch = "x86_64"), target_os = "linux", all(target_os = "android", target_arch = "aarch64")))]
pub fn pause_lets_front_readers_go() -> bool {
    PAUSED.load(Relaxed) && !PATCH_PAUSE.load(Relaxed)
}

/// Whether the program is paused for a report or an inspection (not a patch's moment).
pub fn paused() -> bool {
    PAUSED.load(SeqCst) && !PATCH_PAUSE.load(SeqCst)
}

/// A quit was asked for (inspect::events::quit_releases): a program paused for a report or an
/// inspection goes on, so its quit runs to the end. A patch's pause ends with its install.
pub fn quit_resumes() {
    if paused() {
        eprintln!("relax: a quit: the paused program goes on so that it can quit");
        resume_program();
    }
}

/// A run's end began: the program's threads go on so they can be ended, and a parked hit stops
/// waiting.
pub fn run_ends() {
    GO.notify_all();
    resume_program();
}

/// Ends a pause (as `resume`).
pub fn resume_program() -> usize {
    PATCH_PAUSE.store(false, SeqCst);
    PAUSED.store(false, SeqCst);
    let n = pause_imp::resume();
    super::mem::mark("resume");
    n
}

/// True when the thread is stopped for inspection: parked at a breakpoint or a panic, or a
/// program thread while the program is paused (a thread not yet held by the pause sweep, at most
/// 5 ms, may still move: the script stack read is then best effort).
pub fn stopped(t: &super::threads::Thread) -> bool {
    parked_break_of(t.os_id).is_some()
        || super::events::panic_parked(t.os_id)
        || (PAUSED.load(Relaxed) && program_thread(t))
}

/// Program threads (main and the threads the program started; not Relax's own, not inspect's).
pub fn program_thread(t: &super::threads::Thread) -> bool {
    let main = crate::jit::MAIN_TID.load(Relaxed);
    if (t.handle != 0 && t.handle == main) || t.os_id == std::process::id() as u64 {
        return true;
    }
    !(runtime_name(&t.name) || (t.handle != 0 && t.handle == crate::owner::owner_tid()))
}

/// A name the runtime gives its own threads: its compilers, checks, monitor, writers and the owner
/// (`run-owner`), and gandalf's.
fn runtime_name(name: &str) -> bool {
    name.starts_with("run-") || name.starts_with("gandalf")
}

/// A thread `runtime_cpu_ns` has seen: its id, whether it is the runtime's (by its name, read on
/// its first two looks: a thread takes its name just after it starts), and its CPU at the last look.
#[derive(Clone, Copy)]
struct Seen {
    id: u64,
    runtime: bool,
    looks: u8,
    cpu: u64,
}

/// The threads `runtime_cpu_ns` saw at its last look, by id; this look's, kept for its storage;
/// what the runtime threads that ended since had run.
static SEEN: relax_session::sync::Mutex<(Vec<Seen>, Vec<Seen>, u64)> = relax_session::sync::Mutex::new((Vec::new(), Vec::new(), 0));

/// The CPU the runtime's own threads have run (not `program_thread`s: its compiles, checks,
/// monitor and owner), in nanoseconds: none of it is the program's work, and a test's idle rule
/// leaves it out of the app's (makepad_remote::runtime_cpu_ns, through `relax_runtime_cpu_ns`). A
/// thread that ended keeps what it had run at the last look: the count only grows.
///
/// The app's UI thread reads it for every look a test's wait takes (`uicounts`, twice per poll), so
/// it is cheap: the threads from one listing (`threads::each_thread`), a name only while a thread is
/// new, and each runtime thread's own CPU clock (ns): about 70 us of the UI thread with 69 threads on
/// a loaded gate box, 5 of them the clocks. Read from the full thread list (three files a
/// thread on Linux, one of them waiting for the thread to leave its CPU) the wait's polls cost the
/// UI thread 4-8 ms each on a loaded gate box, 8% of a core at 20 Hz: an idle app read as busy for
/// two minutes.
pub fn runtime_cpu_ns() -> u64 {
    static HOOKED: std::sync::Once = std::sync::Once::new();
    HOOKED.call_once(|| crate::run_threads::on_thread_end(note_thread_end));
    crate::zone_alloc::kept_with(|| {
        let mut g = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let (last, now, ended) = &mut *g;
        now.clear();
        super::threads::each_thread(|id, name, cpu| {
            let was = last.binary_search_by_key(&id, |s| s.id).ok().map(|i| last[i]);
            let (runtime, looks) = match was {
                Some(s) if s.looks >= 2 => (s.runtime, s.looks),
                _ => (runtime_name(&name()), was.map_or(1, |s| s.looks + 1)),
            };
            let cpu = if runtime { cpu().unwrap_or(was.map_or(0, |s| s.cpu)) } else { 0 };
            now.push(Seen { id, runtime, looks, cpu });
        });
        now.sort_unstable_by_key(|s| s.id);
        let gone = |id: u64| now.binary_search_by_key(&id, |n| n.id).is_err();
        let mut ends = ENDS.lock().unwrap_or_else(|e| e.into_inner());
        // a runtime thread that ended (or that took a program thread's name) keeps what it had
        // run: to its end where it said so (`note_thread_end`), else at the last look
        for s in last.iter().filter(|s| s.runtime) {
            let said = gone(s.id) && ends.iter().any(|e| e.0 == s.id);
            if !said && now.binary_search_by_key(&s.id, |n| n.id).map_or(true, |i| !now[i].runtime) {
                *ended += s.cpu;
            }
        }
        // what it said, once it is gone (a look that sees it still leaving counts it as running),
        // whether a look saw it or not: a thread that started and ended between two looks
        ends.retain(|&(id, cpu)| {
            if !gone(id) {
                return true;
            }
            *ended += last.binary_search_by_key(&id, |s| s.id).map_or(cpu, |i| cpu.max(last[i].cpu));
            false
        });
        drop(ends);
        std::mem::swap(last, now);
        *ended + last.iter().map(|s| s.cpu).sum::<u64>()
    })
}

/// The runtime threads that ended and said what they ran to their end (`note_thread_end`): id,
/// CPU (ns). A look (`runtime_cpu_ns`) takes each once the thread is gone.
static ENDS: relax_session::sync::Mutex<Vec<(u64, u64)>> = relax_session::sync::Mutex::new(Vec::new());

/// A runtime thread of the run ends (run_threads' end hook, which the first look sets): what it
/// ran to its end, for the next look, which sees it only while it runs. (Without it, what a
/// thread ran after the last look, a short check's whole run, counted as the program's: a test's
/// idle rule saw the test process busy beside the app for minutes, 11-10.)
fn note_thread_end() {
    if !std::thread::current().name().is_some_and(runtime_name) {
        return;
    }
    let cpu = relax_session::clock::cpu_ns();
    let id = super::threads::self_os_id();
    crate::zone_alloc::kept_with(|| ENDS.lock().unwrap_or_else(|e| e.into_inner()).push((id, cpu)));
}

/// [`runtime_cpu_ns`] for the program (a loader symbol, jit.rs `loader_symbol`): makepad-remote
/// finds it at its first read, whichever copy of the program's crates reads it.
pub(crate) extern "C" fn relax_runtime_cpu_ns() -> u64 {
    runtime_cpu_ns()
}

/// What the runtime's own threads that run now (those [`runtime_cpu_ns`] counts) have spent
/// runnable, waiting for a core, in ns (`threads::waited_ns`: Linux's run_delay; 0 where the OS
/// keeps none per thread). None of it is CPU the program wanted: a test's idle rule takes it out of
/// what the app's threads wanted (makepad_remote::runtime_waited_ns, through
/// `relax_runtime_waited_ns`), so a busy JIT on a loaded box never holds an idle verdict back. Of
/// the threads that run now only, as the app's own sum (makepad_hal's `threads_waited_ns`): a thread
/// that ended takes its wait out of both. A file a runtime thread: read at a test's looks only.
pub fn runtime_waited_ns() -> u64 {
    // this look's threads, each named the runtime's or the program's
    runtime_cpu_ns();
    crate::zone_alloc::kept_with(|| {
        let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        seen.0.iter().filter(|s| s.runtime).map(|s| super::threads::waited_ns(s.id)).sum::<u64>()
    })
}

/// [`runtime_waited_ns`] for the program (a loader symbol, jit.rs `loader_symbol`).
pub(crate) extern "C" fn relax_runtime_waited_ns() -> u64 {
    runtime_waited_ns()
}

/// The host's UI thread of a hosted run (run.rs `host_thread`: the process's main thread, on the
/// HAL's main loop, the app's main on a thread of its own).
fn host_ui_thread(t: &super::threads::Thread) -> bool {
    let host = crate::run::host_thread();
    host != 0 && t.os_id == host
}

/// The threads a pause holds: the program threads, but never the host's UI thread. That one runs
/// the host's own main loop, not the program's code, and held it is a window that stops drawing and
/// taking input: macOS suspended it (AppKit's main thread) for a stale access's report, and the
/// app's window froze with its decision nowhere on screen (11-08); Linux held it only when a sweep
/// found it running or in a futex. A stack read (`frame_in`, `report_old_frames`) still reads it.
fn pause_holds(t: &super::threads::Thread) -> bool {
    program_thread(t) && !host_ui_thread(t)
}

/// Whether the pause holds thread `os_id` now: `makepad inspect threads`.
pub fn held_now(os_id: u64) -> bool {
    pause_imp::holds(os_id)
}

/// The pause by suspension (macOS: Mach; Windows x64: SuspendThread), in a window in which the
/// allocator's locks are this thread's (`lock_allocator`).
#[cfg(any(target_vendor = "apple", all(windows, target_arch = "x86_64")))]
mod pause_imp {
    static HELD: relax_session::sync::Mutex<Vec<crate::inspect::threads::Thread>> = relax_session::sync::Mutex::new(Vec::new());

    /// What this module holds of a run, as a fresh process has it (`run_end`).
    pub(crate) unsafe fn reset_statics() {
        relax_session::reset_static(&HELD, relax_session::sync::Mutex::new(Vec::new()));
        relax_session::reset_static(&DECLINED, relax_session::sync::Mutex::new(Vec::new()));
    }
    #[cfg(target_vendor = "apple")]
    extern "C" {
        static mach_task_self_: u32;
        fn malloc_get_all_zones(task: u32, reader: *const u8, out: *mut *const usize, count: *mut u32) -> i32;
    }

    /// Every malloc zone's lock taken (zone->introspect->force_lock, as fork() does) while the
    /// threads are suspended: no thread stops holding an allocator lock, so inspect's commands
    /// (which allocate) keep working while the program is paused. Nothing may allocate between
    /// `lock_allocator` and `unlock_allocator` (this thread would wait for itself).
    #[cfg(target_vendor = "apple")]
    unsafe fn zones() -> &'static [usize] {
        let mut addrs: *const usize = std::ptr::null();
        let mut n = 0u32;
        if malloc_get_all_zones(mach_task_self_, std::ptr::null(), &mut addrs, &mut n) != 0 || addrs.is_null() {
            return &[];
        }
        std::slice::from_raw_parts(addrs, n as usize)
    }
    /// malloc_zone_t: introspect is its 13th word; malloc_introspection_t: force_lock, force_unlock
    /// are its 6th and 7th
    #[cfg(target_vendor = "apple")]
    unsafe fn zone_fn(zone: usize, k: usize) -> Option<unsafe extern "C" fn(usize)> {
        let intro = *((zone as *const usize).add(12));
        if intro == 0 {
            return None;
        }
        let f = *((intro as *const usize).add(k));
        (f != 0).then(|| std::mem::transmute::<usize, unsafe extern "C" fn(usize)>(f))
    }

    pub fn pause(want: &dyn Fn(&crate::inspect::threads::Thread) -> bool) -> usize {
        let skip = crate::inspect::SERVER_TIDS.lock().unwrap().clone();
        let mut list = crate::inspect::threads::list();
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        held.reserve(list.len());
        let picked: Vec<bool> = list.iter().map(|t| !(crate::inspect::is_inspect_thread(t, &skip) || !want(t))).collect();
        let mut rest: Vec<crate::inspect::threads::Thread> = Vec::with_capacity(list.len());
        build_windows();
        unsafe { hold_picked(&mut list, &picked, &mut held, &mut rest) };
        drop((list, picked, rest));
        // a thread inside the compiler's front end goes on (super::pause_lets_front_readers_go)
        if super::pause_lets_front_readers_go() {
            let readers = front_readers();
            let mut out = Vec::new();
            let mut k = 0;
            while k < held.len() {
                if held[k].handle != 0 && readers.contains(&held[k].handle) {
                    let t = held.remove(k);
                    crate::inspect::threads::resume(&t);
                    out.push(t);
                } else {
                    k += 1;
                }
            }
            if !out.is_empty() {
                let n = held.len();
                // (HELD's lock first released: a sweep takes DECLINED's, then HELD's)
                drop(held);
                DECLINED.lock().unwrap_or_else(|e| e.into_inner()).extend(out);
                let _k = crate::zone_alloc::kept();
                let _ = crate::run_threads::spawn("run-inspect-pause", || {
                    crate::inspect::heap::exclude_this_thread();
                    while crate::run_threads::sleep(std::time::Duration::from_millis(5)) && sweep_declined() {}
                });
                return n;
            }
        }
        held.len()
    }
    /// The threads the pause let go inside the compiler's front end (pause), until it holds them.
    static DECLINED: relax_session::sync::Mutex<Vec<crate::inspect::threads::Thread>> = relax_session::sync::Mutex::new(Vec::new());
    /// The pthread handles of the threads with a front read now (jit::front_holders: listed from
    /// before a thread takes its read until after it gave it back).
    fn front_readers() -> Vec<u64> {
        crate::jit::front_holders::threads()
    }
    /// The pause's windows (the zones locked, the threads suspended): the picked threads of `list`
    /// (all moved out) suspended into `held`, the others into `rest`. No allocation or free in
    /// there: `held` and `rest` have room, the threads move out of `list` by drain (its buffer is
    /// freed after the unlock, as a thread's name is when it drops).
    unsafe fn hold_picked(list: &mut Vec<crate::inspect::threads::Thread>, picked: &[bool], held: &mut Vec<crate::inspect::threads::Thread>, rest: &mut Vec<crate::inspect::threads::Thread>) {
        lock_allocator();
        for (k, t) in list.drain(..).enumerate() {
            if picked[k] && crate::inspect::threads::suspend(&t) {
                held.push(t);
            } else {
                rest.push(t);
            }
        }
        unlock_allocator();
    }
    /// `declined`'s threads suspended, whether each was into `stopped` (it has room).
    unsafe fn hold_declined(declined: &[crate::inspect::threads::Thread], stopped: &mut Vec<bool>) {
        lock_allocator();
        for t in declined {
            stopped.push(crate::inspect::threads::suspend(t));
        }
        unlock_allocator();
    }
    /// Under a JIT (this runtime run by another Relax, as its own tests are under `--live`) the
    /// windows' code is built before an allocator lock is taken: a lazy compile in there asks that
    /// JIT's compiler, whose allocations wait for the locks this thread holds (on Windows, those of
    /// its other threads), and the process hangs (macOS hangs of the reload tests under the JIT,
    /// 11-17). The JIT builds them with all
    /// they reach through `__relax_precompile`, as Relax std's fork_exec asks before its fork
    /// (which locks the zones too). Each pause asks: an edit of this code sends it back to its lazy
    /// stubs, and an ask with nothing left to build is one walk. Native: no such symbol.
    fn build_windows() {
        let at = precompile_symbol();
        if at != 0 {
            let precompile = unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(*const usize, usize, bool) -> u64>(at) };
            let roots = [hold_picked as *const () as usize, hold_declined as *const () as usize];
            unsafe { precompile(roots.as_ptr(), roots.len(), false) };
        }
    }
    /// The JIT's `__relax_precompile` (its loader's symbol, found through dlsym); 0 natively.
    #[cfg(target_vendor = "apple")]
    fn precompile_symbol() -> usize {
        extern "C" {
            fn dlsym(handle: *mut u8, name: *const u8) -> *mut u8;
        }
        const RTLD_DEFAULT: *mut u8 = -2isize as *mut u8;
        unsafe { dlsym(RTLD_DEFAULT, b"__relax_precompile\0".as_ptr()) as usize }
    }
    /// The JIT's `__relax_precompile` (its loader answers GetProcAddress for it, whatever the
    /// module); 0 natively.
    #[cfg(windows)]
    fn precompile_symbol() -> usize {
        use relax_session::win32::{GetModuleHandleExW, GetProcAddress};
        // (GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: the executable's handle, nothing taken)
        let mut exe = 0;
        unsafe {
            GetModuleHandleExW(2, std::ptr::null(), &mut exe);
            GetProcAddress(exe, b"__relax_precompile\0".as_ptr()) as usize
        }
    }
    #[cfg(target_vendor = "apple")]
    unsafe fn lock_allocator() {
        for &z in zones() {
            if let Some(f) = zone_fn(z, 5) {
                f(z);
            }
        }
    }
    #[cfg(target_vendor = "apple")]
    unsafe fn unlock_allocator() {
        for &z in zones().iter().rev() {
            if let Some(f) = zone_fn(z, 6) {
                f(z);
            }
        }
    }
    /// The process heap's lock taken (HeapLock) while the threads are suspended: the heap the
    /// system allocator, the C runtime and the system's own calls allocate from, so no thread
    /// stops holding it and inspect's commands keep working while the program is paused. (Only
    /// that heap: a private heap made without serialization has no lock to take, HeapLock on it
    /// is undefined, and inspect allocates from none.) A thread waiting for the lock stops there:
    /// `threads::suspend` returns once its thread has stopped, so none takes it after the unlock.
    #[cfg(windows)]
    unsafe fn lock_allocator() {
        relax_session::win32::HeapLock(relax_session::win32::GetProcessHeap());
    }
    #[cfg(windows)]
    unsafe fn unlock_allocator() {
        relax_session::win32::HeapUnlock(relax_session::win32::GetProcessHeap());
    }
    /// One sweep of the threads the pause let go: each is stopped, and held when it has left the
    /// front end (let go again when not). False: none is left to hold, or the pause ended.
    fn sweep_declined() -> bool {
        let mut declined = DECLINED.lock().unwrap_or_else(|e| e.into_inner());
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        // (a resume clears the flag, then takes HELD's lock: a sweep it did not wait for holds nothing)
        if !super::PAUSED.load(std::sync::atomic::Ordering::SeqCst) {
            declined.clear();
            return false;
        }
        held.reserve(declined.len());
        let mut stopped = Vec::with_capacity(declined.len());
        build_windows();
        unsafe { hold_declined(&declined, &mut stopped) };
        let readers = front_readers();
        let mut k = 0;
        for ok in stopped {
            if !ok {
                // it ended
                declined.remove(k);
            } else if declined[k].handle != 0 && readers.contains(&declined[k].handle) {
                crate::inspect::threads::resume(&declined[k]);
                k += 1;
            } else {
                held.push(declined.remove(k));
            }
        }
        !declined.is_empty()
    }
    pub fn resume() -> usize {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        let n = held.len();
        for t in held.drain(..) {
            crate::inspect::threads::resume(&t);
        }
        drop(held);
        DECLINED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        n
    }
    pub fn holds(os_id: u64) -> bool {
        HELD.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|t| t.os_id == os_id)
    }
}

#[cfg(target_os = "linux")]
mod pause_imp {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    static HELD: relax_session::sync::Mutex<Vec<(u64, &'static crate::inspect::threads::HoldSlot)>> = relax_session::sync::Mutex::new(Vec::new());

    /// What this module holds of a run, as a fresh process has it (`run_end`).
    pub(crate) unsafe fn reset_statics() {
        relax_session::reset_static(&HELD, relax_session::sync::Mutex::new(Vec::new()));
    }
    /// Holds the running threads now and keeps holding threads as they start running (every
    /// 5 ms) until resume; blocked threads are never signalled.
    pub fn pause(want: &'static (dyn Fn(&crate::inspect::threads::Thread) -> bool + Sync)) -> usize {
        let n = sweep(want);
        { let _k = crate::zone_alloc::kept();
        let _ = crate::run_threads::spawn("run-inspect-pause", move || {
            crate::inspect::heap::exclude_this_thread();
            while super::PAUSED.load(Relaxed) && crate::run_threads::sleep(std::time::Duration::from_millis(5)) {
                sweep(want);
            }
        });
        }
        n
    }
    fn sweep(want: &dyn Fn(&crate::inspect::threads::Thread) -> bool) -> usize {
        let skip = crate::inspect::SERVER_TIDS.lock().unwrap().clone();
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        // (a resume clears the flag, then takes this lock: a sweep it did not wait for holds nothing,
        // or a thread held here would stay held with nobody to release it)
        if !super::PAUSED.load(SeqCst) {
            return 0;
        }
        let mut list = crate::inspect::threads::list();
        crate::inspect::name_handles(&mut list);
        for t in list {
            if skip.contains(&t.os_id) || t.name.starts_with("run-inspect") || t.name.starts_with("makepad-remote") || !want(&t) || held.iter().any(|h| h.0 == t.os_id) || !holdable(&t) || crate::inspect::threads::is_held(t.os_id) {
                continue;
            }
            if let Ok(slot) = crate::inspect::threads::hold_paused(t.os_id) {
                held.push((t.os_id, slot));
            }
        }
        held.len()
    }
    /// A thread the sweep holds: one that runs, or one that waits in a futex or sleeps (their
    /// callers retry an interrupted wait: std's locks, condvars, parking and sleep, glibc's).
    /// Threads blocked in other system calls (reads, polls: third-party code may not retry an
    /// EINTR) are held once they run. Holding only running threads held none of a program that
    /// mostly sleeps between short bursts (a 5 ms sweep rarely sees it running): SAFE2's
    /// "0 threads held" under `makepad run`, the program ran on.
    fn holdable(t: &crate::inspect::threads::Thread) -> bool {
        // nanosleep, futex, clock_nanosleep (x86_64: 35/202/230; aarch64 asm-generic: 101/98/115)
        #[cfg(target_arch = "x86_64")]
        const RETRYABLE_WAITS: [i64; 3] = [35, 202, 230];
        #[cfg(target_arch = "aarch64")]
        const RETRYABLE_WAITS: [i64; 3] = [101, 98, 115];
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        const RETRYABLE_WAITS: [i64; 0] = [];
        t.state == "running" || (t.state == "waiting" && t.syscall.is_some_and(|s| RETRYABLE_WAITS.contains(&s.0)))
    }
    pub fn resume() -> usize {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        let n = held.len();
        for (_, s) in held.drain(..) {
            crate::inspect::threads::release_hold(s);
        }
        n
    }
    pub fn holds(os_id: u64) -> bool {
        crate::inspect::threads::is_held(os_id)
    }
}

#[cfg(any(all(windows, not(target_arch = "x86_64")), target_os = "android"))]
mod pause_imp {
    pub fn pause(_want: &'static (dyn Fn(&crate::inspect::threads::Thread) -> bool + Sync)) -> usize {
        0
    }
    pub fn resume() -> usize {
        0
    }
    pub fn holds(_os_id: u64) -> bool {
        false
    }

    pub(crate) unsafe fn reset_statics() {}
}

fn site_letter(k: Kind) -> &'static str {
    match k {
        Kind::Count => "C",
        Kind::Break => "B",
        Kind::Restart => "R",
    }
}

/// `count <fn> [time=1]` | `break <fn>|<file>:<line>` | `probes` | `rm <group|all>` |
/// `continue [K<n>|all]` | `pause` | `resume`
pub fn cmd(req: &Req, out: &mut Out) {
    match req.cmd.as_str() {
        "count" | "break" | "restartable" => {
            let Some(q) = req.pos.first() else {
                out.err("usage: count <fn> [time=1] | break <fn>|<file>:<line> | restartable <fn>");
                return;
            };
            let kind = match req.cmd.as_str() {
                "count" => Kind::Count,
                "break" => Kind::Break,
                _ => Kind::Restart,
            };
            match add(kind, q, req.get("time") == Some("1"), req.get("tier").is_some_and(|t| t.eq_ignore_ascii_case("o1"))) {
                Ok((group, sites, inliners)) => {
                    out.measured(&format!("probe group G{} installed ({} slot(s), {} inliner(s) rebuilt)", group, sites.len(), inliners.len()), "owner: instrumented builds", &[]);
                    for (si, name, slot, row) in sites {
                        out.line(&format!("{{\"site\":\"{}{}\",\"slot\":{},\"fn\":{},{}}}", site_letter(kind), si, slot, json_str(&short(&name, 160)), row));
                    }
                    for r in inliners {
                        out.line(&r);
                    }
                    out.line(&format!("{{\"more\":[\"probes\",\"rm G{}\"{}]}}", group, if kind == Kind::Break { ",\"watch on=break\",\"continue all\"" } else { "" }));
                }
                Err(e) => out.err(&e),
            }
        }
        "probes" => {
            // a snapshot per call: `probes since=<seq>` reports the change since one
            let now = counters();
            let t = crate::clock::wall_ns();
            let seq = SNAP_SEQ.fetch_add(1, SeqCst) + 1;
            out.measured("installed probes", "probe counters", &[]);
            if let Some(since) = req.get("since").and_then(|v| v.parse::<u64>().ok()) {
                probes_since(since, &now, t, out);
            }
            {
                let mut snaps = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
                snaps.push_back((seq, t, now));
                while snaps.len() > 32 {
                    snaps.pop_front();
                }
            }
            let sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
            for (i, s) in sites.iter().enumerate() {
                if !s.on.load(Relaxed) {
                    continue;
                }
                let hits = s.hits.load(Relaxed);
                let ns = s.ns.load(Relaxed);
                let time = if ns > 0 { format!(",\"total_ms\":{:.3},\"per_call_us\":{:.3}", ns as f64 / 1e6, ns as f64 / 1e3 / hits.max(1) as f64) } else { String::new() };
                out.line(&format!("{{\"site\":\"{}{}\",\"group\":\"G{}\",\"slot\":{},\"fn\":{},\"hits\":{}{}}}", site_letter(s.kind), i, s.group, s.slot, json_str(&short(&s.label, 160)), hits, time));
            }
            drop(sites);
            let lease = crate::domain::current_lease();
            let parked = PARKED.lock().unwrap_or_else(|e| e.into_inner());
            for p in parked.iter().filter(|p| p.lease == lease) {
                out.line(&format!("{{\"parked\":\"K{}\",\"site\":\"B{}\",\"tid\":\"{}\"}}", p.id, p.site, super::tid_label(p.os_id)));
            }
            drop(parked);
            let mut injected = Vec::new();
            super::probes::counters(&mut injected);
            for (k, h, ns) in injected.iter().filter(|x| !x.0.contains(" count ")) {
                out.line(&format!("{{\"probe\":{},\"hits\":{}{}}}", json_str(&short(k, 160)), h, if *ns > 0 { format!(",\"est_ms\":{:.3}", *ns as f64 / 1e6) } else { String::new() }));
            }
            // which code versions each one is on
            let mut owners: Vec<(super::patches::Owner, String)> = GROUPS.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|g| (super::patches::Owner::Group(g.0), g.3.clone())).collect();
            owners.extend(super::probes::live().into_iter().map(|(id, hook)| (super::patches::Owner::Probe(id), hook)));
            owners.extend(super::codever::pin_owners());
            match super::codever::owner_rows(owners) {
                Some(rows) => {
                    for r in rows {
                        out.line(&r);
                    }
                }
                None => out.line(&format!("{{\"versions\":{}}}", json_str(&format!("the owner is busy ({}): code versions not listed", crate::owner::serving_note())))),
            }
            out.line(&format!("{{\"paused\":{},\"seq\":{},\"rearm\":\"probes since={}\"}}", PAUSED.load(Relaxed), seq, seq));
        }
        "rm" => {
            let w = req.pos.first().map(String::as_str).unwrap_or("all");
            let g = if w == "all" { None } else { w.trim_start_matches('G').parse::<u32>().ok() };
            if w != "all" && g.is_none() {
                out.err("usage: rm <G<n>|all>");
                return;
            }
            match remove_rows(g) {
                Ok((n, rows)) => {
                    for r in rows {
                        out.line(&r);
                    }
                    out.line(&format!("{{\"removed_groups\":{}}}", n));
                }
                Err(e) => out.err(&e),
            }
        }
        "continue" => {
            let w = req.pos.first().map(String::as_str).unwrap_or("all");
            let lease = crate::domain::current_lease();
            let n = continue_hits(&PARKED.lock().unwrap_or_else(|e| e.into_inner()), lease, w);
            GO.notify_all();
            out.line(&format!("{{\"continued\":{}}}", n));
        }
        "pause" => {
            if PAUSED.swap(true, SeqCst) {
                out.err("already paused");
                return;
            }
            let n = pause_imp::pause(&pause_holds);
            super::mem::mark("pause");
            out.line(&format!("{{\"paused_threads\":{},\"at_ms\":{},\"more\":[\"stacks\",\"why-hung\",\"resume\"]}}", n, now_ms()));
        }
        "resume" if req.pos.is_empty() => {
            PAUSED.store(false, SeqCst);
            let n = pause_imp::resume();
            super::mem::mark("resume");
            out.line(&format!("{{\"resumed_threads\":{}}}", n));
        }
        _ => out.err("unknown probe command"),
    }
}

#[cfg(test)]
mod name_tests {
    use super::{name_match, Match};

    #[test]
    fn fn_queries_name_impl_methods() {
        let n = "ttf_parser::Face::parse";
        assert_eq!(name_match(n, "ttf_parser::Face::parse"), Match::Exact);
        assert_eq!(name_match(n, "Face::parse"), Match::Tail);
        assert_eq!(name_match(n, "crate::Face::parse"), Match::Exact);
        assert_eq!(name_match(n, "ace::parse"), Match::Loose);
        assert_eq!(name_match(n, "Glyph::parse"), Match::None);
        let t = "makepad_model_script::vector::<Outline as ttf_parser::OutlineBuilder>::move_to";
        assert_eq!(name_match(t, "<Outline as ttf_parser::OutlineBuilder>::move_to"), Match::Tail);
        assert_eq!(name_match(t, "Outline::move_to"), Match::Tail);
        assert_eq!(name_match(t, "makepad_model_script::vector::Outline::move_to"), Match::Exact);
        assert_eq!(name_match(t, "crate::vector::Outline::move_to"), Match::Exact);
        assert_eq!(name_match("a::b::f", "crate::f"), Match::Tail);
    }
}

#[cfg(all(test, any(target_vendor = "apple", all(any(target_os = "linux", windows), target_arch = "x86_64"))))]
mod pause_tests {
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

    /// A pause for a report holds no program thread inside the compiler's front end: the thread
    /// runs on while it reads, is held once it has left, and a front writer gets in while the
    /// program stays paused. (Held while it read, the main thread kept the front end for as long
    /// as a stale access stayed parked: the module fixtures' `inspect eval` failed after 30 s,
    /// "the compiler's front end stayed busy (read by makepad at typeck_ahead)", 11-12.) The
    /// reader stands still between the two steps of taking its read and of giving it back
    /// (jit::FRONT_READ_BETWEEN), where it still counted as no reader while the lock was its own:
    /// held there, it kept every front writer out (a test run under the JIT, once, 11-24). The
    /// first pause of its process: a hang ends at the deadline (the next test's).
    #[test]
    fn a_pause_holds_no_thread_inside_the_compilers_front_end() {
        if !crate::test_child::run_alone_within(module_path!(), "a_pause_holds_no_thread_inside_the_compilers_front_end", 120) {
            return;
        }
        use crate::jit::FRONT_RW;
        // where the reader stands: 1 between taking its read's two steps, 2 holding the read, 3
        // between giving it back's two steps, 4 out of the front end (its last stand: held there
        // or on its way, it is seen held, not at 4)
        static AT: AtomicU32 = AtomicU32::new(0);
        // how far it may go: past position p once GO is p or more
        static GO: AtomicU32 = AtomicU32::new(0);
        fn stand(at: u32) {
            AT.store(at, SeqCst);
            while GO.load(SeqCst) < at {
                std::hint::spin_loop();
            }
        }
        fn between(step: u32) {
            stand(if step == 1 { 1 } else { 3 });
        }
        fn reached(at: u32) {
            while AT.load(SeqCst) != at {
                std::thread::yield_now();
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::Builder::new().name("pause-reader".into()).spawn(move || {
            // a read taken and given back once first: under a JIT its code is built before the
            // pause (a lazy compile while the pause holds the program's threads can wait for
            // what one of them holds in the JIT running these tests, which this pause knows
            // nothing of)
            drop(crate::jit::front_read("pause test"));
            crate::jit::FRONT_READ_BETWEEN.with(|h| h.set(Some(between)));
            tx.send(crate::inspect::threads::self_os_id()).unwrap();
            let read = crate::jit::front_read("pause test");
            stand(2);
            drop(read);
            stand(4);
        }).unwrap();
        let os_id = rx.recv().unwrap();
        reached(1);
        // The pause is asked for, and its effect read, from a thread of the runtime's inspector
        // (as `inspect pause` and a stale access's report are): the pause holds every program
        // thread, this test's own among them (on Linux, held asleep, it waited out the hold's 10
        // minutes). A reader held where it should run on cannot go on: the steps end there.
        let inspector = std::thread::Builder::new().name("run-inspect-t".into()).spawn(move || {
            let mut seen: Vec<(&'static str, bool)> = Vec::new();
            super::pause_program();
            'steps: {
                let held = super::held_now(os_id);
                seen.push(("a thread about to take its front read is not held by the pause", !held));
                seen.push(("a front writer gets in before the reader has taken its lock", FRONT_RW.try_write().is_ok()));
                if held {
                    break 'steps;
                }
                GO.store(1, SeqCst);
                reached(2);
                let held = super::held_now(os_id);
                seen.push(("a thread holding a front read is not held by the pause", !held));
                seen.push(("(the reader still read: no writer got in)", FRONT_RW.try_write().is_err()));
                if held {
                    break 'steps;
                }
                GO.store(2, SeqCst);
                reached(3);
                let held = super::held_now(os_id);
                seen.push(("a thread giving its front read back is not held by the pause before it has left", !held));
                seen.push(("a front writer gets in once the reader has given its lock back", FRONT_RW.try_write().is_ok()));
                if held {
                    break 'steps;
                }
                GO.store(3, SeqCst);
                // Once it has left, the pause's sweep (every 5 ms) holds it, wherever it is then:
                // at 4, or on its way there (a JIT's lazy compile on that way is a wait the sweep
                // holds it in), so this waits for the hold, not for 4.
                let t0 = std::time::Instant::now();
                while !super::held_now(os_id) && t0.elapsed().as_secs() < 5 {
                    std::thread::yield_now();
                }
                seen.push(("the thread is held once it has left the front end", super::held_now(os_id)));
                seen.push(("a front writer gets in while the program stays paused", FRONT_RW.try_write().is_ok()));
            }
            super::resume_program();
            GO.store(4, SeqCst);
            seen
        }).unwrap();
        let seen = inspector.join().unwrap();
        reader.join().unwrap();
        for (what, ok) in &seen {
            assert!(ok, "{what}");
        }
        assert_eq!(seen.len(), 8, "every step of the reader was seen: {seen:?}");
    }

    /// A patch's pause is the first a fresh process takes, a program thread running: it holds the
    /// thread, and lets it go. Under a JIT (these tests' own runs) the code between the pause's
    /// zone locks was then still to build, and its compile waited for an allocation that waited
    /// for those locks: the process hung, its parent with it (macOS, 11-17). A hung child is ended
    /// at the deadline, and the test fails.
    #[test]
    fn a_patch_pause_first_in_a_process_holds_its_threads_and_lets_them_go() {
        if !crate::test_child::run_alone_within(module_path!(), "a_patch_pause_first_in_a_process_holds_its_threads_and_lets_them_go", 120) {
            return;
        }
        static STEP: AtomicU32 = AtomicU32::new(0);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new().name("pause-worker".into()).spawn(move || {
            tx.send(crate::inspect::threads::self_os_id()).unwrap();
            while STEP.load(SeqCst) < 1 { std::hint::spin_loop(); }
        }).unwrap();
        let os_id = rx.recv().unwrap();
        // (from a thread of the runtime, as a patch's install runs on its owner)
        let patch = std::thread::Builder::new().name("run-patch-t".into()).spawn(move || {
            let paused = super::pause_for_patch();
            let held = super::held_now(os_id);
            let resumed = super::resume_program();
            (paused, held, resumed)
        }).unwrap();
        let (paused, held, resumed) = patch.join().unwrap();
        STEP.store(1, SeqCst);
        worker.join().unwrap();
        assert!(paused, "the patch's pause pauses the program");
        assert!(held, "it holds the running program thread");
        assert!(resumed >= 1, "and lets it go ({resumed} threads)");
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    pause_imp::reset_statics();
    reset(&SITES, Mutex::new(Vec::new()));
    reset(&GROUPS, Mutex::new(Vec::new()));
    reset(&SNAPS, Mutex::new(std::collections::VecDeque::new()));
    reset(&PARKED, Mutex::new(Vec::new()));
    reset(&PAUSED, AtomicBool::new(false));
    reset(&PATCH_PAUSE, AtomicBool::new(false));
}
