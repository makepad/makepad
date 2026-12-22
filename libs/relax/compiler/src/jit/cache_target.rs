//! Emit an unlinked desktop or MakepadOS JIT cache body. The caller owns verified, target-lowered
//! RIR, its slot/symbol identities, and the target runtime's cache stamps.
//! Use the baseline optimizer's output before any process-local instrumentation.
//! In particular, indirect-call profile counters embed live pointers in integer constants.
use relax_backend::rir;
#[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
use relax_backend::arm64;
#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
use relax_backend::x64;
use rir::{Callee, CConv, Func, Inst, Reloc, RelocAt, RelocKind, Sym, SymClass};
use relax_session::{options::{CheckTarget, CpuFeatures}, Options};
use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use super::o3_baseline::{calls_in, calls_slot, frame_fits, Snap};
use crate::owner::{self, Class};
use super::x64 as host_isa;
use crate::cache::{pool_pack, pool_publish, pool_record::{FrontRecord, UnlinkedEncoding, UnlinkedOutput, WaveBytes}};
use relax_pool_wire::{Digest32, NeverCancel, recipe::AppSeal, record};

/// Platform-independent digest of the Relax packages and bundled standard
/// library. Native store keys still include the target binary's build stamps.
pub fn seed_compatibility() -> &'static str {
    let provenance = env!("RELAX_PROVENANCE");
    provenance.split_once(" jit ").map_or(provenance, |(_, jit)| jit)
}

/// The options a MakepadOS resident runs its apps with, on its own processor. Its stores' keys
/// name them, so the installer makes its keys of the same.
pub fn resident_options() -> Options {
    // The device loads every module, including ones reached only through host callbacks. The cfg
    // is makepad-jit's own, so target predicates (e.g. `platform/hal/Cargo.toml`'s
    // `not(makepad_os)`) resolve as in its build. Its code is for its pool partition's CPU class,
    // as the installer's (`configure`): a body of unknown extensions (inline assembly, such as
    // black_box's barrier) declares every extension its options allow, so a host probe (an M4's
    // dot products) would put each such body outside its partition.
    let cpu = MakepadOsTarget::resident().map_or_else(CpuFeatures::default, MakepadOsTarget::cpu);
    Options { source_eager: true, cfgs: vec!["makepad_os".into()], cpu, ..Options::default() }
}

/// The two memory barriers produced by the black_box intrinsic. Compare the
/// whole block so even an empty template with clobbers or fixups is rejected.
/// Keep the call intact through optimization and target register allocation.
fn opaque_barrier(f: &Func, block: &rir::AsmBlock, args: &[rir::VReg], results: &[rir::VReg]) -> bool {
    if !results.is_empty() { return false; }
    let inputs = match args {
        [] => Vec::new(),
        [v] if f.vregs.get(v.0 as usize) == Some(&rir::Cls::I) => vec![relax_backend::asm::PReg::int(0)],
        _ => return false,
    };
    *block == rir::AsmBlock::opaque(inputs)
}

/// An audited `asm!` leaf (`allow_effect(inline_asm, ..)`, `lower/asm.rs`): its bytes come from
/// the source alone, with no symbol, PC-relative datum, stack access or call, so they mean the
/// same on every receiver of the host's instruction set. Check them again rather than trust the
/// contract's flag.
fn audited_leaf(a: &rir::AsmBlock, args: &[rir::VReg], target: CheckTarget) -> bool {
    use relax_backend::asm::{policy, Arch};
    let host = match target {
        CheckTarget::Host => true,
        CheckTarget::LinuxX64 => cfg!(not(target_arch = "aarch64")),
        CheckTarget::LinuxArm64 => cfg!(target_arch = "aarch64"),
        _ => false,
    };
    host && a.mem.present && a.fixups.is_empty() && args.len() == a.ins.len() && a.opts & rir::ASM_NORETURN == 0
        && policy::check_contract(Arch::host(), &a.code, &[], &a.mem).is_ok()
}

// These AArch64 operations use a run-time register or no operand. Match
// the whole instruction stream and clobbers: a block with no relocations
// can still embed an address or bypass immutable dispatch.
fn cache_maintenance(f: &Func, a: &rir::AsmBlock, args: &[rir::VReg], results: &[rir::VReg]) -> bool {
    use relax_backend::asm::PReg;
    let flags = rir::ASM_NOSTACK | rir::ASM_PRESERVES_FLAGS;
    if !a.fixups.is_empty() || args.len() != a.ins.len() || results.len() != a.outs.len()
        || args.iter().chain(results).any(|v| f.vregs.get(v.0 as usize) != Some(&rir::Cls::I)) { return false; }
    let (words, tail) = a.code.as_chunks::<4>();
    if !tail.is_empty() { return false; }
    const DSB_ISH: [u8; 4] = 0xd503_3b9fu32.to_le_bytes();
    const ISB: [u8; 4] = 0xd503_3fdfu32.to_le_bytes();
    match (words, a.ins.as_slice(), a.outs.as_slice()) {
        ([DSB_ISH] | [ISB] | [DSB_ISH, ISB], [], []) => a.opts == flags && a.regs == 0 && a.writes == 0,
        ([word], [reg], []) | ([word], [], [reg]) if !reg.vec && reg.n < 31 => {
            let code = u32::from_le_bytes(*word);
            if *reg != PReg::int((code & 31) as u8) || a.regs != 1 << reg.bit() { return false; }
            match code & !31 {
                0xd53b_0020 => a.ins.is_empty() && a.writes == a.regs && a.opts == (flags | rir::ASM_NOMEM), // MRS CTR_EL0
                0xd50b_7b20 | 0xd50b_7520 => a.outs.is_empty() && a.writes == 0 && a.opts == flags, // DC CVAU, IC IVAU
                _ => false,
            }
        }
        _ => false,
    }
}

// These instructions run on the receiver. Neither the producer's CPU
// features nor its floating-point environment become part of the image.
fn target_instruction(f: &Func, inst: &Inst, target: CheckTarget) -> bool {
    match inst {
        Inst::FpEnv(..) => true,
        Inst::Cpuid(..) | Inst::Xgetbv(..) => target == CheckTarget::LinuxX64,
        Inst::Call(Callee::Asm(a), args, rets) => target == CheckTarget::LinuxArm64 && cache_maintenance(f, a, args, rets),
        _ => false,
    }
}

/// Fresh lowering can pass a function pointer through a parameter, a load,
/// a call result or a symbolic address. An immediate is never a call target,
/// even if it moves through other registers before reaching the call. Only the
/// blocks the entry reaches can call or define a pointer that reaches a call.
fn portable_calls(u: &super::Unit, raw: &Func) -> bool {
    use crate::syms::SymKind;
    let callable = |s: Sym| s.off == 0 && match u.syms.kind_ref(s.id) {
        Some(SymKind::Rt(name)) => !matches!(*name, "tls_base" | "coverage_disabled"),
        Some(SymKind::Thunk(_)) => true,
        Some(SymKind::Provided(name)) => !name.starts_with("static:"),
        Some(SymKind::Foreign(_)) => u.syms.foreign_def(s.id).is_some_and(|d| u.prog.def(d).kind == crate::program::DefKind::ForeignFn),
        _ => false,
    };
    let mut indirect = false;
    for inst in raw.blocks.iter().flat_map(|b| &b.insts) {
        match inst {
            Inst::TlsAddr(_, s) if *s == u.rs.tls_base => {}
            Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s) => {
                let Some(SymKind::ThreadLocal(d)) = u.syms.kind_ref(s.id) else { return false };
                let Some(place) = u.tls_places.get(d) else { return false };
                if place.sym != *s || place.fixed != matches!(inst, Inst::TlsStatic(..)) { return false; }
            }
            Inst::Addr(_, s) if matches!(u.syms.kind_ref(s.id), Some(SymKind::ThreadLocal(_) | SymKind::Rt("tls_base"))) => return false,
            Inst::Call(Callee::Asm(a), args, rets) if opaque_barrier(raw, a, args, rets) => {}
            Inst::Call(Callee::Asm(a), args, _) if audited_leaf(a, args, u.prog.session.options.check_target) => {}
            _ if target_instruction(raw, inst, u.prog.session.options.check_target) => {}
            Inst::Call(Callee::Asm(_) | Callee::Part(_), ..)
            | Inst::Coverage { .. } | Inst::FpEnv(..) | Inst::Cpuid(..) | Inst::Xgetbv(..) => return false,
            Inst::Call(Callee::Host(s) | Callee::CHost(s, _), ..) if !callable(*s) => return false,
            Inst::Call(Callee::Indirect(_) | Callee::CIndirect(..), ..) => indirect = true,
            _ => {}
        }
    }
    if !indirect { return true; }
    let reach = relax_backend::regalloc::reachable(raw);
    let reached = || raw.blocks.iter().zip(&reach).filter(|(_, r)| **r).flat_map(|(b, _)| &b.insts);
    let mut pointers = vec![false; raw.vregs.len()];
    for inst in reached() {
        if let Inst::Call(Callee::Indirect(v) | Callee::CIndirect(v, _), ..) = inst { pointers[v.0 as usize] = true; }
    }
    loop {
        let mut changed = false;
        for inst in reached().rev() {
            let mut used = false;
            inst.defs(|v| used |= pointers[v.0 as usize]);
            if !used { continue; }
            let mut mark = |v: rir::VReg| {
                changed |= !pointers[v.0 as usize];
                pointers[v.0 as usize] = true;
            };
            match inst {
                Inst::Mov(_, v) => mark(*v),
                Inst::Sel(_, _, a, b) | Inst::SelCmp(_, _, a, b) => { mark(*a); mark(*b); }
                Inst::Load(..) | Inst::LoadX(..) | Inst::Call(..) | Inst::FnAddr(..) => {}
                Inst::Addr(_, s) if callable(*s) => {}
                _ => return false,
            }
        }
        if !changed { return true; }
    }
}

/// A pool record carries source positions and inline contexts. PC_VARS
/// locals are discarded by the encoder, so never copy or allocate them
/// through the optimization pipeline.
fn unlinked_source(u: &mut super::Unit, slot: u32) -> Result<Func, String> {
    // SAFETY: the owner holds exclusive access to this uninstalled unit.
    let raw = unsafe { super::source_rir(u, slot) }?;
    Ok(unlinked_body(u, slot, raw))
}

fn unlinked_body(u: &super::Unit, slot: u32, mut raw: Func) -> Func {
    raw.dbg = Vec::new();
    raw.lowering = None;
    // A front remaps the lowering digest together with its temporary slots.
    // The intrinsic expander can subsequently replace the entire body.
    if u.fns[slot as usize].name().starts_with("core::arch::") { raw.digest = None; }
    raw
}

/// The receiver verifies the identity of every slot and symbol in this digest.
fn checked_digest(u: &super::Unit, raw: &Func) -> Result<std::sync::Arc<rir::BodyDigest>, String> {
    raw.verify()?;
    if raw.plain_calls || raw.naked || !raw.pending.is_empty() || !raw.inl_slots.is_empty()
        || !raw.nounwind_inputs.is_empty() || !raw.call_summaries.is_empty() || !raw.nocapture.is_empty()
        || !portable_calls(u, raw) {
        return Err(format!("{} requires target-specific dependencies", raw.name));
    }
    Ok(raw.digest.clone().unwrap_or_else(|| crate::gate::take(raw)))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MakepadOsTarget { Arm64Llsc, Arm64Lse, X86_64 }

/// The receiver derives this proof from its independently measured launch
/// inputs. A cross build observes no execution and cannot attest a hot prefix.
pub use crate::cache::pool_runtime::AppFactEnv as TargetFacts;

// These are the length-prefixed MKP*02 fields in jit_manifest::pool_app_seal.
// The compiler cannot depend on the OS. Recheck the fields it can measure
// independently before admitting code to a caller-supplied app seal.
fn measured(parts: &[&[u8]]) -> Digest32 {
    let mut bytes = Vec::new();
    for part in parts {
        bytes.extend_from_slice(&(part.len() as u64).to_le_bytes());
        bytes.extend_from_slice(part);
    }
    pool_pack::digest(&bytes)
}

/// A closed, unlinked application. Both producers publish through the same
/// generation writer. MKPJCP02 exports pin that generation on the OS side.
pub struct TargetPool {
    pub(crate) abi: Digest32,
    pub(crate) recipe: pool_pack::RecipeSpec,
    pub(crate) bindings: Vec<pool_pack::BindingSpec>,
    pub(crate) checked: pool_publish::CheckedSymbols,
    pub(crate) functions: Vec<std::sync::Arc<crate::cache::pool_capture::CapturedFn>>,
    pub(crate) data: Vec<(Vec<u8>, bool)>,
}

impl TargetPool {
    /// Tier accounting only. The publisher verifies each record before election.
    pub fn verdicts(&self) -> impl ExactSizeIterator<Item = Result<relax_pool_wire::TierVerdict, relax_pool_wire::WireError>> + '_ {
        self.functions.iter().map(|f| record::StampedFnRecord::decode_hot(&*f.bytes).map(|r| r.body.verdict))
    }

    pub fn publish<B: pool_publish::PoolBackend>(self, publisher: &pool_publish::PoolPublisher<B>,
        request: pool_publish::PublishRequest<'_>) -> Result<pool_publish::Publication, String> {
        self.publish_change(publisher, request, false)
    }

    /// Rebase a resident's execution observations and tier promotions against the same source.
    pub fn publish_upgrade<B: pool_publish::PoolBackend>(self, publisher: &pool_publish::PoolPublisher<B>,
        request: pool_publish::PublishRequest<'_>) -> Result<pool_publish::Publication, String> {
        self.publish_change(publisher, request, true)
    }

    fn publish_change<B: pool_publish::PoolBackend>(self, publisher: &pool_publish::PoolPublisher<B>,
        request: pool_publish::PublishRequest<'_>, upgrade: bool) -> Result<pool_publish::Publication, String> {
        let done = self.write_image(publisher, request, upgrade, &mut None, || true)?;
        super::jit_obs().inc_pool_bytes(done.report.bytes_written);
        Ok(done)
    }
}

/// Callees a snapshot offers beyond the direct ones, and how many call levels it follows.
const SNAPSHOT_CALLEES: usize = 256;
const SNAPSHOT_DEPTH: usize = 16;
/// Raw RIR a callee over its own limit may have and still be offered, when it simplifies to
/// SIMPLIFIED instructions (SIMPLIFIED_HINTED with an explicit `#[inline]`).
const SIMPLIFY_RAW: usize = 600;
const SIMPLIFIED: usize = 60;
const SIMPLIFIED_HINTED: usize = 120;
const INLINE_SHARDS: usize = 16;
const INLINE_NODE_BYTES: u64 = 192;
const RESIDENT_INLINE_BYTES: u64 = 32 << 20;
const DESKTOP_INLINE_BYTES: u64 = 256 << 20;
const PINNED_INLINE_BYTES: u64 = 96 << 20;

type InlineCallee = (Arc<Func>, u8);

// Match the ordered inliner's panic and cleanup exclusions. A cold call
// must not spend a snapshot or make its enclosing accessor look costly.
// Recursion and the emitted relocation walk still see every block.
fn hot_blocks(f: &Func) -> impl Iterator<Item = (usize, &rir::Block)> {
    let cold = relax_codegen::opt::callee_cold_blocks(f);
    f.blocks.iter().enumerate().filter(move |(i, _)| !cold.as_ref().is_some_and(|c| c[*i]))
}

fn calls(f: &Func) -> impl Iterator<Item = u32> + '_ {
    hot_blocks(f).flat_map(|(_, b)| calls_in(b))
}

/// Formatting is cold by its name alone (`is_cold_name`: `::fmt`, `fmt::`, float printing), for
/// speculation; labels, serializers and logs run it every frame, so the precompile builds it at O3.
/// `#[cold]`, diverging, panic and abort fns stay cold.
fn cold_for_precompile(u: &super::Unit, id: u32) -> bool {
    if matches!(u.fns[id as usize].key(), super::FnKey::Inst(d, _) if super::is_cold_def(&u.prog, &u.tcx, *d)) { return true; }
    let mut name = u.fns[id as usize].name().to_string();
    for format in ["::fmt", "fmt::", "::exact_to_string", "StackBuf::finish"] {
        name = name.replace(format, "::");
    }
    super::is_cold_name(&name)
}

#[derive(Clone, Copy, PartialEq)]
enum InlineScope { Cold, Off, Core, All }

impl InlineScope {
    fn caller(u: &super::Unit, id: u32, raw: &Func, desktop: bool) -> Self {
        if raw.plain_calls || raw.naked || !raw.pending.is_empty()
            || matches!(u.fns[id as usize].key(), super::FnKey::Sandbox(_) | super::FnKey::Plain(_) | super::FnKey::Ctfe(_))
            || crate::sandbox::is_sandboxed_slot(u, id)
        { return Self::Off; }
        let opts = &u.session.options;
        if cold_for_precompile(u, id) {
            return if super::skip_cold_o3(u, id) { Self::Cold } else { Self::Off };
        }
        // Only a desktop receiver can promote these through the call stub.
        // Keep destructors' tiny field calls eligible for inlining.
        if desktop && !super::rir_insts_le(raw, 799) && !super::has_backedge(raw)
            && super::counted_key(u, u.fns[id as usize].key())
            && !matches!(u.fns[id as usize].key(), super::FnKey::Inst(d, _) if matches!(u.prog.name(*d), "drop" | "drop_in_place"))
            && super::relax_mark(u, id) < 3 && !relax_backend::stats::opt_off(opts, "-o3skipgiant")
        { return Self::Cold; }
        if raw.blocks.iter().flat_map(calls_in).next().is_none() { return Self::Off; }
        let cfg = relax_codegen::opt::OptCfg::from_options(opts);
        match super::noinl_caller(opts.noinl.as_deref(), &raw.name) {
            Some(true) => Self::Off,
            _ if !cfg.inline => Self::Off,
            None if cfg.inline_all => Self::All,
            _ => Self::Core,
        }
    }

    fn allows(self, u: &super::Unit, c: u32) -> bool {
        match self {
            Self::All => true,
            Self::Core => matches!(u.fns[c as usize].key(), super::FnKey::Inst(d, _) if u.prog.def(*d).krate == u.core_crate),
            Self::Cold | Self::Off => false,
        }
    }
}

struct InlineEntry {
    raw: Arc<Func>,
    /// An oversized callee may still need standalone code. Such a
    /// lowering is consumed once and is never offered to the inliner.
    attrs: Option<u8>,
    bytes: u64,
    stamp: u64,
}

#[derive(Default)]
struct InlineShard {
    entries: crate::fxhash::HashMap<u32, InlineEntry>,
    rejected: Box<[u64]>,
    lru: BTreeSet<(u64, u32)>,
    clock: u64,
    wave_start: u64,
    pinned: u64,
    bytes: u64,
    hits: u64,
    misses: u64,
    evicted: u64,
}

impl InlineShard {
    fn reject(&mut self, id: u32) {
        let n = id as usize / INLINE_SHARDS;
        if let Some(bits) = self.rejected.get_mut(n / 64) { *bits |= 1 << (n % 64); }
    }
}

/// One immutable check session. Only verified, canonical slot ids cross from
/// the owner to the optimizer. No lock is held across lowering or codegen.
struct InlineRirCache {
    shards: [Mutex<InlineShard>; INLINE_SHARDS],
    per_shard: u64,
    candidate_bytes: u64,
}

impl InlineRirCache {
    fn new(bytes: u64) -> Self {
        let per_shard = bytes / INLINE_SHARDS as u64;
        // A bit per slot avoids repeatedly lowering large bodies
        // without pushing useful entries through the LRU. Reserve 1/256 of
        // the budget. Slots outside the bitmap just repeat the check.
        let words = per_shard.min(DESKTOP_INLINE_BYTES / INLINE_SHARDS as u64) / (256 * 8);
        let shards = std::array::from_fn(|_| Mutex::new(InlineShard {
            rejected: vec![0; words as usize].into_boxed_slice(), bytes: words * 8, ..Default::default()
        }));
        // Keep one replacement budget beside the pinned leaves. A
        // transient candidate still has its original eligibility limit.
        let candidate_bytes = per_shard.min(DESKTOP_INLINE_BYTES / INLINE_SHARDS as u64) - words * 8;
        let per_shard = per_shard.min(2 * PINNED_INLINE_BYTES / INLINE_SHARDS as u64);
        Self { shards, per_shard, candidate_bytes }
    }

