//! The PC sampler and profiles, the settled state and tier statistics.

use super::*;

// ---- the on-demand PC sampler (RELAX_PROFILE; not part of tier-up)
//
// A sampler thread reads the pc of every thread running JIT code (registered by call_jit)
// every SAMPLE_MS -- without signals, so no system call of the program is ever interrupted
// (EINTR): on macOS by suspending the thread for a Mach thread_get_state, on Linux from a
// perf_event task-clock sampling ring the kernel fills. pcs inside the JIT code region are
// mapped to functions for the profile file (and RELAX_FIELD_PROF's field profile). It runs
// only when a profile is asked for: tier-up counts calls (count stubs) and loop iterations (loop
// counters, rt_loop_hot), and the counted tier measures the work.

pub(crate) const SAMPLE_MS: u64 = 2;

/// The sampler hands what it read to the owner at most this often (sampler_thread) ...
pub(super) const SAMPLE_BATCH: std::time::Duration = std::time::Duration::from_millis(16);

/// ... or once this many samples wait
pub(super) const SAMPLE_BATCH_PCS: usize = 2048;

/// callers credited with a sample too (a loop calling a hot callee is hot itself)
#[cfg(not(target_os = "android"))]
pub(crate) const SAMPLE_CALLERS: usize = 2;

#[inline]
pub(super) fn sampler_enter(exec_base: u64, exec_size: u64) {
    // A catch inside an export can be the process's first entry here.
    progress_start();
    if !sampling_on() {
        return;
    }
    sampler_register(exec_base, exec_size);
}

#[inline(never)]
pub(super) fn sampler_register(exec_base: u64, exec_size: u64) {
    EXEC_LO.store(exec_base, Ordering::Relaxed);
    EXEC_HI.store(exec_base + exec_size, Ordering::Relaxed);
    let me = os::thread::current();
    {
        let mut g = SAMPLED.lock().unwrap();
        match g.iter_mut().find(|x| x.0 == me) {
            Some(x) => x.1 += 1,
            None => {
                if let Some(h) = os::sample::open_this_thread(me) {
                    g.push((me, 1, h));
                }
            }
        }
    }
    SAMPLER.call_once(|| {
        { let _k = crate::zone_alloc::kept();
        crate::lifeline::spawn("run-sampler".to_string(), crate::lifeline::OnPanic::Restart, None, sampler_thread);
        }
    });
}

#[inline]
pub(super) fn sampler_leave() {
    if !sampling_on() {
        return;
    }
    sampler_unregister();
}

#[inline(never)]
pub(super) fn sampler_unregister() {
    let me = os::thread::current();
    let mut g = SAMPLED.lock().unwrap();
    if let Some(k) = g.iter().position(|x| x.0 == me) {
        g[k].1 -= 1;
        if g[k].1 == 0 {
            let (_, _, h) = g.swap_remove(k);
            os::sample::close(h);
        }
    }
}

/// RELAX_DUMP of an O1 / baseline build: its code (.bin), the RIR it was emitted from (.rir) and
/// its frame size and slots (.frame: `frame <bytes>`, then `slot <n> <size> <align>` per slot)
/// A back-end job's result leaves its job arena (zone_alloc::copy_out): code, pc map and relocations
/// are copied into the heap of the thread's phase; the job's own copies die with the job.
pub(super) fn copied_out(c: x64::Compiled) -> x64::Compiled {
    let x64::Compiled { used_features, code, pc_map, frame_size, text_len, alloc_sig, relocs, part_calls, rir_map, rir_emitted } = c;
    crate::zone_alloc::copy_out(|| x64::Compiled {
        used_features,
        code: code.clone(),
        pc_map: pc_map.clone(),
        frame_size,
        text_len,
        alloc_sig,
        relocs: relocs.clone(),
        part_calls: part_calls.clone(),
        rir_map: rir_map.clone(),
        rir_emitted: rir_emitted.clone(),
    })
}

pub(super) fn dump_o1(func: &relax_backend::rir::Func, c: &x64::Compiled) {
    if let Some(base) = dump_base(&func.name) {
        let _ = std::fs::write(format!("{}.bin", base), &c.code[..c.text_len as usize]);
        let _ = std::fs::write(format!("{}.rir", base), func.dump());
        let _ = std::fs::write(format!("{}.emit.rir", base), &c.rir_emitted);
        let (at, end, _) = relax_backend::frame::slot_layout(func, 0, true, true);
        let mut m = format!("frame {} slot-area {} of {}\n", c.frame_size, end, slot_bytes(func));
        for (k, sl) in func.slots.iter().enumerate() {
            m.push_str(&format!("slot {} {} {} at {}{}\n", k, sl.size, sl.align, at[k], if sl.arg { " arg" } else { "" }));
        }
        let _ = std::fs::write(format!("{}.frame", base), m);
    }
}

