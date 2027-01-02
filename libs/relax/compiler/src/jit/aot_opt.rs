//! The optimizers of a body built once: one O3 pass, or baseline cleanup for a cold one. The
//! precompile walk, live edits and the O3 tiers build through these.
use super::*;
use relax_backend::rir::{CallRef, Callee, Func, PackedFunc};
use relax_codegen::opt::{self, OptCfg};
use relax_session::sync::Mutex;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::{Arc, atomic::AtomicPtr};

pub(super) type Snap = Vec<(u32, Arc<Func>, u8)>;

/// Whether code with this frame may be cached and installed at a slot's first
/// call. The caps bound what inlining adds to a frame: a recursive caller pays
/// it at every level. A body that took in no other body has only its own
/// locals, which each of its tiers needs too.
pub(super) fn frame_fits(frame: u32, recursive: bool, inlined: bool) -> bool {
    !inlined || frame <= if recursive { TIER1_CACHE_FRAME_MAX } else { TIER1_CACHE_FRAME_MAX_FLAT }
}

pub(super) fn calls_in<'a>(f: &'a Func, b: relax_backend::rir::BlockRef<'a>) -> impl Iterator<Item = u32> + 'a {
    let insts = if b.may_have(relax_backend::rir::op::CALL) { b.insts } else { &[] };
    insts.iter().filter_map(|i| match f.ops.as_call(i) {
        Some(CallRef { callee: Callee::Fn(c), .. }) => Some(c), _ => None,
    })
}

// C ABI calls cannot be substituted by the Rust inliner but can recurse
// into the caller and pay for its enlarged frame at every level.
pub(super) fn calls_slot(f: &Func, slot: u32) -> bool {
    f.blocks.insts_with(relax_backend::rir::op::CALL).any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(c) | Callee::CFn(c, _), .. }) if c == slot))
}

pub(super) fn baseline_env(u: &Unit) -> x64::Env {
    let e = &u.env;
    x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume,
        opt_regs: true, syms: e.syms, sym_class: e.sym_class, near: e.near }
}

pub(super) fn verify_precompile() -> bool {
    static RIR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    #[cfg(feature = "verify")]
    if relax_backend::verify_sem::verify_sem_on() { return true; }
    cfg!(any(test, debug_assertions)) || relax_backend::rir::verify_passes_on()
        || crate::lower::shape::verify_on()
        || *RIR.get_or_init(|| std::env::var_os("RELAX_VERIFY_RIR").is_some_and(|v| v == "1"))
}

/// Static O3 for upgrades, first-code builds and the installer.
pub(super) fn optimize_baseline(
    options: &crate::options::Options, id: u32, name: &str, func: Func,
    snap: &[(u32, Arc<Func>, u8)], get: &dyn Fn(u32) -> Option<(*const Func, u8)>,
    single: &dyn Fn(u32, u32) -> bool, ro: Option<relax_backend::passes::RoReader>, cfg: &OptCfg,
    policy: Tier1Opts,
) -> Result<(Func, Vec<(u32, usize)>, [u32; opt::RULE_NAMES.len()]), String> {
    let mut frequencies = |_: usize, f: &Func| {
        (!options.no_block_freq).then(|| inline_structural_freqs(f))
    };
    let mut rules = [0; opt::RULE_NAMES.len()];
    let mut build = |f: &mut Func, nw: &dyn Fn(u32) -> bool| {
        Ok(tier1_optimize_body_with(options, f, id, name, snap, get, single, ro, cfg, nw,
            &mut frequencies, false, &mut rules, &INLINE_STATS, policy, None))
    };
    let (func, deps) = if policy.bounds.is_some() {
        crate::nounwind::optimize_snapshot(func, snap, &mut build)
    } else {
        crate::nounwind::QueryCx::new(snap).optimize(id, func, &mut build)
    }?;
    if verify_precompile() { func.verify()?; }
    Ok((func, deps, rules))
}

/// Keep the lowering digest and the normal slot dispatch. Both backends try
/// the streaming emitter on baseline RIR and handle unsupported ops themselves. `snap`: the callees
/// it copies, as they were lowered. Returns the slots copied too.
pub(super) fn cold_cache_target(options: &crate::options::Options, id: u32, mut func: Func, snap: &[(u32, Arc<Func>, u8)]) -> Result<(Func, Vec<u32>), String> {
    use relax_backend::rir::{op, Inst, Term};
    let inlined = if snap.is_empty() { Vec::new() } else {
        debug_assert!(snap.iter().all(|(_, f, attrs)| opt::InlineLimits::tiny_callee(f, *attrs)));
        // A short list of wrappers fits in one cache line. Keep the same
        // first-match rule as the index without allocating a table for it.
        let index = (std::mem::size_of_val(snap) > 64).then(|| snap_index(snap));
        let get = |c| {
            let i = match &index {
                Some(index) => *index.get(&c)?,
                None => snap.iter().position(|v| v.0 == c)?,
            };
            Some((Arc::as_ptr(&snap[i].1), snap[i].2))
        };
        let copies = opt::inline_calls(options, &mut func, id, &get, &|_| false, &opt::InlineLimits::baseline_tiny());
        copied_slots(copies, &func)
    };
    baseline_rir(options, &mut func, None);
    opt::demote_invokes(&mut func, &|_| false);
    relax_backend::passes::simplify_fold_dce(&mut func, None, OptCfg::from_options(options).imm);
    // The emitter skips the blocks this left dead, but still sets up the thread-local access of one
    // that reads a static: relocations the pool refuses as an incomplete set.
    relax_backend::passes::compact_reachable(&mut func);
    // A wrapper can build a result directly in its caller's slot. A straight-line
    // leaf with no copies inlined can instead read the original slot.
    let forwarded = func.slots.len() > 1 && if inlined.is_empty() {
        func.blocks.len() == 1 && opt::forward_slot_copies(&mut func)
    } else {
        opt::forward_slot_dests(&mut func)
    };
    if forwarded {
        relax_backend::passes::dce(&mut func);
        opt::compact_slots(&mut func);
    }
    // Wrappers can leave a whole aggregate copied out through the return
    // pointer. Only pay for cross-block alias analysis for a large copy.
    const RESULT_COPY: u32 = 32;
    if !inlined.is_empty() && !func.slots.is_empty() && func.sret().is_some_and(|out| func.blocks.iter().any(|b|
        matches!(b.insts.last(), Some(Inst::Copy(d, _, n)) if *d == out && *n >= RESULT_COPY))) {
        // Forwarding can move a SlotAddr away from the start of its lifetime.
        for slot in func.slots.iter_mut() { slot.set_born(false); }
        if opt::forward_slot_dests_x(options, &mut func, RESULT_COPY) {
            relax_backend::passes::simplify_fold_dce(&mut func, None, OptCfg::from_options(options).imm);
            relax_backend::passes::compact_reachable(&mut func);
            opt::compact_slots(&mut func);
        }
    }
    // Keep an expensive floating-point fallback off the successful path of
    // a checked call. The sink pass proves the operation is pure and used on
    // just one edge, and respects changes to the floating-point environment.
    if func.blocks.iter().any(|b| b.may_have(op::FLOAT) && b.may_have(op::CALL) && matches!(b.term, Term::Branch(..))
        && b.insts.iter().any(|i| matches!(i, Inst::FBin(..) | Inst::FMulAdd(..)))) {
        relax_backend::passes::sink_to_successor(&mut func);
    }
    func.set_baseline(true);
    if verify_precompile() { func.verify()?; }
    Ok((func, inlined))
}

/// The slots whose bodies `func` holds copies of, in order.
fn copied_slots(copies: Vec<(u32, usize)>, func: &Func) -> Vec<u32> {
    let mut slots = copies.into_iter().map(|(slot, _)| slot).chain(func.aux().inl_slots.iter().copied()).collect::<Vec<_>>();
    slots.sort_unstable();
    slots.dedup();
    slots
}

/// RELAX_DUMP of an O3 baseline build (`dump_base`): an upgrade as `.t1`, the files tier_up writes
/// for its builds, and a precompiled cache target's as `.pre`, so one dump dir holds both for a
/// file-by-file compare (tools/run/tools/asmcmp). `.map` needs `set_rir_map` before the emit;
/// `src` renders a source position.
pub(super) fn dump_o3(base: &str, kind: &str, func: &Func, c: &relax_backend::rir::Compiled, src: &dyn Fn(u64) -> String) {
    let _ = std::fs::write(format!("{base}.{kind}.bin"), &c.code[..c.text_len as usize]);
    let slots = func.slots.iter().enumerate().map(|(i, x)| format!("{}:{}/{}", i, x.size, x.align())).collect::<Vec<_>>().join(" ");
    let _ = std::fs::write(format!("{base}.{kind}.frame"), format!("frame {} slot-area {} of {}\nslots (size/align): {}\n",
        c.frame_size, relax_backend::frame::slot_layout(func, 0, true, true).1, slot_bytes(func), slots));
    let _ = std::fs::write(format!("{base}.{kind}.rir"), func.dump());
    // offset<TAB>block<TAB>instruction (- = terminator)<TAB>source position, per emitted RIR instruction
    let mut m = String::new();
    let mut pi = 0usize;
    for &(off, b, i) in &c.rir_map {
        while pi + 1 < c.pc_map.len() && c.pc_map[pi + 1].0 <= off { pi += 1; }
        let pos = c.pc_map.get(pi).map_or(0, |x| x.1);
        let ins = if i == u32::MAX { "-".to_string() } else { i.to_string() };
        m.push_str(&format!("{:x}\t{}\t{}\t{}\n", off, b, ins, src(pos)));
    }
    let _ = std::fs::write(format!("{base}.{kind}.map"), m);
    let _ = std::fs::write(format!("{base}.{kind}.emit.rir"), &c.rir_emitted);
}

/// `simple`: `func` as a full build's first `opt_pipeline` leaves it, when a caller's snapshot already
/// ran it. A bounded build never reads it: whether the cache still holds one depends on the workers.
pub(super) fn optimize_cache_target(options: &crate::options::Options, id: u32, name: &str, mut func: Func, simple: Option<&PackedFunc>,
    marked: bool, straight: Option<usize>, snap: &[(u32, Arc<Func>, u8)]) -> Result<(Func, Vec<u32>), String> {
    let mut cfg = Tier1Cfg::from_options(options).ok_or("O3 disabled for target")?.opt;
    let index = snap_index(snap);
    let get = |c| index.get(&c).map(|&i| (Arc::as_ptr(&snap[i].1), snap[i].2));
    // An indirect call may turn direct during simplification. With neither
    // that nor an offered direct site the final pipeline can start from raw.
    cfg.inline = cfg.inline && !snap.is_empty() && func.blocks.insts_with(relax_backend::rir::op::CALL)
        .any(|i| match func.ops.as_call(i).map(|c| c.callee) {
            Some(Callee::Fn(c)) => index.contains_key(&c),
            Some(Callee::Indirect(_)) => true,
            _ => false,
        });
    cfg.inline_all &= cfg.inline;
    // None: no loop, or nothing to copy.
    let depths = (cfg.inline && has_backedge(&func)).then(||
        relax_backend::regalloc::loop_depths(&func, &relax_backend::regalloc::reachable(&func)));
    let repeated = depths.as_ref().is_some_and(|depths|
        func.blocks.iter().enumerate().any(|(i, b)| depths[i] > 0 && calls_in(&func, b).next().is_some()));
    // Every early copy carries its source digest and inline context
    // through the priced round.
    let raw = opt::inst_count(&func);
    if cfg.inline {
        let early = repeated || marked && !rir_insts_le(&func, 69);
        let copied = early && {
            let mut limits = o1_inline_limits(options, name);
            limits.budget = limits.budget.min(raw + 200);
            let copies = if let Some(largest) = straight {
                // This round prices no sites. A callee called outside the loops as well waits for the next.
                let looped = loop_callees(&func, depths.as_deref(), snap, &index);
                opt::inline_calls(options, &mut func, id, &|c| index.get(&c).filter(|&&i| snap[i].2 & opt::ATTR_ALWAYS != 0
                    || looped[i] || rir_insts_le(&snap[i].1, largest)).map(|&i| (Arc::as_ptr(&snap[i].1), snap[i].2)), &|_| false, &limits)
            } else {
                opt::inline_calls(options, &mut func, id, &get, &|_| false, &limits)
            };
            !copies.is_empty()
        };
        // A full build prices its sites in the simplified body. A bounded one prices them as
        // lowered: its one pipeline runs behind the copies.
        if straight.is_none() {
            match simple.filter(|_| !copied) {
                // A round that copies nothing leaves `func` as it was lowered.
                Some(simple) => func.load_from_packed(simple),
                None => opt_pipeline(options, &mut func, None, &cfg, true, false, &|_| false),
            }
        }
        if early { relax_backend::passes::renumber_rpo(&mut func); }
    }
    let bounds = precompile_bounds(options, &func, raw, repeated, straight, &get);

    let policy = Tier1Opts { lto: false, cold_tiny: false, shared_prep: false, bounds: Some(bounds), room: None };
    let steps = if cfg.inline { loop_steps(&func, snap, &index) } else { Vec::new() };
    let (func, deps, _) = optimize_baseline(options, id, name, func, snap, &get, &|owner, c| owner == id && steps.contains(&c), None, &cfg, policy)?;
    let inlined = copied_slots(deps, &func);
    Ok((func, inlined))
}

/// The explicit `#[inline]` dispatch bodies (an interpreter's `match` over its opcodes) `func` calls
/// at one site, when it has no such `match` itself: at a loop's, that body is the loop's step and
/// moves in whatever the ordinary rules say of its size. Whether other functions call it too is not
/// in the snapshot, and what a caller's code is must not depend on it.
fn loop_steps(func: &Func, snap: &[(u32, Arc<Func>, u8)], index: &crate::fxhash::HashMap<u32, usize>) -> Vec<u32> {
    let hinted = |attrs: u8| attrs & opt::ATTR_SRC_HINT != 0;
    if !snap.iter().any(|s| hinted(s.2)) { return Vec::new(); }
    // no call, one, or more
    let mut sites = vec![0u8; snap.len()];
    for c in func.blocks.iter().flat_map(|b| calls_in(func, b)) {
        if let Some(&i) = index.get(&c) { sites[i] = (sites[i] + 1).min(2); }
    }
    let steps: Vec<u32> = snap.iter().zip(sites).filter(|((_, body, attrs), n)| *n == 1 && hinted(*attrs) && dispatches(body)).map(|(s, _)| s.0).collect();
    if !steps.is_empty() && dispatches(func) { return Vec::new(); }
    steps
}

fn compared_regs(f: &Func) -> impl Iterator<Item = u32> + '_ {
    f.blocks.iter().flat_map(|b| b.insts).filter_map(|i| match *i {
        relax_backend::rir::Inst::ICmpI(_, _, _, x, _) => Some(x.0),
        _ => None,
    })
}

/// Fast prefilter for `dispatches`: returns false if no register reaches `STEP_ARMS` comparisons.
fn may_dispatch(f: &Func) -> bool {
    const { assert!(STEP_ARMS <= u8::MAX as usize); }
    if f.blocks.n_insts() < STEP_ARMS { return false; }
    let mut arms = [0u8; 256];
    compared_regs(f).any(|x| {
        let n = &mut arms[x as u8 as usize];
        *n += 1;
        *n as usize == STEP_ARMS
    })
}

/// Whether `f` compares one value with the constants of a large `match`.
fn dispatches(f: &Func) -> bool {
    if !may_dispatch(f) { return false; }
    let mut arms = crate::fxhash::HashMap::<u32, usize>::default();
    compared_regs(f).any(|x| { let n = arms.entry(x).or_default(); *n += 1; *n >= STEP_ARMS })
}

/// Which bodies of the snapshot only `func`'s loops reach, however many calls away: none of those it
/// calls outside them itself. A callee that only a straight-line callee calls is not one either: the
/// early round copies it only where that callee's own copy (a small one) came in first, and the
/// priced round then judges the call by where it stands. `depths`: of `func`'s blocks, if it has a loop.
fn loop_callees(func: &Func, depths: Option<&[u32]>, snap: &[(u32, Arc<Func>, u8)], index: &crate::fxhash::HashMap<u32, usize>) -> Vec<bool> {
    let mut near = vec![false; snap.len()];
    let Some(depths) = depths else { return near };
    let mut todo = Vec::new();
    let mut reach = |f: &Func, b: relax_backend::rir::BlockRef, todo: &mut Vec<usize>| for c in calls_in(f, b) {
        if let Some(&i) = index.get(&c) { if !std::mem::replace(&mut near[i], true) { todo.push(i); } }
    };
    for (b, _) in func.blocks.iter().zip(depths).filter(|(_, d)| **d > 0) { reach(func, b, &mut todo); }
    while let Some(i) = todo.pop() {
        for b in &snap[i].1.blocks { reach(&snap[i].1, b, &mut todo); }
    }
    for (b, _) in func.blocks.iter().zip(depths).filter(|(_, d)| **d == 0) {
        for c in calls_in(func, b) { if let Some(&i) = index.get(&c) { near[i] = false; } }
    }
    near
}

/// The room of a body without a loop, besides its own size. A site is charged its callee as
/// lowered, and a chain of generic wrappers (`Option::and_then` over a parser's `read`) folds to a
/// fraction of that: a small accessor needs a few hundred instructions to take in the calls it is
/// made of. A large body needs no more than a small one does.
const INLINE_ROOM: usize = 600;
/// A loop's: the early round gave it as much already.
const LOOP_ROOM: usize = 200;

/// The size from which a bounded body grows by at most half of itself, and by no more than
/// LARGE_ROOM, the early round's copies included: each later pass pays for all of it.
const LARGE: usize = 1000;
const LARGE_ROOM: usize = 1500;

/// The largest call tree a body without a loop takes in whole, past INLINE_ROOM.
const TREE_ROOM: usize = 2500;

/// What taking in every call of `func`, and theirs, is charged at most: the instructions of the
/// snapshot bodies, each once per path to it. None past TREE_ROOM, or for a recursion.
fn call_tree_insts(func: &Func, get: &dyn Fn(u32) -> Option<(*const Func, u8)>) -> Option<usize> {
    fn take(f: &Func, path: &mut Vec<u32>, left: usize, get: &dyn Fn(u32) -> Option<(*const Func, u8)>) -> Option<usize> {
        f.blocks.iter().flat_map(|b| calls_in(f, b)).try_fold(left, |left, c| {
            let Some((body, _)) = get(c) else { return Some(left) };
            if path.contains(&c) { return None; }
            // SAFETY: `get` returns bodies of the caller's snapshot, which outlives this walk.
            let body = unsafe { &*body };
            let left = left.checked_sub(opt::inst_count(body).max(1))?;
            path.push(c);
            let left = take(body, path, left, get);
            path.pop();
            left
        })
    }
    take(func, &mut Vec::new(), TREE_ROOM, get).map(|left| TREE_ROOM - left)
}