    fn shard(&self, id: u32) -> std::sync::MutexGuard<'_, InlineShard> {
        self.shards[id as usize % INLINE_SHARDS].lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, id: u32) -> Option<Option<InlineCallee>> {
        let mut shard = self.shard(id);
        let n = id as usize / INLINE_SHARDS;
        if shard.rejected.get(n / 64).is_some_and(|bits| bits & (1 << (n % 64)) != 0) { return Some(None); }
        let InlineShard { entries, clock, hits, misses, .. } = &mut *shard;
        let Some(entry) = entries.get_mut(&id) else { *misses += 1; return None };
        let Some(attrs) = entry.attrs else { return Some(None) };
        *hits += 1;
        if entry.stamp != 0 {
            // The tree key is a lower bound. Refresh it only when the
            // entry reaches the eviction frontier, keeping hits O(1).
            *clock += 1;
            entry.stamp = *clock;
        }
        Some(Some((entry.raw.clone(), attrs)))
    }

    /// Workers have joined. Keep hot wrappers and pinned leaves, but release
    /// replaceable entries unused for a whole wave before packing its journal.
    fn finish_wave(&self, flush: bool) {
        for shard in &self.shards {
            let mut shard = shard.lock().unwrap_or_else(|e| e.into_inner());
            let InlineShard { entries, lru, bytes, pinned, clock, wave_start, evicted, .. } = &mut *shard;
            if flush {
                *evicted += entries.len() as u64;
                *bytes -= entries.values().map(|e| e.bytes).sum::<u64>();
                *pinned = 0;
                *entries = Default::default();
                lru.clear();
            } else {
                // A tree key can lag a hit. Refresh it just as on insertion.
                while let Some(&(stamp, id)) = lru.first() {
                    if stamp > *wave_start { break; }
                    lru.pop_first();
                    let latest = entries[&id].stamp;
                    if latest > *wave_start {
                        lru.insert((latest, id));
                    } else {
                        *bytes -= entries.remove(&id).unwrap().bytes;
                        *evicted += 1;
                    }
                }
            }
            *wave_start = *clock;
        }
    }

    fn source(&self, id: u32) -> Option<Arc<Func>> {
        let mut shard = self.shard(id);
        let InlineShard { entries, lru, bytes, hits, misses, .. } = &mut *shard;
        // Inline candidates have already been simplified. The standalone
        // build must start at the original lowering, even on a cache hit.
        if entries.get(&id).is_none_or(|e| e.attrs.is_some()) { *misses += 1; return None; }
        *hits += 1;
        let entry = entries.remove(&id).unwrap();
        *bytes -= entry.bytes;
        lru.remove(&(entry.stamp, id));
        debug_assert_eq!(Arc::strong_count(&entry.raw), 1);
        Some(entry.raw)
    }

    fn insert(&self, id: u32, callee: Option<InlineCallee>) -> Option<InlineCallee> {
        self.store(id, callee.map(|(raw, attrs)| (raw, Some(attrs))))
    }

    // Both targets price the simplified body, retaining its checked source
    // digest. No other callee or read-only data participates in this pass.
    fn prepare(&self, id: u32, mut f: Arc<Func>, attrs: u8, options: &Options) -> Option<InlineCallee> {
        let cfg = relax_codegen::opt::OptCfg::from_options(options);
        super::opt_pipeline(options, Arc::make_mut(&mut f), None, &cfg, true, false, &|_| false);
        self.insert(id, Some((f, attrs)))
    }

    fn store(&self, id: u32, mut body: Option<(Arc<Func>, Option<u8>)>) -> Option<InlineCallee> {
        #[cfg(any(test, debug_assertions))]
        if let Some((raw, _)) = &body {
            assert_persistent(Arc::as_ptr(raw));
            assert_persistent(raw.blocks.as_ptr());
            assert_persistent(raw.vregs.as_ptr());
            assert_persistent(raw.slots.as_ptr());
            for block in &raw.blocks {
                assert_persistent(block.insts.as_ptr());
                assert_persistent(block.pos.as_ptr());
            }
        }
        if let Some(raw) = body.as_mut().and_then(|(f, _)| Arc::get_mut(f)) {
            raw.blocks.shrink_to_fit();
            raw.vregs.shrink_to_fit();
            raw.slots.shrink_to_fit();
            for b in &mut raw.blocks {
                b.insts.shrink_to_fit();
                b.pos.shrink_to_fit();
            }
        }
        // Charge both tiers, including the Arc, map and LRU nodes. Reserve
        // at least half the budget for replacement even on a leaf-heavy app.
        let bytes = body.as_ref().map_or(0, |(f, _)| INLINE_NODE_BYTES + crate::memreport::rir_storage(f, true));
        let mut shard = self.shard(id);
        // A sparse switch can dwarf its instruction count. Even transient
        // snapshots must fit an empty shard. Current LRU occupancy must
        // never decide which calls are eligible for a particular worker.
        let room = self.per_shard - shard.rejected.len() as u64 * 8;
        let limit = self.candidate_bytes;
        if body.as_ref().is_none_or(|(_, attrs)| attrs.is_none()) || bytes > limit {
            shard.reject(id);
        }
        let (raw, attrs) = body.filter(|_| bytes <= limit)?;
        let callee = attrs.map(|a| (raw.clone(), a));
        if shard.entries.contains_key(&id) || bytes > room - shard.pinned { return callee; }
        while shard.bytes + bytes > self.per_shard {
            let (stamp, old) = shard.lru.pop_first().unwrap();
            let entry = &shard.entries[&old];
            if stamp != entry.stamp {
                // Only a second use can earn a pin. Never take the space
                // already promised to the incoming body.
                let pin_cap = (self.per_shard / 2).min(PINNED_INLINE_BYTES / INLINE_SHARDS as u64);
                if entry.bytes <= 4096 && shard.pinned + entry.bytes <= pin_cap.min(room - bytes)
                    && super::rir_insts_le(&entry.raw, 32)
                    && !entry.raw.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Call(..))) {
                    let charge = entry.bytes;
                    shard.pinned += charge;
                    shard.entries.get_mut(&old).unwrap().stamp = 0;
                } else {
                    let latest = entry.stamp;
                    shard.lru.insert((latest, old));
                }
                continue;
            }
            shard.bytes -= shard.entries.remove(&old).unwrap().bytes;
            shard.evicted += 1;
        }
        shard.clock += 1;
        let stamp = shard.clock;
        shard.lru.insert((stamp, id));
        shard.bytes += bytes;
        debug_assert!(shard.bytes <= self.per_shard);
        shard.entries.insert(id, InlineEntry { raw, attrs, bytes, stamp });
        callee
    }

    /// Offer a body over its raw limit when its simplified size is small. One
    /// refused may still need standalone code, which starts at its lowering.
    fn simplify(&self, id: u32, mut raw: Arc<Func>, attrs: u8, options: &Options) -> Option<InlineCallee> {
        use relax_codegen::opt;
        let mut f = (*raw).clone();
        super::opt_pipeline(options, &mut f, None, &opt::OptCfg::from_options(options), true, false, &|_| false);
        if opt::inst_count(&f) <= if attrs & opt::ATTR_SRC_HINT != 0 { SIMPLIFIED_HINTED } else { SIMPLIFIED } {
            return self.insert(id, Some((Arc::new(f), attrs)));
        }
        Arc::make_mut(&mut raw).patch_flag = None;
        self.store(id, Some((raw, None)))
    }

    fn candidate(&self, u: &super::Unit, id: u32, mut raw: Func, attrs: u8) -> Option<InlineCallee> {
        if calls_slot(&raw, id) { return None; }
        // Keep the program allocator behind a normal slot call. Neither a
        // copy nor a summary of its implementation can enter the snapshot.
        if raw.used_features & rir::IrFeature::AllocatorShim.bit() != 0 && u.session.options.check_target == CheckTarget::Host {
            return None;
        }
        // Native asm can carry process-local information even when it
        // has no fixups. Only the intrinsic black-box fence and audited leaves may be copied.
        let target = u.session.options.check_target;
        if raw.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i,
            Inst::Call(Callee::Asm(a), args, rets) if !opaque_barrier(&raw, a, args, rets) && !audited_leaf(a, args, target))) { return None; }
        // A precomputed hash alone never attests portability.
        let digest = checked_digest(u, &raw).ok()?;
        if !digest.syms.is_empty() && crate::gate::Resolver::new(u, &mut crate::gate::Session).first_unresolved(&digest).is_some() {
            return None;
        }
        raw.digest = Some(digest);
        raw.patch_flag = super::patch_flag(u, id);
        Some((Arc::new(raw), attrs))
    }

    /// Gather a breadth-first prefix in call order. Cache hits and misses
    /// have the same ordering, depth and distinct-slot budget.
    fn snapshot(&self, scope: InlineScope, root: u32, raw: &Func, mut fill: impl FnMut(&mut [(u32, Option<InlineCallee>)])) -> Snap {
        if matches!(scope, InlineScope::Off | InlineScope::Cold) { return Snap::new(); }
        let mut walk = InlineSnapshot::new(root, raw);
        while walk.gather(self, root) {
            if walk.needs_fill(scope) { fill(&mut walk.next); }
            walk.accept(root);
        }
        walk.snap
    }
}

// One caller's breadth-first snapshot. A desktop worker can hand off the
// missing callees between gather and accept and work on another caller.
struct InlineSnapshot {
    seen: crate::fxhash::HashSet<u32>,
    snap: Snap,
    edges: Vec<u32>,
    frontier: std::ops::Range<usize>,
    setup: std::ops::Range<usize>,
    child_start: usize,
    next: Vec<(u32, Option<InlineCallee>)>,
    in_loop: bool,
    cap: usize,
    depth: usize,
}

impl InlineSnapshot {
    fn new(root: u32, raw: &Func) -> Self {
        let depth = super::has_backedge(raw).then(||
            relax_backend::regalloc::loop_depths(raw, &relax_backend::regalloc::reachable(raw)));
        let mut direct = crate::fxhash::HashSet::default();
        let mut seen = crate::fxhash::HashSet::default();
        let mut edges = Vec::new();
        let mut setup = Vec::new();
        for (i, b) in hot_blocks(raw) {
            let repeated = depth.as_ref().is_some_and(|d| d[i] > 0);
            for id in calls_in(b).filter(|&id| id != root) {
                if direct.insert(id) && !repeated { setup.push(id); }
                if repeated && seen.insert(id) { edges.push(id); }
            }
        }
        let end = edges.len();
        let loops = end != 0;
        if loops { edges.extend(setup); } else { edges = setup; }
        seen.clear();
        let child_start = edges.len();
        let frontier = 0..if loops { end } else { child_start };
        Self { seen, snap: Vec::new(), edges, frontier, setup: end..child_start, child_start, next: Vec::new(),
            in_loop: loops, cap: direct.len() + SNAPSHOT_CALLEES, depth: 0 }
    }

    fn needs_fill(&self, scope: InlineScope) -> bool {
        scope == InlineScope::Core || self.next.iter().any(|(_, f)| f.is_none())
    }

    fn gather(&mut self, inline: &InlineRirCache, root: u32) -> bool {
        // Refused callees take no place, but looking at them must end too.
        let limit = self.cap * 10;
        while self.snap.len() < self.cap && self.seen.len() < limit {
            // Resume this frontier before visiting children. A full batch
            // can still leave room when some of its callees are refused.
            for i in self.frontier.by_ref() {
                let id = self.edges[i];
                if id == root || !self.seen.insert(id) { continue; }
                match inline.get(id) {
                    Some(None) => {}
                    hit => self.next.push((id, hit.flatten())),
                }
                if self.snap.len() + self.next.len() == self.cap || self.seen.len() == limit { break; }
            }
            if !self.next.is_empty() { return true; }
            if self.depth + 1 < SNAPSHOT_DEPTH && self.child_start < self.edges.len() {
                self.frontier = self.child_start..self.edges.len();
                self.child_start = self.edges.len();
                self.depth += 1;
                continue;
            }
            // Complete the loop subtree first. Filling the first frontier
            // with setup calls can starve a repeated index of both children.
            if !self.in_loop { return false; }
            self.in_loop = false;
            self.frontier = self.setup.clone();
            self.child_start = self.edges.len();
            self.depth = 0;
        }
        false
    }

    fn accept(&mut self, root: u32) {
        for (id, callee) in self.next.drain(..) {
            let Some((f, attrs)) = callee else { continue };
            if calls_slot(&f, root) { continue; }
            self.edges.extend(calls(&f));
            self.snap.push((id, f, attrs));
        }
    }
}

#[derive(Clone, Copy)]
struct TargetPolicy {
    cold: bool,
    marked: bool,
    copy_ver: Option<(Sym, u64)>,
}

impl TargetPolicy {
    fn new(u: &super::Unit, slot: u32, cold: bool) -> Self {
        // Explicit inline boundaries also merit optimizing their callees.
        let marked = !cold && matches!(u.fns[slot as usize].key(), super::FnKey::Inst(d, _) if
            super::inline_never(&u.prog, *d) || super::inline_attrs(&u.prog, *d) & relax_codegen::opt::ATTR_HINT != 0);
        Self { cold, marked, copy_ver: None }
    }
}

/// One verified baseline whose relocation ids still belong to the check session.
/// The emitter never installs it or resolves ids to addresses in this process.
pub struct TargetBaseline {
    pub slot: u32,
    pub(crate) cold: bool,
    pub compiled: rir::Compiled,
    pub(crate) digest: std::sync::Arc<crate::gate::CodeDigest>,
    pub(crate) inlined: Vec<u32>,
    pub(crate) nounwind: Vec<(u32, bool)>,
    pub(crate) facts: crate::cache::pool_capture::BuildFacts,
}

#[cfg(any(test, debug_assertions))]
fn assert_persistent<T>(ptr: *const T) {
    assert!(!crate::zone_alloc::burst_owns(ptr.cast()), "precompile result retained job storage");
}

impl TargetBaseline {
    #[cfg(any(test, debug_assertions))]
    fn check_storage(&self) {
        let c = &self.compiled;
        assert_persistent(c.code.as_ptr());
        assert_persistent(c.relocs.as_ptr());
        assert_persistent(c.pc_map.as_ptr());
        assert_persistent(c.part_calls.as_ptr());
        assert_persistent(c.rir_map.as_ptr());
        assert_persistent(c.rir_emitted.as_ptr());
        assert_persistent(self.inlined.as_ptr());
        assert_persistent(self.nounwind.as_ptr());
        assert_persistent(Arc::as_ptr(&self.digest));
        assert_persistent(self.digest.ctx.as_ptr());
        for dg in std::iter::once(&self.digest.own).chain(self.digest.ctx.iter().map(|c| &c.1)) {
            if let crate::gate::Dg::Taken(d) = dg {
                assert_persistent(Arc::as_ptr(d));
                assert_persistent(d.slots.as_ptr());
                assert_persistent(d.syms.as_ptr());
            }
        }
    }

    /// Both installers use the same verified baseline. Only the emitter
    /// knows whether slots and symbols belong to this host or a cross target.
    /// A frame cap limits what copies can add, never the body's own locals.
    /// Its loops carry no counters: one image serves PGO and plain runs, and
    /// a counted window starts at a call (the dispatch's count stub).
    fn build(opts: &Options, slot: u32, raw: Arc<Func>, policy: TargetPolicy, snap: &[(u32, Arc<Func>, u8)],
        mut emit: impl FnMut(&Func) -> Result<rir::Compiled, String>) -> Result<Self, String> {
        let name = raw.name.clone();
        // The profiler keeps the name until the outer record closes.
        crate::zone_alloc::copy_out(|| relax_codegen::fncost::name(slot, &name));
        relax_codegen::fncost::size(true, &raw);
        let cold = policy.cold;
        let recursive = !snap.is_empty() && calls_slot(&raw, slot);
        let mut attempt = |input: Func, candidates: &[_]| {
            let opt = crate::zone_alloc::copy_out(|| relax_codegen::fncost::phase(4));
            let (func, inlined) = if cold {
                debug_assert!(candidates.is_empty());
                (super::o3_baseline::cold_cache_target(opts, input)?, Vec::new())
            } else {
                super::o3_baseline::optimize_cache_target(opts, slot, &name, input, policy.marked, candidates)?
            };
            crate::zone_alloc::copy_out(|| drop(opt));
            relax_codegen::fncost::size(false, &func);
            let compiled = emit(&func)?;
            let copied = !inlined.is_empty();
            if !frame_fits(compiled.frame_size, recursive || copied && calls_slot(&func, slot), copied) { return Ok(None); }
            if relax_codegen::opt::inline_trace(&name) {
                let calls = compiled.relocs.iter().filter(|r| matches!(r.target, Reloc::Call(_) | Reloc::Body(_) | Reloc::Slot(_))).count();
                eprintln!("inline-trace {name}: emitted {calls} direct calls");
            }
            let (facts, nounwind, inlined) = crate::zone_alloc::copy_out(|| (
                crate::cache::pool_capture::BuildFacts::lowered(&func), func.nounwind_inputs.clone(), inlined.clone()));
            Ok::<_, String>(Some(Self { slot, cold, compiled, digest: crate::gate::of_func(&func), facts, inlined, nounwind }))
        };
        if !snap.is_empty() {
            let mut input = (*raw).clone();
            if super::live_inline_guards(opts) && policy.copy_ver.is_some() && snap.iter().any(|(_, f, _)| f.patch_flag.is_some()) {
                input.copy_ver = policy.copy_ver;
            }
            if let Some(body) = attempt(input, snap)? { return Ok(body); }
        }
        attempt(Arc::unwrap_or_clone(raw), &[])?.ok_or_else(|| format!("{name}: unexpected inline copy with inlining disabled"))
    }
}

/// Slot allocation includes bookkeeping (e.g. closure owners). Only a call,
/// a function value or an initializer reachable from a root adds work.
#[derive(Default)]
struct ProgramWalk {
    slots: Vec<u32>,
    seen: Vec<bool>,
    symbols: crate::fxhash::HashSet<u32>,
}

impl ProgramWalk {
    fn add(&mut self, slot: u32) {
        let i = slot as usize;
        if self.seen.len() <= i { self.seen.resize(i + 1, false); }
        if !std::mem::replace(&mut self.seen[i], true) { self.slots.push(slot); }
    }

    fn follow_lowered(&mut self, u: &super::Unit, digest: &rir::BodyDigest) {
        let symbols = digest.syms.iter().copied().map(Sym::new).collect();
        self.follow(u, digest.slots.clone(), symbols);
    }

    fn follow_emitted(&mut self, u: &super::Unit, body: &TargetBaseline) {
        let mut refs = super::RefList::default();
        let mut symbols = Vec::new();
        for r in &body.compiled.relocs {
            match r.target {
                Reloc::Sym(s) => {
                    if let Some(slot) = u.syms.tier_slot(s.id) { refs.slots.push(slot); }
                    else { symbols.push(s); }
                }
                target => refs.reloc(target, &u.syms),
            }
        }
        self.follow(u, refs.slots, symbols);
    }

    // The resident format has no separate desktop symbol dictionary.
    fn follow_resident(&mut self, u: &super::Unit, body: &TargetBaseline) {
        self.follow_emitted(u, body);
        for &slot in &body.inlined { self.add(slot); }
        for &(slot, _) in &body.nounwind { self.add(slot); }
    }

    fn follow(&mut self, u: &super::Unit, mut slots: Vec<u32>, symbols: Vec<Sym>) {
        crate::syms::initial_thunks_seen(u, symbols, true, &mut slots, &mut self.symbols);
        for slot in slots { self.add(slot); }
    }
}

/// A foreign function taken as a slot needs an ABI-transparent tail jump.
/// The ordinary snapshot patcher supplies a veneer if the branch is far.
fn foreign_jump(u: &super::Unit, slot: u32, def: crate::program::DefId, x86: bool) -> Result<TargetBaseline, String> {
    let sym = u.foreign_code_sym(def).ok_or("unresolved foreign declaration")?;
    let (code, at, kind) = match x86 {
        #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
        true => (vec![0xe9, 0, 0, 0, 0], 1, RelocKind::X64Branch32),
        #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
        false => (0x1400_0000u32.to_le_bytes().to_vec(), 0, RelocKind::A64Branch26),
        #[cfg(not(feature = "cross-backends"))]
        _ => return Err("foreign jump needs a cross backend".into()),
    };
    let compiled = rir::Compiled {
        used_features: rir::IrFeature::CoreAbi.bit() | rir::IrFeature::TailCall.bit(),
        text_len: code.len() as u32, code, pc_map: vec![], frame_size: 0, alloc_sig: 0,
        relocs: vec![RelocAt { at, kind, target: Reloc::Sym(sym) }],
        part_calls: vec![], rir_map: vec![], rir_emitted: String::new(),
    };
    let digest = crate::gate::of_func(&Func::new(u.link_name(def), u.prog.def(def).file));
    Ok(TargetBaseline { slot, cold: false, compiled, digest, inlined: vec![], nounwind: vec![], facts: Default::default() })
}

#[derive(Default)]
struct DesktopOrder {
    discovered: ProgramWalk,
    by_size: std::collections::BinaryHeap<(bool, u32, std::cmp::Reverse<u32>)>,
    calls: Vec<(u32, Box<[u32]>)>,
}

impl DesktopOrder {
    /// Long bodies compete with reusable lowerings by size. Short fresh
    /// bodies can wait until the wrappers have consumed their cached RIR.
    fn enqueue(&mut self, u: &super::Unit, inline: &InlineRirCache) {
        let Self { discovered, by_size, .. } = self;
        // Compute each weight once, even if a large frontier spans many waves.
        for id in discovered.slots.drain(..) {
            let reuse = inline.shard(id).entries.get(&id).is_some_and(|e| e.stamp != 0);
            // A lazily parsed body is one token. Its span still estimates work
            // and needs no binary searches through the file's tokens.
            let size = super::src_span(u, id).map_or(0, |(_, lo, hi)| hi.saturating_sub(lo));
            by_size.push((reuse || size >= 1024, size, std::cmp::Reverse(id)));
        }
    }

    fn take(&mut self, count: usize) -> impl Iterator<Item = u32> + '_ {
        (0..count.min(self.by_size.len())).map(move |_| {
            let (_, _, std::cmp::Reverse(id)) = self.by_size.pop().unwrap();
            id
        })
    }

    fn next(&mut self, u: &super::Unit, roots: &[u32], wave: usize, inline: &InlineRirCache) -> (Vec<u32>, usize) {
        for &id in roots { self.discovered.add(u.resolve_alias(id)); }
        self.enqueue(u, inline);
        let ids = self.take(wave).collect();
        (ids, self.by_size.len())
    }
}