/// RELAX_PROFILE_FROM_MS=<ms>: count samples only after that long since the first sample (steady state of
/// an app: startup's O1 code stays out of the profile)
pub(super) fn profile_started() -> bool {
    let (t0, from) = T.get_or_init(|| (std::time::Instant::now(), std::env::var("RELAX_PROFILE_FROM_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0)));
    t0.elapsed().as_millis() as u64 >= *from
}

/// A slot's counted build (PGO, `counted_build`): the O3 input its counters count, one counter
/// per block of it. The counted code stays the slot's code until O3 replaces it; the counts stay
/// for every O3 build of the slot (retiers too) until a patch or a new first build drops them.
pub(super) struct FrequencyProfile {
    /// the counted RIR (its address and block count: the O3 snapshot takes the counts 1:1 when it
    /// builds from the same RIR)
    pub(super) rir: usize,
    pub(super) blocks: usize,
    /// (source position, block) of the counted RIR, sorted: a RIR stored since (an O2 build's)
    /// takes the counts by position
    pub(super) pos_blocks: Vec<(u64, u32)>,
    /// the blocks that have a counter (profile::instrument leaves out moves-only tail blocks)
    pub(super) counted: Vec<bool>,
    /// kept-heap words the counted code increments (never freed: retired counted code may still
    /// run on another thread)
    pub(super) counters: &'static [AtomicU64],
    /// the counted RIR's indirect calls and what each was seen to call (kept as the counters are)
    pub(super) ic_keys: Vec<IcKey>,
    pub(super) ics: &'static [IndirectSiteIc],
}

/// RELAX_OPT=-twinpgo: SPEC-V twins get no counted build, and their bases neither their
/// counts nor their heat (counted_build, Unit::profile_of, take_twin_heat)
pub(super) fn twin_pgo_off(options: &relax_session::Options) -> bool {
    relax_backend::stats::opt_off(options, "-twinpgo")
}

impl Unit {
    /// Slot `id`'s counted build's profile, or (a SPEC-V base that has none) its twin's: the same
    /// body, which ran in the base's place while its verdict was out (counts_for maps it by
    /// source position).
    pub(super) fn profile_of(&self, id: u32) -> Option<&FrequencyProfile> {
        if matches!(*self.fns[id as usize].key(), FnKey::Ctfe(_)) { return None; }
        self.frequency_profiles.get(&id).or_else(|| self.plain_twin_of(id).and_then(|t| self.frequency_profiles.get(&t)))
    }

    /// The PGO counts slot `id`'s O3 build puts on the blocks of `rir` (its O3 input or a
    /// snapshot callee's): its profile's (`profile_of`), None when it has none or nothing ran.
    pub(crate) fn pgo_counts_for(&self, id: u32, rir: &relax_backend::rir::Func) -> Option<Vec<f32>> {
        self.profile_of(id).and_then(|p| p.counts_for(rir))
    }

    /// `pgo_counts_for` for a snapshot callee: the counts its window ended with (`settle_counts`)
    /// where it has ended, so every build that takes the callee in meanwhile puts the same counts
    /// on it; its live counts while it is still counting.
    pub(crate) fn pgo_callee_counts(&self, id: u32, rir: &relax_backend::rir::Func) -> Option<Vec<f32>> {
        let p = self.profile_of(id)?;
        let settled = SETTLED_COUNTS.lock().unwrap_or_else(|e| e.into_inner()).get(&(p.counters.as_ptr() as usize)).cloned();
        match settled {
            Some(v) => p.counts_from(rir, &|b| v[b]),
            None => p.counts_for(rir),
        }
    }

    /// Slot `id`'s PGO counts as (source position, executions of the counted block holding it),
    /// for makepad inspect `asm` (None: the slot has no counted build). The positions are the
    /// counted (pre-O3) RIR's: the fn's own code, not what O3 inlines into it later.
    pub(crate) fn pgo_counts(&self, id: u32) -> Option<Vec<(u64, u64)>> {
        if matches!(*self.fns[id as usize].key(), FnKey::Ctfe(_)) { return None; }
        let p = self.frequency_profiles.get(&id)?;
        Some(p.pos_blocks.iter().filter(|(_, b)| p.counted.get(*b as usize).copied().unwrap_or(false)).map(|&(pos, b)| (pos, p.counters[b as usize].load(Ordering::Relaxed))).collect())
    }
}

impl FrequencyProfile {
    /// The counts for the blocks of `rir` (the O3 input), None when nothing ran.
    pub(super) fn counts_for(&self, rir: &relax_backend::rir::Func) -> Option<Vec<f32>> {
        self.counts_from(rir, &|b| self.counters[b].load(Ordering::Relaxed))
    }

    /// `counts_for` with the counter of block b read by `read`.
    pub(super) fn counts_from(&self, rir: &relax_backend::rir::Func, read: &dyn Fn(usize) -> u64) -> Option<Vec<f32>> {
        let c = |b: usize| if self.counted[b] { read(b) as f32 } else { -1.0 };
        if (0..self.counters.len()).all(|b| read(b) == 0) {
            return None;
        }
        if rir as *const _ as usize == self.rir && rir.blocks.len() == self.blocks {
            return Some((0..self.blocks).map(c).collect());
        }
        Some(rir.blocks.iter().map(|b| {
            let mut n = -1.0f32;
            for p in b.pos.iter().chain(std::iter::once(&b.term_pos)) {
                let k = self.pos_blocks.partition_point(|x| x.0 < *p);
                for &(q, blk) in &self.pos_blocks[k..] {
                    if q != *p { break; }
                    n = n.max(c(blk as usize));
                }
            }
            n
        }).collect())
    }
}

pub(super) fn inline_structural_freqs(f: &relax_backend::rir::Func) -> Vec<f32> {
    let nb = f.blocks.len();
    if nb == 0 { return Vec::new(); }
    // Propagate path probability over the forward CFG. Reverse postorder
    // cuts feedback edges; loop depth supplies their repeat weight instead.
    let mut seen = vec![false; nb];
    let mut order = Vec::with_capacity(nb);
    let mut stack = Vec::with_capacity(nb);
    stack.push((0usize, false));
    while let Some((b, exit)) = stack.pop() {
        if exit { order.push(b); continue; }
        if seen[b] { continue; }
        seen[b] = true;
        stack.push((b, true));
        for to in f.blocks[b].term.succs() {
            if !seen[to as usize] { stack.push((to as usize, false)); }
        }
    }
    let reach = seen;
    let depth = relax_backend::regalloc::loop_depths(f, &reach);
    let cold = relax_backend::dom::cold_blocks(f, &reach);
    order.reverse();
    let mut rank = vec![usize::MAX; nb];
    for (i, &b) in order.iter().enumerate() { rank[b] = i; }
    let weights = relax_backend::switch::CaseWeights::new(f, order.iter().copied());
    let exits = depth.iter().any(|&d| d != 0).then(|| LoopExits::new(f, &reach, &order, &rank, &cold, &weights));
    let mut mass = vec![0.0f32; nb];
    mass[0] = 1.0;
    for &b in &order {
        let forward = |to: &u32| rank[*to as usize] > rank[b] && !cold[*to as usize];
        let n = f.blocks[b].term.succs().filter(forward).count();
        if n > 0 {
            for to in f.blocks[b].term.succs().filter(forward) {
                let share = mass[b] * weights.share(b, to, n) as f32;
                mass[to as usize] += share * exits.as_ref().map_or(1.0, |e| e.scale(b, to as usize, None));
            }
        }
    }
    let legacy = relax_backend::stats::opt_env_off("-coldzero");
    // One full trip through a depth-one loop is the reference even in
    // a straight-line wrapper. A wrapper alone does not imply a hot site.
    let mut reference = if legacy { 0.01f32 } else { 8.0 };
    for (b, d) in depth.iter().enumerate() {
        let zero = if legacy { *d == 0 } else { !reach[b] || cold[b] };
        if zero {
            mass[b] = 0.0;
        } else {
            mass[b] *= 8f32.powi((*d).min(4) as i32);
            reference = reference.max(mass[b]);
        }
    }
    for v in &mut mass {
        *v /= reference;
        if legacy { *v = v.max(0.01); }
    }
    mass
}

/// A loop is left once per entry. Splitting the mass evenly at its tests
/// sends only part of it out through its exits, and the rest returns over a
/// back edge that the forward walk never follows. Each loop passed would then
/// halve what comes after it (a later loop's body fell under HOT_FREQ). So the
/// exits of a loop share its entry mass in the proportions the split gives
/// them, with inner loops solved first.
struct LoopExits {
    /// per loop (innermost first): its blocks, the next loop out, and the
    /// factor that brings its exits' share of one entry up to the whole entry
    loops: Vec<(Vec<bool>, usize, f32)>,
    /// per block: the innermost loop holding it
    inner: Vec<usize>,
}

impl LoopExits {
    fn new(f: &relax_backend::rir::Func, reach: &[bool], order: &[usize], rank: &[usize], cold: &[bool],
           weights: &relax_backend::switch::CaseWeights) -> Self {
        let nb = f.blocks.len();
        let mut inner = vec![usize::MAX; nb];
        let preds = relax_backend::regalloc::preds_of(f, reach);
        let found = relax_backend::regalloc::natural_loops(f, reach, &preds, true);
        let headers: Vec<usize> = found.iter().map(|(h, _)| *h as usize).collect();
        let parents: Vec<usize> = (0..found.len()).map(|k| {
            found[k + 1..].iter().position(|(_, m)| m[headers[k]]).map_or(usize::MAX, |j| k + 1 + j)
        }).collect();
        for (k, (_, blocks)) in found.iter().enumerate() {
            for (b, &held) in blocks.iter().enumerate() {
                if held && inner[b] == usize::MAX { inner[b] = k; }
            }
        }
        let loops = found.into_iter().zip(parents).map(|((_, blocks), parent)| (blocks, parent, 1.0)).collect();
        let mut exits = Self { loops, inner };
        let mut local = vec![0.0f32; nb];
        for (k, &h) in headers.iter().enumerate() {
            local[h] = 1.0;
            let mut out = 0.0f32;
            for &b in order.iter().filter(|&&b| exits.loops[k].0[b]) {
                let forward = |to: &u32| rank[*to as usize] > rank[b] && !cold[*to as usize];
                let n = f.blocks[b].term.succs().filter(forward).count();
                if n == 0 { continue; }
                for to in f.blocks[b].term.succs().filter(forward) {
                    let share = local[b] * weights.share(b, to, n) as f32;
                    let to = to as usize;
                    let s = share * exits.scale(b, to, Some(k));
                    if exits.loops[k].0[to] { local[to] += s; } else { out += s; }
                }
            }
            for (b, &held) in exits.loops[k].0.iter().enumerate() {
                if held { local[b] = 0.0; }
            }
            if out > 0.0 { exits.loops[k].2 = 1.0 / out; }
        }
        exits
    }

    /// The factor on the edge `b -> to`: the product of the loops it leaves,
    /// up to (not including) `upto`.
    fn scale(&self, b: usize, to: usize, upto: Option<usize>) -> f32 {
        let mut k = self.inner[b];
        let mut scale = 1.0;
        while k != usize::MAX && Some(k) != upto && !self.loops[k].0[to] {
            scale *= self.loops[k].2;
            k = self.loops[k].1;
        }
        scale
    }
}

#[cfg(test)]
#[test]
fn structural_frequency_shares_mass_between_cases() {
    use relax_backend::rir::{Cls, Cond, Func, Inst, Term};
    let mut f = Func::new("cases".into(), 0);
    let x = f.vreg(Cls::I);
    f.params.push(x);
    for _ in 0..7 { f.block(); }
    for i in 0..3 {
        let c = f.vreg(Cls::I);
        let (cond, t, e) = if i == 1 { (Cond::Ne, 2, 5) } else { (Cond::Eq, i + 4, i + 1) };
        let b = &mut f.blocks[i as usize];
        b.insts.push(Inst::ICmpI(cond, false, c, x, i as i64));
        b.term = Term::Branch(c, t, e);
    }
    for b in &mut f.blocks[3..] { b.term = Term::Ret(vec![]); }
    assert_eq!(&inline_structural_freqs(&f)[3..], &[0.03125; 4]);
    // Changing the last discriminant starts a new distribution.
    let y = f.vreg(Cls::I);
    f.params.push(y);
    if let Inst::ICmpI(_, _, _, v, _) = &mut f.blocks[2].insts[0] { *v = y; }
    let freq = inline_structural_freqs(&f);
    assert_eq!(freq[4], freq[5]);
    assert_eq!(freq[4], 2.0 * freq[6]);
}

#[cfg(test)]
#[test]
fn tier_up_structural_frequency_excludes_cold_and_unreachable_paths() {
    use relax_backend::rir::{Cls, Func, Term};
    let mut f = Func::new("paths".into(), 0);
    let cond = f.vreg(Cls::I);
    f.params.push(cond);
    for _ in 0..5 { f.block(); }
    f.blocks[0].term = Term::Branch(cond, 1, 2);
    f.blocks[1].term = Term::Ret(vec![]);
    f.blocks[2].term = Term::Jump(3);
    f.blocks[4].term = Term::Ret(vec![]);
    assert_eq!(inline_structural_freqs(&f), [0.125, 0.125, 0.0, 0.0, 0.0]);
}

#[cfg(test)]
#[test]
fn tier_up_structural_frequency_keeps_mass_after_each_loop() {
    use relax_backend::rir::{Cls, Func, Term};
    let shape = |terms: &[Term]| {
        let mut f = Func::new("loops".into(), 0);
        let cond = f.vreg(Cls::I);
        f.params.push(cond);
        for t in terms {
            f.block();
            f.blocks.last_mut().unwrap().term = match t { Term::Branch(_, a, b) => Term::Branch(cond, *a, *b), t => t.clone() };
        }
        inline_structural_freqs(&f)
    };
    let c = relax_backend::rir::VReg(0);
    // Three loops in a row: each body as hot as the first, the tail as the entry.
    let seq = shape(&[Term::Jump(1), Term::Branch(c, 2, 3), Term::Jump(1), Term::Branch(c, 4, 5), Term::Jump(3),
        Term::Branch(c, 6, 7), Term::Jump(5), Term::Ret(vec![])]);
    assert_eq!([seq[2], seq[4], seq[6]], [0.5; 3], "{seq:?}");
    assert_eq!(seq[7], seq[0]);
    // An inner loop leaves the rest of its outer body as hot as the part before it.
    let nest = shape(&[Term::Jump(1), Term::Branch(c, 2, 6), Term::Jump(3), Term::Branch(c, 4, 5), Term::Jump(3),
        Term::Jump(1), Term::Ret(vec![])]);
    assert_eq!(nest, [0.03125, 0.25, 0.125, 1.0, 0.5, 0.125, 0.03125]);
}

/// The source position of the instruction a JIT pc is in (current or retired code of its slot).
pub(super) fn pc_source_pos(u: &Unit, pc: u64) -> Option<u64> {
    let (start, _, id) = u.code.read().unwrap_or_else(|e| e.into_inner()).entry_at(pc)?;
    let f = &u.fns[id as usize];
    let map = if pc >= f.code && pc < f.code + f.code_len as u64 {
        &f.meta().pc_map
    } else {
        &f.history().retired.iter().find(|r| pc >= r.0 && pc < r.0 + r.1 as u64)?.2
    };
    let off = (pc - start) as u32;
    // profiles key source places: without the inline context (positions matched as before it)
    map.lookup(off).map(relax_backend::rir::pos_plain)
}

#[derive(Clone)]
pub struct FieldSite {
    pub func: String,
    pub file: u32,
    pub line_lo: u32,
    pub line_hi: u32,
    pub at: String,
    pub ty: String,
    pub field: u32,
    pub fname: String,
    pub off: u32,
    pub size: u32,
    pub ssize: u32,
    pub salign: u32,
    pub fixed: bool,
}

pub fn field_note(s: FieldSite) {
    let _k = crate::zone_alloc::kept();
    let mut g = FIELD_SITES.lock().unwrap();
    let m = g.get_or_insert_with(std::collections::HashMap::new);
    m.entry((s.func.clone(), s.ty.clone(), s.field, s.file, s.line_lo)).or_insert_with(|| s.clone());
}

pub(super) fn field_prof_write() {
    let Some(path) = std::env::var("RELAX_FIELD_PROF").ok().filter(|s| !s.is_empty()) else { return };
    // samples per (file, byte) sorted, so a line's samples are one range sum
    let mut by_file: std::collections::HashMap<u32, Vec<(u32, u64)>> = std::collections::HashMap::new();
    if let Some(h) = FIELD_HIST.lock().unwrap().as_ref() {
        for (&pos, &n) in h {
            by_file.entry((pos >> 32) as u32).or_default().push((pos as u32, n));
        }
    }
    for v in by_file.values_mut() {
        v.sort_unstable();
        let mut acc = 0u64;
        for x in v.iter_mut() {
            acc += x.1;
            x.1 = acc;
        }
    }
    let line_samples = |file: u32, lo: u32, hi: u32| -> u64 {
        let Some(v) = by_file.get(&file) else { return 0 };
        let a = v.partition_point(|x| x.0 < lo);
        let b = v.partition_point(|x| x.0 <= hi);
        if b == 0 || b <= a {
            return 0;
        }
        v[b - 1].1 - if a > 0 { v[a - 1].1 } else { 0 }
    };
    let g = FIELD_SITES.lock().unwrap();
    let Some(m) = g.as_ref() else { return };
    // a source line shared by several instances (a generic fn's monomorphs, or one inlined
    // into many callers) gets its samples once, split evenly over the types accessed there
    let mut per_line: std::collections::HashMap<(u32, u32), std::collections::HashSet<&str>> = std::collections::HashMap::new();
    for s in m.values() {
        per_line.entry((s.file, s.line_lo)).or_default().insert(s.ty.as_str());
    }
    let mut out = String::new();
    for s in m.values() {
        let k = per_line.get(&(s.file, s.line_lo)).map_or(1, |x| x.len().max(1)) as u64;
        let n = line_samples(s.file, s.line_lo, s.line_hi) / k;
        if n == 0 {
            continue;
        }
        out.push_str(&format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n", n, s.func, s.at, s.ty, s.field, s.fname, s.off, s.size, s.ssize, s.salign, s.fixed as u8));
    }
    drop(g);
    let tmp = format!("{}.tmp", path);
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Writes the RELAX_PROFILE table and the dumped fns' per-instruction samples.
pub(super) fn profile_write() {
    let Some(p) = profile_path() else { return };
    if field_prof_on() {
        field_prof_write();
    }
    let g = PROFILE.lock().unwrap();
    let Some(m) = g.as_ref() else { return };
    let mut rows: Vec<(&String, &(u64, bool, u32))> = m.iter().collect();
    rows.sort_unstable_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(b.0)));
    let mut out = String::new();
    for (name, (n, t1, len)) in rows {
        out.push_str(&format!("{}\t{}\t{}\t{}\n", n, if *t1 { 1 } else { 0 }, len, name));
    }
    drop(g);
    let tmp = format!("{}.tmp", p);
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(&tmp, p);
    }
    // per-instruction samples of dumped fns: `<offset hex> <samples>` (offsets into the current code,
    // i.e. the .t1.bin once O3 installed)
    let codes = PC_CODE.lock().unwrap().clone().unwrap_or_default();
    if let Some(pm) = PC_PROFILE.lock().unwrap().as_ref() {
        let mut by: std::collections::HashMap<&String, Vec<(u32, u64)>> = std::collections::HashMap::new();
        for ((name, code, off), n) in pm {
            if codes.get(name).map(|c| c.0) == Some(*code) {
                by.entry(name).or_default().push((*off, *n));
            }
        }
        for (name, mut v) in by {
            if let Some(base) = dump_base(name) {
                v.sort_unstable();
                let s: String = v.iter().map(|(o, n)| format!("{:x} {}\n", o, n)).collect();
                let t1 = codes.get(name).map_or(false, |c| c.1);
                let _ = std::fs::write(format!("{}{}.prof", base, if t1 { ".t1" } else { "" }), s);
            }
        }
    }
}

/// RELAX_O3_PROGRESS: a thread writes the progress file (o3_progress_write) from the first
/// JIT call on.
#[inline]
pub(super) fn progress_start() {
    if PROGRESS.is_completed() {
        return;
    }
    progress_start_once();
}

#[cold]
#[inline(never)]
pub(super) fn progress_start_once() {
    PROGRESS.call_once(|| {
        if std::env::var_os("RELAX_O3_PROGRESS").is_none_or(|v| v.is_empty()) {
            return;
        }
        let _k = crate::zone_alloc::kept();
        let _ = crate::run_threads::spawn("run-progress", || {
            let mut last = std::time::Instant::now();
            // every 100 ms while the state moves, once a second after 5 s without a change
            let mut still = 0u32;
            while !TIER_STOP.load(Ordering::SeqCst) {
                if o3_progress_write(&mut last) { still = 0 } else { still = still.saturating_add(1) }
                if !crate::run_threads::sleep(std::time::Duration::from_millis(if still >= 50 { 1000 } else { 100 })) { break; }
            }
        });
    });
}

/// RELAX_O3_PROGRESS=<path>: the O3 state as one line `pending installs` rewritten every 100 ms,
/// for a benchmark that times only once the optimised code has settled: `pending` = builds queued or
/// running or counting (PGO), plus one while the startup phase holds the workers; `installs` = O3 installs so far.
/// The file exists from the first write on; a program that never reads it pays nothing.
/// O3 builds queued, and running now, with the slot of one running (postframe::activity: the
/// run's JIT ring, makepad inspect `jit`).
pub(crate) fn o3_counts() -> (u64, u64, Option<u32>) {
    let queued = queue::counts()[2] as u64;
    let active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    (queued, active.len() as u64, active.first().copied())
}

/// O3 builds finished so far (installed, dropped or failed: a worker's job ended).
pub(crate) fn o3_finished() -> u64 {
    TIER1_FINISHED.load(Ordering::Relaxed)
}

/// The body of `sampler_thread` (jit.rs).
pub(super) fn sampler_thread_body(started: &'static std::sync::OnceLock<std::time::Instant>) {
    // macOS coalesces the timers of background-QoS threads (a process started from a
    // daemon or a script): a 2 ms sleep then lasts tens of ms and loops never get enough
    // samples to tier up. The sampler asks for interactive QoS (no coalescing).
    makepad_cpu_budget::set_thread_class(makepad_cpu_budget::INTERACTIVE);
    let mut wait = os::sample::Wait::new();
    let mut pcs: Vec<os::sample::Sample> = Vec::with_capacity(4096);
    let mut selfs: Vec<os::sample::Sample> = Vec::with_capacity(1024);
    let mut last = std::time::Instant::now();
    let mut last_write = std::time::Instant::now();
    let mut last_batch = std::time::Instant::now();
    let periods = sample_periods();
    let mut period_index = 0;
    // wakes in a row in which no sampled thread was on a CPU (macOS: an idle app); past
    // IDLE_WAKES the sampler sleeps IDLE_MS between looks instead of SAMPLE_MS (a 500 Hz
    // suspend / resume of every JIT thread of an idle app cost ~8% of a core). A sample's
    // weight is capped by the thread's CPU time, so the longer sleep does not over-credit it.
    const IDLE_WAKES: u32 = 50;
    const IDLE_MS: u64 = 20;
    let mut idle_wakes = 0u32;
    // Settled: no lazy compile, no O3 queue push and no O3 install for SETTLED_AFTER. The
    // samples of a settled program find nothing to promote, yet at SAMPLE_MS they suspended
    // every JIT thread 500 times a second (an animating app: the sampler thread alone used
    // ~25 ms of CPU per second, after the O3 queue had drained). Settled, it looks every
    // SETTLED_MS (each sample weighs the elapsed time, capped at 16 SAMPLE_MS: full credit at
    // 32 ms), so a loop that turns hot is still promoted after one or two looks, and the
    // first compile, push or install puts it back on SAMPLE_MS. Diagnostic cadences
    // (RELAX_SAMPLE_MS) are kept as given.
    loop {
        crate::lifeline::beat();
        let period = periods[period_index];
        period_index = (period_index + 1) % periods.len();
        // Linux selects irregular observations from its perf stream. Drain
        // often enough to avoid overflowing the ring even for long intervals.
        let sleep_ms = if cfg!(target_os = "linux") && periods.len() > 1 { period.min(32) } else { period };
        let sleep_ms = if idle_wakes >= IDLE_WAKES { sleep_ms.max(IDLE_MS) } else { sleep_ms };
        let settled = update_sampler_settled();
        let sleep_ms = if settled { sleep_ms.max(SETTLED_MS) } else { sleep_ms };
        wait.sleep(sleep_ms);
        if TIER_STOP.load(Ordering::SeqCst) || crate::run_threads::ending() { break; }
        // Direct-PC samplers use the time since the previous wake. Linux's ring
        // supplies each observation's own period instead. A sleep the OS stretched
        // (timer coalescing of low-QoS / nice'd processes: 2 ms became ~18 ms on the bench
        // mini) weighs more, so hotness tracks CPU time, not the number of wake-ups
        let now = std::time::Instant::now();
        let weight = ((now - last).as_secs_f64() * 1000.0 / SAMPLE_MS as f64).round().clamp(1.0, 16.0) as u32;
        last = now;
        let _job = compile_job();
        let (lo, hi) = (EXEC_LO.load(Ordering::Relaxed), EXEC_HI.load(Ordering::Relaxed));
        {
            let g = SAMPLED.lock().unwrap();
            let mut on_cpu = false;
            for (_, _, h) in g.iter() {
                on_cpu |= os::sample::read(h, &mut pcs, &mut selfs, lo, hi, weight);
            }
            idle_wakes = if on_cpu { 0 } else { idle_wakes.saturating_add(1) };
        }
        if sample_trace() {
            let t = started.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() * 1000.0;
            let threads = SAMPLED.lock().map(|g| g.len()).unwrap_or(0);
            eprintln!("sampler: t={:.1} ms, {} threads, {} pcs", t, threads, pcs.len());
        }
        // the samples go to the owner in batches, one unit call per SAMPLE_BATCH (not one per
        // 2 ms wake: an animating app at idle woke the owner 500 times a second for them)
        if !TIER_STOP.load(Ordering::SeqCst) && last_batch.elapsed() < SAMPLE_BATCH && pcs.len() < SAMPLE_BATCH_PCS && selfs.len() < SAMPLE_BATCH_PCS {
            continue;
        }
        last_batch = std::time::Instant::now();
        let profiling = profile_path().is_some() && profile_started();
        // a wasm export's run: every slot's CPU samples decide which shipping bodies take O3
        // (wasm_export::sampled_hot)
        let exporting = crate::wasm_export::enabled();
        if (profiling || exporting) && !selfs.is_empty() && !TIER_STOP.load(Ordering::SeqCst) {
            owner::publish(|| {
                let _k = crate::zone_alloc::kept();
                let up = cur_unit();
                if !up.is_null() {
                    let u = unsafe { &*up };
                    if exporting {
                        crate::wasm_export::note_samples(u, selfs.iter().filter_map(|s| u.find_fn(s.pc).map(|id| (id, s.weight as u64))));
                    }
                    if !profiling {
                        return;
                    }
                    if field_prof_on() {
                        let mut fh = FIELD_HIST.lock().unwrap();
                        let fh = fh.get_or_insert_with(std::collections::HashMap::new);
                        for &os::sample::Sample { pc, weight } in &selfs {
                            if let Some(pos) = pc_source_pos(u, pc) {
                                *fh.entry(pos).or_insert(0) += weight as u64;
                            }
                        }
                    }
                    {
                        let mut g = PROFILE.lock().unwrap();
                        let m = g.get_or_insert_with(std::collections::HashMap::new);
                        let mut pp = PC_PROFILE.lock().unwrap();
                        let pm = pp.get_or_insert_with(std::collections::HashMap::new);
                        let mut pc_code = PC_CODE.lock().unwrap();
                        let pcm = pc_code.get_or_insert_with(std::collections::HashMap::new);
                        for &os::sample::Sample { pc, weight } in &selfs {
                            if let Some(id) = u.find_fn(pc) {
                                let f = &u.fns[id as usize];
                                let t1 = !f.history().retired.is_empty();
                                let e = m.entry(f.name().to_string()).or_insert((0, t1, f.code_len));
                                e.0 += weight as u64;
                                e.1 = t1;
                                e.2 = f.code_len;
                                // per-instruction counts of the dumped fns' current code
                                if pc >= f.code && pc < f.code + f.code_len as u64 && dump_base(&f.name()).is_some() {
                                    *pm.entry((f.name().to_string(), f.code, (pc - f.code) as u32)).or_insert(0) += weight as u64;
                                    pcm.insert(f.name().to_string(), (f.code, t1));
                                }
                            }
                        }
                    }
                    if last_write.elapsed().as_millis() >= 500 {
                        last_write = std::time::Instant::now();
                        profile_write();
                    }
                }
            });
        }
        selfs.clear();
        pcs.clear();
    }
}

/// The unit is going away (end of `makepad test` / run): the background O3 and sampler
/// threads must not touch it again. They take the unit lock for every access to it, so
/// holding the lock from here on (never released: the process is ending) stops them.
impl Unit {
    /// Ends the run's code: nothing executes it from here on, so every thread in it leaves at its
    /// next instruction (`end_on_fault`, whichever native call it is in now returns first). Compiles
    /// in flight finish and their code is never reached. Its addresses are never reused. The flag
    /// goes up only once the code no longer executes: a lazy call that sees it jumps into that code
    /// to fault there, and until the flip is done that address would run. One caller, once.
    pub(crate) fn end_code(&self) {
        if self.glue_end == 0 || self.code_ended.load(Ordering::Acquire) {
            return;
        }
        let page = os::mem::page_size();
        let hi = (self.exec_base + self.exec_size - os::mem::CODE_TAIL) & !(page - 1);
        // (its entry glue is of the ended run too, it just keeps running)
        crate::stale::register_run_end(self.exec_base, hi, format!("unit {:#x}", self.exec_base));
        os::mem::end_code(self.glue_end, (hi - self.glue_end) as usize);
        self.code_ended.store(true, Ordering::Release);
        #[cfg(windows)]
        unsafe {
            os::win32::SetEvent(self.end_event);
        }
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        if self.staging { return; }
        // inspect's requests on this unit that wait for the owner find it gone, one being served
        // finishes first
        crate::inspect::patches::Instruments::get(self, None).end();
        #[cfg(windows)]
        unsafe {
            os::win32::CloseHandle(self.end_event);
        }
        crate::domain::forget_tls_keys(self.syms.dom0());
        if !self.retired {
            crate::borrowck::lazy::stop();
        }
        // checks ahead in flight finish against this unit's program first
        {
            let _w = front_write();
            queue::retire_front(&self.front);
        }
        lowered_end();
        // Only the unit the process-wide O3 machinery (tier threads: TIER_UNIT; sampler:
        // UNIT) can reach is stopped, and its lock is kept: a build that loaded the pointer
        // must never resume on a freed unit. Any other unit (never ran code, never tiered)
        // leaves the lock alone -- taking it here left it held by a thread that was gone, and
        // the next unit dropped on another thread spun in lock_unit forever.
        let me = self as *mut Unit;
        if self.tier1.is_some() && (TIER_UNIT.load(Ordering::SeqCst) == me || unsafe { UNIT } == me) {
            TIER_STOP.store(true, Ordering::SeqCst);
            // parked O3 workers see the stop and end
            tier_wake_all();
            if profile_path().is_some() {
                profile_write();
            }
            TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
            if !owner::is_owner() {
                // A popped O3 job registers in TIER_ACTIVE before it loads TIER_UNIT, so
                // once TIER_UNIT is null and TIER_ACTIVE is empty no build can still reach this
                // unit. The sampler uses UNIT only under the lock: clear it under the lock.
                // Keeping the lock instead (the old way) left it held by a thread that may be
                // gone, and the next unit retired on another thread spun forever
                // (serve::lazy_tests in the parallel lib suite).
                while !TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    std::thread::yield_now();
                }
            }
            // A pending owner fold must also see retirement on owner-thread drop.
            owner::call(owner::Class::Program, || {
                if unsafe { UNIT } == me {
                    unsafe { UNIT = std::ptr::null_mut() };
                }
            });
        }
        // A unit that never tiered has no tier thread or sampler on it, and may still be the
        // runtime's: a thread that starts later must not read a freed one.
        if self.tier1.is_none() && unsafe { UNIT } == me {
            unsafe { UNIT = std::ptr::null_mut() };
        }
        // a retired unit's code and data go with it (nothing calls into it any more); the
        // program's own unit lives to process exit
        crate::coverage::forget(self);
        if !std::thread::panicking() { self.flush_query_errors(true); }
        if self.retired {
            let rest = UNIT_DATA_SIZE + UNIT_RW_SIZE + (crate::syms::SYM_CAP * 8) as u64;
            os::mem::release(self.exec_base, self.exec_size as usize, rest as usize);
            // Only what it used stays taken: the rest never was the address of anything, and each
            // restart would take 1.8 GB of address space for good. (Windows: a reservation goes
            // back whole or not at all.)
            #[cfg(unix)]
            {
                let page = os::mem::page_size();
                for (next, end) in [(&self.code_next, self.exec_base + self.exec_size), (&self.data_next, self.data_end), (&self.rw_next, self.rw_end)] {
                    let from = (next.load(Ordering::Acquire) + page - 1) & !(page - 1);
                    if from < end {
                        os::mem::free(from, (end - from) as usize);
                    }
                }
            }
            os::mem::free(self.syms.classes, crate::syms::SYM_CAP);
            self.sandbox.release();
            // the slot segments: stubs first, then the table words and tier records (the thunks
            // went with the code area)
            for seg in 0..relax_backend::rir::SLOT_SEGS {
                // no-codegen: segment 0 is the precompiled glue (pools in the binary, the static
                // table) and the only segment; its tier records alone were mapped for this unit
                if seg == 0 && self.prog.session.options.no_codegen {
                    if let Some(&(off, len)) = self.nc_window.get() {
                        os::mem::free(self.slots.tier(0), len as usize * TIER_REC);
                        nc_window_free(off);
                    }
                    continue;
                }
                if self.slots.has_seg(seg) {
                    let count = relax_backend::rir::SlotTable::seg_slots(seg);
                    os::mem::release(self.slots.seg_base(1, seg), count * STUB_SIZE, count * (self.slots.table_stride() as usize + TIER_REC));
                }
            }
        }
        #[cfg(unix)]
        fork_locks::unregister(self);
    }
}

/// An auxiliary unit (the proc-macro world) is about to be dropped mid-run: compile jobs are
/// parked, the speculative queue forgets it (its slot ids mean nothing to another unit) and the
/// runtime's unit pointer no longer names it. Its Drop then leaves the process-wide machinery
/// alone. Called with no unit lock held.
pub unsafe fn retire_unit(up: *mut Unit) {
    pause_compile_jobs("unit's retirement", false);
    owner::call(owner::Class::Program, || {
        (&mut *up).flush_cache_records();
        (&mut *up).retired = true;
        if SPEC_UNIT.load(Ordering::Acquire) == up {
            SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
        }
        // its queued ids and its slots in the build state, also when speculation is on another
        // unit: a unit allocated at its address later must not take them
        queue::retain(|job| !matches!(job, queue::Job::Spec(unit, _) | queue::Job::Reach(unit, _, _) | queue::Job::O2(unit, _, _) if *unit == up as usize));
        forget_unit_slots(up as usize);
        if UNIT == up {
            UNIT = std::ptr::null_mut();
        }
        if AUX_UNITS_ANY.load(Ordering::Acquire) {
            let mut aux = AUX_UNITS.lock().unwrap_or_else(|e| e.into_inner());
            aux.retain(|&p| p != up as usize);
            AUX_UNITS_ANY.store(!aux.is_empty(), Ordering::Release);
        }
    });
    resume_compile_jobs(false);
}

/// A retiring unit's slots in the process-wide build state, which is keyed by the unit's address:
/// gone. A unit allocated at that address later (the program's, after a build script's or the
/// proc-macro world's unit) read them as its own: `complete_provisional` and the O2 and O3 builds
/// indexed its `fns` with the other unit's ids ("AppendVec index out of bounds"), and the twin,
/// startup and aot queues would speculate on them. Returns how many entries went.
pub(super) fn forget_unit_slots(unit: usize) -> usize {
    fn lock<T>(m: &relax_session::sync::Mutex<T>) -> relax_session::sync::MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }
    let mut gone = 0;
    let mut mine = |k: usize| {
        let it = k == unit;
        gone += usize::from(it);
        !it
    };
    lock(&PROVISIONAL).retain(|e| mine(e.0));
    lock(&O2_LATER).retain(|e| mine(e.0));
    lock(&O1V_HELD).retain(|e| mine(e.0));
    lock(&TWIN_O3_BASES).retain(|e| mine(e.0));
    lock(&TWIN_AWAIT).retain(|e| mine(e.0));
    lock(&TWIN_PENDING).retain(|e| mine(e.0));
    lock(&UNVERIFIED_LEFT).retain(|e| mine(e.0));
    lock(&UNVERIFIED_IN).retain(|e| mine(e.0));
    lock(&STARTUP_ROOTS).retain(|e| mine(e.0));
    lock(&STARTUP_CACHED).retain(|e| mine(e.0));
    lock(&AOT_DEFERRED).retain(|e| mine(e.0));
    {
        let mut b = lock(&BASE);
        b.hit.retain(|e| mine(e.0));
        b.twins.retain(|e| mine(e.0));
    }
    for set in [&COMPLETING, &O2_SEEN, &O1V_SEEN, &O1V_STANDALONE] {
        if let Some(s) = lock(set).as_mut() {
            s.retain(|e| mine(e.0));
        }
    }
    if let Some(m) = lock(&LINKED_PROVISIONAL).as_mut() {
        m.retain(|k, _| mine(k.0));
    }
    if let Some(s) = OFFERED.get() {
        lock(s).retain(|e| mine(e.0));
    }
    lock(&TWIN_USERS).retain(|k, _| mine(k.0));
    lock(&O3_BUILD_NOTES).retain(|k, _| mine(k.0));
    gone
}