/// How far a precompiled body may grow, free copies included. The early round has already grown
/// `func` from `raw` instructions. A loop's room follows the raw size, so that growth neither
/// compounds nor makes a small loop dense.
fn precompile_bounds(options: &crate::options::Options, func: &Func, raw: usize, repeated: bool, straight: Option<usize>, get: &dyn Fn(u32) -> Option<(*const Func, u8)>) -> opt::InlineBounds {
    let n = opt::inst_count(func);
    if let Some(straight) = straight.filter(|_| raw >= LARGE) {
        let growth = (raw / 2).min(LARGE_ROOM).saturating_sub(n.saturating_sub(raw));
        return opt::InlineBounds { depth: usize::MAX, insts: n + growth, dense: false, room: growth, straight };
    }
    // A bounded body is priced as lowered, and simplifies to about half of that: its room follows
    // what is left. `tier1_simplify` lowers the ceiling for its second round likewise.
    let lowered = n;
    let (n, raw) = if straight.is_some() { (n / 2, raw / 2) } else { (n, raw) };
    let straight = straight.unwrap_or(usize::MAX);
    let mut sites = 0;
    let mut always = 0;
    if repeated && n.min(raw) >= 1000 {
        let depths = relax_backend::regalloc::loop_depths(func, &relax_backend::regalloc::reachable(func));
        for (i, b) in func.blocks.iter().enumerate() {
            for c in calls_in(func, b) {
                if let Some((_, attrs)) = get(c) {
                    if depths[i] > 0 { sites += 1; }
                    if attrs & opt::ATTR_ALWAYS != 0 { always += 1; }
                }
            }
        }
    }
    if sites >= 60 || sites >= 12 && always >= 6 {
        let growth = (5 * n).min(30_000);
        return opt::InlineBounds { depth: 9, insts: n + growth, dense: true, room: growth, straight };
    }
    // Straight-line glue of a few instructions rarely gains from a deep copy.
    // Room for a part of a call tree leaves calls between the copies: more than INLINE_ROOM
    // goes only to a body whose whole tree then fits.
    let growth = if !repeated && n <= opt::INLINE_FREE_INSTS { 60 }
        else if repeated { (n.min(raw) + LOOP_ROOM).min(n.max(4000)) }
        else {
            let tree = if relax_backend::stats::opt_off(options, "-treeroom") { None } else { call_tree_insts(func, get) };
            (n + INLINE_ROOM).min(n.max(4000)).max(tree.unwrap_or(0))
        };
    opt::InlineBounds { depth: usize::MAX, insts: lowered + growth, dense: false, room: growth, straight }
}

/// Probe before the runner resolves a cold graph. A hit leaves the verified
/// candidate pinned for hosted preflight and launch. Only desktop checkouts
/// that can publish a precompile should take the offline path.
pub fn needs_o3_precompile(sess: &crate::Session, args: &[String]) -> Result<bool, String> {
    let crate::run::HostedArgs::Resolve { workspace, package, flags, profile, .. } = crate::run::hosted_args(sess, args) else { return Ok(false) };
    let (session, workspace, package, flags) = (&profile, workspace.as_str(), package.as_str(), flags.as_slice());
    let options = &session.options;
    if !cfg!(all(unix, not(target_os = "android"))) || !options.tier1 || options.allow_c || options.no_codegen || session.runtime.boot_only
        || options.check_target != crate::options::CheckTarget::Host
        || !matches!(crate::cache::mode_from_env(options), Some(crate::cache::Mode::On))
        || std::env::var_os("RELAX_POOL_BACKEND").is_some_and(|v| v == "v1")
        || ["RELAX_SCRIPT_DEPTH", "RELAX_BUILD_SCRIPT", "RELAX_WASM_EXPORT"].iter().any(|k| std::env::var_os(k).is_some())
        || crate::vfs::is_virtual(workspace) || crate::vfs::recording() || crate::why::enabled() {
        return Ok(false);
    }
    crate::run::checkout_std_env(workspace);
    if crate::run::o3_pool_preflight(session, workspace, package, flags) { return Ok(false); }
    // The desktop driver falls back to legacy storage for a refused
    // checkout. Only a missing directory can be created by precompile.
    if let Err(e) = crate::run::desktop_pool_root(workspace, false) {
        if e.kind() != std::io::ErrorKind::NotFound { return Err(e.to_string()); }
    }
    // A standalone workspace can depend on sources outside every portable
    // root. Such a program can run, but its source sites cannot be published.
    let unify = crate::run::unify_for(session, package, false);
    let graph = crate::unitgraph::unit_graph(session, workspace, package, flags, false, &unify)?;
    let anchors = crate::dirs::Anchors::current(&crate::std_dir());
    if graph.units.iter().any(|u| anchors.anchored(&u.src_path).is_none()) {
        return Err("a dependency lies outside the O3 cache roots".into());
    }
    Ok(true)
}

/// A rebuild shares the grant with other compiler queues. Keep one core
/// for an active window, and make progress at background priority on one core.
fn rebuild_width(cores: usize, rendering: bool) -> usize {
    cores.saturating_sub(usize::from(rendering)).max(1)
}

pub(crate) fn patch_workers(session: &crate::Session) -> usize {
    let cores = session.runtime.parse_jobs.min(makepad_cpu_budget::cores() as usize);
    let stacks = crate::unit_cache::worker_headroom() / crate::run_threads::COMPILER_STACK as u64;
    let rendering = first_present_seen() && crate::postframe::ui_in_episode();
    rebuild_width(cores, rendering).min(stacks.max(1) as usize)
}

// ------------------------------------------------------------ upgrades of installed bodies
//
// The pool's prewarm and a lease's settle ask for O3 of bodies that already run at a lower tier.
// Each request names its slots: nothing here scans a unit or runs on its own.

/// What the host leaves to background compiles and pool work.
#[derive(Clone, Copy, Debug)]
pub struct UpgradeLimits {
    pub min_free_ram_bytes: u64,
    pub max_code_bytes: u64,
}

impl Default for UpgradeLimits {
    fn default() -> Self {
        Self { min_free_ram_bytes: 256 << 20, max_code_bytes: 64 << 20 }
    }
}

const UPGRADE_INLINE_CAP: usize = 32;
const BURST_FLOOR: usize = 16 << 20;
const BURST_CEILING: usize = 128 << 20;
// MakepadOS keeps the app resident, including when a hot path keeps the PGO queue busy.
const PERSISTENT: bool = cfg!(feature = "makepados");
/// Wall time per attempted upgrade, including a retry without inlining. Zero: no limit.
const UPGRADE_MAX_MS: u64 = if PERSISTENT { 15_000 } else { 0 };
const LEASE_BATCH: u32 = if PERSISTENT { 512 } else { 2048 };
static UPGRADE_LIMITS: Mutex<Option<UpgradeLimits>> = Mutex::new(None);
static ENABLED: AtomicBool = AtomicBool::new(false);
static MIN_FREE_RAM: AtomicU64 = AtomicU64::new(256 << 20);
static COLD_TAIL_SCAN: AtomicBool = AtomicBool::new(true);
static UI_BUSY: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());
static FREE_RAM: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());
static O3_BASELINE_INSTALLED: AtomicU32 = AtomicU32::new(0);
static O3B_ACTIVE: AtomicU8 = AtomicU8::new(0);
static O3B_CODE_BYTES: AtomicU64 = AtomicU64::new(0);
/// The unit whose slots ran over a budget, and those slots: no later request builds them again.
static UPGRADE_SKIPPED: Mutex<(usize, BTreeSet<u32>)> = Mutex::new((0, BTreeSet::new()));

#[derive(Clone, Copy)]
struct UpgradeJob {
    unit: usize,
    work: Work,
    start: std::time::Instant,
    max_ms: u64,
    burst_limit: usize,
    pressure_limited: bool,
}