enum DesktopBody {
    Lowered { raw: Arc<Func>, env: host_isa::Env, scope: InlineScope, policy: TargetPolicy },
    Foreign(TargetBaseline),
}

type InlineMiss = (usize, u32, (u8, usize));

struct DesktopBatch {
    walk: InlineSnapshot,
    fresh: Vec<(usize, u32, Option<(Arc<Func>, Option<u8>)>, bool)>,
}

enum DesktopSnapshot {
    Ready(Snap),
    Missing(Box<DesktopBatch>, Vec<InlineMiss>),
}

type Receipt = Box<(TargetBaseline, Box<[u32]>)>;

enum OnOwner {
    Lower,
    Values(usize),
    Candidates(Box<DesktopBody>, Box<DesktopBatch>, Vec<InlineMiss>),
    Capture(Receipt),
}

enum OnWorker {
    Front(usize),
    Compile(Box<DesktopBody>, Option<Box<DesktopBatch>>),
    Prepare(Receipt),
    Encode(Box<UnlinkedEncoding>),
    Serve(OnOwner),
}

/// One worker lends the owner a turn while its peers prepare fronts, fill
/// snapshots, optimize bodies and encode records. Inline misses return to
/// the same queues so they need no dedicated worker waiting on the owner.
#[derive(Default)]
struct Tasks {
    slots: Vec<u32>,
    next: usize,
    retired: bool,
    ready: VecDeque<(usize, OnWorker)>,
    pending: VecDeque<(usize, OnOwner)>,
    contended: VecDeque<(usize, Receipt)>,
    serving: usize,
}

impl Tasks {
    // One dictionary release wakes one waiter. A worker that loses the
    // race always returns to other work, even under sustained contention.
    fn prepared(&mut self) {
        if let Some((index, receipt)) = self.contended.pop_front() {
            self.ready.push_back((index, OnWorker::Prepare(receipt)));
        }
    }
}

pub(super) struct DesktopJobs {
    queue: Mutex<Tasks>,
    workers: usize,
    pub capacity: usize,
}

pub(super) struct DesktopJob {
    pub slot: u32,
    index: usize,
    work: OnWorker,
}

impl DesktopJobs {
    fn new(slots: Vec<u32>, workers: usize, remaining: usize, reuse: bool) -> Self {
        // A narrow start needs the next round to bring in more workers.
        // When prior images exist every new edge must go through adoption.
        let capacity = if workers > 1 && slots.len() >= workers && !reuse { remaining } else { slots.len() };
        Self { queue: Mutex::new(Tasks { slots, ..Default::default() }), workers, capacity }
    }

    fn tasks(&self) -> std::sync::MutexGuard<'_, Tasks> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn into_slots(self) -> Vec<u32> {
        self.queue.into_inner().unwrap_or_else(|e| e.into_inner()).slots
    }

    /// Feed the next emitted edges to a full team while long bodies from
    /// this frontier still run. The walk lock serializes new discoveries.
    fn refill(&self, u: &super::Unit, walk: &mut DesktopOrder, inline: &InlineRirCache, total: &std::sync::atomic::AtomicU64) {
        if walk.discovered.slots.is_empty() && walk.by_size.is_empty() { return; }
        let mut tasks = self.tasks();
        if tasks.retired || tasks.slots.len() == self.capacity || tasks.slots.len() - tasks.next > self.workers { return; }
        if !walk.discovered.slots.is_empty() {
            // Weighing a large fanout can take time. Let workers drain
            // their current queues without waiting for the heap or cache.
            drop(tasks);
            total.fetch_add(walk.discovered.slots.len() as u64, std::sync::atomic::Ordering::Release);
            walk.enqueue(u, inline);
            tasks = self.tasks();
            if tasks.retired { return; }
        }
        let count = self.workers.min(self.capacity - tasks.slots.len());
        tasks.slots.extend(walk.take(count));
    }

    pub(super) fn take(&self) -> Option<DesktopJob> {
        let mut tasks = self.tasks();
        if tasks.serving != 0 || tasks.pending.is_empty() {
            if let Some((index, work)) = tasks.ready.pop_front() {
                return Some(DesktopJob { slot: tasks.slots[index], index, work });
            }
            if tasks.next < tasks.slots.len() {
                let index = tasks.next;
                tasks.next += 1;
                return Some(DesktopJob { slot: tasks.slots[index], index, work: OnWorker::Front(0) });
            }
        }
        // If only owner work remains, a caller takes a single request
        // instead of retiring while the last bodies still need workers.
        // A non-capture user (e.g. the stream writer) can also have held
        // the dictionary. Drain any final waiters before retiring.
        let pending = tasks.pending.pop_front().or_else(|| tasks.contended.pop_front().map(|(i, r)| (i, OnOwner::Capture(r))));
        let Some((index, request)) = pending else {
            // Leave discoveries for a new full team once any worker exits.
            tasks.retired = true;
            drop(tasks);
            crate::zone_alloc::compiler_hand_back_idle();
            return None;
        };
        tasks.serving += 1;
        Some(DesktopJob { slot: tasks.slots[index], index, work: OnWorker::Serve(request) })
    }
}

/// A desktop installation walks unlinked references. There is no live
/// dispatch table to scan for call edges and no program to supply hotness.
pub(crate) struct DesktopWalk<'a> {
    recorder: &'a crate::cache::pool_record::PoolRecorder,
    front: std::sync::Arc<super::FrontShared>,
    checker: Arc<dyn crate::borrowck::lazy::FrontSource>,
    checks: crate::conc::MemoMap<(u64, crate::program::DefId), Arc<std::sync::OnceLock<()>>>,
    session: std::sync::Arc<crate::Session>,
    walk: std::sync::Mutex<DesktopOrder>,
    inline: InlineRirCache,
    gate: Option<Arc<crate::cache::TargetGate>>,
    cold: std::sync::atomic::AtomicUsize,
}

impl<'a> DesktopWalk<'a> {
    pub(crate) fn new(u: &super::Unit, recorder: &'a crate::cache::pool_record::PoolRecorder) -> Self {
        let bytes = if cfg!(feature = "makepados") { RESIDENT_INLINE_BYTES } else { DESKTOP_INLINE_BYTES };
        let gate = u.cache.as_ref().map(|cache| cache.target_gate(u));
        if u.cache_target_only {
            let parents = u.front.desktop_parents.get_or_init(Default::default);
            let epoch = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
            for (&slot, body) in &u.bodies { parents.insert(slot, (epoch, body.clone())); }
        }
        Self { recorder, front: u.front.clone(), session: u.session.clone(), walk: Default::default(), inline: InlineRirCache::new(bytes), cold: Default::default(), gate,
            checker: Arc::new(super::BorrowckFront(u.front.clone())), checks: Default::default() }
    }

    /// The offline pool has no legacy per-instance store. All instances
    /// and closures share the identity body's verdict in this collection.
    /// Publish it before lowering so even the worker sees disjoint checks.
    fn check(&self, slot: u32) {
        if !crate::borrowck::lazy::gandalf_enabled(&self.session.options) { return; }
        let read = super::front_read("precompile verdict");
        let u = read.unit_of(&self.front);
        let Some(owner) = u.borrowck_owner_slot(slot) else { return };
        let super::FnKey::Inst(def, _) = *u.fns[owner as usize].key() else { return };
        let epoch = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
        let key = (epoch, def);
        let once = self.checks.get(&key).unwrap_or_else(|| self.checks.insert_first(key, Arc::default()));
        once.get_or_init(|| {
            if u.check_first_item(owner).is_none() { return; }
            crate::borrowck::lazy::check_before_run(&u.prog, &u.tcx, &self.checker, def, epoch, None, None);
        });
    }

    pub(super) fn next(&self, u: &mut super::Unit, roots: &[u32], wave: usize) -> Result<(Vec<u32>, Vec<u32>, usize), String> {
        let mut walk = self.walk.lock().unwrap_or_else(|e| e.into_inner());
        if roots.is_empty() && walk.discovered.slots.is_empty() && walk.by_size.is_empty() {
            self.recorder.follow_initializers(u, |slot| walk.discovered.add(slot))?;
        }
        let (mut ids, pending) = walk.next(u, roots, wave, &self.inline);
        let adopted = self.recorder.adopt(u, &mut ids, |slot| walk.discovered.add(slot))?;
        Ok((ids, adopted, pending + walk.discovered.slots.len()))
    }

    pub(super) fn jobs(&self, slots: Vec<u32>, workers: usize, remaining: usize) -> DesktopJobs {
        DesktopJobs::new(slots, workers, remaining, self.recorder.has_reuse())
    }

    fn discover(&self, u: &super::Unit, jobs: &DesktopJobs, body: &TargetBaseline, calls: Box<[u32]>,
        total: &std::sync::atomic::AtomicU64) {
        let mut walk = self.walk.lock().unwrap_or_else(|e| e.into_inner());
        walk.calls.push((body.slot, calls));
        walk.discovered.follow_emitted(u, body);
        jobs.refill(u, &mut walk, &self.inline, total);
        if body.cold { self.cold.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
    }

    /// The startup packer is the first reader. Keep the slots immutable
    /// during the worker round, including on an interrupted walk.
    pub(super) fn publish_calls(&self, u: &mut super::Unit) {
        let mut walk = self.walk.lock().unwrap_or_else(|e| e.into_inner());
        for (id, calls) in walk.calls.drain(..) { u.fns[id as usize].meta_mut().calls = calls; }
    }

    /// Release the frontend handles here. The immutable RIR can be dropped
    /// on a worker while the compiler retires its program.
    pub(crate) fn finish(self) -> impl FnOnce() + Send + 'static {
        let cold = self.cold.load(std::sync::atomic::Ordering::Relaxed);
        if cold != 0 { eprintln!("relax precompile: {cold} cold functions routed to fast_emit"); }
        if self.session.options.verbose {
            let (mut pinned, mut bytes, mut hits, mut misses, mut evicted) = (0, 0, 0, 0, 0);
            for s in &self.inline.shards {
                let s = s.lock().unwrap_or_else(|e| e.into_inner());
                pinned += s.pinned;
                bytes += s.bytes;
                hits += s.hits;
                misses += s.misses;
                evicted += s.evicted;
            }
            eprintln!("relax precompile: inline RIR {} MiB ({} MiB pinned), {hits} hits, {misses} misses, {evicted} evictions", bytes >> 20, pinned >> 20);
        }
        let inline = self.inline;
        move || drop(inline)
    }

    fn lower(u: &mut super::Unit, slot: u32) -> Result<DesktopBody, String> {
        if !u.cache_target_only || u.fns[slot as usize].is_compiled() {
            return Err("unlinked precompile requires a fresh slot".into());
        }
        if let super::FnKey::Inst(d, _) = *u.fns[slot as usize].key() {
            if u.prog.def(d).kind == crate::program::DefKind::ForeignFn {
                return foreign_jump(u, slot, d, cfg!(target_arch = "x86_64")).map(DesktopBody::Foreign);
            }
        }
        if !u.verdict_clean(slot) { return Err(format!("uncertified body: {}", u.pending_why(slot))); }
        let raw = Arc::new(unlinked_source(u, slot)?);
        Ok(Self::source(u, slot, raw))
    }

    fn source(u: &super::Unit, slot: u32, raw: Arc<Func>) -> DesktopBody {
        let scope = InlineScope::caller(u, slot, &raw, !cfg!(feature = "makepados"));
        let mut policy = TargetPolicy::new(u, slot, scope == InlineScope::Cold);
        if matches!(scope, InlineScope::Core | InlineScope::All) && super::has_backedge(&raw) {
            policy.copy_ver = super::copy_ver(u, slot);
        }
        DesktopBody::Lowered { raw, env: super::o3_baseline::baseline_env(u), scope, policy }
    }

    fn front(&self, slot: u32) -> Option<DesktopBody> {
        self.check(slot);
        let cached = self.inline.source(slot);
        if cached.is_none() && !owner::is_owner() {
            let _want = super::WantConsts::on();
            super::prefront_slot_once(&self.front, slot);
        }
        let read = super::front_read("precompile source");
        let u = read.unit_of(&self.front);
        if !u.cache_target_only || u.fns[slot as usize].is_compiled() || !u.verdict_clean(slot) { return None; }
        let raw = match cached {
            Some(raw) => raw,
            None => Arc::new(unlinked_body(u, slot, super::take_desktop_lowered(u, slot, false, self.gate.as_deref())?)),
        };
        Some(Self::source(u, slot, raw))
    }

    fn missing(&self, scope: InlineScope, batch: &mut DesktopBatch) -> Vec<InlineMiss> {
        let walk = &mut batch.walk;
        let mut missing = Vec::new();
        {
            let read = super::front_read("precompile inline");
            let u = read.unit_of(&self.front);
            for (i, &mut (id, ref mut body)) in walk.next.iter_mut().enumerate() {
                if !scope.allows(u, id) { *body = None; continue; }
                if body.is_some() { continue; }
                if let Some(attrs) = super::aot_precompile_callee_attrs(u, id) {
                    missing.push((i, id, attrs));
                } else {
                    *body = self.inline.insert(id, None);
                }
            }
        }
        // A sibling may have published between gathering the frontier
        // and reaching this callee. Do not front or take it a second time.
        missing.retain(|&(i, id, attrs)| {
            if let Some(hit) = self.inline.get(id) {
                batch.walk.next[i].1 = hit;
                return false;
            }
            self.check(id);
            if !super::prefront_slot_once(&self.front, id) { return true; }
            let read = super::front_read("precompile candidate");
            let u = read.unit_of(&self.front);
            if !u.verdict_clean(id) { return true; }
            let Some(raw) = super::take_desktop_lowered(u, id, true, self.gate.as_deref()) else { return true };
            self.classify(u, batch, (i, id, attrs), unlinked_body(u, id, raw));
            false
        });
        missing
    }

    // Only the owner synthesizes glue and resolves mutable symbol identities.
    fn take_candidates(&self, u: &mut super::Unit, batch: &mut DesktopBatch, missing: Vec<InlineMiss>) {
        for (i, id, attrs) in missing {
            if let Some(hit) = self.inline.get(id) {
                batch.walk.next[i].1 = hit;
                continue;
            }
            if !u.verdict_clean(id) { continue; }
            let Ok(raw) = unlinked_source(u, id) else { continue };
            self.classify(u, batch, (i, id, attrs), raw);
        }
    }

    fn classify(&self, u: &super::Unit, batch: &mut DesktopBatch, (i, id, attrs): InlineMiss, raw: Func) {
        let fits = super::rir_insts_le(&raw, attrs.1);
        let simplify = !fits && super::rir_insts_le(&raw, SIMPLIFY_RAW);
        let body = if fits || simplify {
            self.inline.candidate(u, id, raw, attrs.0).map(|(raw, a)| (raw, Some(a)))
        } else { Some((Arc::new(raw), None)) };
        batch.fresh.push((i, id, body, simplify));
    }

    fn publish_candidates(&self, batch: &mut DesktopBatch) {
        // Simplify, shrink, charge and evict immutable bodies outside the owner.
        for (i, id, body, simplify) in batch.fresh.drain(..) {
            batch.walk.next[i].1 = match body {
                Some((raw, Some(attrs))) if simplify => self.inline.simplify(id, raw, attrs, &self.session.options),
                Some((raw, Some(attrs))) => self.inline.prepare(id, raw, attrs, &self.session.options),
                other => self.inline.store(id, other),
            };
        }
    }

    fn snapshot(&self, slot: u32, body: &mut DesktopBody, resume: Option<Box<DesktopBatch>>)
        -> Result<DesktopSnapshot, String> {
        let DesktopBody::Lowered { raw, scope, .. } = body else { return Ok(DesktopSnapshot::Ready(Snap::new())) };
        let mut batch = if let Some(mut batch) = resume {
            self.publish_candidates(&mut batch);
            batch.walk.accept(slot);
            batch
        } else {
            if let Some(fresh) = Arc::get_mut(raw) {
                if cfg!(feature = "makepados") || super::o3_baseline::verify_precompile() { fresh.verify()?; }
                if fresh.digest.is_none() { fresh.digest = Some(crate::gate::take(fresh)); }
            }
            if matches!(scope, InlineScope::Off | InlineScope::Cold) { return Ok(DesktopSnapshot::Ready(Snap::new())); }
            Box::new(DesktopBatch { walk: InlineSnapshot::new(slot, raw), fresh: Vec::new() })
        };
        while batch.walk.gather(&self.inline, slot) {
            if batch.walk.needs_fill(*scope) {
                let missing = self.missing(*scope, &mut batch);
                if !missing.is_empty() { return Ok(DesktopSnapshot::Missing(batch, missing)); }
                self.publish_candidates(&mut batch);
            }
            batch.walk.accept(slot);
        }
        Ok(DesktopSnapshot::Ready(batch.walk.snap))
    }

    pub(super) unsafe fn build(&self, up: *mut super::Unit, jobs: &DesktopJobs, job: DesktopJob,
        outputs: &[UnlinkedOutput], first: usize, total: &std::sync::atomic::AtomicU64,
        keys: &mut crate::cache::GateWorker) -> Result<Option<bool>, String> {
        let _zone = crate::zone_alloc::compiler();
        let _job = super::compile_job();
        let index = job.index;
        let slot = job.slot;
        let error = |id: u32, why: String| owner::publish(|| format!("precompile slot {id} {}: {why}", (&*up).fns[id as usize].name()));
        let fail = |why| error(slot, why);
        let (mut body, calls) = match job.work {
            OnWorker::Serve(mut request) => return owner::call(Class::Program, || -> Result<Option<bool>, String> {
                let (mut i, mut id) = (index, slot);
                loop {
                    let ready = match request {
                        OnOwner::Lower => OnWorker::Compile(Box::new(Self::lower(&mut *up, id).map_err(|why| error(id, why))?), None),
                        OnOwner::Values(attempt) => {
                            super::const_drain_front(&(&*up).front);
                            if attempt < super::WANT_ROUNDS { OnWorker::Front(attempt) }
                            else { OnWorker::Compile(Box::new(Self::lower(&mut *up, id).map_err(|why| error(id, why))?), None) }
                        }
                        OnOwner::Candidates(body, mut batch, missing) => {
                            self.take_candidates(&mut *up, &mut batch, missing);
                            OnWorker::Compile(body, Some(batch))
                        }
                        OnOwner::Capture(body) => {
                            if self.gate.as_ref().is_some_and(|gate| !gate.current(&*up)) {
                                return Err("precompile collection changed during capture".into());
                            }
                            let (body, calls) = *body;
                            self.discover(&*up, jobs, &body, calls, total);
                            let o3 = !body.cold;
                            let encode = self.recorder.prepare_unlinked(&*up, body, o3).map_err(|why| error(id, why))?;
                            OnWorker::Encode(Box::new(encode))
                        }
                    };
                    let mut tasks = jobs.tasks();
                    if matches!(ready, OnWorker::Encode(_)) { tasks.prepared(); }
                    if matches!(ready, OnWorker::Compile(_, Some(_)) | OnWorker::Front(_)) {
                        tasks.ready.push_front((i, ready));
                    } else {
                        tasks.ready.push_back((i, ready));
                    }
                    // Yield to a pending external request between bodies.
                    if tasks.serving == 1 && !owner::request_waiting() {
                        if let Some(next) = tasks.pending.pop_front() {
                            (i, request) = next;
                            id = tasks.slots[i];
                            continue;
                        }
                    }
                    tasks.serving -= 1;
                    return Ok(None);
                }
            }),
            OnWorker::Prepare(receipt) => *receipt,
            work @ (OnWorker::Front(_) | OnWorker::Compile(..)) => {
                // A ready front can stay local through optimization. Hand
                // it off only when a mutable owner decision is needed.
                let (mut work, resume) = if let OnWorker::Front(attempt) = work {
                    let noted = super::want_notes();
                    let Some(body) = self.front(slot) else {
                        // Keep the worker available for independent bodies
                        // while the owner evaluates this front's constants.
                        let request = if super::want_notes() != noted { OnOwner::Values(attempt + 1) } else { OnOwner::Lower };
                        jobs.tasks().pending.push_back((index, request));
                        return Ok(None);
                    };
                    (body, None)
                } else {
                    let OnWorker::Compile(body, resume) = work else { unreachable!() };
                    (*body, resume)
                };
                let snap = match self.snapshot(slot, &mut work, resume).map_err(fail)? {
                    DesktopSnapshot::Ready(snap) => snap,
                    DesktopSnapshot::Missing(batch, missing) => {
                        jobs.tasks().pending.push_front((index, OnOwner::Candidates(Box::new(work), batch, missing)));
                        return Ok(None);
                    }
                };
                let _cost = relax_codegen::fncost::Record::new(slot, 1, "O3");
                let start = std::time::Instant::now();
                let body = match work {
                    // This ABI tail jump is the final body of the foreign slot.
                    DesktopBody::Foreign(jump) => jump,
                    DesktopBody::Lowered { raw, env, policy, .. } => {
                        let cold = policy.cold;
                        // Only the optimizer and emitter use scratch. Snapshots,
                        // the inline cache and the packed output outlive this job.
                        let _arena = crate::zone_alloc::job("O3Baseline", self.session.runtime.burst_arena);
                        let options = &self.session.options;
                        TargetBaseline::build(options, slot, raw, policy, &snap, |cg| {
                            let freq = (!cold && cg.blocks.len() > 1 && !options.no_block_freq).then(|| super::inline_structural_freqs(cg));
                            // A retry without copies writes over the first attempt's dump.
                            let dump = super::dump_base(&cg.name);
                            if dump.is_some() { super::x64::set_rir_map(true); }
                            let mut compiled = super::compile_for_slots(options, cg, &env, freq.as_deref())?;
                            compiled.pc_map.dedup_by(|a, b| a.0 < relax_backend::dbgloc::PC_VARS && a.1 == b.1);
                            if let Some(base) = dump {
                                let read = super::front_read("precompile dump");
                                let u = read.unit_of(&self.front);
                                super::o3_baseline::dump_o3(&base, "pre", cg, &compiled, &|pos| u.pos_str(rir::pos_file(pos), pos as u32));
                            }
                            Ok(super::copied_out(compiled))
                        }).map_err(|why| crate::zone_alloc::copy_out(|| fail(why)))?
                    }
                };
                drop(_cost);
                #[cfg(any(test, debug_assertions))]
                body.check_storage();
                // Preserve direct dispatch in machine order. Taken addresses
                // still participate in full reachability.
                let calls = crate::zone_alloc::slots_with(|| body.compiled.relocs.iter().filter_map(|r| match r.target {
                    Reloc::Call(to) | Reloc::Body(to) | Reloc::Slot(to) => Some(to),
                    _ => None,
                }).collect());
                if start.elapsed().as_secs() >= 2 && self.session.options.verbose {
                    eprintln!("relax precompile: {}", fail(format!("{:.3}s", start.elapsed().as_secs_f64())));
                }
                (body, calls)
            }
            OnWorker::Encode(encode) => {
                encode.finish(&outputs[first + index]).map_err(fail)?;
                return self.encoded(outputs, index).map_err(fail);
            }
        };
        if let Some(gate) = &self.gate {
            let read = super::front_read("precompile gate");
            let u = read.unit_of(&self.front);
            if let Some(digest) = Arc::get_mut(&mut body.digest).filter(|d| d.holds_taken()) {
                gate.prepare(u, digest, keys);
            }
            if !gate.current(u) { return Err("precompile collection changed during capture".into()); }
            match self.recorder.try_prepare_front(u, &body) {
                FrontRecord::Ready(encode) => {
                    jobs.tasks().prepared();
                    self.discover(u, jobs, &body, calls, total);
                    let aux = u.aux;
                    drop(read);
                    encode.finish_front(body, aux, &outputs[first + index]).map_err(fail)?;
                    return self.encoded(outputs, index).map_err(fail);
                }
                FrontRecord::Busy => {
                    jobs.tasks().contended.push_back((index, Box::new((body, calls))));
                    return Ok(None);
                }
                FrontRecord::Owner => {}
            }
        }
        jobs.tasks().pending.push_back((index, OnOwner::Capture(Box::new((body, calls)))));
        Ok(None)
    }