/// The settled sampler's period (sampler_thread)
pub(super) const SETTLED_MS: u64 = 32;

pub fn jit_settled() -> bool {
    !UNSETTLED.load(Ordering::Relaxed)
}

pub(super) fn sampler_activity() -> u64 {
    busy::activity()
}

pub(crate) fn start_cpu_budget() {
    let mut activity = SAMPLER_ACTIVITY.lock().unwrap();
    *activity = Some((sampler_activity(), std::time::Instant::now()));
    UNSETTLED.store(true, Ordering::Relaxed);
    SAMPLER_SETTLED.store(false, Ordering::Relaxed);
    BUDGET_RUN.store(true, Ordering::Release);
}

// Ordinary runs have no PC sampler. Reuse the existing monitor's tick so they still report
// when they settle, without enabling profiling or adding a polling thread.
pub(crate) fn poll_settled() {
    if !sampling_on() {
        update_sampler_settled();
    }
}

/// The sampling period a newly opened source starts with at least (ms; Linux: the kernel's period)
#[cfg(target_os = "linux")]
pub(crate) fn sampler_period_floor() -> u64 {
    if SAMPLER_SETTLED.load(Ordering::Relaxed) { SETTLED_MS } else { SAMPLE_MS }
}

/// makepad inspect `why-tier uncounted`: the slots whose calls are not counted, so they never
/// queue O3 -- still counting (T_COUNTING) with their count stub not their entry (other code was
/// installed over it: false), or of a counted kind (counted_key) with code below O3 and never
/// armed (no count stub, tier state 0: true).
pub(crate) fn tier_uncounted(u: &Unit) -> Vec<(u32, bool)> {
    if u.tier1.is_none() {
        return Vec::new();
    }
    let mut v = Vec::new();
    for id in 0..u.fns.len() as u32 {
        let f = &u.fns[id as usize];
        if !f.is_compiled() {
            continue;
        }
        let (state, stub) = unsafe {
            let rec = tier_rec(&u.slots, id);
            ((*rec.add(3)).load(Ordering::Relaxed), (*rec.add(2)).load(Ordering::Relaxed))
        };
        if state == T_COUNTING && stub != 0 && slot_word(u, id) != stub {
            v.push((id, false));
        } else if state == 0 && stub == 0 && f.code_len > 0 && counted_key(u, f.key()) && u.forward_of(id).is_none()
            && !matches!(crate::inspect::codever::kind_at(u, f.code).tier, tier::O3 | tier::INSTRUMENTED_O3)
        {
            v.push((id, true));
        }
    }
    v
}