thread_local! {
    static UPGRADE_JOB: Cell<Option<UpgradeJob>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PathologicalReason { BurstLimit, RamFloor, Timeout }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpgradeBail {
    Transient,
    Pathological { reason: PathologicalReason, burst_bytes: usize, elapsed_ms: u64, free_ram: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Installed,
    Deferred,
    Interrupted,
    // A changed program may produce a different body.
    Parked,
    Skipped(PathologicalReason),
}

/// Opens O3 upgrades to the host's prewarm and leases, within `limits`.
pub fn set_upgrade_limits(limits: UpgradeLimits) {
    *UPGRADE_LIMITS.lock().unwrap_or_else(|e| e.into_inner()) = Some(limits);
    MIN_FREE_RAM.store(limits.min_free_ram_bytes, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Release);
}

pub fn set_upgrade_probes(ui_busy: fn() -> bool, free_ram_bytes: fn() -> u64) {
    UI_BUSY.store(ui_busy as *mut (), Ordering::Release);
    FREE_RAM.store(free_ram_bytes as *mut (), Ordering::Release);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Slot `f` runs O3 code built without a profile. Hydration may revisit a slot: counted once.
pub(crate) fn note_linked(f: &FnEntry) {
    if !f.swap_o3_baseline(true, Ordering::AcqRel) && enabled() {
        O3_BASELINE_INSTALLED.fetch_add(1, Ordering::Relaxed);
    }
}

/// The slots that run O3 code built without a profile, and the upgrades being built.
pub fn o3_baseline_counts() -> (u32, u8) {
    (O3_BASELINE_INSTALLED.load(Ordering::Relaxed), O3B_ACTIVE.load(Ordering::Relaxed))
}

/// Physical slots an upgrade refuses for the life of this unit, for a prewarm plan to look past.
/// The pointer is only used as an identity.
pub fn prewarm_skipped_slots(up: *mut Unit) -> BTreeSet<u32> {
    let s = UPGRADE_SKIPPED.lock().unwrap_or_else(|e| e.into_inner());
    if s.0 == up as usize { s.1.clone() } else { BTreeSet::new() }
}

fn busy() -> bool {
    let p = UI_BUSY.load(Ordering::Acquire);
    !p.is_null() && unsafe { std::mem::transmute::<*mut (), fn() -> bool>(p)() }
}

pub(super) fn free_ram() -> u64 {
    let p = FREE_RAM.load(Ordering::Acquire);
    if p.is_null() { u64::MAX } else { unsafe { std::mem::transmute::<*mut (), fn() -> u64>(p)() } }
}

/// Headroom above the host's reserve. Below it background compiles pause.
fn ram_headroom(free: u64) -> Option<u64> {
    free.checked_sub(MIN_FREE_RAM.load(Ordering::Relaxed))
}

pub(crate) fn available_ram() -> Option<u64> { ram_headroom(free_ram()) }

/// What an offline precompile may still take: by the host's probe, if it has one, and by what the
/// machine and this process's cgroup have left.
pub(super) fn precompile_headroom() -> u64 {
    available_ram().unwrap_or(0).min(crate::unit_cache::worker_headroom())
}

/// The code the background tails of all pooled children may link together: the machine's code
/// budget where the host measures its RAM. None elsewhere, where they link every body.
pub(super) fn tail_code_limit() -> Option<u64> {
    if free_ram() == u64::MAX { return None; }
    UPGRADE_LIMITS.lock().unwrap_or_else(|e| e.into_inner()).map(|l| l.max_code_bytes)
}

/// Whether a run's background tail also links the bodies no launch has called (the default);
/// without it they link on demand. The host may learn it only once it knows what it launches from.
pub fn set_cold_tail_scan(on: bool) {
    COLD_TAIL_SCAN.store(on, Ordering::Relaxed);
}

pub(super) fn cold_tail_scan() -> bool {
    COLD_TAIL_SCAN.load(Ordering::Relaxed)
}

fn runtime_stopped() -> bool {
    SPEC_STOP.load(Ordering::Acquire) || TIER_STOP.load(Ordering::Acquire)
        || crate::preempt::is_stopped() || crate::run_threads::ending() || owner::exit_tid() != 0
}

fn unit_stopped(up: *mut Unit) -> bool {
    up.is_null() || TIER_UNIT.load(Ordering::Acquire) != up || runtime_stopped()
}

fn stopped(up: *mut Unit) -> bool {
    !enabled() || unit_stopped(up)
}

fn tier_pressure() -> bool {
    Work::Lease.profile_pressure() || !TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

#[derive(Clone, Copy)]
pub(super) enum Work {
    Walk,
    Selected,
    Lease,
    /// A bounded function a live run's samples found hot, built in full (hot_promote.rs).
    Promote,
}

impl Work {
    fn stopped(self, up: *mut Unit) -> bool {
        if matches!(self, Self::Lease) {
            !enabled() || up.is_null() || TIER_UNIT.load(Ordering::Acquire) == up || runtime_stopped()
        } else if matches!(self, Self::Promote) {
            // (a run that started with nothing below O3 has no tiering unit)
            let tiering = TIER_UNIT.load(Ordering::Acquire);
            !hot_promote::lives(up) || !tiering.is_null() && tiering != up || runtime_stopped()
        } else {
            stopped(up)
        }
    }

    /// O3 builds of a profile or a mark wait for this work or run. A promotion is a job of their
    /// tier itself.
    fn profile_pressure(self) -> bool {
        queue::counts()[queue::O3] != 0 || queue::running()[queue::O3] > usize::from(matches!(self, Self::Promote))
    }

    // The automatic walk can leave cold callees at a lower tier. The pool
    // explicitly requests each elected body, even on an infrequent path.
    pub(super) fn wants(self, u: &Unit, id: u32) -> bool {
        self.try_wants(u, id).unwrap_or_else(|| !skip_cold_o3(u, id))
    }

    /// `wants` in a publish, which may not wait for a query (rule I-PUB): None when only an
    /// owner call can tell.
    pub(super) fn try_wants(self, u: &Unit, id: u32) -> Option<bool> {
        if matches!(self, Self::Selected | Self::Promote) { return Some(true); }
        try_skip_cold_o3(u, id).map(|skip| !skip)
    }

    /// What `try_wants` could not tell, from an owner call of `class`, which may wait. Keep the
    /// answer: a signature CodeDB does not have stays unread.
    unsafe fn settle(self, up: *mut Unit, id: u32, class: owner::Class) -> bool {
        owner::call(class, || self.wants(&*up, id))
    }
}

unsafe fn admitted(up: *mut Unit, limits: UpgradeLimits, work: Work) -> bool {
    !work.stopped(up)
        && (matches!(work, Work::Lease | Work::Promote) || FIRST_PRESENT.load(Ordering::Acquire))
        && DEMAND_COMPILES.load(Ordering::SeqCst) == 0 && !busy()
        && !PATCH_OPEN.load(Ordering::SeqCst) && RELOADING.load(Ordering::Acquire) == 0
        // TIER_ACTIVE includes other workers' first builds in this same walk.
        // profile_build still excludes active roots and inlinees at take and install.
        && (PERSISTENT || if matches!(work, Work::Lease) { !tier_pressure() } else { !work.profile_pressure() })
        && !settle_rebuild::running() && !(*up).lean_now()
        && (matches!(work, Work::Lease) || O3B_CODE_BYTES.load(Ordering::Relaxed) < limits.max_code_bytes)
        && free_ram() >= limits.min_free_ram_bytes
}

pub(super) fn upgrade_checkpoint() {
    let Some(job) = UPGRADE_JOB.get() else { return };
    let up = job.unit as *mut Unit;
    let bail = if job.work.stopped(up) || DEMAND_COMPILES.load(Ordering::SeqCst) > 0
        || PATCH_OPEN.load(Ordering::SeqCst)
        || RELOADING.load(Ordering::Acquire) != 0
        || !PERSISTENT && job.work.profile_pressure()
        // (nobody waits for a promotion: whoever pauses the compile jobs waits for none of it)
        || matches!(job.work, Work::Promote) && BG_PAUSE.load(Ordering::SeqCst)
        || busy() || unsafe { (*up).lean_now() }
    {
        UpgradeBail::Transient
    } else {
        let free_ram = free_ram();
        let low = ram_headroom(free_ram).is_none();
        let (burst_bytes, exceeded) = crate::zone_alloc::burst_usage();
        let elapsed_ms = job.start.elapsed().as_millis() as u64;
        let reason = if low && burst_bytes >= BURST_FLOOR {
            Some(PathologicalReason::RamFloor)
        } else if low || exceeded && job.pressure_limited {
            None
        } else if exceeded {
            Some(PathologicalReason::BurstLimit)
        } else if job.max_ms != 0 && elapsed_ms >= job.max_ms {
            Some(PathologicalReason::Timeout)
        } else {
            None
        };
        if let Some(reason) = reason {
            UpgradeBail::Pathological { reason, burst_bytes, elapsed_ms, free_ram }
        } else if low || exceeded {
            UpgradeBail::Transient
        } else {
            return;
        }
    };
    // The payload outlives the job. Keep it off the chunks we are about to release.
    crate::zone_alloc::copy_out(|| std::panic::resume_unwind(Box::new(bail)));
}

struct UpgradeScope;

impl UpgradeScope {
    fn enter(unit: usize, work: Work, limits: UpgradeLimits) -> Self {
        let burst_limit = (free_ram().saturating_sub(limits.min_free_ram_bytes) / 2).clamp(BURST_FLOOR as u64, BURST_CEILING as u64) as usize;
        UPGRADE_JOB.set(Some(UpgradeJob {
            unit, work, start: std::time::Instant::now(), max_ms: UPGRADE_MAX_MS, burst_limit,
            pressure_limited: burst_limit < BURST_CEILING,
        }));
        if !matches!(work, Work::Lease) { O3B_ACTIVE.fetch_add(1, Ordering::Relaxed); }
        Self
    }
}

impl Drop for UpgradeScope {
    fn drop(&mut self) {
        if UPGRADE_JOB.take().is_some_and(|j| !matches!(j.work, Work::Lease)) {
            O3B_ACTIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

pub(super) fn upgrade_limits() -> Option<UpgradeLimits> {
    enabled().then(|| *UPGRADE_LIMITS.lock().unwrap_or_else(|e| e.into_inner())).flatten()
}

unsafe fn upgrade(up: *mut Unit, id: u32, limits: UpgradeLimits, work: Work) -> Outcome {
    let _job = compile_job();
    with_budget(up, id, limits, work, || compile_upgrade(up, id, limits, work))
}

unsafe fn with_budget(up: *mut Unit, id: u32, limits: UpgradeLimits, work: Work, build: impl FnOnce() -> Outcome) -> Outcome {
    let result = {
        let _scope = UpgradeScope::enter(up as usize, work, limits);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(build))
    };
    let bail = match result {
        Ok(outcome) => return outcome,
        Err(p) => match p.downcast::<UpgradeBail>() {
            Ok(bail) => *bail,
            Err(p) => std::panic::resume_unwind(p),
        },
    };
    // The job arena and unwind payload are gone before trimming either heap.
    crate::zone_alloc::compiler_hand_back_idle();
    crate::zone_alloc::burst_trim();
    let UpgradeBail::Pathological { reason, burst_bytes, elapsed_ms, free_ram } = bail else {
        return Outcome::Interrupted;
    };
    // Both the reserve and the derived burst budget can recover. Stop this
    // attempt immediately, but let a later request retry with more RAM.
    if reason == PathologicalReason::RamFloor { return Outcome::Interrupted; }
    let first = matches!(work, Work::Lease) || {
        let mut s = UPGRADE_SKIPPED.lock().unwrap_or_else(|e| e.into_inner());
        if s.0 != up as usize { *s = (up as usize, BTreeSet::new()); }
        s.1.insert(id)
    };
    if first {
        let name = owner::publish(|| (&*up).display_name(id).into_owned());
        eprintln!("[o3-baseline] skipped slot {id} ({name}): {reason:?} (burst={} MiB, elapsed={} ms, free={} MiB)",
            burst_bytes >> 20, elapsed_ms, free_ram >> 20);
    }
    Outcome::Skipped(reason)
}

pub(super) unsafe fn upgrade_for_prewarm(up: *mut Unit, id: u32, limits: UpgradeLimits, work: Work) -> bool {
    if !admitted(up, limits, work) { return false; }
    let _z = crate::zone_alloc::compiler();
    {
        let s = UPGRADE_SKIPPED.lock().unwrap_or_else(|e| e.into_inner());
        if s.0 == up as usize && s.1.contains(&id) { return false; }
    }
    let result = upgrade(up, id, limits, work);
    if matches!(result, Outcome::Installed | Outcome::Deferred | Outcome::Parked) {
        crate::zone_alloc::compiler_hand_back_idle();
    }
    matches!(result, Outcome::Installed)
}

/// A running domain can keep every installed body. A trusted Store producer
/// must finish its pass before it can consume this profile's source clocks.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LeaseUpgrade {
    Complete(usize),
    Interrupted(usize),
}

/// One pass over a lease's existing bodies on its background worker. The
/// caller supplies the lease's first-frame and admission policy. No unit
/// pointer, slot number or work list outlives it.
///
/// # Safety
/// The caller pins the auxiliary unit through this call, including unwind,
/// and holds no owner lock. Cancellation must be a nonblocking observation.
pub(crate) unsafe fn upgrade_lease(up: *mut Unit, cancelled: impl Fn() -> bool) -> LeaseUpgrade {
    use LeaseUpgrade::{Complete, Interrupted};
    let Some(limits) = upgrade_limits() else { return Complete(0) };
    if owner::is_owner() || UPGRADE_JOB.get().is_some()
        || Work::Lease.stopped(up) || (*up).lean_now() { return Complete(0); }
    if cancelled() || !admitted(up, limits, Work::Lease) { return Interrupted(0); }
    let _z = crate::zone_alloc::compiler_thread();
    ensure_altstack();
    let _priority = crate::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "lease O3");
    let end = {
        let _job = compile_job();
        owner::publish(|| {
            // SAFETY: the caller holds the unit pin, mutations run on this owner.
            let u = unsafe { &*up };
            if !u.aux || u.retired || u.tier1.is_some() || !u.session.options.tier1
                || u.session.options.no_codegen || u.cache_target_only || u.immutable_dispatch()
                || u.hydrate.pool_bridge().is_some() || inspect_o3_on() { return 0; }
            u.fns.len() as u32
        })
    };
    let mut next = 0u32;
    let mut installed = 0;
    let mut settled: Option<(u32, bool)> = None;
    loop {
        if next == end { return Complete(installed); }
        if cancelled() || owner::main_waiting() || !admitted(up, limits, Work::Lease) { break; }
        let _job = compile_job();
        let start = next;
        let mut unread = None;
        let slot = owner::publish(|| {
            let u = &*up;
            if u.stats.tier1_code_bytes >= limits.max_code_bytes || u.code_lean() {
                next = end;
                return None;
            }
            let stop = next.saturating_add(LEASE_BATCH).min(end);
            while next < stop && !owner::main_waiting() && !owner::request_waiting() && !owner::may_yield() {
                let id = next;
                let Some(open) = candidate(u, id, Work::Lease).or(settled.filter(|k| k.0 == id).map(|k| k.1)) else {
                    unread = Some(id);
                    return None;
                };
                next += 1;
                if !open || !available(u, id, Work::Lease) { continue; }
                let f = &u.fns[id as usize];
                let Some(ticket) = TierTake::capture(u, id) else { continue };
                let root = f.meta().rir.as_ref()?.clone();
                let take = Take {
                    root, ticket, has_contracts: false, ro: None,
                    cfg: OptCfg { inline: false, inline_all: false, ..u.opt },
                    env: baseline_env(u),
                };
                return Some((id, f.name().to_string(), take));
            }
            None
        });
        if let Some(id) = unread {
            settled = Some((id, Work::Lease.settle(up, id, owner::Class::Background)));
            continue;
        }
        if next == start { break; }
        let Some((id, name, take)) = slot else { continue };
        let known = settled.filter(|k| k.0 == id).map(|k| k.1);
        if cancelled() { break; }
        if relax_codegen::interp::selected(&name) || relax_codegen::native::outline_whole(&name) { continue; }
        let result = with_budget(up, id, limits, Work::Lease, || {
            let body = match ensure_sufficient_stack(|| build_body(up, id, &name, &take, &Snap::new(), &HashMap::new())) {
                Ok(body) => body, Err(outcome) => return outcome,
            };
            upgrade_checkpoint();
            if cancelled() { return Outcome::Interrupted; }
            owner::publish(|| {
                if !admitted(up, limits, Work::Lease) { return Outcome::Interrupted; }
                let u = &mut *up;
                if !u.fns[id as usize].meta().rir.as_ref().is_some_and(|r| Arc::ptr_eq(r, &take.root)) {
                    return Outcome::Deferred;
                }
                install_body(u, id, limits, Work::Lease, known, take.ticket, body)
            })
        });
        if result == Outcome::Interrupted { break; }
        if result == Outcome::Installed { installed += 1; }
        crate::zone_alloc::compiler_hand_back_idle();
    }
    if (*up).lean_now() { Complete(installed) } else { Interrupted(installed) }
}

fn profile_build(u: &Unit, id: u32) -> bool {
    TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
        || queue::has_o3(u as *const Unit as usize, id)
}

/// `profile_build`, for the promotion of slot `id`, which is registered for the slot itself.
fn other_build(u: &Unit, id: u32) -> bool {
    TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|&&a| a == id).count() > 1
        || queue::queues_o3(u as *const Unit as usize, id)
}

/// None: an owner call has to tell (`Work::try_wants`).
pub(super) fn candidate(u: &Unit, id: u32, work: Work) -> Option<bool> {
    if id as usize >= u.fns.len() { return Some(false); }
    let f = &u.fns[id as usize];
    let open = f.is_compiled() && (matches!(work, Work::Promote) || !f.is_o3(Ordering::Acquire) && !f.is_o3_baseline(Ordering::Acquire))
        && f.alias_of().is_none() && f.meta().build_err.is_none()
        && match *f.key() { FnKey::Inst(d, _) => matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn),
                         FnKey::Closure(..) => true, _ => is_synthetic_inline_key(f.key()) };
    if open { work.try_wants(u, id) } else { Some(false) }
}

// The private pass, named glue and shims have no tier state. Ordinary
// resident slots still require a running one. O3 code counts nothing.
fn can_upgrade(key: &FnKey, state: u64, work: Work) -> bool {
    if matches!(work, Work::Promote) { return true; }
    if matches!(work, Work::Lease) || is_synthetic_inline_key(key) { state == 0 } else { state == T_COUNTING }
}

fn lease_body(u: &Unit, id: u32) -> bool {
    let f = &u.fns[id as usize];
    let Some(r) = f.meta().rir.as_ref() else { return false };
    // No re-lowering, cross-unit profile lookup, speculative code or
    // provisional facts. The same checks guard publication after a patch.
    u.aux && !u.retired && u.tier1.is_none() && !u.immutable_dispatch() && !u.prog.has_edit_versions()
        && !f.is_patched(Ordering::Acquire) && f.patch_gen() == 0 && f.meta().spec.is_none()
        && !u.cache.as_ref().is_some_and(|c| c.is_standin_o3(id))
        && !r.naked() && r.aux().pending.is_empty() && !r.has_withheld() && !needs_relower(u, id, r)
}

// A producer's final Store record also carries O1 copies and the transitive
// bodies behind the root's facts. Require witnesses for each of those inputs.
unsafe fn lease_input(u: &Unit, id: u32) -> bool {
    if !valid_callee(u, id) { return false; }
    let f = &u.fns[id as usize];
    lease_body(u, id) && !f.is_building() && !f.is_inflight(Ordering::Acquire)
        && !f.is_instrumented(Ordering::Acquire) && u.verdict_clean(id) && u.o3_allowed(id)
        && f.meta().normal_rir.as_ref().is_none_or(|r| r.aux().pending.is_empty()
            && !r.has_withheld() && !needs_relower(u, id, r))
}

unsafe fn available(u: &Unit, id: u32, work: Work) -> bool {
    let f = &u.fns[id as usize];
    let state = (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire);
    !f.is_unverified(Ordering::Acquire) && !f.is_building() && !f.is_inflight(Ordering::Acquire)
        && can_upgrade(f.key(), state, work) && match work {
            Work::Lease => lease_body(u, id),
            Work::Promote => !other_build(u, id),
            _ => !profile_build(u, id),
        }
        && u.forward_of(id).is_none() && u.o3_allowed(id) && u.verdict_clean(id)
        && !f.is_instrumented(Ordering::Acquire)
}

/// The checks of a build after its first one, which found that `work` wants the slot: `known` is
/// the owner's answer, if that check needed one (`Work::settle`). Without one, a signature that
/// does not answer now (CodeDB's index is busy) takes nothing back.
unsafe fn eligible(u: &Unit, id: u32, work: Work, known: Option<bool>) -> bool {
    candidate(u, id, work).or(known) != Some(false) && available(u, id, work)
}

// An upgrade may leave a retained body in place when the verified version
// needs fresh lowering. Never optimize or inline it without the verdict's checks.
fn needs_relower(u: &Unit, id: u32, rir: &Func) -> bool {
    rir.plain_calls() || upgradable(rir) && !u.fns[id as usize].is_d3_lowered(Ordering::Relaxed)
        && u.disjoint_checks(id).is_some()
}

unsafe fn valid_callee(u: &Unit, id: u32) -> bool {
    if id as usize >= u.fns.len() { return false; }
    let f = &u.fns[id as usize];
    !f.is_unverified(Ordering::Acquire) && !f.is_patched(Ordering::Acquire) && f.meta().build_err.is_none()
        && !matches!(*f.key(), FnKey::Ctfe(_) | FnKey::Plain(_) | FnKey::Sandbox(_))
}

unsafe fn safe_callee(u: &Unit, id: u32) -> bool {
    valid_callee(u, id)
        && (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) != T_QUEUED && !profile_build(u, id)
}

/// Whether slot `id` runs a bounded build the pool certified: linked from the pool, or a slab's
/// copy of the pool's body, which has no certificate in the Unit's tables. Owner thread.
pub(super) fn runs_bounded(u: &Unit, id: u32) -> bool {
    let f = &u.fns[id as usize];
    if u.tier1.is_none() || f.is_patched(Ordering::Acquire) { return false; }
    let verdict = if f.is_compiled() { u.pool_verdict(id) } else {
        u.hydrate.pool_bridge().and_then(|b| pool_demand::prelink_candidates(b)(id)).map(|(_, stored)| stored.verdict)
    };
    verdict.is_some_and(|v| v.rank == relax_pool_wire::TierRank::O3Baseline && !v.capped)
}

/// Whether a promotion may build slot `id`, which its front has named. (the calls of a Base slab's
/// body would never reach the build)
fn promotable(u: &Unit, id: u32) -> bool {
    runs_bounded(u, id) && !slab_load::in_base(u, id) && candidate(u, id, Work::Promote) == Some(true)
        && matches!(u.fns[id as usize].key(), FnKey::Inst(..) | FnKey::Closure(..)) && !aot_class::is_full(u, id)
}

/// Builds slot `id` in full on this compile worker and installs the build. None: this is not the
/// moment to start one; false: no build of it can take the slot.
///
/// # Safety
/// The caller's thread has registered `id` in `TIER_ACTIVE` and keeps it there through the call.
/// `up` was the runtime's unit when the build was asked for. It may be gone since: nothing reads it
/// before `hot_promote::lives` says that it is not, which holds it for the rest of the call.
pub(super) unsafe fn promote_full(up: *mut Unit, id: u32) -> Option<bool> {
    let limits = UpgradeLimits::default();
    if owner::is_owner() { return None; }
    // As every build here: whoever swaps the allocator, forks or retires the unit waits for its end,
    // which a pause brings on at the next checkpoint.
    let _job = compile_job();
    let (gate, linked) = owner::publish(|| {
        // SAFETY: `admitted` begins with `lives`.
        unsafe {
            if !admitted(up, limits, Work::Promote) || id as usize >= (&*up).fns.len() { return None; }
            Some(((*up).hydrate.clone(), (&*up).fns[id as usize].is_compiled()))
        }
    })?;
    // (a warm start runs without the compiler's front: a function worth a build asks for it, and
    // that makes the slots that run a slab's bodies the Unit's)
    if gate.pool_bridge().is_some() && !gate.is_ready() {
        gate.request(HydrateDemand::Host);
        return (gate.state() == HydrateState::Failed).then_some(false);
    }
    // A slab's body is in no table of the Unit. The slot links the pool's at its next call.
    if !linked { return None; }
    let _z = crate::zone_alloc::compiler();
    let result = with_budget(up, id, limits, Work::Promote, || ensure_sufficient_stack(|| build_full(up, id, limits)));
    crate::zone_alloc::compiler_hand_back_idle();
    Some(match result {
        Outcome::Installed => {
            hot_promote::note(up, id);
            true
        }
        Outcome::Deferred | Outcome::Interrupted => true,
        Outcome::Parked | Outcome::Skipped(_) => false,
    })
}

/// The ahead-of-time build of slot `id` as a marked function's, its fronts in short owner turns.
unsafe fn build_full(up: *mut Unit, id: u32, limits: UpgradeLimits) -> Outcome {
    /// Callees lowered in one turn: a program thread's first call may wait for a turn.
    const TURN: usize = 4;
    if !materialize_tier_root(up, id) { return Outcome::Deferred; }
    let Some((ticket, name)) = owner::publish(|| {
        if !hot_promote::lives(up) { return None; }
        let u = &*up;
        if !promotable(u, id) || !u.refresh_verified(id) || !available(u, id, Work::Promote) || !u.certified(id) { return None; }
        let ticket = TierTake::capture(u, id)?;
        Some((ticket, u.fns[id as usize].name().to_string()))
    }) else { return Outcome::Deferred };
    let _label = crate::postframe::ActiveLabelGuard::enter(1, &name);
    let mut fronts = PatchFronts::new();
    let turn = |f: &mut dyn FnMut()| {
        upgrade_checkpoint();
        let mut ran = false;
        owner::call(owner::Class::Background, || if hot_promote::lives(up) {
            f();
            ran = true;
        });
        // (the unit is going: this leaves the build)
        if !ran { upgrade_checkpoint(); }
    };
    let mut lowered = Ok(false);
    turn(&mut || lowered = split_front::front_guarded(up, id, || fronts.lower(up, id)));
    if !matches!(lowered, Ok(true)) { return Outcome::Parked; }
    let target = fronts.targets_in_turns(up, &[id], true, TURN, &turn, &|n, job| (0..n).for_each(job)).pop();
    drop(fronts);
    let Some((_, target)) = target else { return Outcome::Parked };
    upgrade_checkpoint();
    let session = unit_session(up);
    let built = {
        let _passes = UPGRADE_JOB.get().map(|j| crate::zone_alloc::watch_passes(j.burst_limit, upgrade_checkpoint));
        let _arena = crate::zone_alloc::job("hot O3", session.runtime.burst_arena);
        target.build(&session.options, id, &|pos| {
            let _front = front_read("hot O3 dump");
            (&*up).pos_str(relax_backend::rir::pos_file(pos), pos as u32)
        }).map_err(|e| crate::zone_alloc::copy_out(|| e.clone()))
    };
    let Ok(built) = built else { return Outcome::Parked };
    let body = Body { compiled: built.compiled, inlined: built.inlined, o3_inlined: Vec::new(), nounwind: built.nounwind,
        summaries: Vec::new(), digest: built.digest };
    upgrade_checkpoint();
    prebuild_callees(up, &body.compiled.relocs, &[]);
    if realtime_before_install(up, id, &body.compiled.relocs).cut { return Outcome::Deferred; }
    owner::publish(|| {
        if !admitted(up, limits, Work::Promote) { return Outcome::Deferred; }
        install_body(&mut *up, id, limits, Work::Promote, None, ticket, body)
    })
}

struct Take {
    has_contracts: bool,
    root: Arc<Func>,
    ticket: TierTake,
    cfg: OptCfg,
    env: x64::Env,
    ro: Option<relax_backend::passes::RoReader>,
}

impl Take {
    unsafe fn capture(u: &Unit, id: u32, root: Arc<Func>) -> Result<Self, Outcome> {
        Ok(Take {
            has_contracts: relax_front::item_hints::has_contracts(&u.prog),
            root, ticket: TierTake::capture(u, id).ok_or(Outcome::Deferred)?,
            cfg: u.tier1.as_ref().ok_or(Outcome::Parked)?.opt, ro: u.ro_reader(),
            env: baseline_env(u),
        })
    }
}

struct Body {
    compiled: x64::Compiled,
    inlined: Vec<u32>,
    o3_inlined: Vec<u32>,
    nounwind: Vec<(u32, bool)>,
    summaries: Vec<u32>,
    digest: Arc<crate::gate::CodeDigest>,
}

unsafe fn compile_upgrade(up: *mut Unit, id: u32, limits: UpgradeLimits, work: Work) -> Outcome {
    upgrade_checkpoint();
    if !materialize_tier_root(up, id) { return Outcome::Deferred; }
    let look = |known: Option<bool>| {
        let u = &*up;
        // The verifier can finish after a lower-tier install. Clear a stale
        // flag here only when its matching verdict is clean.
        if !candidate(u, id, work).or(known)? || !u.refresh_verified(id) || !available(u, id, work) { return Some(None); }
        let f = &u.fns[id as usize];
        let missing = f.meta().rir.is_none();
        let need_rir = missing || f.meta().rir.as_ref().is_some_and(|r| upgradable(r));
        let needs_front = !is_synthetic_inline_key(f.key()) && (missing || (need_rir && f.meta().lowering.is_none()));
        let (needs_front, front) = refront_settled(up, id, needs_front);
        Some(Some((front, needs_front, need_rir, f.name().to_string())))
    };
    let mut known = None;
    let looked = owner::publish(|| look(None)).or_else(|| {
        known = Some(work.settle(up, id, owner::Class::Background));
        owner::publish(|| look(known))
    });
    let Some(Some((front, needs_front, need_rir, name))) = looked else { return Outcome::Deferred };
    let _label = crate::postframe::ActiveLabelGuard::enter(1, &name);
    if need_rir {
        let _front_site = FrontSite::enter(7);
        if needs_front {
            let _ = prefront_slot(&front, id);
        }
        build_off_owner(up, &[(id, RirMode::Normal)]);
    }
    upgrade_checkpoint();
    let take = owner::publish(|| {
        let u = &*up;
        if !eligible(u, id, work, known) { return Err(Outcome::Deferred); }
        let root = u.fns[id as usize].meta().rir.as_ref().ok_or(Outcome::Parked)?.clone();
        if needs_relower(u, id, &root) || root.naked() || !root.aux().pending.is_empty() { return Err(Outcome::Parked); }
        Take::capture(u, id, root)
    });
    let take = match take { Ok(take) => take, Err(outcome) => return outcome };
    let mut snap = Snap::new();
    let mut singles = HashMap::new();
    let mut seen = std::collections::HashSet::from([id]);
    let mut round = vec![(id, take.root.clone())];
    for _ in 0..2 {
        let mut next = Vec::new();
        // Inspect the immutable IR off-owner. Each publish takes at most the remaining snapshot capacity.
        let mut candidates = Vec::new();
        for (parent, rir) in &round {
            for c in rir.blocks.iter().flat_map(|b| calls_in(rir, b)) {
                if seen.insert(c) { candidates.push((*parent, c)); }
                if candidates.len() + snap.len() == UPGRADE_INLINE_CAP { break; }
            }
            if candidates.len() + snap.len() == UPGRADE_INLINE_CAP { break; }
        }
        if candidates.is_empty() { break; }
        owner::publish(|| {
            let u = &*up;
            for (parent, c) in candidates {
                if !safe_callee(u, c) { continue; }
                let Some(r) = inline_body(&u.fns[c as usize]) else { continue };
                let Ok(attrs) = callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, c, take.cfg.inline_all, true, false) else { continue };
                if needs_relower(u, c, r) || !r.aux().pending.is_empty() || attrs & opt::ATTR_ALWAYS == 0 && opt::inst_count(r) > opt::INLINE_HINT_INSTS { continue; }
                if u.single_ref(c) && !u.recursive_fn(c) { singles.insert(c, parent); }
                next.push((c, r.clone()));
                snap.push((c, r.clone(), body_attrs(&u.prog, &u.tcx, &u.fns, c, r, attrs)));
            }
        });
        if next.is_empty() || snap.len() == UPGRADE_INLINE_CAP { break; }
        round = next;
    }
    let body = match build_body(up, id, &name, &take, &snap, &singles) {
        Ok(body) => body, Err(outcome) => return outcome,
    };
    upgrade_checkpoint();
    prebuild_callees(up, &body.compiled.relocs, &[]);
    let rt = realtime_before_install(up, id, &body.compiled.relocs);
    if rt.cut { return Outcome::Deferred; }
    upgrade_checkpoint();
    owner::publish(|| {
        if !admitted(up, limits, work) { return Outcome::Deferred; }
        install_body(&mut *up, id, limits, work, known, take.ticket, body)
    })
}

impl Body {
    fn promote(&self, u: &mut Unit, id: u32, ticket: TierTake, full: bool) -> Result<u64, String> {
        self.register_deps(u, id);
        let c = &self.compiled;
        u.promote_pool_o3(id, ticket, full, &c.code, &c.relocs, &c.pc_map, c.used_features,
            &self.inlined, &self.nounwind, &self.digest, 0)
    }

    fn register_deps(&self, u: &mut Unit, id: u32) {
        note_body_deps(u, id, self.inlined.iter().copied());
        u.fact_deps.record_inlined(id, self.inlined.iter().copied());
        u.fact_deps.record_nounwind(id, self.nounwind.iter().filter(|x| x.1).map(|x| x.0));
        u.fact_deps.record_ip_summary(id, self.summaries.iter().copied());
        note_body_deps(u, id, self.summaries.iter().copied());
        for &callee in &self.inlined {
            if callee != id { note_inlined_copy(u, callee, id); }
        }
    }
}

unsafe fn build_body(up: *mut Unit, id: u32, name: &str, take: &Take, snap: &Snap, singles: &HashMap<u32, u32>) -> Result<Body, Outcome> {
    let session = unit_session(up);
    let options = &session.options;
    let private = (*up).aux;
    let (summaries, mut summary_deps, _) = if private || relax_backend::stats::opt_off(options, "-ipsummary") {
        (Vec::new(), Vec::new(), Vec::new())
    } else {
        collect_ip_summaries(up, &ip_summary_asks(&take.root, snap))
    };
    let index = snap_index(snap);
    let get = |c| index.get(&c).map(|&i| (Arc::as_ptr(&snap[i].1), snap[i].2));
    let single = |parent, c| singles.get(&c) == Some(&parent);
    let contract_root = if take.has_contracts && take.cfg.inline && take.cfg.fold {
        contracts::specialize(up, options, id, &take.root, snap, &mut summary_deps, take.ticket.epoch)
    } else { None };
    let mut cfg_opt = take.cfg;
    let mut retried = false;
    let body = loop {
        upgrade_checkpoint();
        // Only this function's optimizer and backend may unwind at the lower-layer hooks.
        let _passes = UPGRADE_JOB.get().map(|j| crate::zone_alloc::watch_passes(j.burst_limit, upgrade_checkpoint));
        let _arena = crate::zone_alloc::job("O3Baseline", session.runtime.burst_arena);
        let mut func = contract_root.as_ref().filter(|_| !retried).unwrap_or(&take.root).clone();
        if !summaries.is_empty() { func.aux_mut().call_summaries.clone_from(&summaries); }
        upgrade_checkpoint();
        let policy = Tier1Opts { shared_prep: !private, ..Tier1Opts::jit() };
        let optimized = optimize_baseline(options, id, name, func, snap, &get, &single, take.ro, &cfg_opt, policy);
        upgrade_checkpoint();
        let Ok((func, deps, _)) = optimized else { return Err(Outcome::Parked) };
        if private && (upgradable(&func) || !func.aux().pending.is_empty()) { return Err(Outcome::Deferred); }
        let mut o3_inlined: Vec<_> = deps.into_iter().map(|(c, _)| c).collect();
        o3_inlined.sort_unstable();
        o3_inlined.dedup();
        let mut inlined: Vec<_> = o3_inlined.iter().copied().chain(func.aux().inl_slots.iter().copied()).collect();
        inlined.sort_unstable();
        inlined.dedup();
        let freq = (!options.no_block_freq).then(|| inline_structural_freqs(&func));
        let dump = if private { None } else { dump_base(name) };
        if dump.is_some() { x64::set_rir_map(true); }
        let compiled = compile_for_slots(options, &func, &take.env, freq.as_deref());
        upgrade_checkpoint();
        let Ok(compiled) = compiled else { return Err(Outcome::Parked) };
        if let Some(base) = dump {
            // (a debug dump: the program's files, read off the unit, as tier_up's)
            dump_o3(&base, "t1", &func, &compiled, &|pos| (&*up).pos_str(relax_backend::rir::pos_file(pos), pos as u32));
        }
        if !frame_fits(compiled.frame_size, calls_slot(&func, id) || inlined.contains(&id), !inlined.is_empty()) {
            if retried { return Err(Outcome::Parked); }
            retried = true;
            cfg_opt = OptCfg { inline: false, inline_all: false, ..cfg_opt };
            continue;
        }
        // Each source position covers the range to the next change. Keep debug
        // and inline payloads intact, including consecutive equal words.
        let mut compiled = compiled;
        compiled.pc_map.dedup_by(|a, b| a.0 < relax_backend::dbgloc::PC_VARS && a.1 == b.1);
        let compiled = copied_out(compiled);
        let (inlined, o3_inlined, nounwind, digest) = crate::zone_alloc::copy_out(|| {
            (inlined.clone(), o3_inlined.clone(), func.aux().nounwind_inputs.clone(), crate::gate::of_func(&func))
        });
        break Body { compiled, inlined, o3_inlined, nounwind, summaries: summary_deps, digest };
    };
    Ok(body)
}

unsafe fn install_body(u: &mut Unit, id: u32, limits: UpgradeLimits, work: Work, known: Option<bool>, ticket: TierTake, body: Body) -> Outcome {
    let c = &body.compiled;
    let len = relax_backend::rir::split_unwind_info(&c.code).code_len;
    let private = matches!(work, Work::Lease);
    if ticket.pin(u, id, &u.hydrate).is_err() || RELOADING.load(Ordering::Acquire) != 0 || u.code_lean()
        || !eligible(u, id, work, known)
        || private && !body.o3_inlined.is_empty()
        || !body.inlined.iter().all(|&c| c == id || if private { lease_input(u, c) } else { valid_callee(u, c) })
        || !body.o3_inlined.iter().all(|&c| c == id || safe_callee(u, c)) {
        return Outcome::Deferred;
    }
    let used = if private { u.stats.tier1_code_bytes } else { O3B_CODE_BYTES.load(Ordering::Relaxed) };
    if used.saturating_add(len as u64) > limits.max_code_bytes
        || !u.link_check(&c.code[..len], &c.relocs)
        || crate::invalid::group_of(u, id, 0, &body.inlined).is_some_and(|g| crate::invalid::is_dead(u, g)) {
        return Outcome::Parked;
    }
    let rec = tier_rec(&u.slots, id);
    let st = (*rec.add(3)).load(Ordering::SeqCst);
    if !can_upgrade(u.fns[id as usize].key(), st, work) { return Outcome::Deferred; }
    let old = u.fns[id as usize].code;
    let _kind = code_as(CodeKind::new(tier::O3, origin::O3_BASELINE));
    let pool = u.immutable_dispatch();
    let full = matches!(work, Work::Promote) || aot_class::is_full(u, id);
    let installed = if pool {
        body.promote(u, id, ticket, full)
    } else {
        u.install(id, &c.code, &c.relocs, c.pc_map.clone(), 0)
    };
    let Ok(a) = installed else { return Outcome::Parked };
    if a == old { return Outcome::Parked; }
    // From here on every build of it is one in full.
    if matches!(work, Work::Promote) { u.fns[id as usize].set_promoted(true, Ordering::Release); }
    if !pool { u.rearm_counter(id, a); }
    if !pool {
        body.register_deps(u, id);
        let mut table = u.code.write().unwrap_or_else(|e| e.into_inner());
        table.note_inlined(a, &body.inlined);
        table.note_digest(a, Some(body.digest.clone()), crate::gate::DigestOrigin::O3);
    }
    u.fns[id as usize].set_base_code(false, Ordering::Relaxed);
    u.fns[id as usize].set_o3_baseline(true, Ordering::Release);
    // (build_body keeps only a frame that fits: frame_fits)
    if !pool && !inspect_o3_on() && c.used_features & relax_backend::rir::IrFeature::ContractBounds.bit() == 0 {
        let record = u.cache.as_ref().and_then(|cache| {
            if private {
                // Only a trusted producer can record. Static O3 is its final
                // tier. No PGO window or provisional code.
                if !cache.is_lease_producer() || !lease_input(u, id) { return None; }
                cache.defer_record_o3(u, id, &c.code, &c.relocs, &c.pc_map, c.used_features,
                    &body.inlined, &body.nounwind, body.digest)
                    .filter(|p| p.lease_inputs_verified(|slot| lease_input(u, slot)))
            } else {
                cache.defer_record_o3_baseline(u, id, full, &c.code, &c.relocs, &c.pc_map, c.used_features,
                    &body.inlined, &body.nounwind, body.digest)
            }
        });
        if let Some(record) = record {
            u.defer_cache_record(record);
        }
    }
    if private {
        u.stats.tier1_code_bytes += len as u64;
    } else {
        O3B_CODE_BYTES.fetch_add(len as u64, Ordering::Relaxed);
        O3_BASELINE_INSTALLED.fetch_add(1, Ordering::Relaxed);
        if !pool { jit_obs().inc_tier_promotions(1); }
    }
    Outcome::Installed
}

pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&UPGRADE_LIMITS, Mutex::new(None));
    reset(&ENABLED, AtomicBool::new(false));
    reset(&MIN_FREE_RAM, AtomicU64::new(256 << 20));
    reset(&COLD_TAIL_SCAN, AtomicBool::new(true));
    reset(&UI_BUSY, AtomicPtr::new(std::ptr::null_mut()));
    reset(&FREE_RAM, AtomicPtr::new(std::ptr::null_mut()));
    reset(&O3_BASELINE_INSTALLED, AtomicU32::new(0));
    reset(&O3B_ACTIVE, AtomicU8::new(0));
    reset(&O3B_CODE_BYTES, AtomicU64::new(0));
    reset(&UPGRADE_SKIPPED, Mutex::new((0, BTreeSet::new())));
    UPGRADE_JOB.set(None);
}