    fn encoded(&self, outputs: &[UnlinkedOutput], index: usize) -> Result<Option<bool>, String> {
        let batch = super::runtime::PRECOMPILE_PARALLEL_BATCH as usize;
        // Whenever an earlier gap closes, offer the whole contiguous run.
        // The stream stops at its own backpressure boundary.
        if index % batch == 0 { self.recorder.stage_ready(outputs)?; }
        Ok(Some(true))
    }

    pub(super) fn checkpoint(&self, u: &super::Unit, outputs: &mut Vec<UnlinkedOutput>) -> Result<(), String> {
        self.recorder.checkpoint(u, outputs)
    }

    pub(super) unsafe fn pack_wave(&self, up: *mut super::Unit, slots: &[u32],
        outputs: &mut Vec<UnlinkedOutput>, flush: bool) -> Result<(), String> {
        // All workers have joined. The packer only borrows the direct
        // call graph while arranging the initial cohort.
        // A wave of hits has neither a lowered body nor an unpublished
        // receipt. Keep the final flush even when the last wave was reused.
        if outputs.is_empty() && !flush { return Ok(()); }
        // Evict the parse and previous proofs before allocating pack and journal buffers.
        crate::pack::release_scratch();
        if slots.is_empty() && !flush {
            self.recorder.pack_wave(&*up, slots, outputs, flush)?;
            return Ok(());
        }
        // Receipts own their bytes. Release the wave's compiler state before
        // allocating journal buffers, keeping the call graph for the packer.
        if let Some(parents) = self.front.desktop_parents.get() { parents.clear(); }
        let keep_front = !flush && super::o3_baseline::available_ram().is_some_and(|ram| ram > 0)
            && crate::memstat::resident() < crate::stack::physical_memory() as u64 / 2;
        // Release optimizer scratch on the joined workers before allocating
        // the next set of journal and compression buffers.
        crate::pool::retire_idle();
        crate::pool::scope(|scope| {
            scope.spawn(|| self.inline.finish_wave(flush));
            scope.spawn(|| self.recorder.compact_wave());
            super::reclaim_compiler(up, keep_front);
        });
        if keep_front {
            crate::memstat::release_unused_heap_pages();
        } else {
            super::drop_compile_memos();
            relax_types::tcx::drop_process_memos();
        }
        let wave = self.recorder.pack_wave(&*up, slots, outputs, flush)?;
        // The journal just consumed the new dictionary ranges. Keep their
        // pages out of the following wave's lowering and optimization work.
        crate::pack::release_scratch();
        if self.session.options.verbose {
            let (retained, checked) = owner::publish(|| {
                let u = &*up;
                let retained = slots.iter().filter(|&&id| {
                    let meta = u.fns[id as usize].meta();
                    meta.rir.is_some() || meta.lowering.is_some()
                }).count();
                (retained, u.bodies.len())
            });
            let (action, bytes) = match wave {
                WaveBytes::Streamed(n) => ("streamed", n),
                WaveBytes::Spilled(n) => ("spilled", n),
            };
            eprintln!("relax precompile: {action} {} slots ({} bytes), {} MiB resident, {retained} retained lowerings, {checked} checked bodies",
                slots.len(), bytes, crate::memstat::resident() >> 20);
        }
        Ok(())
    }
}

// Only immutable, address-free inputs cross into the optimization pool.
struct Work {
    slot: u32,
    raw: Arc<Func>,
    policy: TargetPolicy,
    snap: Snap,
    classes: crate::fxhash::HashMap<u32, SymClass>,
}

impl Work {
    fn take(u: &super::Unit, slot: u32, raw: Arc<Func>, snap: Snap) -> Result<Self, String> {
        let mut classes = crate::fxhash::HashMap::default();
        // Inline copies add references that the root's own lowering cannot
        // see. Classify them before leaving u.
        for f in std::iter::once(&*raw).chain(snap.iter().map(|(_, f, _)| &**f)) {
            let syms = &f.digest.as_ref().ok_or("missing source digest")?.syms;
            for id in syms.iter().copied().chain(f.patch_flag.map(|s| s.id)) {
                classes.insert(id, crate::syms::class_of(u.syms.kind_ref(id).ok_or("unclassified source symbol")?));
            }
        }
        let policy = TargetPolicy::new(u, slot, super::skip_cold_o3(u, slot));
        Ok(Self { slot, raw, policy, snap, classes })
    }
}

pub(crate) struct TargetCompiledSlot {
    pub body: TargetBaseline,
}

enum TargetJob {
    Lowered(Work),
    Foreign(TargetCompiledSlot),
}

// These symbols are supplied by the receiver's JIT loader even in a stripped
// ELF. Never fall through to a native library or dlsym on the producer.
pub(crate) fn runtime_symbol(name: &str, function: bool) -> bool {
    if super::loader_static(name.as_bytes()).is_some() { return !function; }
    function && !name.as_bytes().contains(&0) && (super::lookup_interposer(name).is_some() || super::loader_symbol(name.as_bytes()).is_some())
}

impl MakepadOsTarget {
    /// The caller loads the resident's crate graph, including matched provided
    /// crates. Even coherence checks can ask the unit to evaluate a constant.
    pub fn snapshot_session(self, prog: crate::program::Program, tcx: crate::tcx::Tcx, core: u32, root: u32)
        -> Result<crate::serve::Session, String> {
        self.validate(&prog.session.options)?;
        if root as usize >= prog.crates.len() || prog.ptr_bytes != 8 { return Err("invalid snapshot root or pointer size".into()); }
        super::COMPILE_ERRORS_FATAL.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut u = super::Unit::new(prog, tcx, core);
        u.cache_target_only = true;
        crate::syms::set_unit(&mut *u);
        u.tcx.check_coherence(&u.prog);
        let mut errors = crate::macro_reg::derive_failures();
        errors.extend(u.prog.errors.iter().chain(&u.tcx.errors).cloned());
        Ok(crate::serve::Session::new(u, root, errors))
    }

    fn foreign(self, u: &super::Unit, slot: u32, def: crate::program::DefId) -> Result<TargetCompiledSlot, String> {
        Ok(TargetCompiledSlot { body: foreign_jump(u, slot, def, self == Self::X86_64)? })
    }

    pub fn pool_features(self) -> u32 {
        if self == Self::Arm64Lse { record::ABI_A64_LSE } else { 0 }
    }