/// The slots stuck below O3 (tier_explain's STUCK verdicts): their calls turned hot and stopped
/// being counted, their code is not O3, and nothing will build it: no queue, build, counted window
/// or verdict is pending. With each its verdict. Unit read (owner job).
pub(crate) fn tier_stuck(u: &Unit) -> Vec<(u32, String)> {
    if u.tier1.is_none() {
        return Vec::new();
    }
    let mut v = Vec::new();
    // (a slot's own place in the queue is a walk of all of it: thousands of slots wait in a cold run)
    let queued = queue::tier_queued();
    for id in 0..u.fns.len() as u32 {
        let f = &u.fns[id as usize];
        if !f.is_compiled() || f.code_len == 0 || unsafe { (*tier_rec(&u.slots, id).add(3)).load(Ordering::Relaxed) } != T_QUEUED {
            continue;
        }
        if queued.contains(&id) || matches!(crate::inspect::codever::kind_at(u, f.code).tier, tier::O3 | tier::INSTRUMENTED_O3) {
            continue;
        }
        let (verdict, _) = tier_explain_at(u, id, None);
        if verdict.starts_with(STUCK_VERDICT) {
            v.push((id, verdict));
        }
    }
    v
}

/// The stuck slots of `tier_stuck` by reason: the most common first (reason, slots, first slots)
pub(crate) fn tier_stuck_reasons(stuck: &[(u32, String)]) -> Vec<(String, Vec<u32>)> {
    let mut by: Vec<(String, Vec<u32>)> = Vec::new();
    for (id, verdict) in stuck {
        // (the reason names no slot: the verdict's own text)
        let why = verdict.trim_start_matches(STUCK_VERDICT).trim_start_matches(": ").to_string();
        match by.iter_mut().find(|x| x.0 == why) {
            Some(x) => x.1.push(*id),
            None => by.push((why, vec![*id])),
        }
    }
    by.sort_by_key(|x| std::cmp::Reverse(x.1.len()));
    by
}

