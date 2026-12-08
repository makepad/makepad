//! Idle upgrades use their own workers and never enter the profiled O3 queue.
use super::*;
use relax_backend::rir::{Callee, Func, Inst};
use relax_codegen::opt::{self, OptCfg};
use std::cell::Cell;
use std::sync::{Arc, atomic::AtomicPtr};
use std::time::Duration;
use relax_session::sync::{Mutex, Condvar};

#[derive(Clone, Copy, Debug)]
pub struct O3BaselineConfig {
    pub enabled: bool,
    pub workers: usize,
    pub start_delay_ns: u64,
    pub demand_quiet_ns: u64,
    pub min_free_ram_bytes: u64,
    pub max_code_bytes: u64,
    pub min_o1_code_len: u32,
    pub max_o1_code_len: u32,
    pub reclaim_every: u32,
}

impl Default for O3BaselineConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            workers: if makepad_cpu_budget::machine_cores() >= 8 { 2 } else { 1 },
            start_delay_ns: 5_000_000_000,
            demand_quiet_ns: 1_000_000_000,
            min_free_ram_bytes: 256 << 20,
            max_code_bytes: if crate::stack::physical_memory() as u64 <= 2 << 30 { 32 << 20 } else { 64 << 20 },
            min_o1_code_len: 49,
            max_o1_code_len: 64 << 10,
            reclaim_every: 32,
        }
    }
}

const O3_BASELINE_INLINE_CAP: usize = 32;
const RETRY_DELAY: Duration = Duration::from_millis(500);
static ENABLED: AtomicBool = AtomicBool::new(false);
static MIN_FREE_RAM: AtomicU64 = AtomicU64::new(256 << 20);
static UI_BUSY: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());
static FREE_RAM: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());
static O3_BASELINE_INSTALLED: AtomicU32 = AtomicU32::new(0);
static O3_BASELINE_ELIGIBLE: AtomicU32 = AtomicU32::new(0);
static O3B_ACTIVE: AtomicU8 = AtomicU8::new(0);
static O3B_CODE_BYTES: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Sweep {
    cfg: Option<O3BaselineConfig>,
    generation: u64,
    scanned_at: Option<u64>,
    scanning: bool,
    slots: Vec<u32>,
    workers: usize,
    reclaim: Vec<u32>,
}
static SWEEP: Mutex<Sweep> = Mutex::new(Sweep {
    cfg: None, generation: 0, scanned_at: None, scanning: false,
    slots: Vec::new(), workers: 0, reclaim: Vec::new(),
});
static WAKE: Condvar = Condvar::new();
thread_local! {
    static IN_O3_BASELINE: Cell<bool> = const { Cell::new(false) };
    static WORKER_UNIT: Cell<usize> = const { Cell::new(0) };
}
pub(super) struct O3BaselineBail;

pub fn set_o3_baseline_config(cfg: O3BaselineConfig) {
    let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    s.cfg = Some(cfg);
    s.generation = s.generation.wrapping_add(1);
    s.scanned_at = None;
    s.slots.clear();
    MIN_FREE_RAM.store(cfg.min_free_ram_bytes, Ordering::Relaxed);
    ENABLED.store(cfg.enabled, Ordering::Release);
    WAKE.notify_all();
}

pub fn set_o3_baseline_probes(ui_busy: fn() -> bool, free_ram_bytes: fn() -> u64) {
    UI_BUSY.store(ui_busy as *mut (), Ordering::Release);
    FREE_RAM.store(free_ram_bytes as *mut (), Ordering::Release);
    wake();
}

pub fn o3_baseline_counts() -> (u32, u32, u8) {
    (O3_BASELINE_INSTALLED.load(Ordering::Relaxed), O3_BASELINE_ELIGIBLE.load(Ordering::Relaxed),
     O3B_ACTIVE.load(Ordering::Relaxed))
}

fn wake() {
    // Share the predicate mutex so run end cannot fall between a check and its wait.
    let _guard = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    WAKE.notify_all();
}

fn busy() -> bool {
    let p = UI_BUSY.load(Ordering::Acquire);
    !p.is_null() && unsafe { std::mem::transmute::<*mut (), fn() -> bool>(p)() }
}

fn free_ram() -> u64 {
    let p = FREE_RAM.load(Ordering::Acquire);
    if p.is_null() { u64::MAX } else { unsafe { std::mem::transmute::<*mut (), fn() -> u64>(p)() } }
}

fn stopped(up: *mut Unit) -> bool {
    !ENABLED.load(Ordering::Acquire) || up.is_null() || TIER_UNIT.load(Ordering::Acquire) != up
        || SPEC_STOP.load(Ordering::Acquire) || TIER_STOP.load(Ordering::Acquire)
        || crate::preempt::is_stopped() || crate::run_threads::ending() || owner::exit_tid() != 0
}

unsafe fn admitted(up: *mut Unit, cfg: O3BaselineConfig) -> bool {
    let now = wall_ns();
    !stopped(up) && FIRST_PRESENT.load(Ordering::Acquire)
        && now.saturating_sub(FIRST_PRESENT_NS.load(Ordering::Acquire)) >= cfg.start_delay_ns
        && DEMAND_COMPILES.load(Ordering::SeqCst) == 0
        && now.saturating_sub(DEMAND_LAST.load(Ordering::SeqCst)) >= cfg.demand_quiet_ns
        && crate::postframe::ui_idle_ns() >= cfg.demand_quiet_ns && !busy()
        && !PATCH_OPEN.load(Ordering::SeqCst) && RELOADING.load(Ordering::Acquire) == 0
        && queue::counts()[2] == 0 && queue::running()[2] == 0
        && TIER_INBOX.is_empty() && TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
        && queue::o2_non_verified_pending() == 0 && !pgo_counting() && !settle_rebuild::running()
        && !(*up).lean_now() && free_ram() >= cfg.min_free_ram_bytes
        && O3B_CODE_BYTES.load(Ordering::Relaxed) < cfg.max_code_bytes
}

pub(super) fn checkpoint() {
    if IN_O3_BASELINE.get() {
        let up = TIER_UNIT.load(Ordering::Acquire);
        let worker_unit = WORKER_UNIT.get();
        let unit_stopped = !ENABLED.load(Ordering::Acquire)
            || (worker_unit != 0 && up as usize != worker_unit)
            || SPEC_STOP.load(Ordering::Acquire)
            || TIER_STOP.load(Ordering::Acquire)
            || crate::preempt::is_stopped()
            || crate::run_threads::ending()
            || owner::exit_tid() != 0;
        if unit_stopped
            || DEMAND_COMPILES.load(Ordering::SeqCst) > 0
            || PATCH_OPEN.load(Ordering::SeqCst)
            || RELOADING.load(Ordering::Acquire) != 0
            || queue::counts()[2] != 0
            || queue::running()[2] != 0
            || busy()
            || free_ram() < MIN_FREE_RAM.load(Ordering::Relaxed)
            || (!up.is_null() && unsafe { (*up).lean_now() })
        {
            std::panic::resume_unwind(Box::new(O3BaselineBail));
        }
    }
}

struct CompileScope;
impl CompileScope {
    fn enter(up: usize) -> Self {
        WORKER_UNIT.set(up);
        IN_O3_BASELINE.set(true);
        O3B_ACTIVE.fetch_add(1, Ordering::Relaxed);
        Self
    }
}
impl Drop for CompileScope {
    fn drop(&mut self) {
        IN_O3_BASELINE.set(false);
        WORKER_UNIT.set(0);
        O3B_ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

struct WorkerGuard;
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        s.workers = s.workers.saturating_sub(1);
    }
}

fn wave_due(s: &Sweep, compiled: u64) -> bool {
    s.scanned_at.is_none_or(|n| compiled.saturating_sub(n) >= 16)
}

pub(super) unsafe fn tick(up: *mut Unit) {
    if stopped(up) || !queue::takes_jobs() { return; }
    let u = &*up;
    if u.aux || u.tier1.is_none() || u.session.options.no_codegen { return; }
    let count = COMPILED_FNS.load(Ordering::Relaxed);
    let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    let Some(cfg) = s.cfg else { return };
    if s.workers < cfg.workers && !crate::run_threads::ending() {
        crate::run_threads::on_end(wake);
        while s.workers < cfg.workers {
            let k = s.workers;
            let unit = up as usize;
            if let Err(e) = crate::run_threads::spawn(&format!("run-o3-baseline-{k}"), move || worker(unit, k)) {
                eprintln!("Relax idle O3 worker: {e}");
                break;
            }
            s.workers += 1;
        }
    }
    if wave_due(&s, count) && !s.scanning { WAKE.notify_all(); }
}