    pub(crate) fn check_partition(self, seal: &AppSeal) -> Result<(), String> {
        use crate::codegen_id;
        if codegen_id::target_tag() != self.tag() || seal.feature_flags != u64::from(self.pool_features())
            || seal.key.target_triple_digest != measured(&[b"MKPTGT02", self.tag().as_bytes()])
            || seal.codegen_id != measured(&[b"MKPCGN02", &codegen_id::id().to_le_bytes(), &codegen_id::front_id().to_le_bytes()])
            || seal.std_digest != measured(&[b"MKPSTD02", crate::std_source::DIGEST.as_bytes()]) {
            return Err("wrong target pool partition, std or compiler identity".into());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn test_graph(self, dir: &std::path::Path, source: &str) -> crate::serve::Session {
        self.test_graph_with(dir, source, |_| {})
    }

    #[cfg(test)]
    pub(crate) fn test_graph_with(self, dir: &std::path::Path, source: &str, options: impl FnOnce(&mut Options)) -> crate::serve::Session {
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.live = false;
        self.configure(&mut session.options);
        options(&mut session.options);
        let session = std::sync::Arc::new(session);
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("graph.rs");
        // Keep the boot file present through check_for_cache's edit detection.
        std::fs::write(&path, source).unwrap();
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("pool_graph", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut loaded = self.snapshot_session(prog, tcx, 0, 0).unwrap();
        loaded.unit.retired = true;
        loaded
    }

    #[cfg(test)]
    pub(crate) fn test_seal(self) -> AppSeal {
        let mut seal = pool_pack::tests::seal(1);
        seal.key.target_triple_digest = measured(&[b"MKPTGT02", self.tag().as_bytes()]);
        seal.feature_flags = u64::from(self.pool_features());
        seal.std_digest = measured(&[b"MKPSTD02", crate::std_source::DIGEST.as_bytes()]);
        seal.codegen_id = measured(&[b"MKPCGN02", &11u128.to_le_bytes(), &12u128.to_le_bytes()]);
        seal
    }

    /// The caller sets the resident keys before loading the checked target
    /// graph. The private lowering Unit is never used to enter an application.
    pub fn prepare_target_pool(self, session: &mut crate::serve::Session, scratch: std::path::PathBuf,
        seal: AppSeal, symbols: &BTreeSet<String>, optional: &[&str]) -> Result<TargetPool, String> {
        use crate::cache::{Cache, Mode};
        self.check_partition(&seal)?;
        let mut walk = ProgramWalk::default();
        let entries = self.walk_program(session, &mut walk)?;
        let u = &mut *session.unit;
        let inline = InlineRirCache::new(RESIDENT_INLINE_BYTES);
        let mut bodies = self.walk_bodies(u, &mut walk, 0, &inline)?;
        let mut cache = Cache::open_in(u, Mode::ReadOnly, scratch)?;
        let recorder = owner::call(Class::Program, || cache.target_recorder(u, self, seal, symbols, optional))?;
        loop {
            // The baseline recorder only accepts O3. Give cold bodies the
            // desktop encoder's first-tier verdict, using the same dictionary.
            let mut cold = owner::call(Class::Program, || {
                let mut cold = Vec::new();
                let mut refused = Vec::new();
                for item in bodies.drain(..) {
                    if item.body.cold {
                        cold.push(item.body);
                    } else if let Err(why) = cache.capture_target_baseline(u, &recorder, &item.body) {
                        refused.push(why);
                    }
                }
                if !refused.is_empty() { return Err(refused.join("\n")); }
                Ok(cold)
            })?;
            if !cold.is_empty() {
                let (returned, outputs) = owner::call(Class::Program, || {
                    let previous = u.cache.replace(Box::new(crate::cache::CacheCell::new(cache)));
                    let outputs = cold.drain(..).map(|body| {
                        let output = UnlinkedOutput::default();
                        recorder.prepare_unlinked(u, body, false)?.finish(&output)?;
                        Ok::<_, String>(output)
                    }).collect::<Result<Vec<_>, _>>();
                    (std::mem::replace(&mut u.cache, previous).unwrap().into_inner(), outputs)
                });
                cache = returned;
                recorder.pack_wave(u, &[], &mut outputs?, false)?;
            }
            let image = owner::call(Class::Program, || recorder.finish(u, entries.main, entries.lang, &entries.ctors, &[]))?;
            let missing = recorder.unbuilt_targets(&image)?;
            if missing.is_empty() { return Ok(image); }
            drop(image);
            // Initializers and proof dependencies can name functions with no
            // surviving machine relocation. A child needs every binding ready.
            let start = walk.slots.len();
            for slot in missing { walk.add(slot); }
            if start == walk.slots.len() { return Err("unresolved target bindings".into()); }
            bodies = self.walk_bodies(u, &mut walk, start, &inline)?;
        }
    }

    fn walk_program(self, session: &mut crate::serve::Session, walk: &mut ProgramWalk)
        -> Result<super::BootSlots, String> {
        self.check_session(session)?;
        let u = &mut *session.unit;
        owner::call(Class::Program, || -> Result<(), String> {
            let def = crate::run::find_main(&u.prog, session.root).ok_or("root has no main function")?;
            let id = u.new_pool_slots(&["main"], &NeverCancel)?;
            if !u.name_slot_as(id, super::FnKey::Inst(def, Vec::new()), None) {
                return Err("ambiguous pool entry".into());
            }
            Ok(())
        })?;
        let entries = owner::call(Class::Program, || super::BootSlots::resolve(u, session.root))?;
        for id in entries.ctors.iter().copied().chain(entries.lang).chain([entries.main]) { walk.add(id); }
        Ok(entries)
    }

    fn walk_bodies(self, u: &mut super::Unit, walk: &mut ProgramWalk, offset: usize, inline: &InlineRirCache)
        -> Result<Vec<TargetCompiledSlot>, String> {
        let session = u.prog.session.clone();
        let width = makepad_cpu_budget::pool_cores().max(1) as usize;
        let mut bodies = Vec::new();
        while offset + bodies.len() < walk.slots.len() {
            let start = offset + bodies.len();
            let end = walk.slots.len().min(start + width);
            let work = owner::call(Class::Program, || -> Result<Vec<_>, String> {
                walk.slots[start..end].iter().map(|&id| {
                    let f = &u.fns[id as usize];
                    if let super::FnKey::Inst(d, _) = *f.key() {
                        if u.prog.def(d).kind == crate::program::DefKind::ForeignFn {
                            return self.foreign(u, id, d).map(TargetJob::Foreign);
                        }
                    }
                    self.work(u, id, inline).map(TargetJob::Lowered).map_err(|why|
                        format!("target slot {id} {}: {why} {:?} {:?}", u.fns[id as usize].name(), u.errors.first(), u.tcx.errors.first()))
                }).collect()
            })?;
            let compile = |job: TargetJob| -> Result<TargetCompiledSlot, String> {
                let work = match job { TargetJob::Lowered(w) => w, TargetJob::Foreign(done) => return Ok(done) };
                Ok(TargetCompiledSlot { body: self.optimize(&session.options, work)? })
            };
            let batch = crate::pool::scope(|scope| -> Result<Vec<_>, String> {
                let mut jobs = work.into_iter();
                let first = jobs.next().unwrap();
                let handles: Vec<_> = jobs.map(|job| scope.spawn(move || compile(job))).collect();
                let mut batch = vec![compile(first)?];
                for h in handles { batch.push(h.join().map_err(|_| "target optimizer panicked")??); }
                Ok(batch)
            })?;
            owner::call(Class::Program, || {
                for body in &batch {
                    walk.follow_resident(u, &body.body);
                }
            });
            bodies.extend(batch);
        }
        if u.fns.iter().any(|f| f.is_compiled()) { return Err("target walk installed executable code".into()); }
        Ok(bodies)
    }

    fn check_session(self, session: &mut crate::serve::Session) -> Result<(), String> {
        let u = &mut session.unit;
        self.validate(&u.prog.session.options)?;
        if u.cache.is_some() || u.fns.iter().any(|f| f.is_compiled()) || u.aot_target || u.web_target {
            return Err("target cache generation requires a fresh check session".into());
        }
        u.cache_target_only = true;
        session.check_for_cache()
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Arm64Llsc => "aarch64-linux-llsc",
            Self::Arm64Lse => "aarch64-linux-lse",
            Self::X86_64 => "x86_64-linux",
        }
    }

    /// The partition this process's code is built for (its codegen tag), when it is one.
    pub fn resident() -> Option<Self> {
        let tag = crate::codegen_id::target_tag();
        [Self::Arm64Llsc, Self::Arm64Lse, Self::X86_64].into_iter().find(|t| t.tag() == tag)
    }

    pub fn check_target(self) -> CheckTarget {
        match self {
            Self::Arm64Llsc | Self::Arm64Lse => CheckTarget::LinuxArm64,
            Self::X86_64 => CheckTarget::LinuxX64,
        }
    }

    /// The CPU class every receiver of the partition has: arm64 bodies run on any core of theirs
    /// (Cortex-A53 / A72 class too), so neither partition uses sdot / udot (FEAT_DotProd),
    /// whatever the build host has.
    pub fn cpu(self) -> CpuFeatures {
        let (arm_lse, arm_dotprod) = match self {
            Self::Arm64Llsc => (Some(false), Some(false)),
            Self::Arm64Lse => (Some(true), Some(false)),
            Self::X86_64 => (None, None),
        };
        CpuFeatures { arm_lse, arm_dotprod, ..CpuFeatures::default() }
    }

    /// Configure the target before resolving any crates. Native proc macros
    /// continue to use their separate host configuration.
    pub fn configure(self, options: &mut Options) {
        options.check_target = self.check_target();
        options.target = options.check_target.triple().into();
        options.cpu = self.cpu();
        options.ctfe = relax_session::options::Ctfe::On;
        options.source_eager = true;
        if !options.cfgs.iter().any(|s| s == "makepad_os") {
            options.cfgs.push("makepad_os".into());
        }
    }

    fn validate(self, options: &Options) -> Result<(), String> {
        if options.no_codegen { return Err("code generation is disabled".into()); }
        #[cfg(not(feature = "cross-backends"))]
        if (self == Self::X86_64) != cfg!(target_arch = "x86_64") {
            return Err(format!("no emitter for {} in this build", self.tag()));
        }
        let target = self.check_target();
        if options.check_target != target || options.target != target.triple() || options.cpu != self.cpu() {
            return Err(format!("expected explicit {} target and CPU for {}", target.triple(), self.tag()));
        }
        Ok(())
    }

    fn lower_body(self, u: &mut super::Unit, slot: u32, walk: Option<&mut ProgramWalk>) -> Result<Func, String> {
        let session = u.prog.session.clone();
        let opts = &session.options;
        self.validate(opts)?;
        if u.web_target || u.aot_target || !opts.cfgs.iter().any(|s| s == "makepad_os")
            || opts.ctfe != relax_session::options::Ctfe::On || opts.live {
            return Err("expected a non-live MakepadOS target front with interpreted constants".into());
        }
        if !u.cache_target_only {
            if u.fns.iter().any(|f| f.is_compiled()) { return Err("target front already has installed slots".into()); }
            u.cache_target_only = true;
        }
        if slot as usize >= u.fns.len() { return Err("target slot out of range".into()); }
        let f = &u.fns[slot as usize];
        if f.is_compiled() || f.is_unverified(std::sync::atomic::Ordering::Acquire)
            || !(super::slot_o3_eligible(u, slot) || matches!(*f.key(), super::FnKey::Glue(..) | super::FnKey::Shim(_)))
            || f.meta().build_err.is_some() {
            return Err(format!("ineligible target slot {slot}"));
        }
        let name = f.name().to_string();
        if !u.check_first_events(slot).is_empty() || !u.verdict_clean(slot) {
            return Err(format!("{name} has no clean borrow-check verdict"));
        }
        let mut raw = unlinked_source(u, slot)?;
        if !u.errors.is_empty() || !u.tcx.errors.is_empty() {
            return Err(format!("incomplete target lowering of {name}"));
        }
        raw.digest = Some(match checked_digest(u, &raw) {
            Ok(d) => d,
            Err(reason) => {
                // A body the receiver has to build can still reach portable children.
                if let Some(walk) = walk {
                    raw.verify()?;
                    walk.follow_lowered(u, &crate::gate::take(&raw));
                }
                return Err(reason);
            }
        });
        Ok(raw)
    }

    fn work(self, u: &mut super::Unit, slot: u32, inline: &InlineRirCache) -> Result<Work, String> {
        let raw = match inline.source(slot) {
            Some(raw) => raw,
            None => Arc::new(self.lower_body(u, slot, None)?),
        };
        let scope = InlineScope::caller(u, slot, &raw, false);
        let snap = inline.snapshot(scope, slot, &raw, |batch| {
            for (id, body) in batch {
                if !scope.allows(u, *id) { *body = None; continue; }
                if body.is_some() { continue; }
                if let Some((attrs, limit)) = super::aot_precompile_callee_attrs(u, *id) {
                    let Ok(raw) = self.lower_body(u, *id, None) else { continue };
                    if super::rir_insts_le(&raw, limit) {
                        if let Some((raw, attrs)) = inline.candidate(u, *id, raw, attrs) {
                            *body = inline.prepare(*id, raw, attrs, &u.session.options);
                            continue;
                        }
                    } else if super::rir_insts_le(&raw, SIMPLIFY_RAW) {
                        if let Some((raw, attrs)) = inline.candidate(u, *id, raw, attrs) {
                            *body = inline.simplify(*id, raw, attrs, &u.session.options);
                            continue;
                        }
                    }
                }
                *body = inline.insert(*id, body.take());
            }
        });
        Work::take(u, slot, raw, snap)
    }

    fn optimize(self, opts: &Options, work: Work) -> Result<TargetBaseline, String> {
        let Work { slot, raw, policy, snap, classes } = work;
        TargetBaseline::build(opts, slot, raw, policy, &snap, |cg| {
            self.emit_body(opts, cg, |s| classes.get(&s.id).copied(), true, true)
        })
    }

    pub fn emit(&self, options: &Options, func: &Func) -> Result<rir::Compiled, String> {
        self.emit_with_symbols(options, func, |_| None)
    }

    /// The emitter can always use a relocatable pool word for an ordinary address.
    /// Linux domain addresses additionally need the receiver's TLS block.
    pub fn emit_with_symbols(&self, options: &Options, func: &Func, classify: impl Fn(Sym) -> Option<SymClass>) -> Result<rir::Compiled, String> {
        self.emit_body(options, func, classify, false, false)
    }

    fn emit_body(&self, options: &Options, func: &Func, classify: impl Fn(Sym) -> Option<SymClass>, snapshot: bool, pool: bool) -> Result<rir::Compiled, String> {
        self.validate(options)?;
        if func.blocks.is_empty() || func.plain_calls || func.naked || (func.baseline && !pool) || !func.pending.is_empty() || func.vregs.contains(&rir::Cls::V256) || func.vregs.contains(&rir::Cls::V512) {
            return Err(format!("{} is not a complete native JIT function", func.name));
        }
        func.verify()?;
        let conv = match self {
            Self::Arm64Llsc | Self::Arm64Lse => CConv::Aapcs64,
            Self::X86_64 => CConv::SysV64,
        };
        let mut f = Cow::Borrowed(func);
        let normalize = |sig: &rir::CSig| match sig.conv {
            CConv::Host => Ok(true),
            c if c == conv => Ok(false),
            c => Err(format!("{} uses incompatible C ABI {c:?} for {}", func.name, self.tag())),
        };
        if let Some(sig) = &func.cabi {
            if normalize(sig)? { f.to_mut().cabi.as_mut().unwrap().conv = conv; }
        }
        let mut addresses = Vec::new();
        let mut tls_block = false;
        let mut tls_fixed = false;
        for (bi, b) in func.blocks.iter().enumerate() {
            if b.pos.len() != b.insts.len() { return Err(format!("{} has incomplete source positions", func.name)); }
            for (ii, inst) in b.insts.iter().enumerate() {
                match inst {
                    Inst::Call(Callee::Host(s) | Callee::CHost(s, _), _, _) if classify(*s) == Some(SymClass::Domain) =>
                        return Err(format!("{} calls a domain offset", func.name)),
                    Inst::Call(Callee::CHost(_, sig) | Callee::CFn(_, sig) | Callee::CIndirect(_, sig), _, _) => {
                        if normalize(sig)? {
                            let Inst::Call(Callee::CHost(_, s) | Callee::CFn(_, s) | Callee::CIndirect(_, s), _, _) =
                                &mut f.to_mut().blocks[bi].insts[ii] else { unreachable!() };
                            s.conv = conv;
                        }
                    }
                    Inst::Addr(_, s) => {
                        let Some(class) = classify(*s) else {
                            return Err(format!("{} needs target address classification for {:?}", func.name, s));
                        };
                        if s.id as usize >= crate::syms::SYM_CAP {
                            return Err(format!("{} has an unsupported target address {s:?}", func.name));
                        }
                        addresses.push((s.id as usize, class));
                    }
                    Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s) => {
                        // The runtime's block base is a named Far symbol.
                        // Declared thread locals are per-run offsets (Imm).
                        let fixed = matches!(inst, Inst::TlsStatic(..));
                        let class = classify(*s);
                        if s.id as usize >= crate::syms::SYM_CAP || s.off != 0
                            || !(class == Some(SymClass::Imm) || !fixed && class == Some(SymClass::Far)) {
                            return Err(format!("{} needs a target TLS offset for {s:?}", func.name));
                        }
                        tls_block |= !fixed;
                        tls_fixed |= fixed;
                    }
                    Inst::Call(Callee::Asm(a), args, rets) if func.digest.is_some() && opaque_barrier(func, a, args, rets) => {}
                    Inst::Call(Callee::Asm(a), args, _) if func.digest.is_some() && audited_leaf(a, args, self.check_target()) => {}
                    _ if snapshot && func.digest.is_some() && target_instruction(func, inst, self.check_target()) => {}
                    Inst::Coverage { .. } | Inst::Call(Callee::Asm(_) | Callee::Part(_), _, _)
                    | Inst::FpEnv(..) | Inst::Cpuid(..) | Inst::Xgetbv(..) =>
                        return Err(format!("{} requires device-local emission", func.name)),
                    _ => {}
                }
            }
        }
        tls_block |= addresses.iter().any(|&(_, class)| class == SymClass::Domain);
        // Linux TLS uses receiver-relative offsets, never host TLS instructions.
        if f.baseline && (tls_block || tls_fixed) { f.to_mut().baseline = false; }
        let freq = (!f.baseline && f.blocks.len() > 1 && !options.no_block_freq).then(|| super::inline_structural_freqs(&f));
        let mut c = match self {
            #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
            Self::X86_64 if pool && !tls_block && !tls_fixed => x64::compile_dispatch(options, &f,
                &x64::Env { near: true, ..x64::Env::standalone(true) }, freq.as_deref(), x64::Dispatch::Immutable)?,
            #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
            Self::Arm64Llsc | Self::Arm64Lse if pool && !tls_block && !tls_fixed => arm64::compile_dispatch(options, &f,
                &arm64::Env { near: true, ..arm64::Env::standalone(true) }, freq.as_deref(),
                arm64::Dispatch::Immutable(arm64::ReceiverSync::Isb))?,
            _ if tls_block || tls_fixed => {
                // Allocation also reads classes for non-domain addresses. Keep the
                // original symbol IDs, including offsets folded into each reference.
                let len = addresses.iter().map(|&(id, _)| id + 1).max().unwrap_or(0);
                let mut classes = vec![u8::MAX; len];
                for (id, class) in addresses {
                    if classes[id] != u8::MAX && classes[id] != class as u8 {
                        return Err(format!("{} has inconsistent classes for symbol {id}", func.name));
                    }
                    classes[id] = class as u8;
                }
                match self {
                    #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
                    Self::X86_64 => x64::compile_linux_cache(options, &f, &classes, freq.as_deref())?,
                    #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
                    Self::Arm64Llsc | Self::Arm64Lse => arm64::compile_linux_cache(options, &f, &classes, freq.as_deref())?,
                    #[cfg(not(feature = "cross-backends"))]
                    _ => return Err(format!("no emitter for {} in this build", self.tag())),
                }
            }
            #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
            Self::Arm64Llsc | Self::Arm64Lse => arm64::compile_freq(options, &f, &arm64::Env { near: true, ..arm64::Env::standalone(true) }, freq.as_deref())?,
            #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
            Self::X86_64 => x64::compile_freq(options, &f, &x64::Env { near: true, ..x64::Env::standalone(true) }, freq.as_deref())?,
            #[cfg(not(feature = "cross-backends"))]
            _ => return Err(format!("no emitter for {} in this build", self.tag())),
        };
        // The Linux TLS emitter uses a standalone environment with no slot
        // table, hence no bypass. Only permanent thunks can dispatch calls.
        if pool && c.relocs.iter().any(|r| matches!(r.target, Reloc::Body(_))) {
            return Err(format!("{} bypasses immutable target dispatch", f.name));
        }
        let split = rir::split_unwind_info(&c.code);
        if split.host.is_none() || split.part.is_some() || !c.part_calls.is_empty() || c.text_len == 0 || c.text_len as usize > split.code_len {
            return Err(format!("{} needs one native function with an unwind trailer", f.name));
        }
        for r in &c.relocs {
            match r.target {
                Reloc::TlsKey if tls_block && r.kind == if *self == Self::X86_64 { RelocKind::Imm32 } else { RelocKind::Pool64 } => {}
                Reloc::TlsSlow if tls_block && r.kind == if *self == Self::X86_64 { RelocKind::X64Branch32 } else { RelocKind::A64Branch26 } => {}
                Reloc::Value(_) | Reloc::TlsKey | Reloc::TlsSlow =>
                    return Err(format!("{} has a device-local relocation", f.name)),
                _ => {}
            }
            if r.kind == RelocKind::Pool64 {
                let at = r.at as usize;
                if c.code[..split.code_len].get(at..at + 8) != Some(&[0; 8][..]) {
                    return Err(format!("{} has a bound or invalid pool word", f.name));
                }
            }
        }
        // Match native::compile_freq. Both the inline stack and symbol dependencies
        // travel with the code when a cache row is loaded by a different process.
        c.relocs.extend(f.notes.iter().map(|&s| RelocAt { at: 0, kind: RelocKind::Note, target: Reloc::Sym(s) }));
        if !c.pc_map.is_empty() { c.pc_map.extend(rir::inline_pc_entries(&f)); }
        Ok(c)
    }
}

#[cfg(test)]
impl TargetPool {
    pub(crate) fn check_link(self, dir: &std::path::Path, target: MakepadOsTarget) {
        use crate::cache::PoolBackendMode;
        use crate::jit::pool_link::{PoolHost, PoolLinkRequest};
        use crate::codegen_id;
        use relax_pool_wire::SourceFence;
        use std::sync::{Arc, RwLock};
        let seal = self.recipe.seal;
        let publisher = crate::store::desktop_pool(&dir.join(target.tag())).unwrap();
        let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
        self.publish(&publisher, pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel }).unwrap();
        let pin = crate::cache::pool_runtime::PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
        let pages = pin.desktop_pages(seal.key.app_id_digest).unwrap();
        let page = crate::cache::pool_index::MappedAppPage::open(&pin, &pages[0], &NeverCancel).unwrap();
        assert!(page.fast_link() && page.mapped_tables().is_some());
        let header = page.fast_launch().unwrap().header;
        assert!(header.total_syms > 0);
        assert!(header.bindings >= header.total_syms);
        page.fast_bindings().unwrap().check_direct_count(header.total_syms).unwrap();
        assert_eq!(page.fast_startup_fns().unwrap().len(), header.startup_fns as usize);
        assert_eq!(page.fast_data_plan().unwrap().len(), header.data_items as usize);
        if (target == MakepadOsTarget::X86_64) == cfg!(target_arch = "x86_64") {
            let facts = Arc::new(TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap());
            let host = PoolHost::for_receiver(&seal, facts.abi, target.pool_features(), &[]).unwrap();
            let mut req = PoolLinkRequest { session: &Arc::new(crate::Session::default()), seal, source,
                current: Arc::new(RwLock::new(source)), dispatch_abi: facts.abi, routes_allocator: false,
                host: &host, facts: &*facts, callbacks: &[], workers: 1, cancel: &NeverCancel };
            let demand = crate::jit::PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(),
                reach: crate::jit::pool_demand::ClosedReach::default(), cancel: Arc::default() };
            let (mut fast, ()) = crate::jit::pool_link::launch_paged(&pin, &req, demand, || Ok(())).unwrap();
            fast.unit.retired = true;
            assert_eq!(fast.unit.hydrate.state(), crate::jit::HydrateState::Deferred);
            use crate::jit::pool_demand::{prepare_prelink, PrelinkOrder};
            // SAFETY: this test pins the private launch through both checks.
            assert!(unsafe { prepare_prelink(&mut *fast.unit, PrelinkOrder::Observed) }.is_none());
            let order = fast.unit.start_order.clone();
            let pending: Vec<_> = order.iter().copied().filter(|&id| !fast.unit.fns[id as usize].is_compiled()
                && page.fast_cold_row(id).unwrap().raw_len != 0).collect();
            // SAFETY: all workers finish before the pinned launch is dropped.
            unsafe { prepare_prelink(&mut *fast.unit, PrelinkOrder::ObservedOrReachable) }.unwrap()();
            assert_eq!(fast.unit.observed_startup_len, 0);
            assert!(fast.unit.observed_startup().is_empty());
            assert_eq!(fast.unit.start_order, order);
            for id in pending {
                let f = &fast.unit.fns[id as usize];
                assert!(f.is_compiled() && !f.is_ran_before(std::sync::atomic::Ordering::Acquire));
            }
            drop(fast);
            let mut out = crate::jit::pool_startup(PoolBackendMode::PoolV2, &*publisher, &req).unwrap().unwrap();
            out.unit.retired = true;
            assert!(out.unit.immutable_dispatch());
            assert!(out.unit.hydrate.pool_bridge().is_some());
            assert_eq!(out.unit.hydrate.state(), crate::jit::HydrateState::Deferred);
            assert_eq!(out.unit.observed_startup_len, 0);
            req.seal.build_env_digest = seal.abi;
            assert!(crate::jit::pool_startup(PoolBackendMode::PoolV2, &*publisher, &req).is_err());
            req.seal = seal;
            req.seal.host_provided_abi = seal.abi;
            assert!(crate::jit::pool_startup(PoolBackendMode::PoolV2, &*publisher, &req).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MakepadOsTarget::*;
    use rir::{AtomOrd, Cls, Mem, RmwOp, Term};

    fn options(t: MakepadOsTarget) -> Options {
        let check_target = t.check_target();
        Options { check_target, target: check_target.triple().into(), cpu: t.cpu(), ..Options::default() }
    }

    #[test]
    fn precompile_waves_share_generic_checks_until_the_final_sweep() {
        isolated_test!(precompile_waves_share_generic_checks_until_the_final_sweep);
        let source = "#![no_std] pub fn generic<T>(x:T)->T { x } pub fn concrete(x:u32)->u32 { x }";
        let (mut u, _) = crate::jit::tests::unit_of("precompile_checks", source, &[], false);
        owner::call(Class::Program, || {
            let [generic, concrete] = ["generic", "concrete"].map(|s| crate::cache::tests::snapshot_def(&u, 0, s));
            let first = Arc::downgrade(&u.tcx.typeck(&u.prog, generic));
            drop(u.tcx.typeck(&u.prog, concrete));
            u.tcx.precompile_wave_checkpoint(usize::MAX);
            assert!(u.tcx.typeck_peek(&u.prog, concrete).is_none());
            assert!(Arc::ptr_eq(&first.upgrade().unwrap(), &u.tcx.typeck(&u.prog, generic)));
            u.tcx.retire_settled();
            assert!(first.upgrade().is_none());
        });
    }

    #[test]
    fn desktop_giant_policy_respects_backedges_and_explicit_o3() {
        isolated_test!(desktop_giant_policy_respects_backedges_and_explicit_o3);
        let src = "#![no_std] pub fn plain() {} #[relax(O3)] pub fn marked() {} pub fn drop() {} pub fn drop_in_place() {}";
        let (u, ids) = crate::jit::tests::unit_of("desktop_giant", src, &["plain", "marked", "drop", "drop_in_place"], false);
        owner::call(Class::Program, || {
            let mut raw = Func::new("plain".into(), 1);
            raw.block();
            let v = raw.vreg(Cls::I);
            raw.blocks[0].insts = vec![Inst::Iconst(v, 1); 798];
            raw.blocks[0].term = Term::Ret(vec![]);
            let cold = |slot, raw: &Func| InlineScope::caller(&u, slot, raw, true) == InlineScope::Cold;
            assert!(!cold(ids[0], &raw));
            raw.blocks[0].insts.push(Inst::Iconst(v, 2));
            assert!(cold(ids[0], &raw));
            assert!(InlineScope::caller(&u, ids[0], &raw, false) != InlineScope::Cold);
            for &id in &ids[1..] { assert!(!cold(id, &raw)); }
            raw.blocks[0].term = Term::Jump(0);
            assert!(!cold(ids[0], &raw));
        });
    }

    #[test]
    fn desktop_formatting_is_o3_and_panics_stay_cold() {
        isolated_test!(desktop_formatting_is_o3_and_panics_stay_cold);
        let src = "#![no_std] pub mod fmt { pub fn write_out() {} } pub struct S; impl S { pub fn fmt(&self) {} }
            pub mod float { pub fn exact_to_string() {} } pub fn panic_now() {} #[cold] pub fn slow() {} pub fn stop() -> ! { loop {} }";
        let (u, ids) = crate::jit::tests::unit_of("desktop_formatting", src, &["write_out", "fmt", "exact_to_string", "panic_now", "slow", "stop"], false);
        owner::call(Class::Program, || {
            let mut raw = Func::new("caller".into(), 1);
            raw.block();
            raw.blocks[0].insts = vec![Inst::Call(Callee::Fn(ids[0]), vec![], vec![])];
            raw.blocks[0].pos = vec![0];
            raw.blocks[0].term = Term::Ret(vec![]);
            let scope = |slot| InlineScope::caller(&u, slot, &raw, true);
            for &id in &ids[..3] {
                assert!(crate::jit::is_cold_fn(&u, id), "{} is cold by its name", u.fns[id as usize].name());
                assert!(scope(id) != InlineScope::Cold, "{} builds at O3", u.fns[id as usize].name());
            }
            for &id in &ids[3..] {
                assert!(scope(id) == InlineScope::Cold, "{} stays fast-emitted", u.fns[id as usize].name());
            }
        });
    }

    #[cfg(all(unix, not(feature = "makepados")))]
    #[test]
    fn desktop_giant_links_countable_o1_and_scalar_float_stays_o3() {
        isolated_test!(desktop_giant_links_countable_o1_and_scalar_float_stays_o3);
        use relax_pool_wire::TierRank;
        let src = format!(r#"#![no_std]
            #[inline(never)] fn giant(mut x: f64) -> f64 {{ {} x }}
            pub extern "C" fn main(x: f64) -> f64 {{ giant(x) * 0.5 - 1.0 }}
        "#, "x = x + 0.25;".repeat(512));
        crate::cache::pool_runtime::with_precompiled_desktop(&src, |mut out, _| {
            let up = &mut *out.unit as *mut super::super::Unit;
            let entry = out.unit.entry(out.main);
            // SAFETY: this test pins the linked unit through the calls and uses main's C ABI.
            unsafe {
                crate::jit::set_runtime_unit(up);
                crate::domain::enter((*up).syms.dom0());
                let run: extern "C" fn(f64) -> f64 = std::mem::transmute(entry as usize);
                for x in [-129.0, -128.0, -0.0, 0.125, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
                    let got = run(x);
                    let want = (x + 128.0) * 0.5 - 1.0;
                    assert!(got.to_bits() == want.to_bits() || got.is_nan() && want.is_nan());
                }
                crate::jit::clear_runtime_unit_for_test(up);
            }
            assert_eq!(out.unit.pool_verdict(out.main).unwrap().rank, TierRank::O3Baseline);
            let bridge = out.unit.hydrate.pool_bridge().unwrap();
            let id = (0..bridge.slot_count() as u32).find(|&s| bridge.slot_binding(s).unwrap().name.contains("::giant")).unwrap();
            let v = out.unit.pool_verdict(id).unwrap();
            assert_eq!(v.rank, TierRank::O1);
            assert!(v.verified && v.counting_eligible && !v.provisional && !v.capped);
        });
    }

    #[test]
    fn desktop_waves_prioritize_large_bodies_without_repeating_roots() {
        isolated_test!(desktop_waves_prioritize_large_bodies_without_repeating_roots);
        let source = "#![no_std] pub fn a(x:u32)->u32 { x } pub fn b(x:u32)->u32 { x + x } pub fn c(x:u32)->u32 { (x ^ 7) + (x ^ 2) }";
        let source = format!("{source} pub fn long(mut x:u32)->u32 {{ {} x }}", "x = x ^ 1;".repeat(128));
        let (mut u, _) = crate::jit::tests::unit_of("desktop_waves", &source, &[], false);
        u.cache_target_only = true;
        owner::call(Class::Program, || {
            let [a, b, c] = ["a", "b", "c"].map(|s| crate::cache::tests::slot(&u, 0, s));
            let cache = InlineRirCache::new(1 << 20);
            let mut queue = DesktopOrder::default();
            assert_eq!(queue.next(&u, &[a, b, a], 1, &cache), (vec![b], 1));
            assert_eq!(queue.next(&u, &[b, c], 1, &cache), (vec![c], 1));
            assert_eq!(queue.next(&u, &[c, b], 2, &cache), (vec![a], 0));
            assert_eq!(queue.next(&u, &[c, b, a], 2, &cache), (vec![], 0));

            let mut ready = Func::new("cached".into(), 1);
            ready.block();
            ready.blocks[0].insts.push(Inst::Call(Callee::Fn(b), vec![], vec![]));
            assert!(cache.insert(a, Some((Arc::new(ready), 0))).is_some());
            let mut queue = DesktopOrder::default();
            assert_eq!(queue.next(&u, &[a, c, b], 3, &cache), (vec![a, c, b], 0));
            let long = crate::cache::tests::slot(&u, 0, "long");
            let mut queue = DesktopOrder::default();
            assert_eq!(queue.next(&u, &[a, b, long], 3, &cache), (vec![long, a, b], 0));
        });
    }

    #[test]
    fn desktop_refill_preserves_wave_positions_and_leaves_work_for_the_next_team() {
        isolated_test!(desktop_refill_preserves_wave_positions_and_leaves_work_for_the_next_team);
        use std::sync::atomic::{AtomicU64, Ordering};
        let source = "#![no_std] pub fn a() {} pub fn b() {} pub fn c(x:u32)->u32 { x + x } pub fn d() {} pub fn e() {}";
        let (mut u, _) = crate::jit::tests::unit_of("desktop_refill", source, &[], false);
        u.cache_target_only = true;
        owner::call(Class::Program, || {
            let [a, b, c, d, e] = ["a", "b", "c", "d", "e"].map(|s| crate::cache::tests::slot(&u, 0, s));
            let cache = InlineRirCache::new(1 << 20);
            let mut walk = DesktopOrder::default();
            let (roots, _) = walk.next(&u, &[a, b], 3, &cache);
            let total = AtomicU64::new(2);
            let jobs = DesktopJobs::new(roots.clone(), 2, 3, false);
            let first = jobs.take().unwrap();
            assert_eq!((first.slot, first.index), (roots[0], 0));
            for id in [d, a, c, c] { walk.discovered.add(id); }
            jobs.refill(&u, &mut walk, &cache, &total);
            let second = jobs.take().unwrap();
            assert_eq!((second.slot, second.index), (roots[1], 1));
            let third = jobs.take().unwrap();
            assert_eq!((third.slot, third.index), (c, 2));
            jobs.refill(&u, &mut walk, &cache, &total);
            assert!(jobs.take().is_none());
            assert_eq!(total.load(Ordering::Acquire), 4);
            assert_eq!(jobs.into_slots(), [roots[0], roots[1], c]);

            let (next, _) = walk.next(&u, &[b, e], 3, &cache);
            assert_eq!(next.len(), 2);
            assert!(next.contains(&d) && next.contains(&e));
            for (workers, reuse, retire) in [(2, true, false), (3, false, false), (2, false, true)] {
                let jobs = DesktopJobs::new(roots.clone(), workers, 3, reuse);
                let mut pending = DesktopOrder::default();
                pending.discovered.add(c);
                if retire {
                    for _ in 0..2 { assert!(jobs.take().is_some()); }
                    assert!(jobs.take().is_none());
                }
                jobs.refill(&u, &mut pending, &cache, &total);
                assert_eq!(jobs.into_slots(), roots);
                assert_eq!(pending.next(&u, &[], 3, &cache), (vec![c], 0));
            }
        });
    }

    #[test]
    fn large_array_from_fn_and_caller_fit_the_target_frame_allowance() {
        isolated_test!(large_array_from_fn_and_caller_fit_the_target_frame_allowance);
        use crate::cache::tests::{snapshot_def, snapshot_dir};
        use crate::jit::FnKey;
        crate::borrowck::lazy::disable_gandalf();
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        // One 261,120-byte array fits. A second full-size receiver or result copy does not.
        let dir = snapshot_dir("array-frame", r#"
            type Row = [usize; 4];
            #[inline(never)]
            fn inspect(rows: &mut [Row]) -> usize { rows[0][0] }
            pub fn fill(count: usize) -> usize {
                let mut rows: [Row; 8160] = core::array::from_fn(|i| [i; 4]);
                inspect(&mut rows[..count])
            }
        "#);
        for target in [X86_64, Arm64Llsc] {
            let mut session = crate::Session::default();
            session.options.tier1 = true;
            session.options.live = false;
            target.configure(&mut session.options);
            let path = dir.join("app.rs");
            let (prog, core, app) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "array_frame", false).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
            let mut loaded = target.snapshot_session(prog, tcx, core, app).unwrap();
            let u = &mut *loaded.unit;
            u.retired = true;
            let jobs = owner::call(Class::Program, || {
                let fill = u.fn_id(FnKey::Inst(snapshot_def(u, app, "fill"), vec![]));
                let caller = target.lower_body(u, fill, None).unwrap();
                let from_fn = caller.blocks.iter().flat_map(|b| &b.insts).find_map(|i| {
                    let Inst::Call(Callee::Fn(id), ..) = i else { return None };
                    let FnKey::Inst(d, _) = u.fns[*id as usize].key() else { return None };
                    (u.prog.def(*d).krate == core && u.prog.name(*d) == "from_fn").then_some(*id)
                }).expect("direct call to core::array::from_fn");
                let callee = target.lower_body(u, from_fn, None).unwrap();
                [(fill, caller), (from_fn, callee)].map(|(slot, raw)| Work::take(u, slot, Arc::new(raw), Vec::new()).unwrap())
            });
            for job in jobs {
                let body = target.optimize(&u.prog.session.options, job).unwrap_or_else(|e| panic!("{target:?}: {e}"));
                assert!(body.compiled.frame_size <= crate::jit::TIER1_CACHE_FRAME_MAX_FLAT);
                assert!(body.compiled.text_len > 0);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn target_pool_partitions_publish_and_link_without_a_front() {
        isolated_test!(target_pool_partitions_publish_and_link_without_a_front);
        use crate::codegen_id::{self, TargetKeyOverride};
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-target-pool-{}", std::process::id()));
        let mut families = BTreeSet::new();
        for target in [Arm64Llsc, Arm64Lse, X86_64] {
            let mut session = crate::Session::default();
            session.options.tier1 = true;
            session.options.live = false;
            target.configure(&mut session.options);
            let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
            let old = codegen_id::set_target_key_override(Some(keys));
            let source = r#"#![no_std]
                #[inline(always)] fn text() -> &'static [u8; 4] { b"pool" }
                #[inline(never)] fn leaf(x: &[u8; 4]) -> &[u8; 4] { x }
                pub fn main() { let _x = leaf(text()); }"#;
            let mut loaded = target.test_graph(&dir, source);
            let seal = target.test_seal();
            let mut bad = seal;
            bad.feature_flags ^= u64::from(record::ABI_A64_LSE);
            assert!(target.prepare_target_pool(&mut loaded, dir.join("bad"), bad, &BTreeSet::new(), &[]).is_err());
            for wrong in [AppSeal { std_digest: seal.abi, ..seal }, AppSeal { codegen_id: seal.abi, ..seal }] {
                assert!(target.check_partition(&wrong).is_err());
            }
            let pool = target.prepare_target_pool(&mut loaded, dir.join("rows"), seal, &BTreeSet::new(), &[]).unwrap();
            assert!(loaded.unit.fns.iter().all(|f| !f.is_compiled()));
            assert_eq!(pool.functions.len(), 3);
            assert!(!pool.data.is_empty());
            assert!(pool.recipe.startup.is_empty());
            let mut copied = BTreeSet::new();
            for f in &pool.functions {
                use crate::cache::pool_cert::{Fact, ReadKind, Subject};
                for read in f.certificate().unwrap().reads() {
                    if let (ReadKind::InlineCopy, Subject::InlineOnly(sym), Fact::Digest(_)) = (read.kind, read.subject, &read.fact) {
                        assert!(pool.functions.iter().any(|g| g.sym == sym && f.sym != sym));
                        copied.insert(sym);
                    }
                }
                let r = f.record().unwrap();
                assert!(families.insert(f.family));
                // a record names the extensions its own code uses, not its partition's: no atomics
                // here, so none (an LSE body links on an LL/SC receiver too)
                assert_eq!(r.abi_flags, 0);
                assert_eq!(r.target_arch == record::TargetArch::X86_64, target == X86_64);
            }
            assert_eq!(copied.len(), 1);
            pool.check_link(&dir, target);

            // Fast emission can conservatively require the partition's complete ISA.
            let cold_dir = dir.join("cold");
            let mut loaded = target.test_graph(&cold_dir, r#"#![no_std]
                #[cold] fn slow(x: u64) -> u64 { x + 1 }
                pub fn main() { let _x = slow(41); }"#);
            let pool = target.prepare_target_pool(&mut loaded, cold_dir.join("rows"), seal, &BTreeSet::new(), &[]).unwrap();
            let cold: Vec<_> = pool.verdicts().map(Result::unwrap).filter(|v| v.rank == relax_pool_wire::TierRank::O1).collect();
            assert!(matches!(&cold[..], [v] if v.verified && !v.provisional && v.counting_eligible && !v.capped));
            pool.check_link(&cold_dir, target);
            codegen_id::set_target_key_override(old);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn target_pool_requires_data_and_only_named_optional_calls() {
        isolated_test!(target_pool_requires_data_and_only_named_optional_calls);
        use crate::codegen_id::{self, TargetKeyOverride};
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-pool-imports-{}", std::process::id()));
        let target = Arm64Llsc;
        let mut session = crate::Session::default();
        session.options.live = false;
        target.configure(&mut session.options);
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let code = r#"#![no_std]
            extern "C" { fn consume(p: *const u8); static INPUT: u8; static __relax_recording: u8; }
            pub fn main() { unsafe { consume(&INPUT); consume(&__relax_recording); consume(b"pool" as *const [u8; 4] as *const u8); } }"#;
        let build = |exports: &[&str], optional: &[&str]| {
            let mut loaded = target.test_graph(&dir, code);
            let symbols = exports.iter().map(|name| name.to_string()).collect();
            target.prepare_target_pool(&mut loaded, dir.join("rows"), target.test_seal(), &symbols, optional)
        };
        let missing = build(&["INPUT"], &[]).err().unwrap();
        assert!(missing.contains("missing required function"), "{missing}");
        let missing = build(&["consume"], &["INPUT"]).err().unwrap();
        assert!(missing.contains("missing required data"), "{missing}");
        let pool = build(&["INPUT"], &["consume"]).unwrap();
        assert!(!pool.data.is_empty());
        // The source, ABI, seal and optional declaration are unchanged.
        // An actual export makes the same import required.
        let required = build(&["INPUT", "consume"], &["consume"]).unwrap();
        assert!(!pool.functions.is_empty());
        assert_eq!(required.functions.len(), pool.functions.len());
        for body in &pool.functions {
            let other = required.functions.iter().find(|f| f.sym == body.sym).unwrap();
            assert_ne!(other.family, body.family);
            assert_ne!(other.object_id, body.object_id);
        }
        let tags: BTreeSet<_> = pool.bindings.iter().map(|b|
            relax_pool_wire::index::Identity::decode(&b.identity).unwrap().tag).collect();
        for tag in 0x8001..=0x8005 { assert!(tags.contains(&tag)); }
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn call() -> Func {
        let mut f = Func::new("cached".into(), 1);
        let x = f.vreg(Cls::I);
        let y = f.vreg(Cls::I);
        f.params.push(x);
        f.rets.push(Cls::I);
        f.block();
        f.blocks[0].insts.push(Inst::Call(Callee::Host(Sym::new(1)), vec![x], vec![y]));
        f.blocks[0].pos.push(11);
        f.blocks[0].term = Term::Ret(vec![y]);
        f.blocks[0].term_pos = 12;
        f.notes.push(Sym::new(2));
        f.inl.push((21, 22));
        f
    }

    #[test]
    fn oversized_inline_front_can_only_be_taken_for_standalone_code() {
        let cache = InlineRirCache::new(1 << 20);
        let initial = cache.shard(7).bytes;
        assert!(cache.store(7, Some((Arc::new(call()), None))).is_none());
        assert!(cache.shard(7).bytes > initial);
        assert!(matches!(cache.get(7), Some(None)));
        let mut raw = cache.source(7).unwrap();
        assert!(Arc::get_mut(&mut raw).is_some());
        assert_eq!(cache.shard(7).bytes, initial);
        assert!(cache.source(7).is_none());
        assert!(matches!(cache.get(7), Some(None)));
    }

    /// A body over its raw limit is offered by what it simplifies to. One refused leaves its
    /// original lowering for the slot's own build.
    #[test]
    fn simplified_size_decides_which_large_bodies_are_offered() {
        use relax_codegen::opt::{inst_count, ATTR_HINT, ATTR_SRC_HINT};
        use rir::{IOp, Mem, I64};
        // `if <cond> { work }`: a constant test drops the work, a parameter's keeps it
        let body = |constant: bool, work: usize| {
            let mut f = Func::new("large".into(), 0);
            let (p, c, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.params.push(p);
            for _ in 0..3 { f.block(); }
            f.blocks[0].insts = vec![if constant { Inst::Iconst(c, 0) } else { Inst::Mov(c, p) }, Inst::Mov(x, p)];
            f.blocks[0].term = Term::Branch(c, 1, 2);
            f.blocks[1].insts = (0..work).map(|k| Inst::IBinI(if k % 2 == 0 { IOp::Mul } else { IOp::Xor }, I64, x, x, 2 * k as i64 + 3)).collect();
            f.blocks[1].insts.push(Inst::Store(Mem::Int(8, false), p, 0, x));
            f.blocks[1].term = Term::Jump(2);
            f.blocks[2].term = Term::Ret(vec![]);
            for b in &mut f.blocks { b.pos = vec![0; b.insts.len()]; }
            f.patch_flag = Some(Sym::new(5));
            Arc::new(f)
        };
        let (options, hinted) = (Options::default(), ATTR_HINT | ATTR_SRC_HINT);
        for (constant, work, attrs, offered) in [(true, 400, 0, true), (false, 400, hinted, false),
            (false, 40, 0, true), (false, 90, ATTR_HINT, false), (false, 90, hinted, true)] {
            let cache = InlineRirCache::new(1 << 20);
            let raw = body(constant, work);
            let got = cache.simplify(7, raw.clone(), attrs, &options);
            assert_eq!(got.is_some(), offered, "constant {constant} work {work} attrs {attrs}");
            assert_eq!(cache.get(7).unwrap().is_some(), offered);
            if let Some((f, a)) = got {
                assert!(a == attrs && f.patch_flag == raw.patch_flag && inst_count(&f) <= SIMPLIFIED_HINTED);
                assert!(cache.source(7).is_none());
            } else {
                let source = cache.source(7).unwrap();
                assert!(source.patch_flag.is_none());
                assert_eq!(inst_count(&source), inst_count(&raw));
            }
        }
    }

    #[test]
    fn inline_rir_cache_enforces_hard_byte_cap() {
        let desktop = InlineRirCache::new(DESKTOP_INLINE_BYTES);
        let big = Arc::new(Func::new("x".repeat(desktop.per_shard as usize), 1));
        assert!(desktop.insert(2, Some((big, 0))).is_some());
        assert!(desktop.get(2).is_none());
        let leaf = Arc::new(Func::new("leaf".into(), 1));
        let mut f = Func::new("wrapper".into(), 1);
        f.block();
        f.blocks[0].insts.push(Inst::Call(Callee::Fn(0), vec![], vec![]));
        let f = Arc::new(f);
        let unit = INLINE_NODE_BYTES + crate::memreport::rir_storage(&f, true);
        let cache = InlineRirCache::new(3 * unit * INLINE_SHARDS as u64);
        let id = |n: u32| n * INLINE_SHARDS as u32;
        assert!(cache.insert(id(0), Some((leaf, 0))).is_some());
        assert_eq!(cache.shard(id(0)).pinned, 0);
        assert!(cache.get(id(0)).unwrap().is_some());
        assert!(cache.insert(id(1), Some((f.clone(), 0))).is_some());
        assert!(cache.insert(id(2), Some((f.clone(), 0))).is_some());
        assert!(cache.get(id(1)).is_some());
        assert!(cache.insert(id(3), Some((f.clone(), 0))).is_some());
        assert!(cache.get(id(2)).is_none(), "the least recently used wrapper was evicted");
        assert!(cache.get(id(1)).is_some());
        for n in 2..40 {
            assert!(cache.insert(id(n), Some((f.clone(), 0))).is_some());
            assert!(cache.shard(id(n)).bytes <= cache.per_shard);
        }
        assert!(cache.get(id(0)).is_some(), "tiny leaf was evicted");
        assert!(cache.insert(id(2), Some((f.clone(), 0))).is_some());
        assert!(cache.get(id(2)).flatten().is_some(), "an evicted slot can return");
        let huge = Func::new("x".repeat(cache.per_shard as usize), 1);
        assert!(cache.insert(id(40), Some((Arc::new(huge), 0))).is_none());
        assert!(matches!(cache.get(id(40)), Some(None)));
        let mut switch = (*f).clone();
        let table = rir::SwitchTable::new(0, vec![0; cache.per_shard as usize / 4], 0);
        switch.blocks[0].term = rir::Term::Switch(rir::VReg(0), Arc::new(table));
        let mut caller = (*f).clone();
        caller.blocks[0].term = rir::Term::Ret(vec![]);
        caller.blocks[0].insts[0] = Inst::Call(Callee::Fn(id(41)), vec![], vec![]);
        let switch = Arc::new(switch);
        let snap = cache.snapshot(InlineScope::All, 1, &caller, |batch| {
            for (id, body) in batch { *body = cache.insert(*id, Some((switch.clone(), 0))); }
        });
        assert!(snap.is_empty(), "oversized tables must stay out of worker snapshots");
        assert!(matches!(cache.get(id(41)), Some(None)), "a small block can still own a large switch");
    }

    #[test]
    fn snapshot_budget_is_shared_by_the_whole_tree() {
        let cap = 24;
        let budget = cap + SNAPSHOT_CALLEES as u32;
        let calls = |start, count| {
            let mut f = Func::new("batch".into(), 1);
            f.block();
            f.blocks[0].term = rir::Term::Ret(vec![]);
            f.blocks[0].insts = (start..start + count).map(|id| Inst::Call(Callee::Fn(id), vec![], vec![])).collect();
            f
        };
        let cache = InlineRirCache::new(1 << 20);
        for id in 1..cap { assert!(cache.insert(id, None).is_none()); }
        assert!(matches!(cache.get(1), Some(None)));
        assert!(cache.insert(u32::MAX, None).is_none());
        assert!(cache.get(u32::MAX).is_none());
        // One wrapper names more callees than the caller's whole budget.
        assert!(cache.insert(cap, Some((Arc::new(calls(cap + 1, 2 * budget)), relax_codegen::opt::ATTR_ALWAYS))).is_some());
        let mut loop_root = calls(1, cap);
        loop_root.blocks[0].term = rir::Term::Jump(0);
        let snap = cache.snapshot(InlineScope::All, 0, &loop_root, |batch| {
            assert_eq!(batch.len(), budget as usize - 1);
            for (_, entry) in batch { *entry = Some((Arc::new(Func::new("leaf".into(), 1)), 0)); }
        });
        assert_eq!(snap.iter().map(|s| s.0).collect::<Vec<_>>(), (cap..cap + budget).collect::<Vec<_>>());

        let flat = cache.snapshot(InlineScope::All, 0, &calls(1, cap), |batch| {
            assert_eq!(batch.len(), budget as usize - 1);
            for (_, entry) in batch { *entry = Some((Arc::new(Func::new("leaf".into(), 1)), 0)); }
        });
        assert_eq!(flat.len(), budget as usize);

        // A loop call is gathered ahead of the setup before it, and every
        // distinct callee of the body itself still has a place.
        let mut root = calls(cap + 1, cap);
        root.block();
        root.blocks[0].term = rir::Term::Jump(1);
        root.blocks[1].insts.push(Inst::Call(Callee::Fn(2 * cap + 1), vec![], vec![]));
        root.blocks[1].term = rir::Term::Jump(1);
        let snap = cache.snapshot(InlineScope::All, 0, &root, |batch| {
            for (_, entry) in batch { *entry = Some((Arc::new(Func::new("leaf".into(), 1)), 0)); }
        });
        assert_eq!(snap.len(), cap as usize + 1);
        assert_eq!(snap[0].0, 2 * cap + 1);

        // The loop's subtree is complete before the one-time setup.
        let wrapper = 2 * cap + 1;
        let snap = cache.snapshot(InlineScope::All, 0, &root, |batch| {
            for (id, entry) in batch {
                let mut f = calls(wrapper + 1, cap);
                f.blocks[0].insts.truncate(if *id == wrapper { 2 } else { 0 });
                *entry = Some((Arc::new(f), 0));
            }
        });
        assert_eq!(snap.len(), cap as usize + 3);
        assert_eq!(snap[..3].iter().map(|x| x.0).collect::<Vec<_>>(), [wrapper, wrapper + 1, wrapper + 2]);

        // A chain is followed for a bounded number of calls.
        let chain = cache.snapshot(InlineScope::All, 0, &calls(1000, 1), |batch| {
            for (id, entry) in batch { *entry = Some((Arc::new(calls(*id + 1, 1)), 0)); }
        });
        assert_eq!(chain.len(), SNAPSHOT_DEPTH);
    }

    #[test]
    fn snapshot_resumes_a_wide_loop_before_following_its_accessors() {
        let body = |ids: std::ops::Range<u32>| {
            let mut f = Func::new("calls".into(), 1);
            f.block();
            f.blocks[0].insts = ids.map(|id| Inst::Call(Callee::Fn(id), vec![], vec![])).collect();
            f.blocks[0].term = Term::Ret(vec![]);
            f
        };
        let mut f = body(1..129);
        f.blocks[0].term = Term::Jump(0);
        let cache = InlineRirCache::new(1 << 20);
        let take = || cache.snapshot(InlineScope::All, 0, &f, |batch| {
            for (id, entry) in batch {
                let children = match *id {
                    1..=128 => 129..130,
                    129..=133 => *id + 1..*id + 2,
                    _ => 0..0,
                };
                *entry = cache.insert(*id, Some((Arc::new(body(children)), 0)));
            }
        }).into_iter().map(|x| x.0).collect::<Vec<_>>();
        let expected = (1..=134).collect::<Vec<_>>();
        assert_eq!(take(), expected);
        assert_eq!(take(), expected);
    }

    #[test]
    fn a_cleanup_loop_does_not_consume_inline_slots() {
        let mut f = Func::new("cleanup".into(), 1);
        let c = f.vreg(rir::Cls::I);
        f.params.push(c);
        for _ in 0..4 { f.block(); }
        f.blocks[0].insts.push(Inst::Call(Callee::Fn(1), vec![], vec![]));
        f.blocks[0].term = rir::Term::Invoke(1, 2);
        f.blocks[1].term = rir::Term::Ret(vec![]);
        f.blocks[2].insts.push(Inst::Call(Callee::Fn(2), vec![], vec![]));
        f.blocks[2].term = rir::Term::Branch(c, 2, 3);
        f.blocks[3].term = rir::Term::Resume;
        assert!(calls_slot(&f, 2));
        let cache = InlineRirCache::new(1 << 20);
        let snap = cache.snapshot(InlineScope::All, 0, &f, |batch| {
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].0, 1);
            batch[0].1 = Some((Arc::new(Func::new("leaf".into(), 1)), 0));
        });
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0, 1);
    }

    /// `SmallVec::len` -> `triple` (four calls, past the small size) -> `spilled` ->
    /// `inline_capacity`: the whole depth-3 tree is offered, hinted or not
    #[test]
    fn snapshot_keeps_a_depth_three_accessor() {
        use relax_codegen::opt::{ATTR_HINT, ATTR_SRC_HINT};
        let body = |children: &[u32], work: usize| {
            let mut f = Func::new("node".into(), 1);
            let v = f.vreg(Cls::I);
            f.block();
            f.blocks[0].insts = vec![Inst::Iconst(v, 1); work];
            f.blocks[0].insts.extend(children.iter().map(|&c| Inst::Call(Callee::Fn(c), vec![], vec![])));
            f.blocks[0].term = Term::Ret(vec![]);
            Arc::new(f)
        };
        for triple in [ATTR_HINT | ATTR_SRC_HINT, ATTR_HINT, 0] {
            let cache = InlineRirCache::new(1 << 20);
            for (id, children, work, attrs) in [(1, &[2][..], 2, ATTR_HINT), (2, &[3, 4, 5][..], 40, triple),
                (3, &[6][..], 4, ATTR_HINT), (4, &[][..], 2, ATTR_HINT), (5, &[][..], 2, ATTR_HINT), (6, &[][..], 1, ATTR_HINT)] {
                assert!(cache.insert(id, Some((body(children, work), attrs))).is_some());
            }
            let ids: Vec<u32> = cache.snapshot(InlineScope::All, 0, &body(&[1], 0), |_| unreachable!()).iter().map(|s| s.0).collect();
            assert_eq!(ids, [1, 2, 3, 4, 5, 6]);
        }
    }

    /// One precompiled image serves PGO and plain runs: its loops count nothing, while the counted
    /// code of the same slot (baseline / O1 / O2) still counts them
    #[test]
    fn target_baselines_count_no_loops() {
        isolated_test!(target_baselines_count_no_loops);
        let source = r#"#![no_std]
            pub fn spin(n: u64) -> u64 { let mut i = 0; let mut x = 0; while i < n { x ^= i; i += 1; } x }"#;
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        Arm64Llsc.configure(&mut session.options);
        let (mut u, slots) = super::super::tests::unit_of_session("loop_target", source, &["spin"], session);
        owner::call(Class::Program, || {
            let Work { slot, raw, policy, classes, snap } = Arm64Llsc.work(&mut u, slots[0], &InlineRirCache::new(RESIDENT_INLINE_BYTES)).unwrap();
            let counted = |f: &Func| f.blocks.iter().flat_map(|b| &b.insts).any(|i|
                matches!(i, Inst::Addr(_, s) if matches!(u.syms.kind_ref(s.id), Some(crate::syms::SymKind::TierRec(_)))));
            // SAFETY: this test is the sole owner of the uninstalled unit.
            let lc = unsafe { super::super::loop_syms(&u, slot) };
            assert!(lc.is_some() && counted(&super::super::with_loop_counters(Cow::Borrowed(&*raw), lc)));
            let opts = &u.prog.session.options;
            let mut emitted = 0;
            TargetBaseline::build(opts, slot, raw, policy, &snap, |cg| {
                assert!(!counted(cg), "{}", cg.dump());
                emitted += 1;
                Arm64Llsc.emit_body(opts, cg, |s| classes.get(&s.id).copied(), true, true)
            }).unwrap();
            assert!(emitted > 0);
        });
    }

    #[test]
    fn precompile_folds_local_constants_before_collecting_callees() {
        isolated_test!(precompile_folds_local_constants_before_collecting_callees);
        crate::borrowck::lazy::disable_gandalf();
        let source = r#"#![no_std]
            fn marker() -> u32 { 3 }
            pub fn dead() -> u32 { if false { marker() } else { 4 } }
            pub fn dynamic(x: bool) -> u32 { if x && true { 4 } else { marker() } }
            pub fn overwritten(x: bool) -> u32 {
                let mut flag = false;
                if x { flag = true; }
                if flag { marker() } else { 4 }
            }"#;
        let (mut u, slots) = super::super::tests::unit_of("precompile_const", source, &["dead", "dynamic", "overwritten", "marker"], false);
        u.cache_target_only = true;
        for (i, &id) in slots[..3].iter().enumerate() {
            let raw = owner::call(Class::Program, || {
                // SAFETY: this test is the sole owner of the pinned, uninstalled unit.
                match DesktopWalk::lower(&mut *u, id)? {
                    DesktopBody::Lowered { raw, .. } => Ok(raw),
                    DesktopBody::Foreign(_) => Err("expected a Rust body".to_string()),
                }
            }).unwrap();
            raw.verify().unwrap();
            assert_eq!(calls_slot(&raw, slots[3]), i != 0, "{} {:?}", raw.name, raw.blocks.iter().flat_map(calls_in).collect::<Vec<_>>());
        }
    }

    #[test]
    fn precompile_evicted_inline_wrapper_can_be_lowered_off_owner_again() {
        isolated_test!(precompile_evicted_inline_wrapper_can_be_lowered_off_owner_again);
        use super::super::{prefront_slot_once, take_lowered_ahead};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = super::super::tests::unit_of("inline_eviction",
            "#![no_std] pub fn caller() -> u32 { target() } fn target() -> u32 { 3 }", &["caller"], false);
        u.cache_target_only = true;
        let slot = ids[0];
        let cache = InlineRirCache::new(128 << 10);
        owner::call(Class::Program, || {
            let super::super::FnKey::Inst(d, args) = u.fns[slot as usize].key() else { unreachable!() };
            let _ = super::super::take_ahead(&u, *d, args);
            assert!(!u.front.is_built(&(*d, args.clone())));
        });
        let mut lower = || {
            assert!(prefront_slot_once(&u.front, slot));
            let raw = owner::call(Class::Program, || take_lowered_ahead(&mut u, slot)).unwrap();
            let body = cache.candidate(&u, slot, raw, 0).unwrap();
            let calls = calls(&body.0).collect::<Vec<_>>();
            assert!(cache.insert(slot, Some(body)).is_some());
            assert!(cache.get(slot).flatten().is_some());
            calls
        };
        let before = lower();
        assert_eq!(before.len(), 1);
        let wrapper = cache.get(slot).unwrap().unwrap();
        cache.finish_wave(false);
        assert!(cache.get(slot).flatten().is_some());
        cache.finish_wave(false);
        assert!(cache.shard(slot).entries.contains_key(&slot));
        cache.finish_wave(false);
        assert!(cache.get(slot).is_none());
        assert_eq!(calls(&wrapper.0).collect::<Vec<_>>(), before);
        assert_eq!(lower(), before);
        for n in 1..=16 { assert!(cache.insert(slot + n * INLINE_SHARDS as u32, Some(wrapper.clone())).is_some()); }
        assert!(cache.get(slot).is_none());
        assert_eq!(lower(), before);
        cache.finish_wave(true);
        assert_eq!(cache.shard(slot).bytes, (128 << 10) / INLINE_SHARDS as u64 / 256);
    }

    #[test]
    fn target_baseline_inlines_wrappers_but_excludes_cold_and_recursive_calls() {
        isolated_test!(target_baseline_inlines_wrappers_but_excludes_cold_and_recursive_calls);
        let source = r#"#![no_std]
            pub fn tiny(x: u64) -> u64 { x ^ 3 }
            #[inline] pub fn wrapper(x: u64) -> u64 { tiny(x) }
            #[inline(always)] pub fn double(x: u64) -> u64 { wrapper(x) ^ tiny(x ^ 9) }
            pub fn hot(x: u64) -> u64 { double(x) }
            #[cold] pub fn slow(x: u64) -> u64 { x ^ 7 }
            #[inline(never)] pub fn separate(x: u64) -> u64 { x ^ 8 }
            pub fn panic_cold(x: u64) -> u64 { x ^ 9 }
            #[cold] pub fn report(x: u64) -> u64 { tiny(x) }
            pub fn recurse(x: u64) -> u64 { if x == 0 { x } else { recurse(x >> 1) ^ x } }
            pub fn other(x: u64) -> u64 { slow(x) ^ separate(x) ^ panic_cold(x) ^ recurse(x) }
            #[inline] fn forward(x: u64) -> u64 { separate(x) }
            pub fn delegate(x: u64) -> u64 { forward(x) }"#;
        let mut session = crate::Session::default();
        Arm64Llsc.configure(&mut session.options);
        let (mut u, slots) = super::super::tests::unit_of_session("inline_target", source,
            &["tiny", "wrapper", "double", "hot", "other", "recurse", "report", "delegate"], session);
        owner::call(Class::Program, || {
            let cache = InlineRirCache::new(RESIDENT_INLINE_BYTES);
            let work = Arm64Llsc.work(&mut u, slots[3], &cache).unwrap();
            let body = Arm64Llsc.optimize(&u.prog.session.options, work).unwrap();
            assert_eq!(body.inlined, slots[..3]);
            assert!(!body.compiled.relocs.iter().any(|r| matches!(r.target, Reloc::Call(_) | Reloc::Body(_) | Reloc::Slot(_))));
            let mut walk = ProgramWalk::default();
            walk.follow_emitted(&u, &body);
            assert!(walk.slots.is_empty(), "a proof without a machine reference requires no slot");
            walk.follow_resident(&u, &body);
            assert!(slots[..3].iter().all(|id| walk.slots.contains(id)));
            for id in &slots[4..7] {
                let work = Arm64Llsc.work(&mut u, *id, &cache).unwrap();
                assert!(work.snap.is_empty());
                let body = Arm64Llsc.optimize(&u.prog.session.options, work).unwrap();
                assert_eq!(body.cold, *id == slots[6]);
                assert!(body.inlined.is_empty());
                assert!(body.compiled.relocs.iter().any(|r| matches!(r.target, Reloc::Call(_) | Reloc::Body(_) | Reloc::Slot(_))));
            }
            // A forwarder is copied although its own callee stays a call.
            let work = Arm64Llsc.work(&mut u, slots[7], &cache).unwrap();
            let [(forward, ..)] = work.snap[..] else { panic!("{} candidates", work.snap.len()) };
            let body = Arm64Llsc.optimize(&u.prog.session.options, work).unwrap();
            assert_eq!(body.inlined, [forward]);
            assert!(body.compiled.relocs.iter().any(|r| matches!(r.target, Reloc::Call(_) | Reloc::Body(_) | Reloc::Slot(_))));
        });
    }

    #[test]
    fn target_pool_preserves_receiver_cache_maintenance_only() {
        isolated_test!(target_pool_preserves_receiver_cache_maintenance_only);
        let source = r#"#![no_std]
            pub unsafe fn sync(addr: usize) -> usize {
                let ctr: usize;
                asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
                asm!("dc cvau, {}", in(reg) addr, options(nostack, preserves_flags));
                asm!("dsb ish", options(nostack, preserves_flags));
                asm!("ic ivau, {}", in(reg) addr, options(nostack, preserves_flags));
                asm!("dsb ish", "isb", options(nostack, preserves_flags));
                ctr
            }"#;
        for target in [Arm64Llsc, Arm64Lse] {
            let mut session = crate::Session::default();
            target.configure(&mut session.options);
            let (mut u, slots) = super::super::tests::unit_of_session("maintenance", source, &["sync"], session);
            owner::call(Class::Program, || {
                let slot = slots[0];
                let mut raw = target.lower_body(&mut u, slot, None).unwrap();
                let options = &u.prog.session.options;
                let body = target.optimize(options, Work::take(&u, slot, Arc::new(raw.clone()), Vec::new()).unwrap()).unwrap();
                assert_ne!(body.compiled.used_features & rir::IrFeature::InlineAsm.bit(), 0);
                let mut seen = 0;
                for i in raw.blocks.iter().flat_map(|b| &b.insts) {
                    let Inst::Call(Callee::Asm(a), args, rets) = i else { continue };
                    assert!(body.compiled.code[..body.compiled.text_len as usize].windows(a.code.len()).any(|b| b == a.code));
                    assert!(!target_instruction(&raw, i, CheckTarget::LinuxX64));
                    let mut bad = a.clone();
                    bad.regs ^= 1;
                    assert!(!cache_maintenance(&raw, &bad, args, rets));
                    let mut bad = a.clone();
                    bad.fixups.push((0, relax_backend::asm::FixKind::Abs32, Sym::new(0)));
                    assert!(!cache_maintenance(&raw, &bad, args, rets));
                    seen += 1;
                }
                assert_eq!(seen, 5);
                let a = raw.blocks.iter_mut().flat_map(|b| &mut b.insts).find_map(|i| match i {
                    Inst::Call(Callee::Asm(a), ..) => Some(a),
                    _ => None,
                }).unwrap();
                a.code.extend_from_slice(&0xd65f_03c0u32.to_le_bytes()); // RET
                assert!(target.emit_body(options, &raw, |_| None, true, true).is_err());
            });
        }
    }

    #[test]
    fn checked_black_box_keeps_only_the_canonical_memory_barrier() {
        isolated_test!(checked_black_box_keeps_only_the_canonical_memory_barrier);
        let source = r#"#![no_std]
            mod intrinsics_mem {
                extern "relax-intrinsic" { pub fn black_box<T>(value: T) -> T; }
            }
            pub fn word(x: u64) -> u64 { unsafe { intrinsics_mem::black_box(x) } }
            pub fn unit() { unsafe { intrinsics_mem::black_box(()) } }"#;
        let mut session = crate::Session::default();
        Arm64Llsc.configure(&mut session.options);
        let (mut u, slots) = super::super::tests::unit_of_session("barrier", source, &["word", "unit"], session);
        crate::owner::call(crate::owner::Class::Program, || {
            for (slot, n) in [(slots[0], 1), (slots[1], 0)] {
                let mut raw = Arm64Llsc.lower_body(&mut u, slot, None).unwrap();
                let body = Arm64Llsc.optimize(&u.prog.session.options, Work::take(&u, slot, Arc::new(raw.clone()), vec![]).unwrap()).unwrap();
                assert!(body.compiled.text_len > 0);
                assert_ne!(body.compiled.used_features & rir::IrFeature::InlineAsm.bit(), 0);
                for (bytes, writes) in [(vec![0; 4], 0), (vec![], 1)] {
                    let (asm, args) = raw.blocks.iter_mut().flat_map(|b| &mut b.insts).find_map(|i| match i {
                        Inst::Call(Callee::Asm(a), args, _) => Some((a, args)),
                        _ => None,
                    }).unwrap();
                    assert_eq!(args.len(), n);
                    asm.code = bytes;
                    asm.writes = writes;
                    assert!(Arm64Llsc.emit(&u.prog.session.options, &raw).is_err());
                }
            }
        });
        assert!(!u.fns.iter().any(|f| f.is_compiled()));
    }

    #[test]
    fn target_baseline_records_only_the_winning_loop_guards() {
        isolated_test!(target_baseline_records_only_the_winning_loop_guards);
        // Verify exit transfers at the split, before the pipeline folds and merges blocks.
        rir::force_verify_passes();
        use super::super::{COPY_VER_OFF, PATCH_FLAG_OFF, TIER1_CACHE_FRAME_MAX_FLAT};
        let mut opts = options(Arm64Lse);
        opts.live = true;
        let word = Sym::new(12).plus(COPY_VER_OFF);
        let flag = Sym::new(13).plus(PATCH_FLAG_OFF);
        let mut leaf = Func::new("step".into(), 0);
        let (x, y) = (leaf.vreg(Cls::I), leaf.vreg(Cls::I));
        leaf.params.push(x);
        leaf.rets.push(Cls::I);
        leaf.block();
        leaf.blocks[0].insts.push(Inst::IBinI(rir::IOp::Add, rir::I64, y, x, 1));
        leaf.blocks[0].pos.push(1);
        leaf.blocks[0].term = Term::Ret(vec![y]);
        let attrs = relax_codegen::opt::ATTR_ALWAYS | relax_codegen::opt::ATTR_PATCHABLE;
        let mut f = Func::new("repeat".into(), 0);
        let (again, v) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(again);
        f.rets.push(Cls::I);
        for _ in 0..3 { f.block(); }
        f.blocks[0].insts.push(Inst::Iconst(v, 0));
        f.blocks[0].pos.push(9);
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::Call(Callee::Fn(1), vec![v], vec![v]); 3];
        f.blocks[1].pos = vec![10, 11, 12];
        f.blocks[1].term = Term::Branch(again, 1, 2);
        f.blocks[2].term = Term::Ret(vec![v]);
        let snap = [(1, Arc::new(leaf.clone()), attrs)];
        let policy = TargetPolicy { cold: false, marked: true, copy_ver: None };
        let plain = TargetBaseline::build(&opts, 0, Arc::new(f.clone()), policy, &snap, |cg| {
            assert!(!cg.patched_path && cg.guard_calls.is_empty() && cg.unguarded_flags.is_empty());
            assert!(cg.copy_ver.is_none() && cg.patch_flag.is_none());
            assert!(!calls_slot(cg, 1), "the loop must actually inline the calls");
            cg.verify()?;
            Arm64Lse.emit_body(&opts, cg, |_| Some(SymClass::Far), true, true)
        }).unwrap();
        assert_eq!(plain.inlined, [1]);
        assert!(!plain.compiled.pc_map.iter().any(|&(_, p)| rir::pos_patched(p)));
        assert!(!plain.compiled.relocs.iter().any(|r| matches!(r.target, Reloc::Sym(s) if s == flag || s == word)));

        opts.opt.push("+guard".into());
        leaf.patch_flag = Some(flag);
        let snap = [(1, Arc::new(leaf), attrs)];
        let policy = TargetPolicy { cold: false, marked: true, copy_ver: Some((word, 0)) };
        for retry in [false, true] {
            let mut attempts = 0;
            let body = TargetBaseline::build(&opts, 0, Arc::new(f.clone()), policy, &snap, |cg| {
                attempts += 1;
                let split = attempts == 1;
                assert_eq!(cg.patched_path, split, "{}", cg.dump());
                assert_eq!(cg.inl_slots.contains(&1), split);
                cg.verify()?;
                assert_eq!(cg.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Addr(_, s) if *s == word)), split);
                let mut c = Arm64Lse.emit_body(&opts, cg, |_| Some(SymClass::Far), true, true)?;
                assert_eq!(c.pc_map.iter().any(|&(_, p)| rir::pos_patched(p)), split);
                if retry && split { c.frame_size = TIER1_CACHE_FRAME_MAX_FLAT + 1; }
                Ok(c)
            }).unwrap();
            assert_eq!(attempts, if retry { 2 } else { 1 });
            assert_eq!(body.inlined.contains(&1), !retry);
            for s in [word, flag] {
                assert_eq!(body.compiled.relocs.iter().any(|r| r.target == Reloc::Sym(s)), !retry, "{s:?} {:?}", body.compiled.relocs);
            }
            assert!(body.compiled.relocs.iter().any(|r| matches!(r.target, Reloc::Call(1) | Reloc::Body(1) | Reloc::Slot(1))));
        }
    }

    #[test]
    fn target_baseline_retries_only_the_inflated_frame_once() {
        isolated_test!(target_baseline_retries_only_the_inflated_frame_once);
        let source = r#"#![no_std]
            mod intrinsics_mem {
                extern "relax-intrinsic" { pub fn black_box<T>(value: T) -> T; }
            }
            #[inline(always)]
            fn big(i: usize) -> u8 {
                let mut row = [0u8; 320 * 1024];
                let ptr = unsafe { intrinsics_mem::black_box(&mut row as *mut [u8; 320 * 1024] as usize) };
                unsafe { *((ptr + i) as *const u8) }
            }
            #[inline(always)]
            fn small(i: usize) -> u8 {
                let mut row = [0u8; 24 * 1024];
                let ptr = unsafe { intrinsics_mem::black_box(&mut row as *mut [u8; 24 * 1024] as usize) };
                unsafe { *((ptr + i) as *const u8) }
            }
            pub fn flat(i: usize) -> u8 { big(i) }
            pub fn deep(i: usize) -> u8 { if i == 0 { 0 } else { small(i) ^ deep(i - 1) } }
            pub extern "C" fn deep_c(i: usize) -> u8 { if i == 0 { 0 } else { small(i) ^ deep_c(i - 1) } }"#;
        let mut session = crate::Session::default();
        Arm64Llsc.configure(&mut session.options);
        let (mut u, slots) = super::super::tests::unit_of_session("inline_frames", source, &["flat", "deep", "big", "small", "deep_c"], session);
        owner::call(Class::Program, || {
            use super::super::{TIER1_CACHE_FRAME_MAX, TIER1_CACHE_FRAME_MAX_FLAT};
            let cache = InlineRirCache::new(RESIDENT_INLINE_BYTES);
            for (slot, helper, cap) in [
                (slots[0], slots[2], TIER1_CACHE_FRAME_MAX_FLAT),
                (slots[1], slots[3], TIER1_CACHE_FRAME_MAX),
                (slots[4], slots[3], TIER1_CACHE_FRAME_MAX),
            ] {
                let Work { slot, raw, policy, classes, snap } = Arm64Llsc.work(&mut u, slot, &cache).unwrap();
                let mut frames = Vec::new();
                let opts = &u.prog.session.options;
                let body = TargetBaseline::build(opts, slot, raw, policy, &snap, |cg| {
                    let c = Arm64Llsc.emit_body(opts, cg, |s| classes.get(&s.id).copied(), true, true)?;
                    frames.push((cg.inl_slots.contains(&helper), c.frame_size));
                    Ok(c)
                }).unwrap();
                assert!(matches!(frames.as_slice(), [(true, n), (false, m)] if *n > cap && *m <= cap), "{frames:?}");
                assert!(body.inlined.is_empty());
                assert!(body.compiled.relocs.iter().any(|r| matches!(r.target, Reloc::Call(id) | Reloc::Body(id) | Reloc::Slot(id) if id == helper)));
            }
        });
    }

    /// A body's own locals are no inlining: neither a flat frame above 256 KiB
    /// nor a recursive one above 16 KiB stops the installer.
    #[test]
    fn target_baselines_keep_large_natural_frames() {
        isolated_test!(target_baselines_keep_large_natural_frames);
        let source = r#"#![no_std]
            mod intrinsics_mem {
                extern "relax-intrinsic" { pub fn black_box<T>(value: T) -> T; }
            }
            pub fn flat(i: usize, x: u8) -> u8 {
                let mut rows = [0u8; 320 * 1024];
                let at = unsafe { intrinsics_mem::black_box(&mut rows as *mut [u8; 320 * 1024] as usize) };
                unsafe { *((at + i) as *mut u8) = x; *((at + (i ^ 1)) as *const u8) }
            }
            pub fn deep(n: usize, x: u8) -> u8 {
                let mut row = [0u8; 24 * 1024];
                let at = unsafe { intrinsics_mem::black_box(&mut row as *mut [u8; 24 * 1024] as usize) };
                unsafe { *((at + n) as *mut u8) = x; }
                if n == 0 { x } else { deep(n - 1, x) ^ unsafe { *((at + 1) as *const u8) } }
            }"#;
        let mut session = crate::Session::default();
        Arm64Llsc.configure(&mut session.options);
        let (mut u, slots) = super::super::tests::unit_of_session("frames", source, &["flat", "deep"], session);
        crate::owner::call(crate::owner::Class::Program, || {
            use super::super::{TIER1_CACHE_FRAME_MAX, TIER1_CACHE_FRAME_MAX_FLAT};
            for (slot, cap) in [(slots[0], TIER1_CACHE_FRAME_MAX_FLAT), (slots[1], TIER1_CACHE_FRAME_MAX)] {
                let raw = Arm64Llsc.lower_body(&mut u, slot, None).unwrap();
                let recursive = raw.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Call(Callee::Fn(c), ..) if *c == slot));
                assert_eq!(recursive, cap == TIER1_CACHE_FRAME_MAX);
                let body = Arm64Llsc.optimize(&u.prog.session.options, Work::take(&u, slot, Arc::new(raw), vec![]).unwrap()).unwrap();
                assert!(body.compiled.frame_size > cap, "{} has a {} byte frame", u.fns[slot as usize].name(), body.compiled.frame_size);
            }
        });
        assert!(!u.fns.iter().any(|f| f.is_compiled()));
    }

    #[test]
    fn audited_asm_leaves_travel_only_to_their_instruction_set() {
        isolated_test!(audited_asm_leaves_travel_only_to_their_instruction_set);
        use relax_backend::asm::PReg;
        let (u, _) = super::super::tests::unit_of_session("asm_leaf", "#![no_std] pub fn a() {}", &["a"], crate::Session::default());
        #[cfg(not(target_arch = "aarch64"))]
        let (add, store, (host, other)) = (vec![0x48, 0x83, 0xc0, 0x01], vec![0x48, 0x89, 0x07], (X86_64, Arm64Lse)); // add rax, 1 / mov [rdi], rax
        #[cfg(target_arch = "aarch64")]
        let (add, store, (host, other)) = (0x9100_0400u32.to_le_bytes().to_vec(), 0xf900_0020u32.to_le_bytes().to_vec(), (Arm64Lse, X86_64)); // add x0, x0, #1 / str x0, [x1]
        crate::owner::call(crate::owner::Class::Program, || {
            let mut f = call();
            let (x, y) = (f.params[0], rir::VReg(1));
            let r = PReg::int(0);
            let audited = rir::AsmMemContract { present: true, bounded: true, ..Default::default() };
            let leaf = |code: &[u8], mem| rir::AsmBlock { code: code.to_vec(), ins: vec![r], outs: vec![r], regs: 1 << r.bit(), writes: 1 << r.bit(), mem, ..rir::AsmBlock::opaque(vec![]) };
            let mut portable = |a: rir::AsmBlock| {
                f.blocks[0].insts[0] = Inst::Call(Callee::Asm(Box::new(a)), vec![x], vec![y]);
                f.digest = None;
                let Ok(digest) = checked_digest(&u, &f) else { return false };
                f.digest = Some(digest);
                assert!(other.emit_with_symbols(&options(other), &f, |_| Some(SymClass::Near)).is_err(), "another instruction set");
                host.emit_with_symbols(&options(host), &f, |_| Some(SymClass::Near)).is_ok()
            };
            assert!(portable(leaf(&add, audited)));
            assert!(!portable(leaf(&add, rir::AsmMemContract::default())), "unaudited asm stays device-local");
            assert!(!portable(leaf(&store, audited)), "a store its contract does not name");
            assert!(portable(leaf(&store, rir::AsmMemContract { writes_mask: 1, ..audited })));
            let mut fixed = leaf(&add, audited);
            fixed.fixups.push((0, relax_backend::asm::FixKind::Abs32, Sym::new(0)));
            assert!(!portable(fixed), "a symbol reference");
        });
    }

    #[test]
    fn portable_calls_require_a_named_or_dynamic_target() {
        isolated_test!(portable_calls_require_a_named_or_dynamic_target);
        let (u, _) = super::super::tests::unit_of_session("callbacks", "#![no_std] pub fn a() {}", &["a"], crate::Session::default());
        crate::owner::call(crate::owner::Class::Program, || {
            let mut f = call();
            let x = f.params[0];
            let y = rir::VReg(1);
            let invoke = |c| Inst::Call(c, vec![x], vec![y]);
            f.blocks[0].insts[0] = invoke(Callee::Host(u.rs.panic_site));
            assert!(checked_digest(&u, &f).is_ok());
            let storage = u.syms.intern(crate::syms::SymKind::Provided("static:test".into()), 0);
            for s in [u.lit_sym(b"data"), storage, u.rs.tls_base, u.rs.coverage_disabled] {
                f.blocks[0].insts[0] = invoke(Callee::Host(s));
                assert!(checked_digest(&u, &f).is_err());
            }
            let target = f.vreg(Cls::I);
            let addr = f.vreg(Cls::I);
            f.blocks[0].insts = vec![Inst::Mov(addr, x), Inst::Mov(target, addr), invoke(Callee::Indirect(target))];
            f.blocks[0].pos = vec![11; 3];
            assert!(checked_digest(&u, &f).is_ok());
            f.blocks[0].insts[0] = Inst::Iconst(addr, 42);
            assert!(f.verify().is_ok());
            assert!(checked_digest(&u, &f).is_err());
            // a block no path from the entry reaches (a diverging arm's) defines no called pointer
            f.blocks[0].insts = vec![Inst::Mov(addr, x), Inst::Mov(target, addr)];
            f.blocks[0].pos = vec![11; 2];
            let join = f.block();
            let dead = f.block();
            f.blocks[join as usize].insts = vec![invoke(Callee::Indirect(target))];
            f.blocks[join as usize].pos = vec![11];
            f.blocks[join as usize].term = std::mem::replace(&mut f.blocks[0].term, Term::Jump(join));
            f.blocks[dead as usize].insts = vec![Inst::Iconst(addr, 0), Inst::Mov(target, addr)];
            f.blocks[dead as usize].pos = vec![11; 2];
            f.blocks[dead as usize].term = Term::Jump(join);
            assert!(f.verify().is_ok());
            assert!(checked_digest(&u, &f).is_ok());
            f.blocks[0].term = Term::Branch(x, join, dead);
            assert!(checked_digest(&u, &f).is_err());
        });
    }

    /// A match that coerces fn items to one fn pointer while some arms `return` (web runtime's
    /// `decode_multi_byte`): the diverged arms store nothing into the pointer, and the call
    /// through it stays portable.
    #[test]
    fn diverging_arms_of_a_fn_pointer_match_keep_the_call_portable() {
        isolated_test!(diverging_arms_of_a_fn_pointer_match_keep_the_call_portable);
        let source = r#"#![no_std]
            fn first(_b: &[u8]) -> (u32, usize) { (1, 1) }
            fn second(_b: &[u8]) -> (u32, usize) { (2, 2) }
            fn third(_b: &[u8]) -> (u32, usize) { (3, 3) }
            pub fn decode(kind: u8, b: &[u8]) -> usize {
                let next: fn(&[u8]) -> (u32, usize) = match kind {
                    0 => first,
                    1 => second,
                    2 | 3 => third,
                    4 => return 7,
                    _ => return 0,
                };
                let (unit, used) = next(b);
                unit as usize + used
            }"#;
        let mut session = crate::Session::default();
        Arm64Llsc.configure(&mut session.options);
        let (mut u, slots) = super::super::tests::unit_of_session("dispatch", source, &["decode"], session);
        crate::owner::call(crate::owner::Class::Program, || {
            let raw = Arm64Llsc.lower_body(&mut u, slots[0], None).unwrap();
            assert!(raw.digest.is_some());
            assert!(raw.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Call(Callee::Indirect(_), ..))));
            let reach = relax_backend::regalloc::reachable(&raw);
            for (b, _) in raw.blocks.iter().zip(&reach).filter(|(_, r)| !**r) {
                assert!(b.insts.iter().all(|i| { let mut defs = false; i.defs(|_| defs = true); !defs }), "a dead block writes: {:?}", b.insts);
            }
        });
        assert!(!u.fns.iter().any(|f| f.is_compiled()));
    }