/// How tier_explain's verdict starts for a slot nothing will build at O3 (tier_stuck)
pub(super) const STUCK_VERDICT: &str = "STUCK below O3";

/// makepad inspect `why-tier`: slot `id`'s tier-up state now, in one verdict (why it is or is not at
/// O3, answer first) and the evidence rows `(what, state)`: the tier record (count stub armed,
/// its call weight, the decayed cost against the threshold, the loop counter), the O3 queue, the
/// counted (PGO) window, the verdict, retiers left, pins. The decision history is the tier log's
/// (inspect/tierlog.rs). Unit read (owner job).
pub(crate) fn tier_explain(u: &Unit, id: u32) -> (String, Vec<(String, String)>) {
    tier_explain_at(u, id, queue::tier_position(id))
}

/// `tier_explain`, its place in the O3 queue (`queue::tier_position`) looked up already.
pub(super) fn tier_explain_at(u: &Unit, id: u32, place: Option<(queue::TierEntry, usize, usize)>) -> (String, Vec<(String, String)>) {
    use crate::inspect::tierlog as tl;
    let mut rows: Vec<(String, String)> = Vec::new();
    let f = &u.fns[id as usize];
    let now = wall_ns();
    let ms = |ns: u64| format!("{:.0} ms", ns as f64 / 1e6);
    let kind = |a: u64| crate::inspect::codever::label(crate::inspect::codever::kind_at(u, a));
    let installed = if f.is_compiled() && f.code_len > 0 { Some(crate::inspect::codever::kind_at(u, f.code)) } else { None };
    let (hist, _, _) = tl::history(id);
    let n = |k: u8| hist.as_ref().map_or(0, |h| h.n[k as usize]);
    let last_s = |k: u8| hist.as_ref().filter(|h| h.n[k as usize] > 0).map(|h| format!("{:.1} s", h.last_ms[k as usize] as f64 / 1e3));
    let retiers = u.retiers.get(&id).copied().unwrap_or(0);
    rows.push(("installed code".into(), installed.map_or("none (not compiled yet)".to_string(), |k| crate::inspect::codever::label(k))));
    let Some(t1) = u.tier1.as_ref() else {
        return ("O3 is off for this unit (no tier-up: no count stubs, no O3 queue)".into(), rows);
    };
    let threshold = t1.threshold;
    let (state, code, stub, last_check, w5, loop_left, rate_q, (cost, spent)) = unsafe {
        let rec = tier_rec(&u.slots, id);
        let w = |i: usize| (*rec.add(i)).load(Ordering::Relaxed);
        (w(3), w(1), w(2), w(4), w(5), w(8), w(7), tier_cost_now(rec, threshold, tier_clock()))
    };
    let word = slot_word(u, id);
    let weight = call_weight(w5 & CODE_BYTES);
    let stub_in = stub != 0 && word == stub;
    let stub_state = if stub == 0 && state == T_FINAL {
        "deferred (direct final: no count stub emitted until re-armed)".to_string()
    } else if stub == 0 {
        "never armed".to_string()
    } else if state == T_QUEUED {
        "out of the slot: queued or tiered up (calls not counted; a calls entry counts again at its O3 pick)".to_string()
    } else if stub_in {
        format!("armed (counting {})", kind(code))
    } else {
        "not in the slot (other code was installed over it)".to_string()
    };
    rows.push(("count stub".into(), format!("{}; weight {} per call ({} code bytes); re-arms {}{}", stub_state, weight, w5 & CODE_BYTES, n(tl::ev::ARM), last_s(tl::ev::ARM).map_or(String::new(), |t| format!(" (last {t})")))));
    let st = match state { 0 => "not armed", T_COUNTING => "counting", T_QUEUED => "queued / tiered (calls not counted)", T_FINAL => "final (settled lukewarm code: count stub out, calls not counted)", _ => "?" };
    let half_s = COST_HALF_LIFE_NS / 1e9;
    rows.push(("tier record".into(), format!("{}; decayed cost {} of {} ({} spent since the last check {} ago in program time (wall less foreground compiles); half-life {:.1} s: O3 needs a steady ~{:.0} units/s = ~{:.0} calls/s at this weight); hot loop charged {}{}", st, cost, threshold, spent, ms(tier_clock().saturating_sub(last_check)), half_s, threshold as f64 * std::f64::consts::LN_2 / half_s, threshold as f64 * std::f64::consts::LN_2 / half_s / weight.max(1) as f64, w5 & LOOP_CHARGED != 0, if state == T_COUNTING && w5 & LOOP_HOT_AT != 0 { format!("; its own loop hot for {} with no call (queued from in there at {})", ms(tier_clock().saturating_sub(rate_q)), ms(IN_LOOP_NS)) } else { String::new() })));
    if loop_left != 0 {
        rows.push(("loop counter".into(), format!("{} back edges left of {} (each chunk's cost goes to the budget)", loop_left, (threshold / LOOP_CHUNK_DIV).max(1))));
    }
    if let Some(h) = &hist {
        let w: Vec<String> = h.windows.iter().map(|(c, q, under)| format!("{}: {} queued, {} checks under the threshold", kind(*c), q, under)).collect();
        if !w.is_empty() {
            rows.push(("cost checks by code".into(), w.join("; ")));
        }
    }
    // the O3 queue and the build running now
    let active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(&id);
    let queued = {
        let inbox = !TIER_INBOX.is_empty();
        place.map(|((_, why, at, _), ahead, total)| {
            format!("waiting ({}) for {}, {} of {} jobs go first", Q_WHY[why as usize], ms(now.saturating_sub(at)), ahead, total)
        }).or_else(|| (inbox && state == T_QUEUED).then(|| "in rt_hot's inbox (moved into the queue by the next worker)".to_string()))
    };
    rows.push(("O3 queue".into(), match (&queued, active) { (_, true) => "its O3 build runs now".into(), (Some(q), _) => q.clone(), (None, _) => "not in it".into() }));
    let counting = COUNTING.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|e| e.id == id).map(|e| (now.saturating_sub(e.at), e.counters.first().map_or(0, |c| c.load(Ordering::Relaxed)), e.lukewarm, e.parked));
    if let Some((age, entries, luke, parked)) = counting {
        rows.push(("counted (PGO) window".into(), format!("open {}, {} entries{}{}", ms(age), entries, if luke { ", lukewarm (needs work)" } else { "" }, if parked { ", PARKED (too little work)" } else { "" })));
    } else if u.frequency_profiles.contains_key(&id) {
        rows.push(("counted (PGO) window".into(), "closed: counts recorded for its O3 build".into()));
    }
    let allowed = u.o3_allowed(id);
    let awaiting = AWAIT_VERDICT.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|x| x.0 == id);
    if let Some(n) = O3_BUILD_NOTES.lock().unwrap_or_else(|e| e.into_inner()).get(&(u as *const Unit as usize, id)) {
        rows.push(("last O3 build".into(), n.clone()));
    }
    {
        let key = u as *const Unit as usize;
        let left: Vec<u32> = UNVERIFIED_LEFT.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|x| x.0 == key && x.2 == id).map(|x| x.1).collect();
        let kept = if u.linked_kept.is_empty() {
            u.kept_users.values().filter(|v| v.contains(&id)).count()
        } else {
            eprintln!("relax: kept users read before fold at {}:{}", file!(), line!());
            let mut keys: crate::fxhash::HashSet<_> = u.kept_users.iter().filter_map(|(&k, v)| v.contains(&id).then_some(k)).collect();
            keys.extend(u.linked_kept.iter().filter_map(|&(c, h)| (h == id && !u.fns[c as usize].is_o3(Ordering::Relaxed)).then_some(c)));
            keys.len()
        };
        // (a twin's state: unverified code for good, whatever its base's verdict, unless that failed)
        let vstate = |c: u32| match u.verdict_state(c) {
            Verdict::Clean => "clean", Verdict::Failed(_) => "failed", Verdict::Pending => "pending",
            Verdict::Unverifiable(_) if matches!(*u.fns[c as usize].key(), FnKey::Plain(_)) => "twin",
            Verdict::Unverifiable(_) => "unverifiable",
        };
        rows.push(("SPEC-V".into(), format!("flagged unverified {}; verdict {}; waits to be built again for: {} unverified callee(s) [{}], {} kept callee(s) turning hot",
            f.is_unverified(Ordering::Relaxed), match (u.verdict_state(id), f.key()) {
                (Verdict::Unverifiable(_), FnKey::Plain(b)) => format!("twin of #{b} (its code stays unverified)"),
                (Verdict::Unverifiable(w), _) => format!("unverifiable ({})", w),
                _ => vstate(id).to_string(),
            }, left.len(),
            left.iter().take(6).map(|&c| format!("#{} {} {}{}", c, short_name(&u.fns[c as usize].name()), vstate(c), if u.fns[c as usize].is_unverified(Ordering::Relaxed) { " flagged" } else { "" })).collect::<Vec<_>>().join(", "), kept)));
    }
    if let FnKey::Plain(_) = *f.key() {
        // the linked code that kept its call to this twin, the clause at its link and its verdict now
        let key = u as *const Unit as usize;
        let mut kept: Vec<(u32, TwinKept)> = TWIN_KEPT_AT.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|x| x.0.0 == key && x.0.2 == id).map(|x| (x.0.1, *x.1)).collect();
        kept.sort_unstable_by_key(|x| x.0);
        if !kept.is_empty() {
            rows.push(("twin calls kept".into(), format!("{} linked caller(s): {}", kept.len(), kept.iter().take(12).map(|&(c, why)| format!("#{} {} ({}; now {})", c, short_name(&u.fns[c as usize].name()), TWIN_KEPT_NAMES[why as usize], u.twin_caller_kept(c).map_or("clean, no checks", |w| TWIN_KEPT_NAMES[w as usize]))).collect::<Vec<_>>().join(", "))));
        }
    }
    if !allowed || awaiting {
        rows.push(("verdict".into(), format!("O3 {}; {}", if allowed { "allowed" } else { "not allowed" }, match u.verdict_state(id) { Verdict::Clean => "clean".to_string(), Verdict::Failed(e) => format!("failed, {} events", e.len()), Verdict::Pending => "pending".to_string(), Verdict::Unverifiable(w) => format!("unverifiable: {}", w) })));
    }
    rows.push(("O3 builds".into(), format!("{} installed, {} dropped, {} not started, {} panicked; retiers used {} of 4", n(tl::ev::O3_INSTALLED), n(tl::ev::O3_DROPPED), n(tl::ev::O3_REFUSED), n(tl::ev::O3_PANIC), retiers)));
    let pin = crate::inspect::codever::pin_of(id);
    if let Some(p) = &pin {
        rows.push(("pinned".into(), p.clone()));
    }
    if rate_q != 0 && state == T_QUEUED {
        rows.push(("rate when queued".into(), format!("{}/s", rate_q)));
    }
    // the verdict, most specific first
    let last_drop = hist.as_ref().and_then(|h| h.recent.iter().rev().find(|e| e.ev == tl::ev::O3_DROPPED || e.ev == tl::ev::O3_REFUSED).copied());
    let at_o3 = installed.is_some_and(|k| matches!(k.tier, tier::O3 | tier::INSTRUMENTED_O3));
    let verdict = if at_o3 {
        format!("runs {} code", crate::inspect::codever::label(installed.unwrap()))
    } else if let Some(p) = pin.filter(|p| p.contains("o1")) {
        format!("pinned by inspect: {}", p)
    } else if !f.is_compiled() {
        "not compiled yet (a lazy stub)".into()
    } else if active {
        "its O3 build runs now".into()
    } else if let Some(q) = queued {
        format!("queued for O3: {}", q)
    } else if let Some((age, _, luke, parked)) = counting {
        if parked { format!("parked in its counted (PGO) build for {}: lukewarm code that showed under {} RIR insts/s of its own work", ms(age), PGO_MIN_WORK) } else { format!("in its counted (PGO) window for {}{}: O3 is queued when it closes", ms(age), if luke { " (lukewarm: closes once its counts show work)" } else { "" }) }
    } else if !allowed {
        "O3 not allowed: borrow-check verdict pending or a patch without a clean verdict".into()
    } else if state == 0 {
        "never armed: no count stub was put in front of its code (a kind that is not counted -- glue, shim, foreign fn -- or code installed without one), so its calls cannot queue O3; only `tier <fn> o3` builds it".into()
    } else if state == T_COUNTING && !stub_in {
        "NOT COUNTED: its count stub is out of the slot (other code was installed over it) -- its calls are not counted, so it is never queued for O3".to_string()
    } else if state == T_FINAL {
        "final: settled lukewarm code (SETTLE-TIER) -- its count stub is out of the slot; it counts again when the program reaches new code, after the periodic re-arm, or when one of its loops turns hot".to_string()
    } else if state == T_COUNTING {
        format!("counting: decayed cost {} of {} ({:.0}%; weight {} per call, half-life {:.1} s): O3 is queued at the first call that finds it over the threshold", cost, threshold, cost as f64 * 100.0 / threshold.max(1) as f64, weight, COST_HALF_LIFE_NS / 1e9)
    } else if state == T_QUEUED {
        match last_drop {
            Some(e) if retiers >= 4 => format!("STUCK below O3: its last O3 build was {} and its 4 retiers are used up; marked queued, so its calls are not counted again", tl::describe(&e, &kind).trim_start_matches("O3 build ")),
            Some(e) => format!("STUCK below O3: marked queued (calls not counted) but in no queue; its last O3 attempt: {}", tl::describe(&e, &kind)),
            None if n(tl::ev::O3_INSTALLED) > 0 => "STUCK below O3: was at O3; its code now is not (a patch, pin or rebuild replaced it) and it is marked queued, so its calls are not counted".into(),
            None => "STUCK below O3: marked queued (calls not counted) but in no queue, and no O3 attempt recorded".into(),
        }
    } else {
        format!("tier state {}", st)
    };
    (verdict, rows)
}