// ---- the bridge to compile_tier1: O3 first builds and wasm exports

pub(super) fn export_o3_mode() -> bool {
    EXPORT_O3.try_with(|c| c.borrow().is_some()).unwrap_or(false)
}

/// The O3 RIR of slot `id` for a wasm export: the JIT's O3 build (its inline snapshot, PGO
/// counts, the whole pipeline) without speculation guards or probes and without native code.
/// None when O3 does not build it (no tier, refused, failed): the caller keeps normal RIR.
pub unsafe fn export_o3_rir(up: *mut Unit, id: u32) -> Option<relax_backend::rir::Func> {
    if (&*up).tier1.is_none() {
        return None;
    }
    EXPORT_O3.with(|c| *c.borrow_mut() = Some(None));
    let _ = compile_tier1(up, id);
    EXPORT_O3.with(|c| c.borrow_mut().take().flatten())
}

/// The trace ran slot `id` hot enough for O3 code (or its source asks for O3 always).
pub fn trace_o3(u: &Unit, id: u32) -> bool {
    u.fns[id as usize].is_o3(Ordering::Relaxed)
}

pub(super) fn o3_first() -> bool {
    O3_FIRST.try_with(|c| c.get()).unwrap_or(false)
}

/// O3_FIRST inside one of compile_tier1's publishes: they run on the owner in a frame of their
/// own (frame_enter clears it there), and an O3-always first build runs on the owner
/// (compile_o3_always) or off it (reach_o3). Restored after.
pub(super) struct O3FirstIn(pub(super) bool, pub(super) u64);

impl O3FirstIn {
    pub(super) fn set(first: bool) -> O3FirstIn {
        O3FirstIn(O3_FIRST.with(|c| c.replace(first)), O3_FIRST_AT.with(|c| c.get()))
    }
}

impl Drop for O3FirstIn {
    fn drop(&mut self) {
        let _ = O3_FIRST.try_with(|c| c.set(self.0));
        let _ = O3_FIRST_AT.try_with(|c| c.set(self.1));
    }
}

/// A nested build may belong to another first install. Preserve both its
/// flag and its result across this build, including an unwinding take.
pub(super) unsafe fn compile_first_o3(up: *mut Unit, id: u32) -> Option<u64> {
    let _first = O3FirstIn::set(true);
    O3_FIRST_AT.with(|c| c.set(0));
    test_compile_panic(up, id);
    let ok = compile_tier1(up, id);
    let at = O3_FIRST_AT.with(|c| c.get());
    (ok && at != 0).then_some(at)
}

/// First O3 entirely on the owner for a nested call or a root whose
/// preparation needed an initializer. A failed build uses the usual tier.
pub(super) unsafe fn compile_o3_always(up: *mut Unit, id: u32) -> Option<u64> {
    if (&*up).tier1.is_none() {
        return None;
    }
    let w0 = wall_ns();
    if build_rir_mode(up, id, RirMode::Normal).is_err() {
        return None;
    }
    let at = compile_first_o3(up, id);
    let u = &*up;
    // the wait is a --verbose diagnostic; a failed build always shows
    let failed = at.is_none();
    if failed || crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("relax O3 always: {} waited {:.1} ms for its O3 build{}", u.fns[id as usize].name(), (wall_ns() - w0) as f64 / 1e6, if failed { " (failed: compiled as usual)" } else { "" });
    }
    at.filter(|_| u.fns[id as usize].is_compiled())
}

/// Sets SIZE_FIRST_BUILD for a scope (restores the outer value).
pub(super) struct SizeFirstBuild(pub(super) bool);

impl SizeFirstBuild {
    pub(super) fn set(on: bool) -> SizeFirstBuild {
        SizeFirstBuild(SIZE_FIRST_BUILD.with(|c| c.replace(on)))
    }
}

impl Drop for SizeFirstBuild {
    fn drop(&mut self) {
        SIZE_FIRST_BUILD.with(|c| c.set(self.0));
    }
}