    #[test]
    fn target_branch_with_jit_metadata() {
        let f = call();
        for t in [Arm64Llsc, Arm64Lse, X86_64] {
            let c = t.emit(&options(t), &f).unwrap();
            let kind = if t == X86_64 { RelocKind::X64Branch32 } else { RelocKind::A64Branch26 };
            assert!(c.relocs.iter().any(|r| r.kind == kind && r.target == Reloc::Sym(Sym::new(1))));
            assert!(c.relocs.contains(&RelocAt { at: 0, kind: RelocKind::Note, target: Reloc::Sym(Sym::new(2)) }));
            assert!(c.pc_map.iter().any(|&(at, p)| at < c.text_len && p == 11));
            assert!(c.pc_map.ends_with(&[(u32::MAX, 21), (u32::MAX, 22)]));
            let split = rir::split_unwind_info(&c.code);
            assert!(split.host.is_some() && split.part.is_none());
            assert!(split.code_len >= c.text_len as usize && split.code_len < c.code.len());
        }
    }

    #[test]
    fn unwinding_slot_call_keeps_both_targets_relocatable() {
        let mut f = call();
        let normal = f.block();
        let pad = f.block();
        f.blocks[0].insts[0] = Inst::Call(Callee::Fn(7), vec![f.params[0]], vec![rir::VReg(1)]);
        f.blocks[normal as usize].term = std::mem::replace(&mut f.blocks[0].term, Term::Invoke(normal, pad));
        f.blocks[pad as usize].term = Term::Resume;
        for t in [Arm64Llsc, Arm64Lse, X86_64] {
            let c = t.emit(&options(t), &f).unwrap();
            assert!(c.relocs.iter().any(|r| r.target == Reloc::Call(7)));
            assert!(c.relocs.iter().any(|r| r.target == Reloc::Resume));
            let info = rir::split_unwind_info(&c.code).host.unwrap();
            assert_eq!(info.pads.len(), 1);
            let (ret, cleanup) = info.pads[0];
            assert!(ret > 0 && ret < c.text_len && cleanup < c.text_len);
        }
    }