pub(super) fn tier_push(id: u32, why: u8, rate: u64) {
    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::QUEUE, why, rate, 0);
    tier_push_locked(id, why, rate, wall_ns());
    // (the push woke a worker if the entry can start)
    TIER_GEN.fetch_add(1, Ordering::SeqCst);
}

pub(super) fn tier_push_locked(id: u32, why: u8, rate: u64, now: u64) {
    TIER_PUSHES.fetch_add(1, Ordering::Relaxed);
    let units = rate_units(why, rate);
    TIER_RATE_DECADES[units.checked_ilog10().map_or(0, |d| d as usize + 1)].fetch_add(1, Ordering::Relaxed);
    if TIER_RATE_TOP.fetch_max(units, Ordering::Relaxed) < units {
        TIER_RATE_TOP_ID.store(id, Ordering::Relaxed);
    }
    busy::note(busy::PUSH + (why as usize).min(Q_WHY.len() - 1));
    queue::push(queue::Job::O3((id, why, now, rate)), now);
    if tier1_trace() {
        // no unit lock here (rt_hot): the slot, not its name
        eprintln!("O3q @{:.3} queued #{} ({}) q={}", wall_ns() as f64 / 1e9, id, Q_WHY[why as usize], queue::counts()[2]);
    }
}

/// Common queue admission order, including running jobs, class, heat, age and blocking reason.
pub(crate) fn queue_view(n: usize) -> Vec<String> {
    let mut rows = queue::view(n);
    let decades: Vec<String> = TIER_RATE_DECADES.iter().enumerate().filter_map(|(d, c)| {
        let c = c.load(Ordering::Relaxed);
        (c > 0).then(|| if d == 0 { format!("0: {c}") } else { format!("1e{}: {c}", d - 1) })
    }).collect();
    let top = TIER_RATE_TOP_ID.load(Ordering::Relaxed);
    let name = (top != u32::MAX).then(|| slot_name(top).unwrap_or_else(|| format!("slot={top}")));
    rows.insert(rows.len().min(1), format!("O3 pushes by rate when queued (cost units/s, decades): {}; highest {:.2e}/s{}",
        if decades.is_empty() { "none".to_string() } else { decades.join(", ") }, TIER_RATE_TOP.load(Ordering::Relaxed) as f64,
        name.map_or_else(String::new, |n| format!(" ({n})"))));
    rows
}