fn worker(unit: usize, k: usize) {
    let _worker = WorkerGuard;
    let _z = crate::zone_alloc::compiler_thread();
    ensure_altstack();
    set_worker(true);
    makepad_cpu_budget::set_thread_idle();
    let up = unit as *mut Unit;
    loop {
        let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        if crate::run_threads::ending() || SPEC_STOP.load(Ordering::Acquire) || TIER_STOP.load(Ordering::Acquire)
            || crate::preempt::is_stopped() || owner::exit_tid() != 0 || TIER_UNIT.load(Ordering::Acquire) != up { break; }
        let count = COMPILED_FNS.load(Ordering::Relaxed);
        let Some(cfg) = s.cfg else {
            drop(WAKE.wait(s).unwrap_or_else(|e| e.into_inner()));
            continue;
        };
        if !cfg.enabled || k >= cfg.workers || s.slots.is_empty() && (s.scanning || !wave_due(&s, count)) {
            drop(WAKE.wait(s).unwrap_or_else(|e| e.into_inner()));
            continue;
        }
        let gen = s.generation;
        drop(s);
        if !unsafe { admitted(up, cfg) } {
            if !crate::run_threads::sleep(RETRY_DELAY) { break; }
            continue;
        }
        s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        if s.generation != gen { continue; }
        if let Some(id) = s.slots.pop() {
            drop(s);
            let result = {
                let _job = compile_job();
                let _scope = CompileScope::enter(unit);
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { compile(up, id, cfg) }))
            };
            match result {
                Ok(true) => unsafe { reclaim(up, id, cfg.reclaim_every) },
                Ok(false) => {}
                Err(p) if p.is::<O3BaselineBail>() => {
                    let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
                    if s.generation == gen { s.slots.push(id); }
                    drop(s);
                    if !crate::run_threads::sleep(RETRY_DELAY) { break; }
                }
                Err(_) => {}
            }
        } else if !s.scanning && wave_due(&s, count) {
            s.scanning = true;
            drop(s);
            let slots = unsafe { discover(up, cfg) };
            s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
            if gen == s.generation {
                if let Some(slots) = slots {
                    O3_BASELINE_ELIGIBLE.store(O3_BASELINE_INSTALLED.load(Ordering::Relaxed).saturating_add(slots.len() as u32), Ordering::Relaxed);
                    s.slots = slots;
                    s.scanned_at = Some(count);
                }
            }
            s.scanning = false;
            WAKE.notify_all();
        }
    }
}

fn pgo_busy(u: &Unit, id: u32) -> bool {
    u.frequency_profiles.contains_key(&id) || TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
        || queue::has_o3(u as *const Unit as usize, id)
}

unsafe fn eligible(u: &Unit, id: u32, cfg: O3BaselineConfig) -> bool {
    let f = &u.fns[id as usize];
    f.compiled && !f.o3.load(Ordering::Acquire) && !f.o3_baseline.load(Ordering::Acquire)
        && !f.unverified.load(Ordering::Acquire) && f.alias_of.is_none() && f.build_err.is_none()
        && !f.building && !f.inflight.load(Ordering::Acquire)
        && (cfg.min_o1_code_len..=cfg.max_o1_code_len).contains(&f.code_len)
        && match f.key { FnKey::Inst(d, _) => matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn),
                         FnKey::Closure(..) => true, _ => false }
        && matches!((*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire), T_COUNTING | T_FINAL)
        && u.forward_of(id).is_none() && u.o3_allowed(id) && u.verdict_clean(id)
        && !crate::inspect::instrument::active(id) && !pgo_busy(u, id)
}

unsafe fn discover(up: *mut Unit, cfg: O3BaselineConfig) -> Option<Vec<u32>> {
    let end = owner::publish(|| (*up).fns.len() as u32);
    let mut ranked = Vec::new();
    for start in (0..end).step_by(1024) {
        if !admitted(up, cfg) { return None; }
        owner::publish(|| {
            let u = &*up;
            for id in start..start.saturating_add(1024).min(end) {
                let f = &u.fns[id as usize];
                if f.compiled && !f.o3.load(Ordering::Relaxed) && f.patch_gen == 0
                    && u.cache.as_ref().is_some_and(|c| c.standin_o3_linked.contains(&id))
                    && !f.o3_baseline.swap(true, Ordering::AcqRel) {
                    O3_BASELINE_INSTALLED.fetch_add(1, Ordering::Relaxed);
                }
                if !eligible(u, id, cfg) { continue; }
                let heat = (*tier_rec(&u.slots, id).add(9)).load(Ordering::Relaxed);
                let library = u.ahead_o3_is_std(id);
                ranked.push((if heat != 0 { 2 } else { u8::from(!library) }, heat, f.code_len, id));
            }
        });
    }
    ranked.sort_unstable();
    Some(ranked.into_iter().map(|x| x.3).collect())
}

unsafe fn reclaim(up: *mut Unit, id: u32, every: u32) {
    let ids = {
        let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        s.reclaim.push(id);
        if s.reclaim.len() < every.max(1) as usize { return; }
        std::mem::take(&mut s.reclaim)
    };
    let old = owner::publish(|| {
        let u = &mut *up;
        let active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        ids.into_iter().filter_map(|s| {
            let f = &mut u.fns[s as usize];
            (!f.building && !f.inflight.load(Ordering::Acquire) && !active.contains(&s)
                && !u.frequency_profiles.contains_key(&s)
                && (*tier_rec(&u.slots, s).add(3)).load(Ordering::Acquire) != T_QUEUED)
                .then(|| (f.rir.take(), f.normal_rir.take(), f.lowering.take()))
        }).collect::<Vec<_>>()
    });
    drop(old);
    crate::zone_alloc::compiler_hand_back_idle();
    crate::zone_alloc::burst_trim();
}

type Snap = Vec<(u32, Arc<Func>, u8)>;

fn calls(f: &Func) -> impl Iterator<Item = u32> + '_ {
    f.blocks.iter().flat_map(|b| &b.insts).filter_map(|i| match i {
        Inst::Call(Callee::Fn(c), ..) => Some(*c), _ => None,
    })
}

unsafe fn valid_callee(u: &Unit, id: u32) -> bool {
    if id as usize >= u.fns.len() { return false; }
    let f = &u.fns[id as usize];
    !f.unverified.load(Ordering::Acquire) && !f.patched.load(Ordering::Acquire) && f.build_err.is_none()
        && !matches!(f.key, FnKey::Ctfe(_) | FnKey::Plain(_) | FnKey::Sandbox(_))
}

unsafe fn safe_callee(u: &Unit, id: u32) -> bool {
    valid_callee(u, id)
        && (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) != T_QUEUED && !pgo_busy(u, id)
}

struct Take {
    root: Arc<Func>,
    epoch: u64,
    version: u32,
    cfg: OptCfg,
    env: x64::Env,
    ro: Option<relax_backend::passes::RoReader>,
    loops: Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)>,
    copy_ver: Option<(relax_backend::rir::Sym, u64)>,
}

struct Body {
    compiled: x64::Compiled,
    inlined: Vec<u32>,
    o3_inlined: Vec<u32>,
    nounwind: Vec<(u32, bool)>,
    summaries: Vec<u32>,
    digest: Arc<crate::gate::CodeDigest>,
    frame_max: u32,
}