    #[test]
    fn atomics_follow_the_target() {
        let mut f = call();
        let value = f.vreg(Cls::I);
        f.params.push(value);
        f.blocks[0].insts[0] = Inst::AtomicRmw(RmwOp::Add, Mem::Int(8, false), AtomOrd::Relaxed, rir::VReg(1), f.params[0], value);
        for t in [Arm64Llsc, Arm64Lse] {
            let c = t.emit(&options(t), &f).unwrap();
            assert_ne!(c.used_features & rir::IrFeature::Atomics.bit(), 0);
            let ldadd = c.code[..c.text_len as usize].chunks_exact(4).any(|w| u32::from_le_bytes(w.try_into().unwrap()) & 0xffe0_fc00 == 0xf820_0000);
            assert_eq!(ldadd, t == Arm64Lse);
        }
    }

    /// Both arm64 partitions take a dot product as the legaliser's expansion, never sdot / udot,
    /// and refuse a CPU with them; that CPU's code of the same body is one sdot.
    #[test]
    fn dot_products_stay_portable() {
        let mut f = Func::new("dot".into(), 1);
        let p = f.vreg(Cls::I);
        f.params.push(p);
        let [acc, a, b, d] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.block();
        f.blocks[0].insts = vec![Inst::VLoad(acc, p, 0), Inst::VLoad(a, p, 16), Inst::VLoad(b, p, 32), Inst::VX3(rir::VX::SDot, d, acc, a, b), Inst::VStore(p, 0, d)];
        f.blocks[0].pos = vec![11; 5];
        // sdot / udot vd.4s|2s, vn.16b|8b, vm.16b|8b
        let dots = |c: &rir::Compiled| c.code[..c.text_len as usize].chunks_exact(4)
            .filter(|w| u32::from_le_bytes((*w).try_into().unwrap()) & 0x9FE0_FC00 == 0x0E80_9400).count();
        for t in [Arm64Llsc, Arm64Lse] {
            let o = options(t);
            assert_eq!(t.cpu().arm_dotprod, Some(false));
            assert!(!arm64::target_dotprod(&o));
            assert_eq!(dots(&t.emit(&o, &f).unwrap()), 0, "{}", t.tag());
            let dot = Options { cpu: CpuFeatures { arm_dotprod: Some(true), ..t.cpu() }, ..o.clone() };
            assert!(t.emit(&dot, &f).is_err());
            assert_eq!(dots(&arm64::compile(&dot, &f, &arm64::Env::standalone(true)).unwrap()), 1, "{}", t.tag());
        }
    }