/// What the compile jobs took so far (makepad inspect `jit spent`).
pub(crate) fn queue_spent(n: usize) -> Vec<String> { queue::spent(n) }

/// The queue's hold ledger, one line (`queue::held_line`).
pub(crate) fn queue_held_line() -> String { queue::held_line() }

/// The JIT pool's line of `inspect cpu` (`queue::pool_line`).
pub(crate) fn queue_pool_line() -> String { queue::pool_line() }

/// Opt-in only: no extra clocks, pass timing, allocations or statistics locks when off.
/// A live session's O3 builds outline their patched path into a private part only with
/// RELAX_OPT=+outline, and -outline keeps the in-function form (the differential's oracle).
pub(super) fn outline_requested(options: &relax_session::Options) -> bool {
    live_inline_guards(options) && relax_backend::stats::opt_off(options, "+outline") && !relax_backend::stats::opt_off(options, "-outline")
}

#[derive(Default)]
pub(super) struct Tier1Stats {
    pub(super) outline: std::collections::BTreeMap<(&'static str, &'static str), (u64, u64)>,
    pub(super) builds: u64,
    pub(super) cpu: u64,
    pub(super) phases: [u64; 3], // snapshot (including RIR rebuild), backend, install
    pub(super) passes: [u64; 16], // backend only; snapshot compiles are counted in snapshot
    pub(super) waits: Vec<u64>,
    pub(super) installs: Vec<u64>, // counts in 1 s buckets since process wall-clock origin
    pub(super) active: usize,
    pub(super) max_active: usize,
}

pub(super) fn outline_stat(event: &'static str, reason: &'static str, cpu: u64) {
    if !tier1_stats_on() { return; }
    let mut g = TIER1_STATS.lock().unwrap();
    let s = g.get_or_insert_with(Tier1Stats::default);
    crate::zone_alloc::kept_with(|| {
        let count = s.outline.entry((event, reason)).or_default();
        count.0 += 1;
        count.1 += cpu;
    });
}

pub(super) struct Tier1Active;

impl Tier1Active {
    pub(super) fn new(queued_at: u64) -> Self {
        let waited = wall_ns().saturating_sub(queued_at);
        let mut g = TIER1_STATS.lock().unwrap();
        let s = g.get_or_insert_with(Tier1Stats::default);
        crate::zone_alloc::kept_with(|| s.waits.push(waited));
        s.active += 1;
        s.max_active = s.max_active.max(s.active);
        Self
    }
}

impl Drop for Tier1Active {
    fn drop(&mut self) {
        if let Some(s) = TIER1_STATS.lock().unwrap().as_mut() { s.active -= 1; }
    }
}

/// RAII accounts for early returns and unwinding too. Only completed attempts contribute
/// CPU totals: a process exiting with builds in flight reports their count separately.
pub(super) struct Tier1Measure {
    pub(super) start: u64,
    pub(super) last: u64,
    pub(super) phase: usize,
    pub(super) phases: [u64; 3],
    pub(super) passes: [u64; 16],
    pub(super) pass_start: [u64; 16],
    pub(super) installed: bool,
}

impl Tier1Measure {
    pub(super) fn new(start: u64) -> Self {
        Self { start, last: start, phase: 0, phases: [0; 3], passes: [0; 16], pass_start: [0; 16], installed: false }
    }
    pub(super) fn phase(&mut self, phase: usize, now: u64) {
        self.phases[self.phase] += now.saturating_sub(self.last);
        if self.phase == 1 {
            let end = relax_backend::stats::pass_local();
            for i in 0..16 { self.passes[i] += end[i] - self.pass_start[i]; }
        }
        self.phase = phase;
        self.last = now;
        if phase == 1 {
            relax_backend::stats::pass_timing_on();
            self.pass_start = relax_backend::stats::pass_local();
        }
    }
}