pub(super) fn export_full() -> bool {
    EXPORT_FULL.try_with(|c| c.get()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn streaming_float_fallback_runs_only_on_its_edge() {
        isolated_test!(streaming_float_fallback_runs_only_on_its_edge);
        use relax_backend::rir::{Cls, FOp, Inst, Term};
        let mut f = Func::new("checked_product".into(), 0);
        let [x, y, value, fallback] = std::array::from_fn(|_| f.vreg(Cls::F64));
        let ok = f.vreg(Cls::I);
        f.set_params([x, y]);
        f.push_ret(Cls::F64);
        for _ in 0..3 { f.block(); }
        let check = f.ops.call(Callee::Fn(1), [x, y], [ok, value]);
        f.blocks.at_mut(0).set_insts(vec![check, Inst::FBin(FOp::Mul, true, fallback, x, y)], 0);
        f.blocks[0].term = Term::Branch(ok, 1, 2);
        f.blocks[1].term = Term::Ret1(value);
        f.blocks[2].term = Term::Ret1(fallback);
        let (f, _) = cold_cache_target(&Default::default(), 0, f, &[]).unwrap();
        let Term::Branch(_, yes, no) = f.blocks[0].term else { panic!("missing check") };
        let computes = |bi: u32| f.blocks.insts(bi as usize).iter().any(|i| matches!(i, Inst::FBin(FOp::Mul, ..)));
        assert!(!computes(0) && !computes(yes) && computes(no));
        f.verify().unwrap();
    }

    #[test]
    fn streaming_wrapper_writes_the_callers_result() {
        isolated_test!(streaming_wrapper_writes_the_callers_result);
        use relax_backend::rir::{Cls, Inst, Mem, Term, CALL_SRET};
        let mut build = Func::new("build".into(), 1);
        let [dst, val] = std::array::from_fn(|_| build.vreg(Cls::I));
        build.set_params([dst, val]);
        build.set_sret(Some(dst));
        build.block();
        for i in 0..8 {
            build.blocks.at_mut(0).push(Inst::Store(Mem::Int(8, false), dst, i * 8, val), 0);
        }
        build.blocks[0].term = Term::Ret0;
        build.verify().unwrap();
        let mut f = Func::new("return_words".into(), 0);
        let [out, arg, tmp] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([out, arg]);
        f.set_sret(Some(out));
        let slot = f.slot(64, 8);
        let call = f.ops.call_with(Callee::Fn(1), CALL_SRET, &[tmp, arg], &[]);
        f.block();
        f.blocks.at_mut(0).set_insts([Inst::SlotAddr(tmp, slot), call, Inst::Copy(out, tmp, 64)], 0);
        f.blocks[0].term = Term::Ret0;
        f.verify().unwrap();
        let snap = [(1, Arc::new(build), opt::ATTR_ALWAYS)];
        let (f, copied) = cold_cache_target(&Default::default(), 0, f, &snap).unwrap();
        assert_eq!(copied, [1]);
        assert!(f.slots.is_empty());
        assert!(!f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::Copy(..))));
        assert_eq!(f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, Inst::Store(..))).count(), 8);
        f.verify().unwrap();
    }

    #[test]
    fn streaming_results_use_the_final_slot() {
        isolated_test!(streaming_results_use_the_final_slot);
        use relax_backend::rir::{Cls, Inst, Mem, Term};
        let mut f = Func::new("result_slot".into(), 0);
        let [x, first, last, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x]);
        f.push_ret(Cls::I);
        let (temp, result) = (f.slot(16, 8), f.slot(16, 8));
        f.slots[result as usize].set_born(true);
        let m = Mem::Int(8, false);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::SlotAddr(first, temp), Inst::Store(m, first, 0, x), Inst::Store(m, first, 8, x),
            Inst::SlotAddr(last, result), Inst::Copy(last, first, 16), Inst::Load(m, out, last, 8),
        ], 0);
        f.blocks[0].term = Term::Ret1(out);
        let (f, copied) = cold_cache_target(&Default::default(), 0, f, &[]).unwrap();
        assert!(f.baseline() && copied.is_empty());
        assert_eq!(f.slots.len(), 1);
        assert!(!f.slots[0].born());
        assert!(!f.blocks.insts(0).iter().any(|i| matches!(i, Inst::Copy(..))));
        f.verify().unwrap();
    }

    #[test]
    fn scalar_cache_target_min_keeps_the_nan_proof() {
        isolated_test!(scalar_cache_target_min_keeps_the_nan_proof);
        use relax_backend::rir::{Cls, FOp, Inst, Term};
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        for (constant, expected) in [(true, FOp::MinLt), (false, FOp::Min)] {
            let mut f = Func::new("minimum".into(), 0);
            let x = f.vreg(Cls::F64);
            let y = f.vreg(Cls::F64);
            let d = f.vreg(Cls::F64);
            f.params.push(x.into());
            f.push_ret(Cls::F64);
            f.block();
            if constant { f.blocks.at_mut(0).push(Inst::Fconst(y, 1.0f64.to_bits(), true), 0); }
            else { f.params.push(y.into()); }
            f.blocks.at_mut(0).push(Inst::FBin(FOp::Min, true, d, x, y), 0);
            f.blocks[0].term = Term::Ret1(d);
            let (bounded, _) = optimize_cache_target(&opts, 0, "minimum", f.clone(), None, false, None, &[]).unwrap();
            let cfg = OptCfg { inline: false, inline_all: false, ..Tier1Cfg::from_options(&opts).unwrap().opt };
            let (full, ..) = optimize_baseline(&opts, 0, "minimum", f, &[], &|_| None, &|_, _| false, None, &cfg, Tier1Opts::jit()).unwrap();
            for body in [bounded, full] {
                assert!(body.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i,
                    Inst::FBin(op, true, ..) if *op == expected)));
            }
        }
    }

    /// `x = f(x)` for each callee, `per` calls of one after another; in a loop when `looped`.
    fn caller(callees: &[u32], per: usize, looped: bool) -> Func {
        use relax_backend::rir::{Callee, Cls, IOp, Inst, Term, I64};
        let mut f = Func::new("caller".into(), 0);
        let (x, n, p) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([x, n, p]);
        f.push_ret(Cls::I);
        for _ in 0..3 { f.block(); }
        f.blocks[0].term = Term::Jump(1);
        for &c in callees {
            let call = f.ops.call(Callee::Fn(c), [x, p], [x]);
            f.blocks.at_mut(1).extend(vec![call; per], 0);
        }
        f.blocks.at_mut(1).push(Inst::IBinI(IOp::Sub, I64, n, n, 1), 0);
        f.blocks[1].term = Term::Branch(n, if looped { 1 } else { 2 }, 2);
        f.blocks[2].term = Term::Ret1(x);
        f
    }

    /// `work` instructions no pass removes; one that writes also stores through its second parameter.
    fn worker(work: usize, writes: bool, calls: Option<u32>) -> Arc<Func> {
        use relax_backend::rir::{Callee, Cls, IOp, Inst, Mem, Term, I64};
        let mut f = Func::new("worker".into(), 0);
        let (x, p) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([x, p]);
        f.push_ret(Cls::I);
        f.block();
        let mut b = f.blocks.at_mut(0);
        b.set_insts((0..work).map(|k| Inst::IBinI(if k % 2 == 0 { IOp::Mul } else { IOp::Xor }, I64, x, x, 2 * k as i64 + 3)).collect::<Vec<_>>(), 0);
        if writes { b.push(Inst::Store(Mem::Int(8, false), p, 0, x), 0); }
        if let Some(c) = calls { b.push(f.ops.call(Callee::Fn(c), [x, p], [x]), 0); }
        b.term = Term::Ret1(x);
        Arc::new(f)
    }

    /// A loop's room and its dense policy follow its size before the early round.
    #[test]
    fn precompile_room_follows_the_raw_size_of_a_loop() {
        let body = worker(1, false, None);
        let bounds = |sites: usize, pad: usize, raw: usize, looped: bool, attrs: u8| {
            let mut f = caller(&[1], sites, looped);
            f.blocks.at_mut(0).set_insts(vec![relax_backend::rir::Inst::Iconst(f.params[0].vreg, 1); pad], 0);
            let n = opt::inst_count(&f);
            let b = precompile_bounds(&Default::default(), &f, raw.min(n), looped, None, &|_| Some((Arc::as_ptr(&body), attrs)));
            (b.depth, b.insts - n, b.dense, n)
        };
        let deep = usize::MAX;
        // Sixty sites are dense in a loop that was large by itself, not in one the early round grew.
        let (.., n) = bounds(60, 1200, deep, true, 0);
        assert_eq!(bounds(60, 1200, deep, true, 0), (9, 5 * n, true, n));
        assert_eq!(bounds(60, 1200, 1000, true, 0), (9, 5 * n, true, n));
        assert_eq!(bounds(60, 1200, 999, true, 0), (deep, 999 + LOOP_ROOM, false, n));
        assert_eq!(bounds(60, 1200, 300, true, 0), (deep, 300 + LOOP_ROOM, false, n));
        assert!(bounds(12, 1200, deep, true, opt::ATTR_ALWAYS).2 && !bounds(12, 1200, deep, true, 0).2);
        assert_eq!(bounds(60, 9000, deep, true, 0).1, 30_000);
        // The other bodies, by their simplified size
        let (.., n) = bounds(1, 100, deep, false, 0);
        assert_eq!(bounds(1, 100, 10, false, 0), (deep, n + INLINE_ROOM, false, n));
        assert_eq!(bounds(1, 3900, 10, false, 0).1, 4000);
        assert_eq!(bounds(1, 0, deep, false, 0).1, 60);
        assert_eq!(bounds(1, 0, deep, true, 0).3, bounds(1, 0, deep, false, 0).3);
        assert!(bounds(1, 0, deep, true, 0).1 > 200, "a tiny loop keeps its room");
    }

    /// A large bounded body grows by half of itself at most, however many calls its loops make.
    #[test]
    fn a_large_bounded_body_keeps_its_size() {
        let body = worker(1, false, None);
        let room = |pad: usize, early: usize, straight: Option<usize>| {
            let mut f = caller(&[1], 60, true);
            f.blocks.at_mut(0).set_insts(vec![relax_backend::rir::Inst::Iconst(f.params[0].vreg, 1); pad], 0);
            let n = opt::inst_count(&f);
            let b = precompile_bounds(&Default::default(), &f, n - early, true, straight, &|_| Some((Arc::as_ptr(&body), 0)));
            assert_eq!(b.insts, n + b.room);
            (b.room, b.dense, n)
        };
        let (got, dense, n) = room(1200, 0, Some(15));
        assert_eq!((got, dense), (n / 2, false));
        assert_eq!(room(9000, 0, Some(15)).0, LARGE_ROOM);
        // What the early round copied comes out of the same room.
        let (got, _, n) = room(1400, 300, Some(15));
        assert_eq!(got, (n - 300) / 2 - 300);
        assert_eq!(room(9000, 600, Some(15)).0, LARGE_ROOM - 600);
        assert_eq!(room(1700, 700, Some(15)).0, 0, "all of it spent");
        let (got, dense, n) = room(1200, 0, None);
        assert_eq!((got, dense), (5 * n, true), "a full body");
        let (got, _, n) = room(300, 0, Some(15));
        assert_eq!(got, n / 2 + LOOP_ROOM, "a small one, by what it simplifies to");
    }

    /// A body without a loop gets more than INLINE_ROOM only when its whole call tree then fits.
    #[test]
    fn precompile_room_takes_in_a_whole_call_tree_or_no_more() {
        // 1 calls 2, 3 calls itself, 4 is no snapshot body
        let room = |callees: &[u32], leaf: usize, looped: bool| {
            let bodies = [worker(300, false, Some(2)), worker(leaf, false, Some(4)), worker(1, false, Some(3))];
            let mut f = caller(callees, 1, looped);
            f.blocks.at_mut(0).set_insts(vec![relax_backend::rir::Inst::Iconst(f.params[0].vreg, 1); 40], 0);
            let n = opt::inst_count(&f);
            let get = |c: u32| bodies.get(c as usize - 1).map(|b| (Arc::as_ptr(b), 0));
            let tree = opt::inst_count(&bodies[0]) + opt::inst_count(&bodies[1]);
            (precompile_bounds(&Default::default(), &f, n, looped, None, &get).room, n, tree)
        };
        let (got, n, tree) = room(&[1], 10, false);
        assert!(tree < n + INLINE_ROOM && got == n + INLINE_ROOM);
        let (got, _, tree) = room(&[1], 900, false);
        assert_eq!(got, tree);
        // a body counts once per path to it: the tree twice is still whole, three times is not
        assert_eq!(room(&[1, 1], 900, false).0, 2 * tree);
        let (got, n, _) = room(&[1, 1, 1], 900, false);
        assert_eq!(got, n + INLINE_ROOM);
        let (got, n, _) = room(&[1, 3], 900, false);
        assert_eq!(got, n + INLINE_ROOM);
        let (got, n, _) = room(&[1], 900, true);
        assert_eq!(got, n + LOOP_ROOM);
    }

    /// A body without a loop gets the later passes too, bounded or not: the bytes it assembles are one load.
    #[test]
    fn precompiled_acyclic_bodies_get_the_later_passes() {
        use relax_backend::rir::{Cls, IOp, Inst, Mem, Term, I64, U64};
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        let mut f = Func::new("word".into(), 0);
        let [x, p, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        let v: [_; 10] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x, p]);
        f.push_ret(Cls::I);
        f.block();
        let mut b = f.blocks.at_mut(0);
        b.set_insts((0..60).map(|k| Inst::IBinI(if k % 2 == 0 { IOp::Mul } else { IOp::Xor }, I64, x, x, 2 * k + 3)).collect::<Vec<_>>(), 0);
        b.push(Inst::Load(Mem::Int(1, false), v[0], p, 0), 0);
        for k in 1..4 {
            let [word, byte, high, next] = [0, 1, 2, 3].map(|i| v[3 * k - 3 + i]);
            b.push(Inst::Load(Mem::Int(1, false), byte, p, k as i32), 0);
            b.push(Inst::IBinI(IOp::Shl, U64, high, byte, 8 * k as i64), 0);
            b.push(Inst::IBin(IOp::Or, U64, next, word, high), 0);
        }
        b.push(Inst::IBin(IOp::Xor, U64, r, x, v[9]), 0);
        b.term = Term::Ret1(r);
        for straight in [None, Some(10)] {
            let (f, _) = optimize_cache_target(&opts, 0, "word", f.clone(), None, false, straight, &[]).unwrap();
            let loads: Vec<_> = f.blocks.iter().flat_map(|b| b.insts).filter_map(|i| if let Inst::Load(m, ..) = i { Some(*m) } else { None }).collect();
            assert_eq!(loads, [Mem::Int(4, false)], "{straight:?}");
        }
    }

    /// `#[relax(simd(fast))]` scalar code without a loop gets its fused multiply-add at any size.
    #[test]
    fn precompiled_acyclic_bodies_keep_their_fast_math() {
        use relax_backend::rir::{Cls, FOp, IOp, Inst, Mem, Term, I64};
        use relax_base::hints::RelaxHints;
        let mut opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        (opts.cpu.avx, opts.cpu.avx2, opts.cpu.fma) = (true, true, true);
        for (pad, hints) in [(0, RelaxHints::SIMD_FAST), (60, RelaxHints::SIMD_FAST), (60, RelaxHints::NONE)] {
            let mut f = Func::new("fused".into(), 0);
            f.aux_mut().hints = hints;
            let [x, p] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [a, b, c, product, sum] = std::array::from_fn(|_| f.vreg(Cls::F64));
            f.set_params([x, p, a, b, c]);
            f.push_ret(Cls::F64);
            f.block();
            let mut body = f.blocks.at_mut(0);
            body.set_insts((0..pad).map(|k| Inst::IBinI(if k % 2 == 0 { IOp::Mul } else { IOp::Xor }, I64, x, x, 2 * k + 3)).collect::<Vec<_>>(), 0);
            body.extend([Inst::Store(Mem::Int(8, false), p, 0, x), Inst::FBin(FOp::Mul, true, product, a, b), Inst::FBin(FOp::Add, true, sum, product, c)], 0);
            body.term = Term::Ret1(sum);
            let (f, _) = optimize_cache_target(&opts, 0, "fused", f, None, false, Some(10), &[]).unwrap();
            let fused = f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::FMulAdd(..)));
            assert_eq!(fused, hints == RelaxHints::SIMD_FAST, "{pad}");
        }
    }

    /// A build that starts from what the inline cache simplified its lowering to makes the same
    /// body, also after an early round that copied nothing. One that copied callees takes the
    /// lowering, and so does one without candidates.
    #[test]
    fn a_simplified_start_changes_nothing() {
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        let (snap, kept) = ([(1, worker(4, false, None), 0)], [(1, worker(700, true, None), 0)]);
        for ((looped, marked, snap, starts), straight) in [(false, false, &snap[..], true), (true, false, &snap[..], false),
            (false, true, &snap[..], false), (false, false, &[][..], false), (true, false, &kept[..], true), (false, true, &kept[..], true),
            (true, true, &kept[..], true)].into_iter().flat_map(|case| [None, Some(10)].map(|straight| (case, straight))) {
            let raw = caller(&[1, 2], 40, looped);
            let build = |simple: Option<&Func>| {
                let (f, inlined) = optimize_cache_target(&opts, 0, "caller", raw.clone(), simple.map(Func::freeze).as_ref(), marked, straight, snap).unwrap();
                (f.dump(), inlined)
            };
            let mut simple = raw.clone();
            opt_pipeline(&opts, &mut simple, None, &OptCfg::from_options(&opts), true, false, &|_| false);
            assert_eq!(build(Some(&simple)), build(None), "looped {looped} marked {marked}");
            // an unrelated body shows which builds read it: no bounded one
            let other = caller(&[2], 1, false);
            assert_eq!(build(Some(&other)) != build(None), starts && straight.is_none(), "looped {looped} marked {marked}");
        }
    }

    /// The snapshot tables hold what sets of slots would, over call graphs with cycles, slots offered
    /// twice and callees without a body.
    #[test]
    fn loop_callees_and_steps_follow_their_definitions() {
        use relax_backend::rir::{Cls, Cond, Inst, Term};
        use std::collections::BTreeSet;
        let mut seed = 7u64;
        let mut pick = |n: u64| { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (seed >> 33) % n };
        let (mut loops, mut steps) = (0, 0);
        for _ in 0..400 {
            // blocks in a row, some of which jump back; each calls a few slots
            let mut body = |blocks: u64, calls: u64| {
                let mut f = Func::new("node".into(), 0);
                let (c, hit) = (f.vreg(Cls::I), f.vreg(Cls::I));
                f.params.push(c.into());
                for _ in 0..=blocks { f.block(); }
                for b in 0..blocks as usize {
                    for _ in 0..pick(calls + 1) {
                        let call = f.ops.call(Callee::Fn(1 + pick(14) as u32), [], []);
                        f.blocks.at_mut(b).push(call, 0);
                    }
                    f.blocks[b].term = if pick(4) == 0 { Term::Branch(c, pick(b as u64 + 1) as u32, b as u32 + 1) } else { Term::Jump(b as u32 + 1) };
                }
                if pick(3) == 0 {
                    for k in 0..STEP_ARMS as i64 - pick(2) as i64 { f.blocks.at_mut(0).push(Inst::ICmpI(Cond::Eq, false, hit, c, k), 0); }
                }
                f.blocks[blocks as usize].term = Term::Ret0;
                f
            };
            let bodies: Vec<_> = (0..12).map(|_| Arc::new(body(2, 1))).collect();
            let func = body(6, 2);
            let snap: Snap = bodies.into_iter().map(|f| (1 + pick(12) as u32, f, if pick(2) == 0 { opt::ATTR_SRC_HINT } else { 0 })).collect();
            let index = snap_index(&snap);
            let body_of = |c: u32| snap.iter().find(|s| s.0 == c);
            let depths = relax_backend::regalloc::loop_depths(&func, &relax_backend::regalloc::reachable(&func));
            let calls = |f: &Func| f.blocks.iter().flat_map(|b| calls_in(f, b)).collect::<Vec<_>>();
            let at = |looped: bool| func.blocks.iter().zip(&depths).filter(|(_, d)| (**d > 0) == looped).flat_map(|(b, _)| calls_in(&func, b)).collect::<Vec<_>>();
            let (mut near, mut todo) = (BTreeSet::new(), at(true));
            while let Some(c) = todo.pop() {
                if near.insert(c) { todo.extend(body_of(c).map_or_else(Vec::new, |s| calls(&s.1))); }
            }
            for c in at(false) { near.remove(&c); }
            let looped = loop_callees(&func, has_backedge(&func).then_some(&depths[..]), &snap, &index);
            for (c, &i) in &index { assert_eq!(looped[i], near.contains(c), "{}", func.dump()); }
            loops += looped.iter().filter(|x| **x).count();

            let arms = |f: &Func| f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, Inst::ICmpI(..))).count() >= STEP_ARMS;
            let all = calls(&func);
            let mut want: Vec<u32> = all.iter().copied().filter(|c| all.iter().filter(|x| *x == c).count() == 1
                && body_of(*c).is_some_and(|s| s.2 != 0 && arms(&s.1))).collect();
            if arms(&func) { want.clear(); }
            let mut got = loop_steps(&func, &snap, &index);
            (want.sort_unstable(), got.sort_unstable());
            assert_eq!(got, want, "{}", func.dump());
            steps += got.len();
        }
        assert!(loops > 100 && steps > 50, "{loops} {steps}");
        // as many compares, of two values
        let mut f = worker(1, false, None).as_ref().clone();
        for k in 0..2 * STEP_ARMS - 2 {
            let (x, hit) = (f.params[k % 2].vreg, f.vreg(Cls::I));
            f.blocks.at_mut(0).push(Inst::ICmpI(Cond::Eq, false, hit, x, k as i64), 0);
        }
        assert!(!dispatches(&f));
    }

    /// The early round and the bounded one share a loop's growth instead of multiplying it.
    #[test]
    fn precompiled_loop_growth_does_not_compound() {
        use relax_backend::rir::Callee;
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        let snap = vec![(1, worker(24, true, None), opt::ATTR_ALWAYS)];
        let root = caller(&[1], 100, true);
        let raw = opt::inst_count(&root);
        let (f, inlined) = optimize_cache_target(&opts, 0, "caller", root, None, false, None, &snap).unwrap();
        assert_eq!(inlined, [1]);
        let n = opt::inst_count(&f);
        // The early round adds up to raw + 200, the bounded one raw + LOOP_ROOM, and some moves stay.
        assert!(n > 2 * raw && n < 4 * raw + 200 + LOOP_ROOM, "{raw} -> {n}");
        assert!(f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(1), .. }))));
    }

    /// A small driver's loop takes in the one `#[inline(always)]` body it runs, too large for its
    /// room: one copy, and no plain body of that size.
    #[test]
    fn a_small_loop_takes_in_its_forced_step() {
        let build = |attrs: u8, sites: usize, work: usize, opt: &str| {
            let mut opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
            opts.opt.push(opt.into());
            let snap = vec![(1, worker(work, true, None), attrs)];
            let (f, inlined) = optimize_cache_target(&opts, 0, "caller", caller(&[1], sites, true), None, false, None, &snap).unwrap();
            (inlined == [1], calls_slot(&f, 1))
        };
        assert_eq!(build(opt::ATTR_ALWAYS, 1, 480, ""), (true, false));
        assert_eq!(build(opt::ATTR_ALWAYS, 1, 480, "-alwaysloop"), (false, true));
        // (one of the two)
        assert_eq!(build(opt::ATTR_ALWAYS, 2, 480, ""), (true, true));
        assert_eq!(build(opt::ATTR_ALWAYS, 1, 700, ""), (false, true));
        assert_eq!(build(0, 1, 480, ""), (false, true));
        // the calls the step came with have the rest of its allowance
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        let snap = vec![(1, worker(250, true, Some(2)), opt::ATTR_ALWAYS), (2, worker(120, true, None), opt::ATTR_HINT)];
        let (f, inlined) = optimize_cache_target(&opts, 0, "caller", caller(&[1], 1, true), None, false, None, &snap).unwrap();
        assert_eq!((inlined, calls_slot(&f, 1), calls_slot(&f, 2)), (vec![1, 2], false, false));
    }

    /// `body` with the compares of a `match` over `arms` constants of its last parameter.
    fn matching(body: &Func, arms: i64) -> Func {
        use relax_backend::rir::{Cls, Cond, IOp, Inst, I64};
        let mut f = body.clone();
        let (x, op, hit) = (f.params[0].vreg, f.params.last().unwrap().vreg, f.vreg(Cls::I));
        for k in 0..arms {
            f.blocks.at_mut(0).insert(0, Inst::IBin(IOp::Add, I64, x, x, hit), 0);
            f.blocks.at_mut(0).insert(0, Inst::ICmpI(Cond::Eq, false, hit, op, k), 0);
        }
        f
    }

    /// ... and an explicit `#[inline]` dispatch body, called at one site of a loop that has none itself.
    #[test]
    fn a_loop_takes_in_its_one_inline_dispatch() {
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        let copied = |attrs: u8, sites: usize, looped: bool, work: usize, arms: i64, own: i64| {
            let snap = vec![(1, Arc::new(matching(&worker(work, true, None), arms)), attrs)];
            optimize_cache_target(&opts, 0, "caller", matching(&caller(&[1], sites, looped), own), None, false, None, &snap).unwrap().1 == [1]
        };
        let hinted = opt::ATTR_HINT | opt::ATTR_SRC_HINT;
        assert!(copied(hinted, 1, true, 480, 40, 0));
        assert!(!copied(hinted, 1, true, 480, 8, 0), "no dispatch");
        assert!(!copied(hinted, 1, true, 480, 40, 40), "one arm of the loop's own dispatch");
        assert!(!copied(opt::ATTR_HINT, 1, true, 480, 40, 0), "only as written in the source");
        assert!(!copied(hinted, 2, true, 480, 40, 0), "two copies");
        assert!(!copied(hinted, 1, false, 480, 40, 0), "outside loops");
        assert!(!copied(hinted, 1, true, 700, 40, 0), "past the allowance");
        let mut wide = matching(&worker(480, true, None), 40);
        while wide.vregs.len() < 1150 { wide.vreg(relax_backend::rir::Cls::I); }
        let snap = vec![(1, Arc::new(wide), hinted)];
        assert!(optimize_cache_target(&opts, 0, "caller", caller(&[1], 1, true), None, false, None, &snap).unwrap().1.is_empty(), "too many registers");
    }

    /// Outside loops a bounded build takes a callee up to its limit; in a loop, what a full one takes.
    #[test]
    fn a_bounded_build_inlines_by_loop_depth() {
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        let limit = relax_session::aot::STRAIGHT;
        let copied = |work: usize, attrs: u8, looped: bool, straight: Option<usize>| {
            let snap = vec![(1, worker(work, false, None), attrs)];
            optimize_cache_target(&opts, 0, "caller", caller(&[1], 1, looped), None, false, straight, &snap).unwrap().1 == [1]
        };
        assert!(copied(limit / 2, 0, false, Some(limit)));
        assert!(!copied(3 * limit, 0, false, Some(limit)));
        assert!(copied(3 * limit, 0, true, Some(limit)), "a loop's callee");
        assert!(copied(3 * limit, opt::ATTR_ALWAYS, false, Some(limit)), "a forced callee");
        assert!(copied(3 * limit, 0, false, None), "a full build");
    }

    /// A reload is certified against the bodies copied and the unwind answers read. Nothing else of
    /// a callee that stayed a call may reach the code, however deep the snapshot offered it.
    #[test]
    fn precompile_reads_only_certified_facts_of_kept_callees() {
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        let small = worker(4, false, Some(3));
        let build = |kept: Arc<Func>| {
            let snap = vec![(1, small.clone(), 0), (2, kept.clone(), 0), (3, kept, 0)];
            let (f, inlined) = optimize_cache_target(&opts, 0, "caller", caller(&[1, 2], 1, true), None, false, None, &snap).unwrap();
            assert_eq!(inlined, [1], "the wrapper alone is copied");
            for id in [2, 3] { assert!(calls_slot(&f, id)); }
            f
        };
        let (pure, writes, unwinds) = (build(worker(700, false, None)), build(worker(900, true, None)), build(worker(700, false, Some(9))));
        assert_eq!(pure.dump(), writes.dump());
        assert_eq!(pure.aux().nounwind_inputs, writes.aux().nounwind_inputs);
        assert_eq!(pure.aux().nounwind_inputs, [(2, true), (3, true)]);
        assert!(unwinds.aux().nounwind_inputs.iter().any(|x| !x.1), "the unwinding answer is certified");
    }

    /// One build's dump: its code, frame, RIR, offset map (each emitted instruction's source
    /// position: the last one at or before its offset) and emitted RIR, under its kind's suffix.
    #[test]
    fn dump_o3_writes_one_file_set_per_kind() {
        use relax_backend::rir::{Cls, Compiled, IrFeature, Term};
        let mut f = Func::new("dumped".into(), 0);
        let x = f.vreg(Cls::I);
        f.params.push(x.into());
        f.push_ret(Cls::I);
        f.block();
        f.blocks[0].term = Term::Ret1(x);
        let c = Compiled { used_features: IrFeature::CoreAbi.bit(), code: vec![1, 2, 3, 4, 5, 6, 7, 8, 9], text_len: 8,
            pc_map: vec![(0, 7), (4, 9)], frame_size: 32, alloc_sig: 0, relocs: vec![], part_calls: vec![],
            rir_map: vec![(0, 0, 0), (6, 0, u32::MAX)], rir_emitted: "emitted".into() };
        let dir = std::env::temp_dir().join(format!("relax-dump-o3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("relax_dump_dumped").display().to_string();
        for kind in ["pre", "t1"] {
            dump_o3(&base, kind, &f, &c, &|pos| format!("L{pos}"));
            let read = |ext: &str| std::fs::read(format!("{base}.{kind}.{ext}")).unwrap();
            assert_eq!(read("bin"), c.code[..8]);
            assert!(String::from_utf8(read("frame")).unwrap().starts_with("frame 32 slot-area "));
            assert_eq!(read("rir"), f.dump().into_bytes());
            assert_eq!(read("map"), b"0\t0\t0\tL7\n6\t0\t-\tL9\n");
            assert_eq!(read("emit.rir"), b"emitted");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_inlining_is_held_to_the_frame_caps() {
        // core::array::from_fn::<[u8; 4096], 80, _> keeps a 320 KiB result in its own frame.
        for recursive in [false, true] {
            assert!(frame_fits(320 << 10, recursive, false));
        }
        assert!(frame_fits(TIER1_CACHE_FRAME_MAX_FLAT, false, true));
        assert!(!frame_fits(TIER1_CACHE_FRAME_MAX_FLAT + 1, false, true));
        assert!(frame_fits(TIER1_CACHE_FRAME_MAX, true, true));
        assert!(!frame_fits(TIER1_CACHE_FRAME_MAX + 1, true, true));
    }

    fn test_cfg() -> UpgradeLimits {
        UpgradeLimits { min_free_ram_bytes: 0, max_code_bytes: 16 << 20 }
    }

    fn arm_baseline_env(up: *mut Unit, cfg: UpgradeLimits) {
        FIRST_PRESENT_NS.store(0, Ordering::Release);
        FIRST_PRESENT.store(true, Ordering::Release);
        DEMAND_LAST.store(0, Ordering::SeqCst);
        DEMAND_COMPILES.store(0, Ordering::SeqCst);
        PATCH_OPEN.store(false, Ordering::SeqCst);
        RELOADING.store(0, Ordering::Release);
        TIER_UNIT.store(up, Ordering::Release);
        unsafe { UNIT = up };
        set_upgrade_limits(cfg);
    }

    fn compile_fn(up: *mut Unit, id: u32) -> u64 {
        let _ = unsafe { compile_slot(up, id) };
        owner::call(owner::Class::Program, || unsafe { (&*up).fns[id as usize].code })
    }

    fn call_io(up: *mut Unit, id: u32, mut io: [u64; 3]) -> [u64; 3] {
        let entry = owner::call(owner::Class::Program, || unsafe { (*up).entry(id) });
        unsafe { call_jit(up, entry, &mut io as *mut [u64; 3] as u64) }
            .unwrap_or_else(|p| panic!("{}", p.message));
        io
    }

    fn lease_unit(names: &[&str]) -> (Box<Unit>, u32) {
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        session.options.live = true;
        let src = "#![no_std]
            pub fn body(io: *mut [u64; 3]) { unsafe { (*io)[1] = (*io)[0] * 5 + 7; } }
            pub fn other(io: *mut [u64; 3]) { unsafe { (*io)[2] = (*io)[0] * 9 + 1; } }";
        let (prog, tcx, defs) = crate::jit::tests::program_of("lease_baseline", src, names, session);
        let mut u = Unit::new_aux(prog, tcx, 0);
        u.hydrate.mark_ready();
        let ids = owner::call(owner::Class::Program, || defs.into_iter().map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect::<Vec<_>>());
        let up = &mut *u as *mut Unit;
        for &id in &ids { assert_ne!(compile_fn(up, id), 0); }
        owner::call(owner::Class::Program, || {
            let mut cache = crate::cache::Cache::open_pool_for_unit(&u).unwrap();
            cache.mode = crate::cache::Mode::ReadOnly;
            u.set_cache(cache);
            for &id in &ids { assert!(u.fns[id as usize].meta().rir.is_some()); }
        });
        (u, ids[0])
    }

    #[test]
    fn upgrades_skip_only_the_over_budget_functions() {
        isolated_test!(upgrades_skip_only_the_over_budget_functions);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_limits",
            "#![no_std] pub fn a(x:u64)->u64{x ^ 42} pub fn b(x:u64)->u64{x ^ 43} pub fn c(x:u64)->u64{x ^ 44}",
            &["a", "b", "c"], false,
        );
        let up = &mut *u as *mut Unit;
        let (large, slow, next) = (ids[0], ids[1], ids[2]);
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);
        // Foreground builds have no callback even under UI pressure.
        set_upgrade_probes(|| true, || u64::MAX);
        let old = ids.iter().map(|&id| compile_fn(up, id)).collect::<Vec<_>>();
        assert!(old.iter().all(|&a| a != 0));
        set_upgrade_probes(|| false, || u64::MAX);
        let _compiler = crate::zone_alloc::compiler();
        let before = crate::zone_alloc::burst_stats();
        // Each probe changes the running job at its first UI check.
        set_upgrade_probes(|| {
            if let Some(mut j) = UPGRADE_JOB.get() {
                (j.burst_limit, j.pressure_limited) = (1, false);
                UPGRADE_JOB.set(Some(j));
            }
            false
        }, || u64::MAX);
        let result = unsafe { upgrade(up, large, cfg, Work::Selected) };
        assert_eq!(result, Outcome::Skipped(PathologicalReason::BurstLimit));
        let after = crate::zone_alloc::burst_stats();
        assert!(after.1 <= before.1 && after.2 <= before.2, "{before:?} -> {after:?}");
        assert_eq!(crate::zone_alloc::burst_usage(), (0, false));

        // Its elapsed time, without sleeping.
        set_upgrade_probes(|| {
            if let Some(mut j) = UPGRADE_JOB.get() {
                j.start -= Duration::from_secs(1);
                j.max_ms = 500;
                UPGRADE_JOB.set(Some(j));
            }
            false
        }, || u64::MAX);
        let timeout = unsafe { upgrade(up, slow, cfg, Work::Selected) };
        assert_eq!(timeout, Outcome::Skipped(PathologicalReason::Timeout));
        assert_eq!(prewarm_skipped_slots(up), BTreeSet::from([large, slow]));
        assert!(prewarm_skipped_slots(std::ptr::null_mut()).is_empty());

        // A budget derived from reduced headroom can grow again. Trigger its
        // real pass checkpoint without allocating a large body in the test.
        set_upgrade_probes(|| {
            if let Some(mut j) = UPGRADE_JOB.get() {
                j.burst_limit = 1;
                UPGRADE_JOB.set(Some(j));
            }
            false
        }, || 64 << 20);
        assert_eq!(unsafe { upgrade(up, next, cfg, Work::Selected) }, Outcome::Interrupted);
        assert_eq!(prewarm_skipped_slots(up), BTreeSet::from([large, slow]));
        set_upgrade_probes(|| false, || u64::MAX);

        DEMAND_COMPILES.store(1, Ordering::SeqCst);
        let interrupted = unsafe { upgrade(up, next, cfg, Work::Selected) };
        assert_eq!(interrupted, Outcome::Interrupted);
        DEMAND_COMPILES.store(0, Ordering::SeqCst);
        assert!(!unsafe { upgrade_for_prewarm(up, large, cfg, Work::Walk) });
        assert_eq!(unsafe { upgrade(up, next, cfg, Work::Selected) }, Outcome::Installed);
        owner::call(owner::Class::Program, || {
            for i in 0..2 {
                let f = &u.fns[ids[i] as usize];
                assert_eq!(f.code, old[i]);
                assert!(!f.is_o3_baseline(Ordering::Acquire));
            }
            assert!(u.fns[next as usize].is_o3_baseline(Ordering::Acquire));
        });
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn prewarm_builds_a_plain_twin_at_o3_and_relinks_it() {
        isolated_test!(prewarm_builds_a_plain_twin_at_o3_and_relinks_it, cores = 4);
        queue::stop_workers(Duration::from_secs(1));
        CHECK_FIRST.store(true, Ordering::Relaxed);
        crate::layout::set_root_crate(0);
        let dir = std::env::temp_dir().join(format!("relax-o3b-twin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let open = || {
            let mut session = crate::Session::default();
            session.options.tier1 = true;
            session.options.tyck_ahead = false;
            let (mut u, ids) = crate::jit::tests::unit_of_session("prewarm_twin", r#"
                #![no_std]
                pub fn work(io: *mut [u64; 3]) {
                    unsafe {
                        let mut n = (*io)[0];
                        let mut acc = 7u64;
                        while n > 0 { acc = acc ^ n; n -= 1; }
                        (*io)[1] = acc;
                    }
                }
            "#, &["work"], session);
            arm_baseline_env(&mut *u, test_cfg());
            let twin = owner::call(owner::Class::Program, || {
                let cache = crate::cache::tests::open_test_cache(&u, &dir);
                u.set_cache(cache);
                u.plain_twin(ids[0])
            });
            (u, twin)
        };
        let check = |u: &mut Unit, twin: u32| {
            owner::call(owner::Class::Program, || {
                let mut c = u.cache.take().unwrap();
                assert_eq!(c.slot_entry_rank(u, twin), Some(Some(7)));
                u.cache = Some(c);
                let f = &u.fns[twin as usize];
                assert!(f.is_compiled() && f.is_unverified(Ordering::Acquire) && f.alias_of().is_none());
                assert!(f.is_o3(Ordering::Acquire) && !f.is_o3_baseline(Ordering::Acquire));
                assert_eq!(SlotWord::of(&u.slots, twin).load(Ordering::Acquire), f.code);
            });
        };
        let (mut cold, twin) = open();
        let up = &mut *cold as *mut Unit;
        let (report, _) = unsafe { precompile_o3_parallel(up, &[twin], 1, &|| false, &|_| {}) }.unwrap();
        assert_eq!(report.compiled_o3, 1, "{report:?}");
        assert!(owner::call(owner::Class::Program, || unsafe { test_write_cache(up) }) > 0);
        check(&mut cold, twin);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);

        let (mut warm, twin) = open();
        let up = &mut *warm as *mut Unit;
        CODE_CACHE_EMPTY.store(false, Ordering::Relaxed);
        owner::call(owner::Class::Program, || unsafe {
            assert!(ready_code_locked(up, twin).is_some());
        });
        check(&mut warm, twin);
        assert_eq!(call_io(up, twin, [3, 0, 0])[1], 7);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(dir);
        std::mem::forget((cold, warm));
    }

    #[test]
    fn provisional_twin_restores_inline_rejection_tracking_by_base() {
        isolated_test!(provisional_twin_restores_inline_rejection_tracking_by_base);
        let (mut u, ids) = crate::jit::tests::unit_of(
            "twin_inputs", "#![no_std] pub fn caller(){} pub fn callee(){}", &["caller", "callee"], false,
        );
        let up = &mut *u as *mut Unit;
        let dir = std::env::temp_dir().join(format!("relax-o3b-deps-{}", std::process::id()));
        owner::call(owner::Class::Program, || {
            u.set_cache(crate::cache::tests::open_test_cache(&u, &dir));
            let caller = u.plain_twin(ids[0]);
            let callee = u.plain_twin(ids[1]);
            u.cache.as_mut().unwrap().note_standin_o3(caller);
            u.attach_snapshot_inlines(caller, &[callee], &[]);
            assert!(u.fns[caller as usize].is_unverified(Ordering::Acquire));
            assert!(!u.fns[caller as usize].is_o3(Ordering::Acquire));
            let registered = || UNVERIFIED_IN.lock().unwrap().contains(&(up as usize, ids[1], caller));
            assert!(registered());
            u.restore_twin_inputs(caller, &[]);
            assert!(!registered(), "a replacement with no inlinees clears the old dependency");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prewarm_excludes_active_slots_without_blocking_unrelated_upgrades() {
        isolated_test!(prewarm_excludes_active_slots_without_blocking_unrelated_upgrades);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_active",
            "#![no_std] pub fn a(x:u64)->u64{x ^ 42} pub fn b(x:u64)->u64{x ^ 43} #[cold] pub fn c(x:u64)->u64{x ^ 44}",
            &["a", "b", "c"], false,
        );
        let up = &mut *u as *mut Unit;
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);
        for &id in &ids { compile_fn(up, id); }
        TIER_ACTIVE.lock().unwrap().push(ids[1]);
        let active = TierActive(ids[1]);
        assert!(tier_pressure());
        assert!(unsafe { admitted(up, cfg, Work::Walk) });
        let (report, _) = unsafe { precompile_o3_parallel(up, &ids, 1, &|| false, &|_| {}) }.unwrap();
        assert_eq!(report.compiled_o3, 1, "{report:?}");
        assert!(u.fns[ids[0] as usize].is_o3_baseline(Ordering::Acquire));
        assert!(!u.fns[ids[1] as usize].is_o3_baseline(Ordering::Acquire));
        assert!(!u.fns[ids[2] as usize].is_o3_baseline(Ordering::Acquire));
        let selected = unsafe { prewarm_selected_o3(up, ids[1..].to_vec(), 1, &|| Ok(false)) }.unwrap();
        assert_eq!((selected.compiled_o3, selected.already_compiled), (1, 1));
        assert!(u.fns[ids[2] as usize].is_o3_baseline(Ordering::Acquire));
        assert!(!u.fns[ids[1] as usize].is_o3_baseline(Ordering::Acquire));
        drop(active);
        assert!(unsafe { upgrade_for_prewarm(up, ids[1], cfg, Work::Walk) });
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn prewarm_upgrades_installed_and_just_linked_lower_tiers_once() {
        isolated_test!(prewarm_upgrades_installed_and_just_linked_lower_tiers_once, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let dir = std::env::temp_dir().join(format!("relax-o3b-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("RELAX_CACHE_DIR", &dir);
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_walk",
            "#![no_std] pub fn a(x:u64)->u64{x ^ 42} pub fn b(x:u64)->u64{x ^ 43} pub fn c(x:u64)->u64{x ^ 44}",
            &["a", "b", "c"], false,
        );
        let [live, disk, full] = [ids[0], ids[1], ids[2]];
        let up = &mut *u as *mut Unit;
        crate::layout::set_root_crate(0);
        arm_baseline_env(up, test_cfg());
        compile_fn(up, live);
        compile_fn(up, full);
        assert!(unsafe { compile_tier1(up, full) });
        let final_code = owner::call(owner::Class::Program, || unsafe {
            test_open_cache(up);
            let (code, pc, relocs, used_features) = crate::jit::compile_fn_with_features(up, disk).unwrap();
            let u = &mut *up;
            let record = u.cache.as_ref().unwrap().defer_record_as(
                u, disk, code, relocs, pc, used_features, crate::cache::RecKind::O2, None,
            ).unwrap();
            u.defer_cache_record(record);
            // The first spill stores the body, its PC map and the crate dependency graph.
            assert_eq!(test_write_cache(up), 3);
            assert_eq!((&*up).cache.as_ref().unwrap().stats.recorded, 1);
            test_open_cache(up);
            CODE_CACHE_EMPTY.store(false, Ordering::Relaxed);
            let u = &*up;
            assert!(!u.fns[disk as usize].is_compiled());
            u.fns[live as usize].set_unverified(true, Ordering::Release);
            assert!(u.verdict_clean(live));
            u.fns[full as usize].code
        });

        let (r, reached) = unsafe { precompile_o3_parallel(up, &ids, 2, &|| false, &|_| {}) }.unwrap();
        assert_eq!(r.compiled_o3, 2, "{r:?}");
        assert_eq!(r.already_compiled, 1, "{r:?}");
        assert_eq!(reached.len(), 3);
        assert!(ids.iter().all(|id| reached.contains(id)));
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            assert_eq!(u.cache.as_ref().unwrap().stats.hits, 1);
            for id in [live, disk] {
                let f = &u.fns[id as usize];
                assert!(f.is_o3_baseline(Ordering::Acquire) && !f.is_o3(Ordering::Acquire));
                assert!(!f.is_unverified(Ordering::Acquire));
            }
            assert_eq!(u.fns[full as usize].code, final_code);
            assert!(u.fns[full as usize].is_o3(Ordering::Acquire));
            assert_eq!(test_write_cache(up), 4, "two upgrades and their PC maps");
            assert_eq!((&*up).cache.as_ref().unwrap().stats.recorded, 2);
        });
        let (again, _) = unsafe { precompile_o3_parallel(up, &ids, 1, &|| false, &|_| {}) }.unwrap();
        assert_eq!(again.compiled_o3, 0);
        assert_eq!(again.already_compiled, 3);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        std::mem::forget(u);
    }

    #[test]
    fn prewarm_rebuilds_linked_generated_code_and_marks_none() {
        isolated_test!(prewarm_rebuilds_linked_generated_code_and_marks_none, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_generated",
            "#![no_std] pub struct Wrap(pub u64); pub fn write(out: &mut u64) { *out = 0x1234; }",
            &["Wrap", "write"], false,
        );
        let up = &mut *u as *mut Unit;
        arm_baseline_env(up, test_cfg());
        let ctor = ids[0];
        let shim = owner::call(owner::Class::Program, || {
            let FnKey::Inst(d, _) = *u.fns[ids[1] as usize].key() else { unreachable!() };
            assert!(!can_upgrade(u.fns[ids[1] as usize].key(), 0, Work::Walk));
            let empty = u.fn_id(FnKey::Glue(GLUE_UNNAMED, u.tcx.tys.unit));
            assert!(!can_upgrade(u.fns[empty as usize].key(), 0, Work::Walk));
            assert!(!splits_off_owner(&u, ctor, false));
            u.fn_id(FnKey::Shim(ShimInstance { kind: ShimKind::Reify(d, None), args: vec![] }))
        });
        for id in [ctor, shim] { compile_fn(up, id); }
        owner::call(owner::Class::Program, || unsafe {
            for id in [ctor, shim] {
                assert!(splits_off_owner(&u, id, false));
                assert_eq!((*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire), 0);
                assert!(eligible(&u, id, Work::Walk, None));
                // Match a lower-tier warm link with no retained lowering.
                let f = &mut u.fns[id as usize];
                f.meta_mut().rir = None;
                f.meta_mut().normal_rir = None;
                f.meta_mut().lowering = None;
            }
        });
        let (report, _) = unsafe { precompile_o3_parallel(up, &[ctor, shim], 2, &|| false, &|_| {}) }.unwrap();
        let entry = owner::call(owner::Class::Program, || unsafe {
            for id in [ctor, shim] {
                let f = &u.fns[id as usize];
                assert!(f.is_o3_baseline(Ordering::Acquire), "{} {report:?}", f.name());
                assert_eq!((*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire), 0);
                assert_eq!(SlotWord::of(&u.slots, id).load(Ordering::Acquire), f.code);
            }
            u.entry(shim)
        });
        let mut out = 0u64;
        unsafe { call_jit(up, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(out, 0x1234);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn lease_baseline_upgrades_only_its_own_dispatch_and_retires() {
        use LeaseUpgrade::Complete;
        isolated_test!(lease_baseline_upgrades_only_its_own_dispatch_and_retires);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let (mut resident, ids) = crate::jit::tests::unit_of("resident_baseline",
            "#![no_std] pub fn body(io: *mut [u64; 3]) { unsafe { (*io)[1] = (*io)[0] + 1; } }", &["body"], false);
        let main = &mut *resident as *mut Unit;
        arm_baseline_env(main, test_cfg());
        let main_code = compile_fn(main, ids[0]);
        let (mut u, id) = lease_unit(&["body"]);
        assert_eq!(id, ids[0]);
        let up = &mut *u as *mut Unit;
        let before = u.fns[id as usize].code;
        let weak = Arc::downgrade(&u.domain_load);
        let counts = o3_baseline_counts();
        let bytes = O3B_CODE_BYTES.load(Ordering::Relaxed);
        let pushes = TIER_PUSHES.load(Ordering::Relaxed);
        let shared = crate::run::PREP_SHARED_BYTES.load(Ordering::Relaxed);
        owner::call(owner::Class::Program, || {
            u.retier(id);
            u.retier_fix(id);
            assert!(u.retiers.is_empty());
        });
        assert_eq!(call_io(up, id, [4, 0, 0])[1], 27);
        // SAFETY: this test pins both units across all calls and retirement.
        unsafe {
            assert_eq!(upgrade_lease(main, || false), Complete(0));
            assert_eq!(upgrade_lease(up, || false), Complete(1));
            assert_eq!(upgrade_lease(up, || false), Complete(0));
            assert_eq!((*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire), 0);
            assert_eq!((*tier_rec(&u.slots, id).add(5)).load(Ordering::Acquire) & RETIER_FIX, 0);
        }
        assert_eq!(call_io(up, id, [8, 0, 0])[1], 47);
        assert_ne!(u.fns[id as usize].code, before);
        assert!(u.fns[id as usize].is_o3_baseline(Ordering::Acquire));
        assert!(u.stats.tier1_code_bytes > 0 && u.pending_cache_records.is_empty());
        assert_eq!(TIER_UNIT.load(Ordering::Acquire), main);
        assert_eq!(TIER_PUSHES.load(Ordering::Relaxed), pushes);
        assert_eq!(O3B_CODE_BYTES.load(Ordering::Relaxed), bytes);
        assert_eq!(o3_baseline_counts(), counts);
        assert_eq!(crate::run::PREP_SHARED_BYTES.load(Ordering::Relaxed), shared);
        assert_eq!(resident.fns[id as usize].code, main_code);
        assert!(!resident.fns[id as usize].is_o3_baseline(Ordering::Acquire));
        // SAFETY: the last worker returned and the test owns the only unit pin.
        unsafe { retire_unit(up); }
        drop(u);
        assert!(weak.upgrade().is_none());
        assert_eq!(call_io(main, id, [8, 0, 0])[1], 9);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }

    /// CodeDB has no signature for the lease's function and never will: the answer the owner
    /// gave before the build still holds when the build is installed.
    #[test]
    fn lease_baseline_installs_a_body_whose_signature_stays_unread() {
        use crate::tcx::FnSigT;
        use relax_types::{codedb_front::FrontDefinition, codedb_types::*, instance::Instance, types::{variance::GenericIndices, TyId, Types}};
        struct Nothing;
        impl TypesCodeDbReader for Nothing {
            type Definition = FrontDefinition;
            fn universe(&self) -> CandidateUniverse { CandidateUniverse { root: [0; 32], declarations: 1 } }
            fn trait_header(&self, _: DefId) -> Result<(bool, GenericIndices), ReadError> { Err(ReadError::Unavailable) }
            fn definition(&self, _: DefId) -> Result<Option<FrontDefinition>, ReadError> { Ok(None) }
            fn type_of(&self, _: &Types, _: DefId) -> Result<Option<TyId>, ReadError> { Ok(None) }
            fn fn_sig(&self, _: &Types, _: DefId) -> Result<Option<Arc<FnSigT>>, ReadError> { Ok(None) }
            fn generic_provenance(&self, _: &Types, _: &Instance) -> Result<Option<Arc<GenericProvenance>>, ReadError> { Ok(None) }
            fn dependent_instances(&self, _: &Types, _: DefId) -> Result<Arc<[Instance]>, ReadError> { Ok(Arc::from([])) }
            fn candidates(&self, _: &Types, _: CandidateQuery) -> Result<Arc<[ImplCandidate]>, ReadError> { Ok(Arc::from([])) }
        }
        isolated_test!(lease_baseline_installs_a_body_whose_signature_stays_unread);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        arm_baseline_env(std::ptr::null_mut(), test_cfg());
        let (mut u, id) = lease_unit(&["body"]);
        let FnKey::Inst(d, _) = *u.fns[id as usize].key() else { panic!("no instance") };
        owner::call(owner::Class::Program, || {
            u.tcx.invalidate_check(&[d]);
            u.tcx.attach_codedb(Arc::new(Nothing));
        });
        assert_eq!(candidate(&u, id, Work::Lease), None);
        // SAFETY: nothing else uses the unit yet.
        assert_eq!([None, Some(true), Some(false)].map(|known| unsafe { eligible(&u, id, Work::Lease, known) }), [true, true, false]);
        let up = &mut *u as *mut Unit;
        // SAFETY: this test pins the auxiliary unit through the pass and its retirement.
        unsafe {
            assert_eq!(upgrade_lease(up, || false), LeaseUpgrade::Complete(1));
            assert!(u.fns[id as usize].is_o3_baseline(Ordering::Acquire));
            assert_eq!(candidate(&u, id, Work::Lease), Some(false), "it has its O3 code");
            retire_unit(up);
        }
    }

    #[test]
    fn lease_baseline_reports_interruption_after_a_partial_install() {
        use LeaseUpgrade::{Complete, Interrupted};
        isolated_test!(lease_baseline_reports_interruption_after_a_partial_install);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        arm_baseline_env(std::ptr::null_mut(), test_cfg());
        let (mut u, first) = lease_unit(&["body", "other"]);
        let up = &mut *u as *mut Unit;
        let built = Cell::new(false);
        // SAFETY: this test pins the auxiliary unit through both passes.
        unsafe {
            assert_eq!(upgrade_lease(up, || UPGRADE_JOB.get().is_some() && built.replace(true)), Interrupted(1));
            assert!(u.fns[first as usize].is_o3_baseline(Ordering::Acquire));
            assert_eq!(upgrade_lease(up, || false), Complete(1));
            assert_eq!(upgrade_lease(up, || false), Complete(0));
            retire_unit(up);
        }
    }

    #[test]
    fn lease_baseline_stops_for_pressure_cancellation_stale_and_provisional_inputs() {
        use LeaseUpgrade::{Complete, Interrupted};
        isolated_test!(lease_baseline_stops_for_pressure_cancellation_stale_and_provisional_inputs);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let cfg = test_cfg();
        arm_baseline_env(std::ptr::null_mut(), cfg);
        let (mut u, id) = lease_unit(&["body"]);
        let up = &mut *u as *mut Unit;
        let before = u.fns[id as usize].code;
        // SAFETY: this isolated test holds the auxiliary unit through retirement.
        unsafe {
            assert_eq!(upgrade_lease(up, || true), Interrupted(0));
            set_upgrade_probes(|| true, || u64::MAX);
            assert_eq!(upgrade_lease(up, || false), Interrupted(0));
            set_upgrade_probes(|| false, || 0);
            set_upgrade_limits(UpgradeLimits { min_free_ram_bytes: 1, ..cfg });
            assert_eq!(upgrade_lease(up, || false), Interrupted(0));
            set_upgrade_probes(|| false, || u64::MAX);
            set_upgrade_limits(UpgradeLimits { max_code_bytes: 1, ..cfg });
            assert_eq!(upgrade_lease(up, || false), Complete(0));
            set_upgrade_limits(cfg);
            let observed = Cell::new(false);
            assert_eq!(upgrade_lease(up, || {
                if UPGRADE_JOB.get().is_none() { return false; }
                observed.set(true);
                true
            }), Interrupted(0));
            assert!(observed.replace(false) && UPGRADE_JOB.get().is_none());
            assert_eq!(upgrade_lease(up, || {
                if UPGRADE_JOB.get().is_some() && !observed.replace(true) { bump_patch_epoch(); }
                false
            }), Complete(0));
            assert!(observed.get());
            owner::call(owner::Class::Program, || {
                let rir = u.fns[id as usize].meta_mut().rir.as_mut().unwrap();
                Arc::make_mut(rir).aux_mut().pending.push(id);
            });
            assert_eq!(upgrade_lease(up, || false), Complete(0));
            assert_eq!(u.fns[id as usize].code, before);
            assert_eq!(u.stats.tier1_code_bytes, 0);
            assert!(u.pending_cache_records.is_empty());
            retire_unit(up);
        }
    }

    #[test]
    fn upgrades_skip_busy_slots_and_never_retier_callers() {
        isolated_test!(upgrades_skip_busy_slots_and_never_retier_callers);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let src = r#"#![no_std]
#[inline(never)]
pub fn opaque_sink(x: u64) -> u64 { x ^ 0x55aa }
pub fn safe_leaf(x: u64) -> u64 { let mut a = opaque_sink(x); let mut k = 0; while k < 3 { a = ((a & 0x0fff_ffff) * 3) + k + 7; k += 1; } opaque_sink(a) }
pub fn queued_callee(x: u64) -> u64 { let mut a = opaque_sink(x); let mut k = 0; while k < 3 { a = ((a & 0x0fff_ffff) * 7) + k + 13; k += 1; } opaque_sink(a) }
pub fn active_callee(x: u64) -> u64 { let mut a = opaque_sink(x); let mut k = 0; while k < 3 { a = ((a & 0x0fff_ffff) * 11) + k + 17; k += 1; } opaque_sink(a) }
pub fn unverified_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 1 }
pub fn patched_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 2 }
pub fn o3_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 3 }
pub fn o3b_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 4 }
pub fn building_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 5 }
pub fn inflight_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 6 }
pub fn alias_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 7 }
pub fn queue_o3_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 8 }
#[inline(never)]
pub fn caller_mix(n: u64) -> u64 {
    let mut t = 0u64;
    let mut i = 0u64;
    while i < n {
        t = (t & 0x0fff_ffff) + safe_leaf(i) + queued_callee(i) + active_callee(i);
        i += 1;
    }
    t
}
"#;
        let names = [
            "safe_leaf", "queued_callee", "active_callee",
            "unverified_fn", "patched_fn", "o3_fn", "o3b_fn",
            "building_fn", "inflight_fn", "alias_fn", "queue_o3_fn", "caller_mix",
        ];
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_skip", src, &names, false);
        let up = &mut *u as *mut Unit;
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);

        for &id in &ids {
            compile_fn(up, id);
        }
        let [
            safe_leaf, queued_callee, active_callee,
            unverified_fn, patched_fn, o3_fn, o3b_fn,
            building_fn, inflight_fn, alias_fn, queue_o3_fn, caller_mix,
        ] = [
            ids[0], ids[1], ids[2], ids[3], ids[4], ids[5], ids[6], ids[7],
            ids[8], ids[9], ids[10], ids[11],
        ];

        // Configure each exclusion state and verify both eligible() and safe_callee().
        let sentinel_user = safe_leaf;
        let retiers_before = owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            (*tier_rec(&u.slots, queued_callee).add(3)).store(T_QUEUED, Ordering::SeqCst);
            TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).push(active_callee);
            u.fns[unverified_fn as usize].set_unverified(true, Ordering::Release);
            u.fns[patched_fn as usize].set_patched(true, Ordering::Release);
            u.fns[o3_fn as usize].set_o3(true, Ordering::Release);
            u.fns[o3b_fn as usize].set_o3_baseline(true, Ordering::Release);
            u.fns[building_fn as usize].set_building(true);
            u.fns[inflight_fn as usize].set_inflight(true, Ordering::Release);
            u.fns[alias_fn as usize].set_alias_of(Some(safe_leaf));
            queue::push(queue::Job::O3((queue_o3_fn, Q_MARKED, wall_ns())), wall_ns());

            for &(bad, label) in &[
                (queued_callee, "T_QUEUED"),
                (active_callee, "TIER_ACTIVE"),
                (unverified_fn, "unverified"),
                (o3_fn, "f.o3"),
                (o3b_fn, "f.o3_baseline"),
                (building_fn, "f.building"),
                (inflight_fn, "f.inflight"),
                (alias_fn, "f.alias_of"),
                (queue_o3_fn, "queue::has_o3"),
            ] {
                assert!(!eligible(u, bad, Work::Selected, None), "eligible() must skip {label}");
            }
            assert!(eligible(u, caller_mix, Work::Selected, None), "caller_mix must be eligible");

            assert!(safe_callee(u, safe_leaf), "safe_leaf must be inline-safe");
            for &(bad, label) in &[
                (queued_callee, "T_QUEUED"),
                (active_callee, "TIER_ACTIVE"),
                (unverified_fn, "unverified"),
                (patched_fn, "patched"),
                (queue_o3_fn, "queue::has_o3"),
            ] {
                assert!(!safe_callee(u, bad), "safe_callee() must forbid inlining {label}");
            }

            // Clear queue_o3_fn and TIER_ACTIVE so admitted() is true. queued_callee stays T_QUEUED:
            // the build itself must leave it a call.
            queue::retain(|_| false);
            TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).retain(|&x| x != active_callee);

            u.kept_users.entry(caller_mix).or_default().push(sentinel_user);
            u.stats.tier1_retier
        });

        assert_eq!(unsafe { upgrade(up, caller_mix, cfg, Work::Selected) }, Outcome::Installed, "an upgrade compiles caller_mix");

        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let inlined = u.direct_inlined_deps(caller_mix);
            assert!(!inlined.contains(&queued_callee), "must never inline T_QUEUED callee");
            assert_eq!(u.stats.tier1_retier, retiers_before, "an upgrade must never call retier");
            assert_eq!(
                u.kept_users.get(&caller_mix).map(Vec::as_slice),
                Some(&[sentinel_user][..]),
                "an upgrade must never drain kept_users"
            );
        });

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn upgrade_cache_rank_replaces_o2_never_o3() {
        isolated_test!(upgrade_cache_rank_replaces_o2_never_o3);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let dir = std::env::temp_dir().join(format!("relax-o3b-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("RELAX_CACHE_DIR", &dir);

        let src = r#"#![no_std]
#[inline(never)]
pub fn f_o1(n: u64) -> u64 {
    let mut a = 1u64;
    let mut i = 0u64;
    while i < n { a = ((a & 0x0fff_ffff) * 31) + i; i += 1; }
    a
}
#[inline(never)]
pub fn f_o2(n: u64) -> u64 {
    let mut a = 2u64;
    let mut i = 0u64;
    while i < n { a = ((a & 0x0fff_ffff) * 33) + i; i += 1; }
    a
}
#[inline(never)]
pub fn f_o3(n: u64) -> u64 {
    let mut a = 3u64;
    let mut i = 0u64;
    while i < n { a = ((a & 0x0fff_ffff) * 37) + i; i += 1; }
    a
}
"#;
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_cache", src, &["f_o1", "f_o2", "f_o3"], false);
        let (f_o1, f_o2, f_o3) = (ids[0], ids[1], ids[2]);
        let up = &mut *u as *mut Unit;
        crate::layout::set_root_crate(0);
        owner::call(owner::Class::Program, || unsafe { test_open_cache(up) });

        let cfg = test_cfg();
        arm_baseline_env(up, cfg);

        for id in [f_o1, f_o2, f_o3] {
            compile_fn(up, id);
        }

        // Seed disk cache: f_o1 at O1 (<=3), f_o2 at O2 (5), f_o3 at full O3 (7).
        assert!(unsafe { compile_tier1(up, f_o3) }, "f_o3 reaches full O3");
        let rank_of = |slot: u32| -> Option<Option<u8>> {
            owner::call(owner::Class::Program, || unsafe {
                let u = &mut *up;
                let mut c = u.cache.take().unwrap();
                let r = c.slot_entry_rank(u, slot);
                u.cache = Some(c);
                r
            })
        };
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let bytes = vec![0x90u8; 32];
            if let Some(c) = u.cache.take() {
                let p1 = c.defer_record_as(u, f_o1, &bytes, &[], &[], 1, crate::cache::RecKind::First, None);
                let p2 = c.defer_record_as(u, f_o2, &bytes, &[], &[], 1, crate::cache::RecKind::O2, None);
                u.cache = Some(c);
                if let Some(p) = p1 { u.defer_cache_record(p); }
                if let Some(p) = p2 { u.defer_cache_record(p); }
            }
            let _ = test_write_cache(up);
            // Mark f_o1 and f_o2 as already linked warm slots to prove RecKind::O3Baseline still upgrades them.
            if let Some(c) = u.cache.as_mut() {
                c.test_mark_linked(f_o1);
                c.test_mark_linked(f_o2);
            }
        });
        assert!(rank_of(f_o1).flatten().is_some_and(|r| r <= 3), "f_o1 starts <= O1 rank: {:?}", rank_of(f_o1));
        assert_eq!(rank_of(f_o2), Some(Some(5)), "f_o2 starts at O2 rank 5");
        assert_eq!(rank_of(f_o3), Some(Some(7)), "f_o3 starts at full O3 rank 7");

        // O3Baseline upgrades both already-linked O1 (f_o1) and O2 (f_o2) slots to rank 6.
        assert_eq!(unsafe { upgrade(up, f_o1, cfg, Work::Selected) }, Outcome::Installed);
        assert_eq!(unsafe { upgrade(up, f_o2, cfg, Work::Selected) }, Outcome::Installed);
        let written = owner::call(owner::Class::Program, || unsafe { test_write_cache(up) });
        assert!(written >= 2, "both O3Baseline upgrades must persist to disk cache");
        assert_eq!(rank_of(f_o1), Some(Some(6)), "f_o1 upgraded to rank 6 (TIER_O3 | TIER_PROVISIONAL)");
        assert_eq!(rank_of(f_o2), Some(Some(6)), "f_o2 upgraded to rank 6 (TIER_O3 | TIER_PROVISIONAL)");

        // O3Baseline must NOT overwrite rank 6, O2 must NOT downgrade rank 6, and O3Baseline must NOT downgrade rank 7.
        let (w_dup, w_o2, w_o3_true, w_o3_false) = owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let bytes = vec![0x90u8; 40];
            let digest = crate::gate::of_func(u.fns[f_o2 as usize].meta().rir.as_ref().unwrap());
            let defer_o3b = |u: &mut Unit, slot: u32| {
                let c = u.cache.take().unwrap();
                let p = c.defer_record_o3_baseline(u, slot, false, &bytes, &[], &[], 1, &[], &[], digest.clone());
                u.cache = Some(c);
                if let Some(p) = p { u.defer_cache_record(p); }
                test_write_cache(u)
            };
            let w_dup = defer_o3b(u, f_o2);
            let w_o2 = {
                let c = u.cache.take().unwrap();
                let p = c.defer_record_as(u, f_o2, &bytes, &[], &[], 1, crate::cache::RecKind::O2, None);
                u.cache = Some(c);
                if let Some(p) = p { u.defer_cache_record(p); }
                test_write_cache(u)
            };
            let w_o3_true = defer_o3b(u, f_o3);
            // Even if f.o3 were transiently false against a rank-7 entry on disk, record_entry rejects rank >= 6.
            u.fns[f_o3 as usize].set_o3(false, Ordering::Relaxed);
            let w_o3_false = defer_o3b(u, f_o3);
            u.fns[f_o3 as usize].set_o3(true, Ordering::Relaxed);
            (w_dup, w_o2, w_o3_true, w_o3_false)
        });
        assert_eq!(w_dup, 0, "O3Baseline must not rewrite existing rank-6 entry");
        assert_eq!(w_o2, 0, "O2 must not downgrade rank-6 entry");
        assert_eq!(w_o3_true, 0, "O3Baseline must not overwrite f.o3 == true slot");
        assert_eq!(w_o3_false, 0, "O3Baseline must not downgrade rank-7 disk entry");
        assert_eq!(rank_of(f_o2), Some(Some(6)));
        assert_eq!(rank_of(f_o3), Some(Some(7)));

        // Full O3 (rank 7) always upgrades a rank-6 O3Baseline entry.
        assert!(unsafe { compile_tier1(up, f_o1) }, "f_o1 promotes to full O3");
        let w_full = owner::call(owner::Class::Program, || unsafe { test_write_cache(up) });
        assert!(w_full >= 1, "rank-7 full O3 must replace rank-6 O3Baseline");
        assert_eq!(rank_of(f_o1), Some(Some(7)), "f_o1 upgraded from rank 6 to rank 7");

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        std::mem::forget(u);
    }

    #[test]
    fn upgrades_bail_on_ui_busy_and_ram_floor() {
        isolated_test!(upgrades_bail_on_ui_busy_and_ram_floor);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        assert!(!enabled() && upgrade_limits().is_none(), "the host opens upgrades");

        static TEST_UI_BUSY: AtomicBool = AtomicBool::new(false);
        static TEST_FREE_RAM: AtomicU64 = AtomicU64::new(1 << 30);
        fn probe_busy() -> bool { TEST_UI_BUSY.load(Ordering::Acquire) }
        fn probe_ram() -> u64 { TEST_FREE_RAM.load(Ordering::Acquire) }

        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_bail",
            "#![no_std] pub fn work(x: u64) -> u64 { x.wrapping_mul(17).wrapping_add(3) }",
            &["work"],
            false,
        );
        let up = &mut *u as *mut Unit;
        let cfg = UpgradeLimits {
            min_free_ram_bytes: 256 << 20,
            max_code_bytes: 64 << 10,
        };
        arm_baseline_env(up, cfg);
        set_upgrade_probes(probe_busy, probe_ram);

        // Admission checks: idle + RAM ok + under cap -> admitted; busy / low RAM / code cap -> paused.
        assert!(unsafe { admitted(up, cfg, Work::Walk) }, "idle with RAM above floor must admit");
        TEST_UI_BUSY.store(true, Ordering::Release);
        assert!(!unsafe { admitted(up, cfg, Work::Walk) }, "ui_busy_probe pauses admission");
        TEST_UI_BUSY.store(false, Ordering::Release);
        TEST_FREE_RAM.store((256 << 20) - 1, Ordering::Release);
        assert!(!unsafe { admitted(up, cfg, Work::Walk) }, "RAM below floor pauses admission");
        assert_eq!(precompile_headroom(), 0);
        TEST_FREE_RAM.store(1 << 30, Ordering::Release);
        assert!(precompile_headroom() <= (1 << 30) - (256 << 20), "the host's probe bounds the machine's");
        O3B_CODE_BYTES.store(cfg.max_code_bytes, Ordering::Relaxed);
        assert!(!unsafe { admitted(up, cfg, Work::Walk) }, "O3B_CODE_BYTES >= max_code_bytes pauses admission");
        O3B_CODE_BYTES.store(0, Ordering::Relaxed);
        assert!(unsafe { admitted(up, cfg, Work::Walk) });

        // Mid-compile bail via upgrade_checkpoint() under UpgradeScope without counting O3 panics.
        let panics0 = TIER1_PANICS.load(Ordering::Relaxed);
        let opt_panics0 = O3_OPT_PANICS[0].load(Ordering::Relaxed);
        {
            let _scope = UpgradeScope::enter(up as usize, Work::Selected, cfg);
            assert_eq!(O3B_ACTIVE.load(Ordering::Relaxed), 1);
            // Idle: no bail.
            assert!(std::panic::catch_unwind(upgrade_checkpoint).is_ok());

            // ui_busy triggers immediate UpgradeBail.
            TEST_UI_BUSY.store(true, Ordering::Release);
            let err = std::panic::catch_unwind(upgrade_checkpoint).unwrap_err();
            assert_eq!(err.downcast_ref::<UpgradeBail>(), Some(&UpgradeBail::Transient));
            TEST_UI_BUSY.store(false, Ordering::Release);

            // Demand compile triggers immediate UpgradeBail.
            DEMAND_COMPILES.store(1, Ordering::SeqCst);
            let err = std::panic::catch_unwind(upgrade_checkpoint).unwrap_err();
            assert_eq!(err.downcast_ref::<UpgradeBail>(), Some(&UpgradeBail::Transient));
            DEMAND_COMPILES.store(0, Ordering::SeqCst);

            // RAM floor breach triggers immediate UpgradeBail.
            TEST_FREE_RAM.store(64 << 20, Ordering::Release);
            let err = std::panic::catch_unwind(upgrade_checkpoint).unwrap_err();
            assert_eq!(err.downcast_ref::<UpgradeBail>(), Some(&UpgradeBail::Transient));
            {
                let _compiler = crate::zone_alloc::compiler();
                let _passes = crate::zone_alloc::watch_passes(2 * BURST_FLOOR, upgrade_checkpoint);
                let _arena = crate::zone_alloc::job("O3Baseline", true);
                let bytes = std::hint::black_box(Vec::<u8>::with_capacity(BURST_FLOOR));
                let err = std::panic::catch_unwind(crate::zone_alloc::pass_checkpoint).unwrap_err();
                assert!(matches!(err.downcast_ref::<UpgradeBail>(),
                    Some(UpgradeBail::Pathological { reason: PathologicalReason::RamFloor, .. })));
                drop(bytes);
            }
            TEST_FREE_RAM.store(1 << 30, Ordering::Release);

            // optimize_tree_panicked re-throws UpgradeBail without bumping panic counters.
            let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = optimize_tree_panicked(up, ids[0], Box::new(UpgradeBail::Transient));
            }))
            .unwrap_err();
            assert!(err.is::<UpgradeBail>(), "optimize_tree_panicked must propagate UpgradeBail");
        }
        assert_eq!(O3B_ACTIVE.load(Ordering::Relaxed), 0);
        assert_eq!(TIER1_PANICS.load(Ordering::Relaxed), panics0, "UpgradeBail must not increment TIER1_PANICS");
        assert_eq!(O3_OPT_PANICS[0].load(Ordering::Relaxed), opt_panics0, "UpgradeBail must not increment O3_OPT_PANICS");

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }
}