    #[test]
    fn c_abi_uses_the_target_without_mutating_the_input() {
        let mut f = call();
        let sig = Box::new(rir::CSig { conv: CConv::Host, args: vec![rir::CArg::Scalar(Mem::Int(8, false))],
            ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false });
        f.cabi = Some(sig.clone());
        f.blocks[0].insts[0] = Inst::Call(Callee::CHost(Sym::new(1), sig), vec![f.params[0]], vec![rir::VReg(1)]);
        for (t, conv) in [(Arm64Llsc, CConv::Aapcs64), (X86_64, CConv::SysV64)] {
            let c = t.emit(&options(t), &f).unwrap();
            let mut explicit = f.clone();
            explicit.cabi.as_mut().unwrap().conv = conv;
            let Inst::Call(Callee::CHost(_, s), _, _) = &mut explicit.blocks[0].insts[0] else { unreachable!() };
            s.conv = conv;
            assert_eq!(c.code, t.emit(&options(t), &explicit).unwrap().code);
            assert_eq!(f.cabi.as_ref().unwrap().conv, CConv::Host);
            let Inst::Call(Callee::CHost(_, s), _, _) = &mut explicit.blocks[0].insts[0] else { unreachable!() };
            s.conv = CConv::Win64;
            assert!(t.emit(&options(t), &explicit).is_err());
            let mut wrong = f.clone();
            wrong.cabi.as_mut().unwrap().conv = CConv::Win64;
            assert!(t.emit(&options(t), &wrong).is_err());
        }
    }

    #[test]
    fn target_domain_keeps_symbols_and_addends_unbound() {
        let mut f = call();
        let domain = Sym::new(5);
        let pool = Sym::new(19);
        let d = rir::VReg(1);
        let p = f.vreg(Cls::I);
        let q = f.vreg(Cls::I);
        f.blocks[0].insts = vec![
            Inst::Addr(d, domain.plus(8)), Inst::Addr(p, pool),
            Inst::Store(Mem::Int(8, false), p, 0, d), Inst::Addr(q, domain.plus(-8)),
        ];
        f.blocks[0].pos = vec![11; 4];
        f.blocks[0].term = Term::Ret(vec![q]);
        let classify = |s: Sym| Some(if s.id == domain.id { SymClass::Domain } else { SymClass::Near });
        for t in [Arm64Llsc, Arm64Lse] {
            let c = t.emit_with_symbols(&options(t), &f, classify).unwrap();
            assert_ne!(c.used_features & rir::IrFeature::TlsAccess.bit(), 0);
            for (target, kind) in [
                (Reloc::TlsKey, RelocKind::Pool64), (Reloc::TlsSlow, RelocKind::A64Branch26),
                (Reloc::Sym(domain.plus(8)), RelocKind::A64MovzMovk),
                (Reloc::Sym(domain.plus(-8)), RelocKind::Pool64), (Reloc::Sym(pool), RelocKind::Pool64),
            ] {
                assert!(c.relocs.iter().any(|r| r.target == target && r.kind == kind), "{target:?} {kind:?}");
            }
            assert!(t.emit_with_symbols(&options(t), &f, |s| {
                if s.off < 0 { Some(SymClass::Far) } else { classify(s) }
            }).is_err());
            assert!(t.emit_with_symbols(&options(t), &call(), |_| Some(SymClass::Domain)).is_err());
        }
        let c = X86_64.emit_with_symbols(&options(X86_64), &f, classify).unwrap();
        assert!(c.relocs.iter().any(|r| r.target == Reloc::TlsKey && r.kind == RelocKind::Imm32));
        assert!(c.relocs.iter().any(|r| r.target == Reloc::TlsSlow && r.kind == RelocKind::X64Branch32));
        for s in [domain.plus(8), domain.plus(-8), pool] {
            assert!(c.relocs.iter().any(|r| r.target == Reloc::Sym(s)), "{s:?}");
        }
        f.blocks[0].insts[0] = Inst::Addr(d, Sym::new(u32::MAX));
        assert!(Arm64Llsc.emit_with_symbols(&options(Arm64Llsc), &f, classify).is_err());
    }

    #[test]
    fn reject_target_mismatch_and_device_local_operations() {
        let t = Arm64Llsc;
        let o = options(t);
        let mut f = call();
        assert!(t.emit(&options(Arm64Lse), &f).is_err());
        assert!(t.emit(&Options { check_target: CheckTarget::Host, ..o.clone() }, &f).is_err());
        assert!(t.emit(&Options { target: X86_64.check_target().triple().into(), ..o.clone() }, &f).is_err());
        assert!(t.emit(&Options { cpu: CpuFeatures::default(), ..o.clone() }, &f).is_err());
        assert!(t.emit(&Options { no_codegen: true, ..o.clone() }, &f).is_err());
        let addr = Sym::new(3);
        let y = rir::VReg(1);
        for i in [Inst::TlsAddr(y, addr), Inst::TlsStatic(y, addr), Inst::Addr(y, addr),
            Inst::Call(Callee::Asm(Box::new(rir::AsmBlock::opaque(vec![]))), vec![], vec![]),
            Inst::Call(Callee::Part(None), vec![], vec![]), Inst::Coverage { word: 0, mask: 1, disabled: addr }] {
            f.blocks[0].insts[0] = i;
            assert!(t.emit(&o, &f).is_err());
        }
        f.blocks[0].insts[0] = Inst::Addr(y, addr);
        let domain = X86_64.emit_with_symbols(&options(X86_64), &f, |_| Some(SymClass::Domain)).unwrap();
        assert!(domain.relocs.iter().any(|r| r.target == Reloc::Sym(addr) && r.kind == RelocKind::Imm32));
        let c = t.emit_with_symbols(&o, &f, |_| Some(SymClass::Near)).unwrap();
        let r = c.relocs.iter().find(|r| r.kind == RelocKind::Pool64 && r.target == Reloc::Sym(addr)).unwrap();
        assert_eq!(&c.code[r.at as usize..][..8], &[0; 8]);
        f.pending.push(1);
        assert!(t.emit_with_symbols(&o, &f, |_| Some(SymClass::Near)).is_err());
    }
}