impl Drop for Tier1Measure {
    fn drop(&mut self) {
        let now = cpu_ns();
        self.phase(2, now);
        let mut g = TIER1_STATS.lock().unwrap();
        let s = g.get_or_insert_with(Tier1Stats::default);
        s.builds += 1;
        s.cpu += now.saturating_sub(self.start);
        for i in 0..3 { s.phases[i] += self.phases[i]; }
        for i in 0..16 { s.passes[i] += self.passes[i]; }
        if self.installed {
            let bucket = (wall_ns() / 1_000_000_000) as usize;
            crate::zone_alloc::kept_with(|| s.installs.resize(s.installs.len().max(bucket + 1), 0));
            s.installs[bucket] += 1;
        }
    }
}

pub(crate) fn tier1_stats_report() {
    if !tier1_stats_on() { return; }
    let g = TIER1_STATS.lock().unwrap();
    let empty = Tier1Stats::default();
    let s = g.as_ref().unwrap_or(&empty);
    let ms = |ns: u64| ns as f64 / 1e6;
    eprintln!("relax o3-stats: builds={} cpu_ms={:.3} max_threads={} in_flight={} (completed attempts; Windows CPU is cycle-estimated)", s.builds, ms(s.cpu), s.max_active, s.active);
    for ((event, reason), (n, cpu)) in &s.outline {
        eprintln!("relax o3-stats: outline {event} ({reason}) n={n} part_cpu_ms={:.3} mean_ms={:.3} total_gap_bytes={}", ms(*cpu), ms(*cpu) / *n as f64, relax_backend::passes::OUTLINE_GAP_BYTES.load(Ordering::Relaxed));
    }
    eprintln!("relax o3-stats: pgo counted_builds={} (o3_origin={}) parked={} counted_cpu_ms={:.3} counted_dropped={} not_counted_no_rir_off_owner={} final_loop_unfinals={}", PGO_STATS[0].load(Ordering::Relaxed), PGO_O3_COUNTED.load(Ordering::Relaxed), PGO_PARKED.load(Ordering::Relaxed), ms(PGO_STATS[1].load(Ordering::Relaxed)), PGO_STATS[2].load(Ordering::Relaxed), PGO_STATS[3].load(Ordering::Relaxed), PGO_LOOP_UNFINALS.load(Ordering::Relaxed));
    let by = |k: usize| TIER_LEFT_BY[k].load(Ordering::Relaxed);
    eprintln!("relax o3-stats: left at pick recount={} loop_cold={} profiled_cold={} retiers_merged={} o2_superseded={}", by(0), by(1), by(2), RETIERS_MERGED.load(Ordering::Relaxed), O2_SUPERSEDED.load(Ordering::Relaxed));
    let p = |k: usize| TIER1_PREP[k].load(Ordering::Relaxed);
    eprintln!("relax o3-stats: preparations simplified={} reused={} missed={} first_difference body={} attrs={} presence={} preparation={} single={}", p(1), p(3), p(4), p(5), p(6), p(7), p(8), p(9));
    if let Some(line) = ahead_o3_line() {
        eprintln!("relax o3-stats: {line}");
    }
    let d = |k: usize| DEVIRT_STATS[k].load(Ordering::Relaxed);
    eprintln!("relax o3-stats: devirt sites_recorded={} rewritten={} arms={} targets_dropped={} megamorphic={}", d(0), d(1), d(2), d(3), d(4));
    let f = |k: usize| FLAT_STATS[k].load(Ordering::Relaxed);
    eprintln!("relax o3-stats: flat nocapture asked={} answered={} reused={} cpu_ms={:.3}", f(0), f(1), f(2), f(3) as f64 / 1e6);
    let (left, once, more) = profiled_left_counts();
    eprintln!("relax o3-stats: pgo profiled_left={left} left_once={once} left_more={more}");
    eprintln!("relax o3-stats: phases_cpu_ms snapshot={:.3} backend={:.3} install={:.3}", ms(s.phases[0]), ms(s.phases[1]), ms(s.phases[2]));
    let passes: Vec<String> = relax_backend::stats::PASS_NAMES.iter().enumerate().map(|(i, n)| format!("{}={:.3}", n, ms(s.passes[i]))).collect();
    eprintln!("relax o3-stats: backend_pass_ms {} (pass slots can overlap; RELAX_PASS_TIMES=wall selects wall time)", passes.join(" "));
    let mut waits = s.waits.clone();
    waits.sort_unstable();
    let pct = |p: usize| ms(waits.get((waits.len() * p).div_ceil(100).saturating_sub(1)).copied().unwrap_or(0));
    eprintln!("relax o3-stats: queue_wait_ms n={} p50={:.3} p90={:.3} p95={:.3} p99={:.3} max={:.3}", waits.len(), pct(50), pct(90), pct(95), pct(99), pct(100));
    let buckets: Vec<String> = s.installs.iter().enumerate().map(|(i, n)| format!("{}s:{}", i, n)).collect();
    eprintln!("relax o3-stats: installs_per_second {} (since process clock start; last bucket partial)", buckets.join(" "));
}

/// The clock tier-up costs decay by (tier record word 4): wall time less the time a foreground
/// compile ran. A cold run waits seconds for its lazy compiles where a warm run of the same work
/// does not; on wall time the same calls decayed further in cold, and cold and warm tiered the
/// same code differently (PGO8: warm built O2 over baseline for core generics cold left baseline).
/// On this clock both see the program's own time.
pub(super) fn tier_clock() -> u64 {
    tier_clocks().0
}

/// (tier_clock, wall_ns) from one clock read: a cost check records both (tier record words 4 and 12).
pub(super) fn tier_clocks() -> (u64, u64) {
    let now = wall_ns();
    let open = if DEMAND_COMPILES.load(Ordering::Relaxed) > 0 { now.saturating_sub(DEMAND_SINCE.load(Ordering::Relaxed)) } else { 0 };
    (now.saturating_sub(DEMAND_BUSY_NS.load(Ordering::Relaxed).saturating_add(open)), now)
}

/// The calls that waited for their code so far, and the wall ms in which at least one did.
pub fn demand_waits() -> (u64, u64) {
    (DEMAND_TOTAL.load(Ordering::Relaxed), DEMAND_BUSY_NS.load(Ordering::Relaxed) / 1_000_000)
}

pub(super) struct StartupCompile { pub(super) foreground: bool }

impl StartupCompile {
    pub(super) fn new() -> Self {
        STARTUP_COMPILES.fetch_add(1, Ordering::SeqCst);
        Self { foreground: false }
    }
    pub(super) fn foreground() -> Self {
        DEMAND_TOTAL.fetch_add(1, Ordering::Relaxed);
        if DEMAND_COMPILES.fetch_add(1, Ordering::SeqCst) == 0 {
            DEMAND_SINCE.store(wall_ns(), Ordering::Relaxed);
        }
        STARTUP_COMPILES.fetch_add(1, Ordering::SeqCst);
        Self { foreground: true }
    }
}

impl Drop for StartupCompile {
    fn drop(&mut self) {
        let now = wall_ns();
        COMPILE_LAST.store(now, Ordering::SeqCst);
        STARTUP_COMPILES.fetch_sub(1, Ordering::SeqCst);
        if self.foreground {
            DEMAND_LAST.store(now, Ordering::SeqCst);
            if DEMAND_COMPILES.fetch_sub(1, Ordering::SeqCst) == 1 {
                DEMAND_BUSY_NS.fetch_add(now.saturating_sub(DEMAND_SINCE.load(Ordering::Relaxed)), Ordering::Relaxed);
            }
        }
    }
}

// One admission polling interval without demand compiles demonstrates program progress.
// Recheck for every job: renewed foreground compilation immediately throttles new builds
// back to worker zero. In-flight builds always finish and install, even during startup.
pub(super) const TIER1_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// The first O3 worker's poll once W0_QUIET polls in a row saw nothing move (w0_activity): its
/// duties (verdict sweep, slow baseline, PGO windows, record encoding) have nothing new, and a
/// queue push still wakes it at once. Parked PGO entries are looked at once a second anyway.
pub(super) const W0_IDLE: std::time::Duration = std::time::Duration::from_secs(1);

pub(super) const W0_QUIET: u32 = 40;

pub(super) fn w0_wake() {
    if W0_IDLING.swap(false, Ordering::SeqCst) {
        queue::wake();
    }
}

/// What the first O3 worker's polls serve: when none of it moves, they find nothing to do.
pub(super) fn w0_activity() -> [u64; 8] {
    [
        TIER_GEN.load(Ordering::Relaxed),
        TIER1_FINISHED.load(Ordering::Relaxed),
        crate::borrowck::lazy::RECORDED.load(Ordering::Relaxed),
        PATCH_EPOCH.load(Ordering::Relaxed),
        crate::reload::UNVERIFIED_PATCHES.load(Ordering::Relaxed) as u64,
        SPECV_RELEASES.load(Ordering::Relaxed),
        PENDING_RECORDS.load(Ordering::Relaxed) as u64,
        (SLOW_BASE.lock().unwrap_or_else(|e| e.into_inner()).len() + TWIN_PENDING.lock().unwrap_or_else(|e| e.into_inner()).len() + COUNTING.lock().unwrap_or_else(|e| e.into_inner()).len()) as u64,
    ]
}

pub(crate) fn tier1_workers_ready() -> bool {
    DEMAND_COMPILES.load(Ordering::SeqCst) == 0
        && wall_ns().saturating_sub(DEMAND_LAST.load(Ordering::SeqCst)) >= TIER1_POLL.as_nanos() as u64
}