unsafe fn compile(up: *mut Unit, id: u32, cfg: O3BaselineConfig) -> bool {
    checkpoint();
    let Some((front, needs_front, need_rir, name)) = owner::publish(|| {
        let u = &*up;
        if !eligible(u, id, cfg) { return None; }
        let f = &u.fns[id as usize];
        let missing = f.rir.is_none();
        let need_rir = missing || f.rir.as_ref().is_some_and(|r| upgradable(r));
        let needs_front = missing || (need_rir && f.lowering.is_none());
        let (needs_front, front) = refront_settled(up, id, needs_front);
        Some((front, needs_front, need_rir, f.name.clone()))
    }) else { return false };
    let _label = crate::postframe::ActiveLabelGuard::enter(1, &name);
    if need_rir {
        let _front_site = FrontSite::enter(7);
        if needs_front {
            let _ = prefront_slot(&front, id);
        }
        build_off_owner(up, &[(id, RirMode::Normal)]);
    }
    checkpoint();
    let Some(take) = owner::publish(|| {
        let u = &*up;
        if !eligible(u, id, cfg) { return None; }
        let root = u.fns[id as usize].rir.as_ref()?.clone();
        if root.plain_calls || root.naked || !root.pending.is_empty() { return None; }
        let e = &u.env;
        Some(Take {
            root, version: u.fns[id as usize].version, epoch: PATCH_EPOCH.load(Ordering::SeqCst),
            cfg: u.tier1.as_ref()?.opt, ro: u.ro_reader(), loops: loop_syms(u, id), copy_ver: copy_ver(u, id),
            env: x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume,
                opt_regs: true, syms: e.syms, sym_class: e.sym_class, near: e.near },
        })
    }) else { return false };
    let mut snap = Snap::new();
    let mut singles = HashMap::new();
    let mut seen = std::collections::HashSet::from([id]);
    let mut round = vec![(id, take.root.clone())];
    for _ in 0..2 {
        let mut next = Vec::new();
        // Inspect the immutable IR off-owner. Each publish takes at most the remaining snapshot capacity.
        let mut candidates = Vec::new();
        for (parent, rir) in &round {
            for c in calls(rir) {
                if seen.insert(c) { candidates.push((*parent, c)); }
                if candidates.len() + snap.len() == O3_BASELINE_INLINE_CAP { break; }
            }
            if candidates.len() + snap.len() == O3_BASELINE_INLINE_CAP { break; }
        }
        owner::publish(|| {
            let u = &*up;
            for (parent, c) in candidates {
                if !safe_callee(u, c) { continue; }
                let Some(r) = inline_body(&u.fns[c as usize]) else { continue };
                let Ok(attrs) = callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, c, take.cfg.inline_all, true, false) else { continue };
                if r.plain_calls || !r.pending.is_empty() || attrs & opt::ATTR_ALWAYS == 0 && opt::inst_count(r) > opt::INLINE_HINT_INSTS { continue; }
                if u.single_ref(c) && !u.recursive_fn(c) { singles.insert(c, parent); }
                next.push((c, r.clone()));
                snap.push((c, r.clone(), attrs));
            }
        });
        if next.is_empty() || snap.len() == O3_BASELINE_INLINE_CAP { break; }
        round = next;
    }
    let session = unit_session(up);
    let options = &session.options;
    let (summaries, summary_deps, _) = collect_ip_summaries(up, &ip_summary_asks(&take.root, &snap));
    let index = snap_index(&snap);
    let get = |c| index.get(&c).map(|&i| (Arc::as_ptr(&snap[i].1), snap[i].2));
    let single = |parent, c| singles.get(&c) == Some(&parent);
    let mut cfg_opt = take.cfg;
    let mut retried = false;
    let body = loop {
        checkpoint();
        let _arena = crate::zone_alloc::job("O3Baseline", session.runtime.burst_arena);
        let mut func = (*take.root).clone();
        func.copy_ver = take.copy_ver;
        func.call_summaries.clone_from(&summaries);
        let mut frequencies = |_: usize, f: &Func| (!options.no_block_freq).then(|| inline_structural_freqs(f));
        let query = crate::nounwind::QueryCx::new(&snap);
        let mut rules = [0; opt::RULE_NAMES.len()];
        let Ok((func, deps)) = query.optimize(id, func, &mut |f, nw| {
            Ok(tier1_optimize(options, f, id, &name, &snap, &get, &single, take.ro, &cfg_opt, nw,
                &mut frequencies, false, None, &mut rules))
        }) else { return false };
        if func.verify().is_err() { return false; }
        let mut o3_inlined: Vec<_> = deps.into_iter().map(|(c, _)| c).collect();
        o3_inlined.sort_unstable();
        o3_inlined.dedup();
        let mut inlined: Vec<_> = o3_inlined.iter().copied().chain(func.inl_slots.iter().copied()).collect();
        inlined.sort_unstable();
        inlined.dedup();
        let recursive = inlined.contains(&id) || calls(&func).any(|c| c == id);
        let frame_max = if recursive { TIER1_CACHE_FRAME_MAX } else { TIER1_CACHE_FRAME_MAX_FLAT };
        let cg = with_loop_counters(std::borrow::Cow::Borrowed(&func), take.loops);
        let freq = (!options.no_block_freq).then(|| inline_structural_freqs(&cg));
        let Ok(compiled) = relax_codegen::native::compile_freq(options, &cg, &take.env, freq.as_deref()) else { return false };
        if compiled.frame_size > frame_max {
            if retried || inlined.is_empty() { return false; }
            retried = true;
            cfg_opt = OptCfg { inline: false, inline_all: false, ..cfg_opt };
            continue;
        }
        let compiled = copied_out(compiled);
        let (inlined, o3_inlined, nounwind, digest) = crate::zone_alloc::copy_out(|| {
            (inlined.clone(), o3_inlined.clone(), func.nounwind_inputs.clone(), crate::gate::of_func(&func))
        });
        break Body { compiled, inlined, o3_inlined, nounwind, summaries: summary_deps, digest, frame_max };
    };
    checkpoint();
    prebuild_callees(up, &body.compiled.relocs, &[]);
    let rt = realtime_before_install(up, id, &body.compiled.relocs);
    if rt.cut { return false; }
    checkpoint();
    owner::publish(|| install_body(&mut *up, id, cfg, take.version, take.epoch, body, rt.cut))
}

struct FinalClaim<'a>(&'a AtomicU64);
impl Drop for FinalClaim<'_> {
    fn drop(&mut self) { self.0.store(T_FINAL, Ordering::SeqCst); }
}

unsafe fn install_body(u: &mut Unit, id: u32, cfg: O3BaselineConfig, version: u32, epoch: u64, body: Body, cut: bool) -> bool {
    let c = &body.compiled;
    let len = relax_backend::rir::split_unwind_info(&c.code).code_len;
    if cut || PATCH_EPOCH.load(Ordering::SeqCst) != epoch || PATCH_OPEN.load(Ordering::SeqCst)
        || RELOADING.load(Ordering::Acquire) != 0 || !admitted(u, cfg) || u.code_lean()
        || !eligible(u, id, cfg) || u.fns[id as usize].version != version
        || O3B_CODE_BYTES.load(Ordering::Relaxed).saturating_add(len as u64) > cfg.max_code_bytes
        || !body.inlined.iter().all(|&c| c == id || valid_callee(u, c))
        || !body.o3_inlined.iter().all(|&c| c == id || safe_callee(u, c))
        || !u.link_check(&c.code[..len], &c.relocs)
        || crate::invalid::group_of(u, id, 0, &body.inlined).is_some_and(|g| crate::invalid::is_dead(u, g)) {
        return false;
    }
    let rec = tier_rec(&u.slots, id);
    let st = (*rec.add(3)).load(Ordering::SeqCst);
    if !matches!(st, T_COUNTING | T_FINAL) { return false; }
    let claim = if st == T_FINAL {
        if (*rec.add(3)).compare_exchange(T_FINAL, T_REARMING, Ordering::SeqCst, Ordering::SeqCst).is_err() { return false; }
        Some(FinalClaim(&*rec.add(3)))
    } else { None };
    let old = u.fns[id as usize].code;
    let _kind = code_as(CodeKind::new(tier::O3, origin::O3_BASELINE));
    let Ok(a) = u.install(id, &c.code, &c.relocs, c.pc_map.clone(), 0) else { return false };
    if a == old { return false; }
    if claim.is_some() {
        (*rec.add(2)).store(0, Ordering::Release);
        (*rec.add(1)).store(a, Ordering::Release);
        (*rec.add(5)).update(Ordering::AcqRel, Ordering::Acquire, |v| (v & !CODE_BYTES) | u64::from(u.fns[id as usize].code_len));
        drop(claim);
    } else {
        u.rearm_counter(id, a);
    }
    note_body_deps(u, id, body.inlined.iter().copied());
    {
        let mut table = u.code.write().unwrap_or_else(|e| e.into_inner());
        table.note_inlined(a, &body.inlined);
        table.note_digest(a, Some(body.digest.clone()), crate::gate::DigestOrigin::O3);
    }
    u.fact_deps.record_inlined(id, body.inlined.iter().copied());
    u.fact_deps.record_nounwind(id, body.nounwind.iter().filter(|x| x.1).map(|x| x.0));
    u.fact_deps.record_ip_summary(id, body.summaries.iter().copied());
    note_body_deps(u, id, body.summaries.iter().copied());
    for &callee in &body.inlined {
        if callee != id { note_inlined_copy(u, callee, id); }
    }
    note_code_guard_reads(u, &c.relocs);
    u.fns[id as usize].base_code.store(false, Ordering::Relaxed);
    u.fns[id as usize].o3_baseline.store(true, Ordering::Release);
    if c.frame_size <= body.frame_max && !inspect_o3_on() {
        if let Some(record) = u.cache.as_ref().and_then(|cache| cache.defer_record_o3_baseline(
            u, id, &c.code, &c.relocs, &c.pc_map, &body.inlined, &body.nounwind, body.digest)) {
            u.defer_cache_record(record);
        }
    }
    O3B_CODE_BYTES.fetch_add(len as u64, Ordering::Relaxed);
    O3_BASELINE_INSTALLED.fetch_add(1, Ordering::Relaxed);
    true
}

pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&ENABLED, AtomicBool::new(false));
    reset(&MIN_FREE_RAM, AtomicU64::new(256 << 20));
    reset(&UI_BUSY, AtomicPtr::new(std::ptr::null_mut()));
    reset(&FREE_RAM, AtomicPtr::new(std::ptr::null_mut()));
    reset(&O3_BASELINE_INSTALLED, AtomicU32::new(0));
    reset(&O3_BASELINE_ELIGIBLE, AtomicU32::new(0));
    reset(&O3B_ACTIVE, AtomicU8::new(0));
    reset(&O3B_CODE_BYTES, AtomicU64::new(0));
    reset(&SWEEP, Mutex::new(Sweep::default()));
    reset(&WAKE, Condvar::new());
    IN_O3_BASELINE.set(false);
    WORKER_UNIT.set(0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::sync::atomic::AtomicU64;

    fn test_cfg() -> O3BaselineConfig {
        O3BaselineConfig {
            enabled: true,
            workers: 1,
            start_delay_ns: 0,
            demand_quiet_ns: 0,
            min_free_ram_bytes: 0,
            max_code_bytes: 16 << 20,
            min_o1_code_len: 1,
            max_o1_code_len: 64 << 10,
            reclaim_every: 32,
        }
    }

    fn arm_baseline_env(up: *mut Unit, cfg: O3BaselineConfig) {
        FIRST_PRESENT_NS.store(0, Ordering::Release);
        FIRST_PRESENT.store(true, Ordering::Release);
        DEMAND_LAST.store(0, Ordering::SeqCst);
        DEMAND_COMPILES.store(0, Ordering::SeqCst);
        PATCH_OPEN.store(false, Ordering::SeqCst);
        RELOADING.store(0, Ordering::Release);
        TIER_UNIT.store(up, Ordering::Release);
        unsafe { UNIT = up };
        set_o3_baseline_config(cfg);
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

    fn want_loop(n: u64, salt: u64) -> u64 {
        let mut acc = salt;
        let mut i = 0u64;
        while i < n {
            acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
            i += 1;
        }
        acc
    }

    #[test]
    fn o3_baseline_rearms_counter_and_still_promotes_to_pgo_o3() {
        isolated_test!(o3_baseline_rearms_counter_and_still_promotes_to_pgo_o3);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let src = r#"#![no_std]
#[inline(never)]
pub fn f_counting(n: u64) -> u64 {
    let mut acc = 11u64;
    let mut i = 0u64;
    while i < n {
        acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
        i += 1;
    }
    acc
}
#[inline(never)]
pub fn f_final(n: u64) -> u64 {
    let mut acc = 23u64;
    let mut i = 0u64;
    while i < n {
        acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
        i += 1;
    }
    acc
}
#[inline(never)]
pub fn f_race(n: u64) -> u64 {
    let mut acc = 37u64;
    let mut i = 0u64;
    while i < n {
        acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
        i += 1;
    }
    acc
}
#[inline(never)]
pub fn f_o2_guard(n: u64) -> u64 {
    let mut acc = 53u64;
    let mut i = 0u64;
    while i < n {
        acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
        i += 1;
    }
    acc
}
pub fn go_counting(io: *mut [u64; 3]) { unsafe { (*io)[1] = f_counting((*io)[0]); } }
pub fn go_final(io: *mut [u64; 3]) { unsafe { (*io)[1] = f_final((*io)[0]); } }
"#;
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_rearm",
            src,
            &["f_counting", "f_final", "f_race", "f_o2_guard", "go_counting", "go_final"],
            false,
        );
        let (f_counting, f_final, f_race, f_o2_guard, go_counting, go_final) =
            (ids[0], ids[1], ids[2], ids[3], ids[4], ids[5]);
        let up = &mut *u as *mut Unit;
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);

        let old_counting = compile_fn(up, f_counting);
        let old_final = compile_fn(up, f_final);
        let _old_race = compile_fn(up, f_race);
        let _old_o2 = compile_fn(up, f_o2_guard);
        assert_eq!(call_io(up, go_counting, [20, 0, 0])[1], want_loop(20, 11));

        // Part A: T_COUNTING -> O3Baseline -> re-armed count stub -> full PGO O3 promotion.
        assert!(unsafe { compile(up, f_counting, cfg) }, "O3Baseline must upgrade T_COUNTING slot");
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let f = &u.fns[f_counting as usize];
            let rec = tier_rec(&u.slots, f_counting);
            let sw = SlotWord::of(&u.slots, f_counting).load(Ordering::SeqCst);
            let stub = (*rec.add(2)).load(Ordering::Acquire);
            assert!(!f.o3.load(Ordering::Acquire), "O3Baseline must keep f.o3 == false");
            assert!(f.o3_baseline.load(Ordering::Acquire), "O3Baseline must set f.o3_baseline == true");
            assert!(!f.base_code.load(Ordering::Relaxed), "O3Baseline must clear base_code");
            assert_ne!(f.code, old_counting, "O3Baseline must install fresh code");
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING, "T_COUNTING preserved");
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), f.code, "rec[1] tracks new O3Baseline code");
            assert_ne!(stub, 0, "count stub re-emitted behind O3Baseline");
            assert_eq!(sw, stub, "SlotWord points at re-armed count stub");
        });
        assert_eq!(call_io(up, go_counting, [20, 0, 0])[1], want_loop(20, 11));
        assert!(unsafe { counted_build(up, f_counting, false) }, "O3Baseline slot still takes counted build");
        assert_eq!(call_io(up, go_counting, [20, 0, 0])[1], want_loop(20, 11));
        assert!(unsafe { compile_tier1(up, f_counting) }, "O3Baseline slot still promotes to full PGO O3");
        assert!(u.fns[f_counting as usize].o3.load(Ordering::Acquire), "PGO promotion sets f.o3 == true");
        assert_eq!(call_io(up, go_counting, [20, 0, 0])[1], want_loop(20, 11));
        // Clear the finished PGO window entry (in production `pgo_poll` drains COUNTING before tier1).
        COUNTING.lock().unwrap_or_else(|e| e.into_inner()).clear();
        queue::retain(|_| false);

        // Part B: T_FINAL -> O3Baseline updates rec[1], clears stale rec[2], updates SlotWord;
        // subsequent settle_rearm_all cleanly materializes a fresh stub pointing at O3Baseline code.
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let rec = tier_rec(&u.slots, f_final);
            assert_ne!((*rec.add(2)).load(Ordering::Acquire), 0);
            SlotWord::of(&u.slots, f_final).store(old_final, Ordering::SeqCst);
            (*rec.add(1)).store(old_final, Ordering::Release);
            (*rec.add(3)).store(T_FINAL, Ordering::SeqCst);
            FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);
        });
        assert!(unsafe { compile(up, f_final, cfg) }, "O3Baseline must upgrade T_FINAL slot");
        let new_final = owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let f = &u.fns[f_final as usize];
            let rec = tier_rec(&u.slots, f_final);
            assert!(!f.o3.load(Ordering::Acquire));
            assert!(f.o3_baseline.load(Ordering::Acquire));
            assert_ne!(f.code, old_final);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_FINAL);
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), f.code);
            assert_eq!((*rec.add(2)).load(Ordering::Acquire), 0, "stale stub cleared under T_FINAL");
            assert_eq!(SlotWord::of(&u.slots, f_final).load(Ordering::SeqCst), f.code);
            f.code
        });
        assert_eq!(call_io(up, go_final, [20, 0, 0])[1], want_loop(20, 23));
        unsafe { settle_rearm_all(up, false) };
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let rec = tier_rec(&u.slots, f_final);
            let stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING, "settle_rearm_all re-armed T_FINAL");
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), new_final);
            assert_ne!(stub, 0);
            assert_eq!(SlotWord::of(&u.slots, f_final).load(Ordering::SeqCst), stub);
        });
        assert_eq!(call_io(up, go_final, [20, 0, 0])[1], want_loop(20, 23));

        // Part C: queue_counting racing T_COUNTING install between u.install and rearm_counter
        // leaves SlotWord == O3Baseline code, rec[3] == T_QUEUED, f.o3 == false, f.o3_baseline == true.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, f_race);
            let old_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, f_race).load(Ordering::SeqCst), old_stub);
            // Simulate O3Baseline installing new code `o3b_code` into SlotWord before rearm_counter,
            // while an app thread concurrently fires queue_counting on the old stub.
            let o3b_code = new_final;
            SlotWord::of(&u.slots, f_race).store(o3b_code, Ordering::SeqCst);
            u.fns[f_race as usize].code = o3b_code;
            u.fns[f_race as usize].o3_baseline.store(true, Ordering::Release);
            assert!(queue_counting(u, f_race, rec, Q_CALLS, 100), "queue_counting wins T_COUNTING -> T_QUEUED");
            assert!(!u.rearm_counter(f_race, o3b_code), "rearm_counter must refuse queued slot");
            assert_eq!(SlotWord::of(&u.slots, f_race).load(Ordering::SeqCst), o3b_code, "SlotWord keeps O3Baseline code");
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_QUEUED);
            assert!(!u.fns[f_race as usize].o3.load(Ordering::Acquire));
            assert!(u.fns[f_race as usize].o3_baseline.load(Ordering::Acquire));
        });
        drain_tier_inbox();
        queue::retain(|_| false);

        // Part D: o2_finish must never downgrade a slot already upgraded by O3Baseline.
        assert!(unsafe { compile(up, f_o2_guard, cfg) });
        let o3b_o2_code = owner::call(owner::Class::Program, || unsafe { (&*up).fns[f_o2_guard as usize].code });
        let fake_o2 = O2Done {
            id: f_o2_guard,
            epoch: PATCH_EPOCH.load(Ordering::SeqCst),
            snapshot: false,
            o1: false,
            skip_store_rir: true,
            kind: queue::O2Kind::Normal,
            t0: 0,
            built: Ok(Err("unused".into())),
            done: Vec::new(),
        };
        owner::call(owner::Class::Program, || unsafe {
            o2_finish(up, fake_o2, false);
            let u = &*up;
            assert_eq!(u.fns[f_o2_guard as usize].code, o3b_o2_code, "o2_finish kept O3Baseline code");
            assert!(u.fns[f_o2_guard as usize].o3_baseline.load(Ordering::Acquire));
        });

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn o3_baseline_skips_active_pgo_and_never_retiers_callers() {
        isolated_test!(o3_baseline_skips_active_pgo_and_never_retiers_callers);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let src = r#"#![no_std]
#[inline(never)]
pub fn opaque_sink(x: u64) -> u64 { x ^ 0x55aa }
pub fn safe_leaf(x: u64) -> u64 { let mut a = opaque_sink(x); let mut k = 0; while k < 3 { a = ((a & 0x0fff_ffff) * 3) + k + 7; k += 1; } opaque_sink(a) }
pub fn hot_callee(x: u64) -> u64 { let mut a = opaque_sink(x); let mut k = 0; while k < 3 { a = ((a & 0x0fff_ffff) * 5) + k + 11; k += 1; } opaque_sink(a) }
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
        t = (t & 0x0fff_ffff) + safe_leaf(i) + hot_callee(i) + queued_callee(i) + active_callee(i);
        i += 1;
    }
    t
}
"#;
        let names = [
            "safe_leaf", "hot_callee", "queued_callee", "active_callee",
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
            safe_leaf, hot_callee, queued_callee, active_callee,
            unverified_fn, patched_fn, o3_fn, o3b_fn,
            building_fn, inflight_fn, alias_fn, queue_o3_fn, caller_mix,
        ] = [
            ids[0], ids[1], ids[2], ids[3], ids[4], ids[5], ids[6], ids[7],
            ids[8], ids[9], ids[10], ids[11], ids[12],
        ];

        // Populate a real PGO frequency profile on hot_callee.
        assert!(unsafe { counted_build(up, hot_callee, false) }, "hot_callee gets frequency_profiles entry");

        // Configure each exclusion state and verify both eligible() and safe_callee().
        let sentinel_user = safe_leaf;
        let (retiers_before, o2_q_before) = owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            assert!(u.frequency_profiles.contains_key(&hot_callee));
            (*tier_rec(&u.slots, queued_callee).add(3)).store(T_QUEUED, Ordering::SeqCst);
            TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).push(active_callee);
            u.fns[unverified_fn as usize].unverified.store(true, Ordering::Release);
            u.fns[patched_fn as usize].patched.store(true, Ordering::Release);
            u.fns[o3_fn as usize].o3.store(true, Ordering::Release);
            u.fns[o3b_fn as usize].o3_baseline.store(true, Ordering::Release);
            u.fns[building_fn as usize].building = true;
            u.fns[inflight_fn as usize].inflight.store(true, Ordering::Release);
            u.fns[alias_fn as usize].alias_of = Some(safe_leaf);
            queue::push(queue::Job::O3((queue_o3_fn, Q_CALLS, wall_ns(), 100)), wall_ns());

            for &(bad, label) in &[
                (hot_callee, "frequency_profiles"),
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
                assert!(!eligible(u, bad, cfg), "eligible() must skip {label}");
            }
            assert!(eligible(u, caller_mix, cfg), "caller_mix must be eligible");

            assert!(safe_callee(u, safe_leaf), "safe_leaf must be inline-safe");
            for &(bad, label) in &[
                (hot_callee, "frequency_profiles"),
                (queued_callee, "T_QUEUED"),
                (active_callee, "TIER_ACTIVE"),
                (unverified_fn, "unverified"),
                (patched_fn, "patched"),
                (queue_o3_fn, "queue::has_o3"),
            ] {
                assert!(!safe_callee(u, bad), "safe_callee() must forbid inlining {label}");
            }

            // Clear queue_o3_fn, TIER_ACTIVE, and active PGO window so admitted() is true, while
            // keeping hot_callee in u.frequency_profiles (parked profile) and queued_callee in T_QUEUED
            // to verify safe_callee filtering end-to-end inside compile().
            queue::retain(|_| false);
            TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).retain(|&x| x != active_callee);
            COUNTING.lock().unwrap_or_else(|e| e.into_inner()).clear();

            u.kept_users.entry(caller_mix).or_default().push(sentinel_user);
            (u.stats.tier1_retier, queue::counts()[1])
        });

        assert!(unsafe { compile(up, caller_mix, cfg) }, "O3Baseline compiles caller_mix");

        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let inlined = u.direct_inlined_deps(caller_mix);
            assert!(!inlined.contains(&hot_callee), "must never inline frequency_profiles callee");
            assert!(!inlined.contains(&queued_callee), "must never inline T_QUEUED callee");
            assert_eq!(u.stats.tier1_retier, retiers_before, "O3Baseline must never call retier");
            assert_eq!(
                u.kept_users.get(&caller_mix).map(Vec::as_slice),
                Some(&[sentinel_user][..]),
                "O3Baseline must never drain kept_users"
            );
            assert_eq!(queue::counts()[1], o2_q_before, "O3Baseline must never call o1v_enqueue");
        });

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn o3_baseline_cache_rank_upgrades_o2_never_downgrades_o3() {
        isolated_test!(o3_baseline_cache_rank_upgrades_o2_never_downgrades_o3);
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

        // Seed disk cache: f_o1 at O1 (<=3), f_o2 at O2 (5), f_o3 at full PGO O3 (7).
        assert!(unsafe { compile_tier1(up, f_o3) }, "f_o3 reaches full PGO O3");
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
                let p1 = c.defer_record_as(u, f_o1, &bytes, &[], &[], crate::cache::RecKind::First, None);
                let p2 = c.defer_record_as(u, f_o2, &bytes, &[], &[], crate::cache::RecKind::O2, None);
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
        assert!(unsafe { compile(up, f_o1, cfg) });
        assert!(unsafe { compile(up, f_o2, cfg) });
        let written = owner::call(owner::Class::Program, || unsafe { test_write_cache(up) });
        assert!(written >= 2, "both O3Baseline upgrades must persist to disk cache");
        assert_eq!(rank_of(f_o1), Some(Some(6)), "f_o1 upgraded to rank 6 (TIER_O3 | TIER_PROVISIONAL)");
        assert_eq!(rank_of(f_o2), Some(Some(6)), "f_o2 upgraded to rank 6 (TIER_O3 | TIER_PROVISIONAL)");

        // O3Baseline must NOT overwrite rank 6, O2 must NOT downgrade rank 6, and O3Baseline must NOT downgrade rank 7.
        let (w_dup, w_o2, w_o3_true, w_o3_false) = owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let bytes = vec![0x90u8; 40];
            let digest = crate::gate::of_func(u.fns[f_o2 as usize].rir.as_ref().unwrap());
            let defer_o3b = |u: &mut Unit, slot: u32| {
                let c = u.cache.take().unwrap();
                let p = c.defer_record_o3_baseline(u, slot, &bytes, &[], &[], &[], &[], digest.clone());
                u.cache = Some(c);
                if let Some(p) = p { u.defer_cache_record(p); }
                test_write_cache(u)
            };
            let w_dup = defer_o3b(u, f_o2);
            let w_o2 = {
                let c = u.cache.take().unwrap();
                let p = c.defer_record_as(u, f_o2, &bytes, &[], &[], crate::cache::RecKind::O2, None);
                u.cache = Some(c);
                if let Some(p) = p { u.defer_cache_record(p); }
                test_write_cache(u)
            };
            let w_o3_true = defer_o3b(u, f_o3);
            // Even if f.o3 were transiently false against a rank-7 entry on disk, record_entry rejects rank >= 6.
            u.fns[f_o3 as usize].o3.store(false, Ordering::Relaxed);
            let w_o3_false = defer_o3b(u, f_o3);
            u.fns[f_o3 as usize].o3.store(true, Ordering::Relaxed);
            (w_dup, w_o2, w_o3_true, w_o3_false)
        });
        assert_eq!(w_dup, 0, "O3Baseline must not rewrite existing rank-6 entry");
        assert_eq!(w_o2, 0, "O2 must not downgrade rank-6 entry");
        assert_eq!(w_o3_true, 0, "O3Baseline must not overwrite f.o3 == true slot");
        assert_eq!(w_o3_false, 0, "O3Baseline must not downgrade rank-7 disk entry");
        assert_eq!(rank_of(f_o2), Some(Some(6)));
        assert_eq!(rank_of(f_o3), Some(Some(7)));

        // Full PGO O3 (rank 7) always upgrades a rank-6 O3Baseline entry.
        assert!(unsafe { compile_tier1(up, f_o1) }, "f_o1 promotes to full PGO O3");
        let w_full = owner::call(owner::Class::Program, || unsafe { test_write_cache(up) });
        assert!(w_full >= 1, "rank-7 PGO O3 must replace rank-6 O3Baseline");
        assert_eq!(rank_of(f_o1), Some(Some(7)), "f_o1 upgraded from rank 6 to rank 7");

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        std::mem::forget(u);
    }

    #[test]
    fn o3_baseline_bails_on_ui_busy_and_ram_floor() {
        isolated_test!(o3_baseline_bails_on_ui_busy_and_ram_floor);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        assert!(!O3BaselineConfig::default().enabled, "O3Baseline must default to disabled");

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
        let cfg = O3BaselineConfig {
            min_free_ram_bytes: 256 << 20,
            max_code_bytes: 64 << 10,
            ..test_cfg()
        };
        arm_baseline_env(up, cfg);
        set_o3_baseline_probes(probe_busy, probe_ram);

        // Admission checks: idle + RAM ok + under cap -> admitted; busy / low RAM / code cap -> paused.
        assert!(unsafe { admitted(up, cfg) }, "idle with RAM above floor must admit");
        TEST_UI_BUSY.store(true, Ordering::Release);
        assert!(!unsafe { admitted(up, cfg) }, "ui_busy_probe pauses admission");
        TEST_UI_BUSY.store(false, Ordering::Release);
        TEST_FREE_RAM.store((256 << 20) - 1, Ordering::Release);
        assert!(!unsafe { admitted(up, cfg) }, "RAM below floor pauses admission");
        TEST_FREE_RAM.store(1 << 30, Ordering::Release);
        O3B_CODE_BYTES.store(cfg.max_code_bytes, Ordering::Relaxed);
        assert!(!unsafe { admitted(up, cfg) }, "O3B_CODE_BYTES >= max_code_bytes pauses admission");
        O3B_CODE_BYTES.store(0, Ordering::Relaxed);
        assert!(unsafe { admitted(up, cfg) });

        // Mid-compile bail via compile_checkpoint() under CompileScope without counting O3 panics.
        let panics0 = TIER1_PANICS.load(Ordering::Relaxed);
        let opt_panics0 = O3_OPT_PANICS[0].load(Ordering::Relaxed);
        {
            let _scope = CompileScope::enter(up as usize);
            assert_eq!(O3B_ACTIVE.load(Ordering::Relaxed), 1);
            // Idle: no bail.
            assert!(std::panic::catch_unwind(compile_checkpoint).is_ok());

            // ui_busy triggers immediate O3BaselineBail.
            TEST_UI_BUSY.store(true, Ordering::Release);
            let err = std::panic::catch_unwind(compile_checkpoint).unwrap_err();
            assert!(err.is::<O3BaselineBail>(), "ui_busy must unwind O3BaselineBail");
            TEST_UI_BUSY.store(false, Ordering::Release);

            // Demand compile triggers immediate O3BaselineBail.
            DEMAND_COMPILES.store(1, Ordering::SeqCst);
            let err = std::panic::catch_unwind(compile_checkpoint).unwrap_err();
            assert!(err.is::<O3BaselineBail>(), "DEMAND_COMPILES > 0 must unwind O3BaselineBail");
            DEMAND_COMPILES.store(0, Ordering::SeqCst);

            // RAM floor breach triggers immediate O3BaselineBail.
            TEST_FREE_RAM.store(64 << 20, Ordering::Release);
            let err = std::panic::catch_unwind(compile_checkpoint).unwrap_err();
            assert!(err.is::<O3BaselineBail>(), "free_ram < floor must unwind O3BaselineBail");
            TEST_FREE_RAM.store(1 << 30, Ordering::Release);

            // optimize_tree_panicked re-throws O3BaselineBail without bumping panic counters.
            let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = optimize_tree_panicked(up, ids[0], Box::new(O3BaselineBail));
            }))
            .unwrap_err();
            assert!(err.is::<O3BaselineBail>(), "optimize_tree_panicked must propagate O3BaselineBail");
        }
        assert_eq!(O3B_ACTIVE.load(Ordering::Relaxed), 0);
        assert_eq!(TIER1_PANICS.load(Ordering::Relaxed), panics0, "O3BaselineBail must not increment TIER1_PANICS");
        assert_eq!(O3_OPT_PANICS[0].load(Ordering::Relaxed), opt_panics0, "O3BaselineBail must not increment O3_OPT_PANICS");

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn o3_settled_ignores_o3_baseline_backlog() {
        isolated_test!(o3_settled_ignores_o3_baseline_backlog);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let src = r#"#![no_std]
#[inline(never)]
pub fn a(n: u64) -> u64 { let mut t = 0u64; let mut i = 0; while i < n { t = (t & 0x0fff_ffff) + i * 3; i += 1; } t }
#[inline(never)]
pub fn b(n: u64) -> u64 { let mut t = 0u64; let mut i = 0; while i < n { t = (t & 0x0fff_ffff) + i * 5; i += 1; } t }
#[inline(never)]
pub fn c(n: u64) -> u64 { let mut t = 0u64; let mut i = 0; while i < n { t = (t & 0x0fff_ffff) + i * 7; i += 1; } t }
"#;
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_settled", src, &["a", "b", "c"], false);
        let up = &mut *u as *mut Unit;
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);

        for &id in &ids {
            compile_fn(up, id);
        }
        let discovered = unsafe { discover(up, cfg) }.expect("discover finds backlog");
        assert!(discovered.len() >= 3, "expected >= 3 eligible slots, got {}", discovered.len());
        {
            let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
            s.slots = discovered.clone();
        }
        O3_BASELINE_ELIGIBLE.store(discovered.len() as u32, Ordering::Relaxed);
        O3B_ACTIVE.store(1, Ordering::Relaxed);

        assert!(o3_settled(&u), "o3_settled must ignore O3Baseline backlog and active baseline worker");

        let tier1_before = TIER1_INSTALLS.load(Ordering::Relaxed);
        let settle_before = settle_activity();
        let installed_before = o3_baseline_counts().0;
        assert!(unsafe { compile(up, ids[0], cfg) });
        assert_eq!(TIER1_INSTALLS.load(Ordering::Relaxed), tier1_before, "O3Baseline must not bump TIER1_INSTALLS");
        assert_eq!(settle_activity(), settle_before, "O3Baseline must not bump settle_activity");
        assert_eq!(o3_baseline_counts().0, installed_before + 1);
        assert!(o3_settled(&u));

        O3B_ACTIVE.store(0, Ordering::Relaxed);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn rearm_counter_and_queue_counting_never_leave_stub_on_queued_slot() {
        isolated_test!(rearm_counter_and_queue_counting_never_leave_stub_on_queued_slot);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        const N: usize = 256;
        let mut src = String::from("#![no_std]\n");
        let mut names_owned = Vec::with_capacity(N);
        for i in 0..N {
            let _ = writeln!(src, "pub fn f{i}(x: u64) -> u64 {{ x.wrapping_add({i}) }}");
            names_owned.push(format!("f{i}"));
        }
        let names: Vec<&str> = names_owned.iter().map(String::as_str).collect();
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_rearm_race", &src, &names, false);
        let up = &mut *u as *mut Unit;
        TIER_UNIT.store(up, Ordering::SeqCst);
        unsafe { UNIT = up };

        // Give every slot a distinct non-zero synthetic code address and arm its counter.
        let base_code = |slot: u32, ver: u64| -> u64 { 0x1000_0000 + (u64::from(slot) << 12) + (ver << 4) };
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for &id in &ids {
                let c0 = base_code(id, 1);
                u.fns[id as usize].compiled = true;
                u.fns[id as usize].code = c0;
                u.fns[id as usize].code_len = 64;
                SlotWord::of(&u.slots, id).store(c0, Ordering::SeqCst);
                u.arm_counter(id, c0);
            }
        });

        // Deterministic Interleaving A: queue_counting wins before rearm_counter.
        let s0 = ids[0];
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s0);
            let old_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), old_stub);
            let new_code = base_code(s0, 2);
            SlotWord::of(&u.slots, s0).store(new_code, Ordering::SeqCst);
            u.fns[s0 as usize].code = new_code;
            assert!(queue_counting(u, s0, rec, Q_CALLS, 50));
            assert!(!u.rearm_counter(s0, new_code));
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_QUEUED);
            assert_eq!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), new_code);
            assert_ne!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), (*rec.add(2)).load(Ordering::Acquire));
        });

        // Deterministic T_REARMING exclusion + rt_hot + queue_now.
        let s1 = ids[1];
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s1);
            let code = (*rec.add(1)).load(Ordering::Acquire);
            let stub = (*rec.add(2)).load(Ordering::Acquire);
            (*rec.add(3)).store(T_REARMING, Ordering::SeqCst);
            assert!(!queue_counting(u, s1, rec, Q_CALLS, 50), "queue_counting must refuse T_REARMING");
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_REARMING);
            let ret = rt_hot(u64::from(s1));
            assert_eq!(ret, code, "rt_hot under T_REARMING must return rec[1] code, never stub");
            assert_ne!(ret, stub);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_REARMING);
            // Restore to T_COUNTING and verify queue_now strips stub before publishing T_QUEUED.
            (*rec.add(3)).store(T_COUNTING, Ordering::SeqCst);
            assert!(queue_now(u, s1, Q_MARKED, 50));
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_QUEUED);
            assert_eq!(SlotWord::of(&u.slots, s1).load(Ordering::SeqCst), code);
        });

        // Deterministic Interleaving B: rearm_counter finishes before queue_counting.
        let s2 = ids[2];
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s2);
            let new_code = base_code(s2, 2);
            SlotWord::of(&u.slots, s2).store(new_code, Ordering::SeqCst);
            u.fns[s2 as usize].code = new_code;
            assert!(u.rearm_counter(s2, new_code));
            let new_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!(SlotWord::of(&u.slots, s2).load(Ordering::SeqCst), new_stub);
            assert!(queue_counting(u, s2, rec, Q_CALLS, 50));
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_QUEUED);
            assert_eq!(SlotWord::of(&u.slots, s2).load(Ordering::SeqCst), new_code);
        });

        // Concurrent 256-slot race stress: owner rearm_counter vs 2 app threads calling queue_counting + rt_hot.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for &id in &ids {
                let c0 = base_code(id, 3);
                u.fns[id as usize].code = c0;
                SlotWord::of(&u.slots, id).store(c0, Ordering::SeqCst);
                u.arm_after_patch(id, c0);
            }
        });
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let up_addr = up as usize;
        let ids_a = ids.clone();
        let ids_b = ids.clone();
        let b1 = barrier.clone();
        let b2 = barrier.clone();
        let t1 = std::thread::spawn(move || {
            let u = unsafe { &*(up_addr as *const Unit) };
            b1.wait();
            for &id in &ids_a {
                unsafe {
                    let rec = tier_rec(&u.slots, id);
                    let _ = queue_counting(u, id, rec, Q_CALLS, 100);
                }
            }
        });
        let t2 = std::thread::spawn(move || {
            let u = unsafe { &*(up_addr as *const Unit) };
            b2.wait();
            for &id in ids_b.iter().rev() {
                unsafe {
                    let rec = tier_rec(&u.slots, id);
                    let stub_before = (*rec.add(2)).load(Ordering::Acquire);
                    let ret = rt_hot(u64::from(id));
                    assert_ne!(ret, stub_before, "rt_hot must never return count stub for slot {id}");
                    let _ = queue_counting(u, id, rec, Q_LOOP, 100);
                }
            }
        });
        barrier.wait();
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for round in 4u64..8 {
                for &id in &ids {
                    let c = base_code(id, round);
                    u.fns[id as usize].code = c;
                    SlotWord::of(&u.slots, id).store(c, Ordering::SeqCst);
                    let _ = u.rearm_counter(id, c);
                }
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();
        drain_tier_inbox();

        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            for &id in &ids {
                let rec = tier_rec(&u.slots, id);
                let st = (*rec.add(3)).load(Ordering::SeqCst);
                let sw = SlotWord::of(&u.slots, id).load(Ordering::SeqCst);
                let stub = (*rec.add(2)).load(Ordering::Acquire);
                let code = (*rec.add(1)).load(Ordering::Acquire);
                assert!(matches!(st, T_COUNTING | T_QUEUED), "slot {id} stuck in transient state {st}");
                if st == T_QUEUED {
                    assert_ne!(sw, stub, "queued slot {id} left pointing at stub {stub:#x}");
                    assert_ne!(sw, 0);
                } else {
                    assert_eq!(sw, stub, "counting slot {id} must point at its stub");
                    assert_ne!(stub, 0);
                    assert_ne!(code, 0);
                }
            }
        });

        let _ = queue::quit();
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn patch_aba_and_duplicate_inbox_push_are_safe() {
        isolated_test!(patch_aba_and_duplicate_inbox_push_are_safe);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let src = r#"#![no_std]
pub fn s0(x: u64) -> u64 { x + 1 }
pub fn s1(x: u64) -> u64 { x + 2 }
pub fn s2(x: u64) -> u64 { x + 3 }
pub fn s3(x: u64) -> u64 { x + 4 }
pub fn s4(x: u64) -> u64 { x + 5 }
pub fn s5(x: u64) -> u64 { x + 6 }
pub fn s6(x: u64) -> u64 { x + 7 }
pub fn s7(x: u64) -> u64 { x + 8 }
pub fn s8(x: u64) -> u64 { x + 9 }
"#;
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_patch_aba",
            src,
            &["s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8"],
            false,
        );
        let [s0, s1, s2, s3, s4, s5, s6, s7, s8] = [
            ids[0], ids[1], ids[2], ids[3], ids[4], ids[5], ids[6], ids[7], ids[8],
        ];
        let up = &mut *u as *mut Unit;
        TIER_UNIT.store(up, Ordering::SeqCst);
        unsafe { UNIT = up };

        let code_of = |slot: u32, ver: u64| -> u64 { 0x2000_0000 + (u64::from(slot) << 12) + (ver << 4) };
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for &id in &ids {
                let c = code_of(id, 1);
                u.fns[id as usize].compiled = true;
                u.fns[id as usize].code = c;
                u.fns[id as usize].code_len = 64;
                SlotWord::of(&u.slots, id).store(c, Ordering::SeqCst);
                u.arm_counter(id, c);
            }
        });

        // 1. Live-patch ABA: descheduled queue_counting holding `tok1` is invalidated by arm_after_patch.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s0);
            let old_code = (*rec.add(1)).load(Ordering::Acquire);
            let old_stub = (*rec.add(2)).load(Ordering::Acquire);
            let tok1 = next_queue_tok();
            assert!((*rec.add(3)).compare_exchange(T_COUNTING, tok1, Ordering::SeqCst, Ordering::SeqCst).is_ok());
            // Owner installs patched code and calls arm_after_patch while tok1 is in flight.
            let new_code = code_of(s0, 2);
            u.fns[s0 as usize].code = new_code;
            u.fns[s0 as usize].patch_gen = 1;
            SlotWord::of(&u.slots, s0).store(new_code, Ordering::SeqCst);
            u.arm_after_patch(s0, new_code);
            let new_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), new_stub);
            // Resumed stale thread sees rec[3] != tok1 and its old stub CAS fails harmlessly.
            assert_ne!((*rec.add(3)).load(Ordering::SeqCst), tok1);
            assert!(SlotWord::of(&u.slots, s0).compare_exchange(old_stub, old_code, Ordering::SeqCst, Ordering::SeqCst).is_err());
            assert!((*rec.add(3)).compare_exchange(tok1, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_err());
            assert_eq!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), new_stub);
        });

        // 2. Duplicate tier_inbox_push without drain terminates cleanly with 1 enqueue and masked tier_why.
        let _ = queue::quit();
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let rec = tier_rec(&u.slots, s1);
            (*rec.add(3)).store(T_QUEUED, Ordering::SeqCst);
            tier_inbox_push(rec, s1, Q_CALLS, 111);
            assert_ne!(tier_why(rec).load(Ordering::Acquire) & INBOX_QUEUED, 0, "INBOX_QUEUED bit set");
            assert_eq!((tier_why(rec).load(Ordering::Acquire) & INBOX_WHY_MASK) as u8, Q_CALLS, "tier_why masks INBOX_QUEUED");
            // Second push before drain must NOT link a duplicate node / cycle into TIER_INBOX.
            tier_inbox_push(rec, s1, Q_LOOP, 222);
            assert_eq!((tier_why(rec).load(Ordering::Acquire) & INBOX_WHY_MASK) as u8, Q_LOOP, "second push updates reason while keeping INBOX_QUEUED");
        });
        let q_before = queue::counts()[2];
        drain_tier_inbox();
        assert!(TIER_INBOX.is_empty(), "drain_tier_inbox terminated without cycling");
        assert_eq!(queue::counts()[2], q_before + 1, "duplicate push enqueued exactly once");
        owner::call(owner::Class::Program, || unsafe {
            let rec = tier_rec(&(*up).slots, s1);
            assert_eq!(tier_why(rec).load(Ordering::Acquire) & INBOX_QUEUED, 0, "INBOX_QUEUED cleared after drain");
        });
        let _ = queue::quit();

        // 3. arm_after_patch decrements FINAL_SLOTS on is_unfinal_tok, and arm_counter_with_flags
        // publishes SlotWord == new_stub before T_COUNTING on a fresh (rec[3] == 0) slot.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let f0 = FINAL_SLOTS.load(Ordering::Relaxed);
            let rec2 = tier_rec(&u.slots, s2);
            let tok_u = next_unfinal_tok();
            assert!(is_unfinal_tok(tok_u));
            (*rec2.add(3)).store(tok_u, Ordering::SeqCst);
            FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);
            let nc2 = code_of(s2, 2);
            u.fns[s2 as usize].code = nc2;
            SlotWord::of(&u.slots, s2).store(nc2, Ordering::SeqCst);
            u.arm_after_patch(s2, nc2);
            assert_eq!((*rec2.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, s2).load(Ordering::SeqCst), (*rec2.add(2)).load(Ordering::Acquire));
            assert_eq!((*rec2.add(1)).load(Ordering::Acquire), nc2);
            assert_eq!(FINAL_SLOTS.load(Ordering::Relaxed), f0, "arm_after_patch decremented FINAL_SLOTS by 1 on unfinal_tok");

            let rec3 = tier_rec(&u.slots, s3);
            (*rec3.add(3)).store(0, Ordering::SeqCst);
            let nc3 = code_of(s3, 2);
            u.fns[s3 as usize].code = nc3;
            SlotWord::of(&u.slots, s3).store(nc3, Ordering::SeqCst);
            u.arm_counter(s3, nc3);
            assert_eq!((*rec3.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, s3).load(Ordering::SeqCst), (*rec3.add(2)).load(Ordering::Acquire));
            assert_eq!((*rec3.add(1)).load(Ordering::Acquire), nc3);
        });

        // 4. Replaced-body T_FINAL guard: arm_after_patch clears rec[2] leaving rec[1] != new_code,
        // so settle_unfinal refuses and never installs a stale stub over the patched body.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s4);
            let old_code = (*rec.add(1)).load(Ordering::Acquire);
            let old_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_ne!(old_stub, 0);
            SlotWord::of(&u.slots, s4).store(old_code, Ordering::SeqCst);
            (*rec.add(3)).store(T_FINAL, Ordering::SeqCst);
            FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);

            let new_code = code_of(s4, 2);
            u.fns[s4 as usize].code = new_code;
            u.fns[s4 as usize].patch_gen = 1;
            SlotWord::of(&u.slots, s4).store(new_code, Ordering::SeqCst);
            u.arm_after_patch(s4, new_code);

            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_FINAL);
            assert_eq!((*rec.add(2)).load(Ordering::SeqCst), 0, "stale stub cleared on T_FINAL patch");
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), old_code, "rec[1] preserved for periodic recount");
            let th = u.tier1.as_ref().unwrap().threshold;
            assert!(!settle_unfinal(u, s4, th), "settle_unfinal must refuse patched T_FINAL without stub");
            assert_eq!(SlotWord::of(&u.slots, s4).load(Ordering::SeqCst), new_code);
        });

        // 5. Missing-stub T_FINAL materialization and descheduled unfinal_tok non-blocking contention
        // in materialize_final_stubs_batch & materialize_unfinal_stubs (Rule I-PUB: zero spins).
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            // s5: T_FINAL with rec[2] == 0 -> materialize_final_stubs_batch materializes fresh stub and stays T_FINAL.
            let rec5 = tier_rec(&u.slots, s5);
            let c5 = u.fns[s5 as usize].code;
            SlotWord::of(&u.slots, s5).store(c5, Ordering::SeqCst);
            (*rec5.add(2)).store(0, Ordering::SeqCst);
            (*rec5.add(3)).store(T_FINAL, Ordering::SeqCst);
            u.materialize_final_stubs_batch(&[s5], false);
            assert_eq!((*rec5.add(3)).load(Ordering::SeqCst), T_FINAL, "stays T_FINAL after stub materialization");
            assert_ne!((*rec5.add(2)).load(Ordering::Acquire), 0, "fresh stub published");
            assert_eq!((*rec5.add(1)).load(Ordering::Acquire), c5);

            // s6: descheduled unfinal_tok with missing stub -> neither materialize_final_stubs_batch nor
            // materialize_unfinal_stubs spins; materialize_unfinal_stubs defers s6 to its retry list.
            let rec6 = tier_rec(&u.slots, s6);
            let c6 = u.fns[s6 as usize].code;
            let tok6 = next_unfinal_tok();
            SlotWord::of(&u.slots, s6).store(c6, Ordering::SeqCst);
            (*rec6.add(1)).store(c6, Ordering::SeqCst);
            (*rec6.add(2)).store(0, Ordering::SeqCst);
            (*rec6.add(3)).store(tok6, Ordering::SeqCst);
            u.materialize_final_stubs_batch(&[s6], false);
            assert_eq!((*rec6.add(3)).load(Ordering::SeqCst), tok6, "batch skipped pre-existing unfinal_tok without spinning");
            let retry = u.materialize_unfinal_stubs(&[s6]);
            assert_eq!(retry, vec![s6], "descheduled unfinal_tok deferred to retry list without spinning");
        });

        // 6. rollback_gen clears tier_rec (rec[3]=0, rec[2]=0, rec[1]=restored, FINAL_SLOTS balanced, o3_baseline=false)
        // and count_again_now never leaves a stub on an invalidated/rolled-back slot.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let f0 = FINAL_SLOTS.load(Ordering::Relaxed);
            for (slot, state) in [(s7, T_FINAL), (s8, next_unfinal_tok())] {
                let prev_code = code_of(slot, 1);
                let patched_code = code_of(slot, 2);
                let f = &mut u.fns[slot as usize];
                f.history = Some(Box::new(SlotHistory {
                    prev: vec![(prev_code, 64, PcMap::default(), 0)],
                    retired: Vec::new(),
                    inlined_into: Vec::new(),
                    copy_hosts: Vec::new(),
                }));
                f.code = patched_code;
                f.code_len = 64;
                f.patch_gen = 7;
                f.o3_baseline.store(true, Ordering::Relaxed);
                let rec = tier_rec(&u.slots, slot);
                (*rec.add(1)).store(patched_code, Ordering::SeqCst);
                (*rec.add(3)).store(state, Ordering::SeqCst);
                FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);
            }
            let rolled = u.rollback_gen(7);
            assert_eq!(rolled.len(), 2);
            assert_eq!(FINAL_SLOTS.load(Ordering::Relaxed), f0, "rollback_gen balanced FINAL_SLOTS");
            for slot in [s7, s8] {
                let prev_code = code_of(slot, 1);
                let rec = tier_rec(&u.slots, slot);
                assert_eq!((*rec.add(3)).load(Ordering::SeqCst), 0, "rollback_gen cleared rec[3]");
                assert_eq!((*rec.add(2)).load(Ordering::SeqCst), 0, "rollback_gen cleared rec[2]");
                assert_eq!((*rec.add(1)).load(Ordering::SeqCst), prev_code, "rollback_gen updated rec[1]");
                assert!(!u.fns[slot as usize].o3_baseline.load(Ordering::Acquire), "rollback_gen cleared o3_baseline");
                assert_eq!(SlotWord::of(&u.slots, slot).load(Ordering::SeqCst), prev_code);
            }
            // count_again_now refuses a slot whose rec[2] == 0 (after rollback) without touching SlotWord.
            let rec7 = tier_rec(&u.slots, s7);
            let prev7 = code_of(s7, 1);
            (*rec7.add(3)).store(T_QUEUED, Ordering::SeqCst);
            count_again_now(up, s7);
            assert_eq!(SlotWord::of(&u.slots, s7).load(Ordering::SeqCst), prev7);
        });

        let _ = queue::quit();
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn concurrent_patch_rearm_queue_and_inbox_stress() {
        isolated_test!(concurrent_patch_rearm_queue_and_inbox_stress);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        const N: usize = 128;
        let mut src = String::from("#![no_std]\n");
        let mut names_owned = Vec::with_capacity(N);
        for i in 0..N {
            let _ = writeln!(src, "pub fn g{i}(x: u64) -> u64 {{ x.wrapping_add({i}) }}");
            names_owned.push(format!("g{i}"));
        }
        let names: Vec<&str> = names_owned.iter().map(String::as_str).collect();
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_stress", &src, &names, false);
        let up = &mut *u as *mut Unit;
        TIER_UNIT.store(up, Ordering::SeqCst);
        unsafe { UNIT = up };

        let code_of = |slot: u32, ver: u64| -> u64 { 0x3000_0000 + (u64::from(slot) << 12) + (ver << 4) };
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for &id in &ids {
                let c = code_of(id, 1);
                u.fns[id as usize].compiled = true;
                u.fns[id as usize].code = c;
                u.fns[id as usize].code_len = 64;
                SlotWord::of(&u.slots, id).store(c, Ordering::SeqCst);
                u.arm_counter(id, c);
            }
        });

        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let up_addr = up as usize;

        let spawn_app = |rev: bool| {
            let stop = stop.clone();
            let barrier = barrier.clone();
            let ids = ids.clone();
            std::thread::spawn(move || {
                let u = unsafe { &*(up_addr as *const Unit) };
                barrier.wait();
                let mut iter = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let slice = if rev { ids.iter().rev().copied().collect::<Vec<_>>() } else { ids.clone() };
                    for id in slice {
                        unsafe {
                            let rec = tier_rec(&u.slots, id);
                            let stub_before = (*rec.add(2)).load(Ordering::Acquire);
                            if (iter + u64::from(id)) & 1 == 0 {
                                let _ = queue_counting(u, id, rec, Q_CALLS, 80);
                            } else {
                                let ret = rt_hot(u64::from(id));
                                assert_ne!(ret, 0, "rt_hot returned null for slot {id}");
                                if stub_before != 0 {
                                    // A stub address is never valid target code to jump into from rt_hot.
                                    assert_ne!(ret, stub_before, "rt_hot returned stub for slot {id}");
                                }
                            }
                        }
                    }
                    iter = iter.wrapping_add(1);
                }
            })
        };
        let app1 = spawn_app(false);
        let app2 = spawn_app(true);
        let drain_stop = stop.clone();
        let drain_barrier = barrier.clone();
        let drainer = std::thread::spawn(move || {
            drain_barrier.wait();
            while !drain_stop.load(Ordering::Relaxed) {
                drain_tier_inbox();
                std::thread::yield_now();
            }
            drain_tier_inbox();
        });

        barrier.wait();
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for round in 2u64..18 {
                for (i, &id) in ids.iter().enumerate() {
                    let c = code_of(id, round);
                    u.fns[id as usize].code = c;
                    SlotWord::of(&u.slots, id).store(c, Ordering::SeqCst);
                    match (round as usize + i) % 3 {
                        0 => { let _ = u.rearm_counter(id, c); }
                        1 => {
                            u.fns[id as usize].patch_gen = round as u32;
                            u.arm_after_patch(id, c);
                        }
                        _ => {
                            let _ = queue_now(u, id, Q_MARKED, 50);
                        }
                    }
                }
            }
        });
        stop.store(true, Ordering::Release);
        app1.join().unwrap();
        app2.join().unwrap();
        drainer.join().unwrap();
        drain_tier_inbox();

        assert!(TIER_INBOX.is_empty(), "TIER_INBOX must drain completely with zero cycles");
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            for &id in &ids {
                let rec = tier_rec(&u.slots, id);
                let st = (*rec.add(3)).load(Ordering::SeqCst);
                let sw = SlotWord::of(&u.slots, id).load(Ordering::SeqCst);
                let stub = (*rec.add(2)).load(Ordering::Acquire);
                let code = (*rec.add(1)).load(Ordering::Acquire);
                assert!(matches!(st, T_COUNTING | T_QUEUED), "slot {id} stuck in transient state {st}");
                assert_eq!(tier_why(rec).load(Ordering::Acquire) & INBOX_QUEUED, 0, "slot {id} kept INBOX_QUEUED");
                if st == T_QUEUED {
                    assert_ne!(sw, stub, "queued slot {id} left pointing at stub");
                    assert_ne!(sw, 0);
                } else {
                    assert_eq!(sw, stub, "counting slot {id} must point at active stub");
                    assert_ne!(stub, 0);
                    assert_ne!(code, 0);
                }
            }
        });

        let _ = queue::quit();
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }
}
