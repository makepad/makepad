//! Emit an unlinked desktop or MakepadOS JIT cache body. The caller owns verified, target-lowered
//! RIR, its slot/symbol identities, and the target runtime's cache stamps.
//! Use the baseline optimizer's output before any process-local instrumentation.
//! In particular, indirect-call profile counters embed live pointers in integer constants.
use relax_backend::rir;
#[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
use relax_backend::arm64;
#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
use relax_backend::x64;
use rir::{CallRef, any_call, Callee, CConv, Func, Inst, PackedFunc, Reloc, RelocAt, RelocKind, Sym, SymClass};
use relax_session::{options::{CheckTarget, CpuFeatures}, Options};
use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicU64, Ordering}};
use super::aot_class::AotClass;
use super::aot_opt::{calls_in, calls_slot, frame_fits, Snap};
use crate::owner::{self, Class};
use super::x64 as host_isa;
use super::template_reuse::{layout_of, Offered, Site, Templates};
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
    // is makepad-relax's own, so target predicates (e.g. `platform/hal/Cargo.toml`'s
    // `not(makepad_os)`) resolve as in its build. Its code is for its pool partition's CPU class,
    // as the installer's (`configure`): a body of unknown extensions (inline assembly, such as
    // black_box's barrier) declares every extension its options allow, so a host probe (an M4's
    // dot products) would put each such body outside its partition.
    let cpu = MakepadOsTarget::resident().map_or_else(CpuFeatures::default, MakepadOsTarget::cpu);
    Options { source_eager: true, cfgs: vec!["makepad_os".into()], cpu, ..Options::default() }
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
        || args.iter().chain(results).any(|v| f.vregs.get(v.0 as usize).map(|v| v.cls()) != Some(rir::Cls::I)) { return false; }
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
        _ if let Some(CallRef { callee: Callee::Asm(a), args, rets, .. }) = f.ops.as_call(inst) => target == CheckTarget::LinuxArm64 && cache_maintenance(f, f.ops.asm(a), args, rets),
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
    for inst in raw.blocks.iter().flat_map(|b| b.insts) {
        match inst {
            Inst::TlsAddr(_, s) if *s == u.rs.tls_base => {}
            Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s) => {
                let Some(SymKind::ThreadLocal(d)) = u.syms.kind_ref(s.id) else { return false };
                let Some(place) = u.tls_places.get(d) else { return false };
                if place.sym != *s || place.fixed != matches!(inst, Inst::TlsStatic(..)) { return false; }
            }
            Inst::Addr(_, s) if matches!(u.syms.kind_ref(s.id), Some(SymKind::ThreadLocal(_) | SymKind::Rt("tls_base"))) => return false,
            _ if let Some(CallRef { callee: Callee::Asm(a), args, rets, .. }) = raw.ops.as_call(inst) && raw.ops.asm(a).is_opaque_barrier(raw, args, rets) => {}
            _ if let Some(CallRef { callee: Callee::Asm(a), args, .. }) = raw.ops.as_call(inst) && audited_leaf(raw.ops.asm(a), args, u.prog.session.options.check_target) => {}
            _ if target_instruction(raw, inst, u.prog.session.options.check_target) => {}
            _ if matches!(raw.ops.as_call(inst), Some(CallRef { callee: Callee::Asm(_) | Callee::Part(_), .. })) => return false,
            Inst::Coverage(..) | Inst::FpEnv(..) | Inst::Cpuid(..) | Inst::Xgetbv(..) => return false,
            _ if let Some(CallRef { callee: Callee::Host(s) | Callee::CHost(s, _), .. }) = raw.ops.as_call(inst) && !callable(s) => return false,
            _ if let Some(CallRef { callee: Callee::Indirect(_) | Callee::CIndirect(..), .. }) = raw.ops.as_call(inst) => indirect = true,
            _ => {}
        }
    }
    if !indirect { return true; }
    let reach = relax_backend::regalloc::reachable(raw);
    let reached = || raw.blocks.iter().zip(&reach).filter(|(_, r)| **r).flat_map(|(b, _)| b.insts);
    let mut pointers = vec![false; raw.vregs.len()];
    for inst in reached() {
        if let Some(CallRef { callee: Callee::Indirect(v) | Callee::CIndirect(v, _), .. }) = raw.ops.as_call(inst) { pointers[v.0 as usize] = true; }
    }
    loop {
        let mut changed = false;
        for inst in reached().rev() {
            let mut used = false;
            inst.defs(&raw.ops, |v| used |= pointers[v.0 as usize]);
            if !used { continue; }
            let mut mark = |v: rir::VReg| {
                changed |= !pointers[v.0 as usize];
                pointers[v.0 as usize] = true;
            };
            match inst {
                Inst::Mov(_, v) => mark(*v),
                Inst::Sel(_, _, a, b) | Inst::SelCmp(_, _, a, b) => { mark(*a); mark(*b); }
                Inst::Load(..) | Inst::LoadX(..) | any_call!() | Inst::FnAddr(..) => {}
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
    let raw = {
        let _reads = super::SourceReads::enter(u, slot);
        unsafe { super::source_rir(u, slot) }?
    };
    Ok(unlinked_body(u, slot, raw))
}

fn unlinked_body(u: &super::Unit, slot: u32, mut raw: Func) -> Func {
    if let Some(a) = raw.aux_if() {
        a.dbg = Vec::new();
        a.lowering = None;
    }
    // A front remaps the lowering digest together with its temporary slots.
    // The intrinsic expander can subsequently replace the entire body.
    if u.fns[slot as usize].name().starts_with("core::arch::") { raw.digest = None; }
    raw
}

/// The receiver verifies the identity of every slot and symbol in this digest.
fn checked_digest(u: &super::Unit, raw: &Func) -> Result<std::sync::Arc<rir::BodyDigest>, String> {
    if super::aot_opt::verify_precompile() { raw.verify()?; }
    if raw.plain_calls() || raw.naked() || !raw.aux().pending.is_empty() || !raw.aux().inl_slots.is_empty()
        || !raw.aux().nounwind_inputs.is_empty() || !raw.aux().call_summaries.is_empty() || !raw.aux().nocapture.is_empty()
        || !portable_calls(u, raw) {
        return Err(format!("{} requires target-specific dependencies", raw.name()));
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

/// One crate of a test's graph; `deps` are indices of earlier ones.
#[cfg(test)]
pub(crate) struct TestCrate<'a> {
    pub name: &'a str,
    pub text: &'a str,
    pub features: &'a [&'a str],
    pub deps: &'a [u32],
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

/// The byte offset Apple's compiled code loads its block's TSD slot from (`Env::reloc_value`).
/// None past the reach of the load.
#[cfg(any(test, all(not(relax), target_vendor = "apple", target_arch = "aarch64")))]
pub(crate) fn tsd_offset(slot: u64) -> Option<u64> { (slot < 4096).then(|| slot * 8) }

/// The thread-local contract of this process's compiled code, which a slab built here is linked
/// for. None where that takes a unit's emitted reader to tell.
pub(crate) fn slab_tls() -> Option<pool_publish::slab_build::HostTls> {
    #[cfg(all(not(relax), any(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
        all(target_vendor = "apple", target_arch = "aarch64"))))]
    {
        use crate::cache::{pool_data::KeyShape, pool_reloc::Key};
        #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
        let (shape, key) = (KeyShape::Arm64Scaled, Key::Arm64ByteOffset(tsd_offset(super::tls_key())?));
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let (shape, key) = (KeyShape::X64Disp, Key::X64Disp(crate::os::tls::jit_offset(0, &|_| 0) as i32));
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        let (shape, key) = (KeyShape::Arm64Signed, Key::Pooled(crate::os::tls::jit_offset(0, &|_| 0)));
        Some(pool_publish::slab_build::HostTls { shape, key, fixed: crate::os::tls::static_tls_base() })
    }
    #[cfg(not(all(not(relax), any(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
        all(target_vendor = "apple", target_arch = "aarch64")))))]
    None
}

/// The thread-local contract of a MakepadOS receiver, the same for every build of its image.
/// It has no fixed reserve: where that is follows the image's own link.
pub fn slab_tls_for(target: MakepadOsTarget) -> pool_publish::slab_build::HostTls {
    use crate::{cache::{pool_data::KeyShape, pool_reloc::Key}, os::tls::makepados_block_offset};
    let (shape, key) = match target {
        MakepadOsTarget::X86_64 => (KeyShape::X64Disp, Key::X64Disp(makepados_block_offset(true) as i32)),
        MakepadOsTarget::Arm64Llsc | MakepadOsTarget::Arm64Lse => (KeyShape::Arm64Signed, Key::Pooled(makepados_block_offset(false) as u64)),
    };
    pool_publish::slab_build::HostTls { shape, key, fixed: None }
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
const INLINE_SHARDS: usize = 64;
/// The largest body ever offered is one part in this many of the cache's nominal size. It decides
/// what a caller copies, so it depends on neither the shards nor the machine's memory.
const OFFER_SHARES: u64 = 16;
const INLINE_NODE_BYTES: u64 = 192;
const RESIDENT_INLINE_BYTES: u64 = 32 << 20;
const DESKTOP_INLINE_BYTES: u64 = 256 << 20;
const PINNED_INLINE_BYTES: u64 = 96 << 20;
/// What the desktop walk keeps of its candidates' lowerings, for their own code.
const DESKTOP_SOURCE_BYTES: u64 = 192 << 20;
/// What it keeps of finished builds, for bodies equal but for what they name, on a small machine.
const DESKTOP_TEMPLATE_BYTES: usize = 64 << 20;
/// The unpacked callees a worker keeps for its next builds, before it drops those unused for
/// THAWED_TURNS builds.
const THAWED_KEPT: usize = 512;
const THAWED_TURNS: u32 = 8;
/// What those take at most between two builds, their packed bodies included, and what the emptied
/// ones take beside them.
const THAWED_BYTES: u64 = if cfg!(feature = "makepados") { 1 << 20 } else { 12 << 20 };
const THAWED_SPARE_BYTES: u64 = THAWED_BYTES / 3;
/// The entries of a snapshot's array it keeps: the callees a caller names itself have no limit.
const THAWED_SNAP: usize = 4 * SNAPSHOT_CALLEES;
/// Simplification does not take a body below one part in this many. One longer than that many times
/// the largest callee a caller copies outside its loops is not offered there, nor simplified for it.
const SHRINK: usize = 7;

type InlineCallee = (Arc<InlineBody>, u8);

/// A separate share for raw callees. Eviction changes reuse, never eligibility.
const TINY_BYTES_PER_SHARD: u64 = (32 << 20) / INLINE_SHARDS as u64;

/// Whether the streaming build may copy `f` as it was lowered.
fn is_tiny(f: &Func, attrs: u8) -> bool {
    relax_codegen::opt::InlineLimits::tiny_callee(f, attrs)
}

/// What a callee just lowered is to the inliner.
#[derive(Default)]
enum Offer {
    /// Neither offered nor worth keeping.
    #[default]
    Never,
    /// Over every limit: kept for its standalone code.
    Large(Arc<Func>),
    /// Too long for the calls outside loops that asked for it: kept for its standalone code.
    Long(Arc<Func>),
    /// Offered with its attributes; `simplify`: if its simplified size is small.
    Candidate { raw: Arc<Func>, attrs: u8, simplify: bool },
    /// Offered to a streaming build as it was lowered.
    Tiny { raw: Arc<Func>, attrs: u8 },
    /// More than a streaming build copies: kept for its standalone code.
    Whole(Arc<Func>),
}

/// A body as the inline cache and the snapshots hold it. Only a build unpacks it (`with_unpacked`).
struct InlineBody {
    body: PackedFunc,
    /// The slots it calls outside its cold blocks, in order.
    calls: Box<[u32]>,
    /// Its instructions as lowered.
    raw: usize,
    /// `template_reuse::layout_of`, once a caller's build asks.
    layout: std::sync::OnceLock<u128>,
}

impl InlineBody {
    fn new(f: Arc<Func>) -> Self {
        let calls = calls(&f).collect();
        let raw = relax_codegen::opt::inst_count(&f);
        Self { body: packed(f), calls, raw, layout: Default::default() }
    }

    /// What the cache's budget is charged, map and LRU nodes included.
    fn charge(&self) -> u64 {
        INLINE_NODE_BYTES + crate::memreport::packed_storage(&self.body) + std::mem::size_of_val(&*self.calls) as u64
    }

    /// `rir_insts_le`
    fn insts_le(&self, limit: usize) -> bool {
        let v = self.body.view();
        v.all_insts().len() + v.blocks().len() <= limit
    }

    /// `aot_opt::calls_slot`
    fn calls_slot(&self, slot: u32) -> bool {
        let none = rir::OpPool::default();
        let ops = self.body.ops().unwrap_or(&none);
        self.body.view().all_insts().iter().any(|i| matches!(ops.as_call(i), Some(CallRef { callee: Callee::Fn(c) | Callee::CFn(c, _), .. }) if c == slot))
    }
}

fn packed(f: Arc<Func>) -> PackedFunc {
    Arc::try_unwrap(f).map_or_else(|f| f.freeze(), Func::into_packed)
}

/// What a caller's build may copy in, in call order.
type InlineSnap = Vec<(u32, Arc<InlineBody>, u8)>;

/// What the desktop walk may keep in memory: finished callees and finished builds. Neither decides
/// what any body compiles to.
struct DesktopRoom {
    inline: u64,
    templates: usize,
}

impl DesktopRoom {
    fn new(headroom: u64) -> Self {
        match headroom >> 30 {
            16.. => Self { inline: 1 << 30, templates: 4 * DESKTOP_TEMPLATE_BYTES },
            8.. => Self { inline: 512 << 20, templates: 2 * DESKTOP_TEMPLATE_BYTES },
            _ => Self { inline: 2 * PINNED_INLINE_BYTES, templates: DESKTOP_TEMPLATE_BYTES },
        }
    }
}

/// Whether a wave's front state and callees stay for the next one: the process takes less than what
/// it may still get (`headroom`), and less than half the machine.
fn memory_to_spare(resident: u64, headroom: u64, physical: u64) -> bool {
    resident < headroom.min(physical / 2)
}

/// The callees this thread's last builds read, unpacked. Callers in a row share most of theirs.
#[derive(Default)]
struct Thawed {
    /// By the packed body's address, which its `Arc` in the entry keeps from being used again.
    bodies: crate::fxhash::HashMap<usize, Unpacked>,
    bytes: u64,
    /// Emptied bodies, for their arrays, and what each takes.
    spare: Vec<(Arc<Func>, u64)>,
    spare_bytes: u64,
    turn: u32,
    /// The last build's snapshot, emptied, for its array.
    snap: Snap,
    /// Inside a `KeepUnpacked`. Elsewhere a build leaves its emptied bodies alone.
    keep: bool,
}

struct Unpacked {
    _packed: Arc<InlineBody>,
    body: Arc<Func>,
    bytes: u64,
    /// The last build that read it.
    used: u32,
}

impl Thawed {
    fn get(&mut self, f: &Arc<InlineBody>) -> Arc<Func> {
        let Self { bodies, bytes, spare, spare_bytes, turn, .. } = self;
        let kept = bodies.entry(Arc::as_ptr(f) as usize).or_insert_with(|| {
            let mut body = spare.pop().map_or_else(|| Arc::new(Func::new(String::new(), 0)), |(body, size)| {
                *spare_bytes -= size;
                body
            });
            Arc::get_mut(&mut body).unwrap().load_from_packed(&f.body);
            let size = f.charge() + crate::memreport::rir_storage(&body, true);
            *bytes += size;
            Unpacked { _packed: f.clone(), body, bytes: size, used: 0 }
        });
        kept.used = *turn;
        kept.body.clone()
    }

    fn trim(&mut self) {
        let Self { bodies, bytes, spare, spare_bytes, turn, keep, .. } = self;
        if *keep && bodies.len() <= THAWED_KEPT && *bytes <= THAWED_BYTES { return; }
        if !*keep {
            spare.clear();
            *spare_bytes = 0;
        }
        // Only the arrays are worth keeping.
        let empty = Func::new(String::new(), 0).freeze();
        // Over the bytes, only the last build's stay, or none.
        let windows: &[u32] = if *keep { &[THAWED_TURNS, 1, 0] } else { &[0] };
        for &turns in windows {
            bodies.retain(|_, kept| {
                if turn.wrapping_sub(kept.used) < turns { return true; }
                *bytes -= kept.bytes;
                if let Some(f) = Arc::get_mut(&mut kept.body).filter(|_| spare.len() < THAWED_KEPT) {
                    f.load_from_packed(&empty);
                    let size = crate::memreport::rir_storage(f, false);
                    if *spare_bytes + size <= THAWED_SPARE_BYTES {
                        *spare_bytes += size;
                        spare.push((kept.body.clone(), size));
                    }
                }
                false
            });
            if *bytes <= THAWED_BYTES { break; }
        }
    }
}

thread_local! {
    static THAWED: std::cell::RefCell<Thawed> = std::cell::RefCell::default();
}

/// While it lives, this thread keeps callees unpacked from one build to the next. Its end frees
/// them, also in an unwind. A build that unwinds ends the keeping early.
pub(super) struct KeepUnpacked(());

impl KeepUnpacked {
    pub(super) fn enter() -> Self {
        THAWED.set(Thawed { keep: true, ..Default::default() });
        Self(())
    }
}

impl Drop for KeepUnpacked {
    fn drop(&mut self) { drop(THAWED.take()); }
}

/// Runs `build` with the bodies of `snap` unpacked. Their arrays stay with the thread, so they are
/// made outside the job's arena, and soon a build allocates none.
fn with_unpacked<R>(snap: &[(u32, Arc<InlineBody>, u8)], build: impl FnOnce(&Snap) -> R) -> R {
    if snap.is_empty() { return build(&Snap::new()); }
    // A build that unwinds leaves the thread none.
    let (mut thawed, mut bodies) = crate::zone_alloc::copy_out(|| {
        let mut thawed = THAWED.take();
        thawed.turn = thawed.turn.wrapping_add(1);
        let mut bodies = std::mem::take(&mut thawed.snap);
        bodies.extend(snap.iter().map(|(id, f, attrs)| (*id, thawed.get(f), *attrs)));
        (thawed, bodies)
    });
    let done = build(&bodies);
    crate::zone_alloc::copy_out(|| {
        bodies.clear();
        if thawed.keep && bodies.capacity() <= THAWED_SNAP { thawed.snap = bodies; }
        thawed.trim();
        THAWED.set(thawed);
    });
    done
}

// Match the ordered inliner's panic and cleanup exclusions. A cold call
// must not spend a snapshot or make its enclosing accessor look costly.
// Recursion and the emitted relocation walk still see every block.
fn hot_blocks(f: &Func) -> impl Iterator<Item = (usize, rir::BlockRef<'_>)> {
    let cold = relax_codegen::opt::callee_cold_blocks(f);
    f.blocks.iter().enumerate().filter(move |(i, _)| !cold.as_ref().is_some_and(|c| c[*i]))
}

fn calls(f: &Func) -> impl Iterator<Item = u32> + '_ {
    hot_blocks(f).flat_map(|(_, b)| calls_in(f, b))
}

/// Formatting is cold by its name alone (`is_cold_name`: `::fmt`, `fmt::`, float printing), for
/// speculation; labels, serializers and logs run it every frame, so the precompile builds it at O3.
/// `#[cold]`, diverging, panic and abort fns stay cold.
fn cold_for_precompile(u: &super::Unit, id: u32) -> bool {
    if matches!(u.fns[id as usize].key(), super::FnKey::Inst(d, _) if super::is_cold_def(&u.prog, &u.tcx, *d)) { return true; }
    is_cold_unformatted(u.fns[id as usize].name())
}

/// `is_cold_name` of `name` with `::` for each of its formatting parts, one kind after the other.
fn is_cold_unformatted(name: &str) -> bool {
    const FORMATS: [&str; 4] = ["::fmt", "fmt::", "::exact_to_string", "StackBuf::finish"];
    if !FORMATS.iter().any(|f| name.contains(f)) { return super::is_cold_name(name); }
    let (mut short, mut long) = ([0u8; 1024], Vec::new());
    let text = match short.get_mut(..name.len()) {
        Some(text) => text,
        None => { long.resize(name.len(), 0); &mut long[..] }
    };
    text.copy_from_slice(name.as_bytes());
    let mut len = text.len();
    for format in FORMATS {
        let (mut from, mut to) = (0, 0);
        while from < len {
            if text[from..len].starts_with(format.as_bytes()) {
                text[to..to + 2].copy_from_slice(b"::");
                from += format.len();
                to += 2;
            } else {
                text[to] = text[from];
                from += 1;
                to += 1;
            }
        }
        len = to;
    }
    super::is_cold_name(std::str::from_utf8(&text[..len]).expect("whole ASCII parts were replaced"))
}

fn fast_baseline(opts: &Options, full: bool, straight: Option<usize>) -> bool {
    !cfg!(feature = "makepados") && !full && straight.is_some() && opts.bounded_fast()
}

#[derive(Clone, Copy, PartialEq)]
enum InlineScope {
    Cold, Off, Core, All,
    /// What a loop reaches, and callees of up to this many instructions (a `Bounded` function).
    Small(usize),
    /// Short acyclic callees as lowered, using the streaming inliner's limits.
    Tiny,
}

impl InlineScope {
    fn caller(u: &super::Unit, id: u32, raw: &Func, desktop: bool, full: bool, limit: Option<usize>) -> Self {
        if raw.plain_calls() || raw.naked() || !raw.aux().pending.is_empty()
            || matches!(u.fns[id as usize].key(), super::FnKey::Sandbox(_) | super::FnKey::Plain(_) | super::FnKey::Ctfe(_))
            || crate::sandbox::is_sandboxed_slot(u, id)
        { return Self::Off; }
        let opts = &u.session.options;
        if !full && cold_for_precompile(u, id) {
            return if super::skip_cold_o3(u, id) { Self::Cold } else { Self::Off };
        }
        // Only a desktop receiver can promote these through the call stub.
        // Keep destructors' tiny field calls eligible for inlining.
        if desktop && !super::rir_insts_le(raw, 799) && !super::has_backedge(raw)
            && super::counted_key(u, u.fns[id as usize].key())
            && !matches!(u.fns[id as usize].key(), super::FnKey::Inst(d, _) if matches!(u.prog.name(*d), "drop" | "drop_in_place"))
            && !full && !relax_backend::stats::opt_off(opts, "-o3skipgiant")
        { return Self::Cold; }
        if raw.blocks.iter().flat_map(|b| calls_in(&raw, b)).next().is_none() { return Self::Off; }
        let cfg = relax_codegen::opt::OptCfg::from_options(opts);
        match super::noinl_caller(opts.noinl.as_deref(), &raw.name()) {
            Some(true) => Self::Off,
            _ if !cfg.inline => Self::Off,
            None if cfg.inline_all => match limit {
                None => Self::All,
                Some(_) if fast_baseline(opts, full, limit) => Self::Tiny,
                Some(n) => Self::Small(n),
            },
            _ if fast_baseline(opts, full, limit) => Self::Off,
            _ => Self::Core,
        }
    }

    fn allows(self, u: &super::Unit, c: u32) -> bool {
        match self {
            Self::All | Self::Small(_) | Self::Tiny => true,
            Self::Core => matches!(u.fns[c as usize].key(), super::FnKey::Inst(d, _) if u.prog.def(*d).krate == u.core_crate),
            Self::Cold | Self::Off => false,
        }
    }
}

struct InlineEntry {
    raw: Arc<InlineBody>,
    /// An oversized callee may still need standalone code. Such a
    /// lowering is consumed once and is never offered to the inliner.
    attrs: Option<u8>,
    /// What such a body simplified to, for its standalone code.
    simple: Option<Arc<InlineBody>>,
    bytes: u64,
    stamp: u64,
}

/// Callees as they were lowered, for streaming builds. A full build never sees one: it prices and
/// copies prepared bodies.
#[derive(Default)]
struct TinyBodies {
    kept: crate::fxhash::HashMap<u32, TinyEntry>,
    bytes: u64,
    order: VecDeque<u32>,
    hits: u64,
    misses: u64,
}

struct TinyEntry {
    raw: Arc<InlineBody>,
    attrs: u8,
    used: bool,
}

// Each slot has a refusal bit and an "offered at least once" bit. Both
// decisions concern immutable RIR and only go from zero to one. The second
// saves a shard lock and a map probe for new slots. It survives eviction:
// only the locked map can tell whether a body is still available.
struct TinySlots(Box<[OnceLock<Box<[AtomicU64]>>]>);

impl TinySlots {
    const REFUSED: u64 = 1;
    const OFFERED: u64 = 2;
    const WORDS: usize = 1 << 15;

    fn new() -> Self {
        // Pages allocate lazily on publication, never on a lookup miss,
        // keeping small live edits free of upfront page allocations.
        let pages = (u32::MAX as usize / 32) / Self::WORDS + 1;
        Self((0..pages).map(|_| OnceLock::new()).collect())
    }

    fn page() -> Box<[AtomicU64]> {
        (0..Self::WORDS).map(|_| AtomicU64::new(0)).collect()
    }

    fn state(&self, id: u32) -> u64 {
        let word = id as usize / 32;
        self.0[word / Self::WORDS].get().map_or(0, |page|
            (page[word % Self::WORDS].load(Ordering::Relaxed) >> (2 * (id % 32))) & 3)
    }

    fn find(&self, id: u32, kept: impl FnOnce() -> Option<InlineCallee>) -> Option<Option<InlineCallee>> {
        match self.state(id) {
            0 => None,
            Self::OFFERED => kept().map(Some),
            _ => Some(None),
        }
    }

    fn counts(&self) -> (u32, u32) {
        let (mut offered, mut refused) = (0, 0);
        for page in self.0.iter().filter_map(OnceLock::get) {
            for word in page.iter() {
                let bits = word.load(Ordering::Relaxed);
                offered += (bits & 0xaaaa_aaaa_aaaa_aaaa).count_ones();
                refused += (bits & 0x5555_5555_5555_5555).count_ones();
            }
        }
        (offered, refused)
    }

    fn refused(&self, id: u32) -> bool { self.state(id) & Self::REFUSED != 0 }

    fn mark(&self, id: u32, bit: u64) {
        let word = id as usize / 32;
        let page = self.0[word / Self::WORDS].get_or_init(Self::page);
        page[word % Self::WORDS].fetch_or(bit << (2 * (id % 32)), Ordering::Relaxed);
    }
}

impl TinyBodies {
    fn get(&mut self, id: u32) -> Option<InlineCallee> {
        let Some(entry) = self.kept.get_mut(&id) else { self.misses += 1; return None };
        self.hits += 1;
        entry.used = true;
        Some((entry.raw.clone(), entry.attrs))
    }

    /// Second chance on eviction, so hits only set a bit. A body too large
    /// for the cache is still offered to this caller and can be lowered again.
    fn insert(&mut self, id: u32, raw: &Arc<InlineBody>, attrs: u8) {
        let bytes = raw.charge();
        if bytes > TINY_BYTES_PER_SHARD || self.kept.contains_key(&id) { return; }
        while self.bytes + bytes > TINY_BYTES_PER_SHARD {
            let old = self.order.pop_front().unwrap();
            let entry = self.kept.get_mut(&old).unwrap();
            if entry.used {
                entry.used = false;
                self.order.push_back(old);
            } else {
                self.bytes -= entry.raw.charge();
                self.kept.remove(&old);
            }
        }
        self.kept.insert(id, TinyEntry { raw: raw.clone(), attrs, used: false });
        self.order.push_back(id);
        self.bytes += bytes;
    }
}

#[derive(Default)]
struct InlineShard {
    tiny: TinyBodies,
    entries: crate::fxhash::HashMap<u32, InlineEntry>,
    rejected: Box<[u64]>,
    /// The callees only ever found too long (`Offer::Long`), with their size.
    long: crate::fxhash::HashMap<u32, usize>,
    /// Lowerings of candidates for their own code, and whether each has been through a whole wave.
    sources: crate::fxhash::HashMap<u32, (PackedFunc, bool)>,
    source_bytes: u64,
    lru: BTreeSet<(u64, u32)>,
    /// Callees a worker makes just now (`InlineRirCache::claim`).
    building: Vec<u32>,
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

    /// `InlineRirCache::get`
    fn get(&mut self, id: u32, room: usize) -> Option<Option<InlineCallee>> {
        let n = id as usize / INLINE_SHARDS;
        if self.rejected.get(n / 64).is_some_and(|bits| bits & (1 << (n % 64)) != 0) { return Some(None); }
        let Self { entries, long, clock, hits, misses, .. } = self;
        if long.get(&id).is_some_and(|&n| n > room) { *hits += 1; return Some(None); }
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
}

#[derive(Default)]
struct InlineSlot {
    state: Mutex<InlineShard>,
    /// Signalled when a claim in this shard ends.
    built: std::sync::Condvar,
}

enum Claim<'a> {
    Known(Option<InlineCallee>),
    Mine(ClaimGuard<'a>),
    /// Another worker makes it.
    Taken,
}

/// The only worker that makes a callee. However it ends, the ones that wait for it go on.
struct ClaimGuard<'a>(&'a InlineSlot, u32);

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        let mut shard = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        shard.building.retain(|&id| id != self.1);
        self.0.built.notify_all();
    }
}

/// One immutable check session. Only verified, canonical slot ids cross from
/// the owner to the optimizer. No lock is held across lowering or codegen.
struct InlineRirCache {
    tiny: TinySlots,
    shards: [relax_base::CachePadded<InlineSlot>; INLINE_SHARDS],
    per_shard: u64,
    candidate_bytes: u64,
    source_room: u64,
}

impl InlineRirCache {
    fn new(bytes: u64) -> Self { Self::with_room(bytes, bytes.min(2 * PINNED_INLINE_BYTES)) }

    /// `bytes`: the nominal size, which decides what may be offered. `room`: what it keeps.
    fn with_room(bytes: u64, room: u64) -> Self {
        // A bit per slot avoids repeatedly lowering large bodies
        // without pushing useful entries through the LRU. Reserve 1/256 of
        // the budget. Slots outside the bitmap just repeat the check.
        let nominal = bytes.min(DESKTOP_INLINE_BYTES);
        let words = nominal / INLINE_SHARDS as u64 / (256 * 8);
        let shards = std::array::from_fn(|_| relax_base::CachePadded::new(InlineSlot {
            state: Mutex::new(InlineShard { rejected: vec![0; words as usize].into_boxed_slice(), bytes: words * 8, ..Default::default() }),
            built: Default::default(),
        }));
        let share = nominal / OFFER_SHARES;
        let candidate_bytes = share - share / (256 * 8) * 8;
        let source_room = if bytes >= DESKTOP_INLINE_BYTES { DESKTOP_SOURCE_BYTES / INLINE_SHARDS as u64 } else { 0 };
        Self { tiny: TinySlots::new(), shards, per_shard: room / INLINE_SHARDS as u64, candidate_bytes, source_room }
    }

    fn slot(&self, id: u32) -> &InlineSlot { &self.shards[id as usize % INLINE_SHARDS] }

    fn shard(&self, id: u32) -> std::sync::MutexGuard<'_, InlineShard> {
        self.slot(id).state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The callee for a call that takes one of up to `room` instructions as lowered. None: unknown.
    /// For a streaming build (`tiny`): the callee as it was lowered.
    fn find(&self, id: u32, room: usize, tiny: bool) -> Option<Option<InlineCallee>> {
        if !tiny { return self.shard(id).get(id, room); }
        self.tiny.find(id, || self.shard(id).tiny.get(id))
    }

    #[cfg(test)]
    fn get(&self, id: u32, room: usize) -> Option<Option<InlineCallee>> { self.find(id, room, false) }

    /// `find`, or the right to make the callee. `wait`: until the worker that makes it is done. Only
    /// for a caller that holds no claim and no front read, so whoever has the claim always ends.
    fn claim(&self, id: u32, room: usize, tiny: bool, wait: bool) -> Claim<'_> {
        let slot = self.slot(id);
        let mut shard = self.shard(id);
        loop {
            let known = if tiny {
                self.tiny.find(id, || shard.tiny.get(id))
            } else { shard.get(id, room) };
            if let Some(known) = known { return Claim::Known(known); }
            if !shard.building.contains(&id) {
                shard.building.push(id);
                return Claim::Mine(ClaimGuard(slot, id));
            }
            if !wait { return Claim::Taken; }
            let _budget = crate::pool::suspend();
            shard = slot.built.wait(shard).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Workers have joined. Keep hot wrappers and pinned leaves, but release
    /// replaceable entries unused for a whole wave before packing its journal,
    /// unless there is memory to `keep` them.
    fn finish_wave(&self, flush: bool, keep: bool) {
        for shard in &self.shards {
            let mut shard = shard.state.lock().unwrap_or_else(|e| e.into_inner());
            let InlineShard { entries, sources, source_bytes, lru, bytes, pinned, clock, wave_start, evicted, .. } = &mut *shard;
            // The wave after the one that found a callee builds it, if anything still calls it.
            sources.retain(|_, (f, seen)| {
                let keep = !flush && !std::mem::replace(seen, true);
                if !keep { *source_bytes -= crate::memreport::packed_storage(f); }
                keep
            });
            if flush {
                *sources = Default::default();
                *evicted += entries.len() as u64;
                *bytes -= entries.values().map(|e| e.bytes).sum::<u64>();
                *pinned = 0;
                *entries = Default::default();
                lru.clear();
            } else if !keep {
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

    /// Keeps the lowering of a candidate for its own code, while there is room.
    fn keep_source(&self, id: u32, raw: impl FnOnce() -> PackedFunc) {
        if self.source_room == 0 { return; }
        let raw = raw();
        let bytes = crate::memreport::packed_storage(&raw);
        let mut shard = self.shard(id);
        if shard.source_bytes + bytes > self.source_room { return; }
        shard.source_bytes += bytes;
        if let Some((old, _)) = shard.sources.insert(id, (raw, false)) {
            shard.source_bytes -= crate::memreport::packed_storage(&old);
        }
    }

    /// The lowering kept of `id`, and what it simplified to if that is still here.
    fn source(&self, id: u32) -> Option<(Arc<Func>, Option<Arc<InlineBody>>)> {
        let mut shard = self.shard(id);
        if let Some((raw, _)) = shard.sources.remove(&id) {
            shard.source_bytes -= crate::memreport::packed_storage(&raw);
            shard.hits += 1;
            // Two workers can each lower a callee both need, and the two halves kept can be of
            // either's: a lowering and what became of it share the digest itself.
            let simple = shard.entries.get(&id).filter(|e| e.attrs.is_some()
                && raw.digest.as_ref().zip(e.raw.body.digest.as_ref()).is_some_and(|(a, b)| Arc::ptr_eq(a, b))).map(|e| e.raw.clone());
            drop(shard);
            return Some((Arc::new(raw.thaw()), simple));
        }
        // Something calls it from a cold block or takes its address.
        if let Some(entry) = shard.tiny.kept.get(&id) {
            let raw = entry.raw.clone();
            shard.hits += 1;
            drop(shard);
            return Some((Arc::new(raw.body.thaw()), None));
        }
        let InlineShard { entries, lru, bytes, hits, misses, .. } = &mut *shard;
        // Inline candidates have already been simplified. The standalone
        // build needs the original lowering too, even on a cache hit.
        if entries.get(&id).is_none_or(|e| e.attrs.is_some()) { *misses += 1; return None; }
        *hits += 1;
        let entry = entries.remove(&id).unwrap();
        *bytes -= entry.bytes;
        lru.remove(&(entry.stamp, id));
        debug_assert_eq!(Arc::strong_count(&entry.raw), 1);
        Some((Arc::new(entry.raw.body.thaw()), entry.simple))
    }

    fn insert(&self, id: u32, callee: Option<(Arc<Func>, u8)>) -> Option<InlineCallee> {
        let raw = callee.as_ref().map_or(0, |(f, _)| relax_codegen::opt::inst_count(f));
        self.store(id, callee.map(|(f, attrs)| (f, Some(attrs))), raw, None)
    }

    // Both targets price the simplified body, retaining its checked source
    // digest. No other callee or read-only data participates in this pass.
    fn prepare(&self, id: u32, mut f: Arc<Func>, attrs: u8, options: &Options) -> Option<InlineCallee> {
        let cfg = relax_codegen::opt::OptCfg::from_options(options);
        let raw = relax_codegen::opt::inst_count(&f);
        self.keep_source(id, || f.freeze());
        super::opt_pipeline(options, Arc::make_mut(&mut f), None, &cfg, true, false, &|_| false);
        self.store(id, Some((f, Some(attrs))), raw, None)
    }

    /// `raw_insts`: the size of the body as lowered. `simple`: `InlineEntry::simple`.
    fn store(&self, id: u32, mut body: Option<(Arc<Func>, Option<u8>)>, raw_insts: usize, simple: Option<Arc<InlineBody>>) -> Option<InlineCallee> {
        #[cfg(any(test, debug_assertions))]
        if let Some((raw, _)) = &body {
            assert_persistent(Arc::as_ptr(raw));
            for buffer in raw.blocks.buffers() { assert_persistent(buffer); }
            assert_persistent(raw.vregs.as_ptr());
            assert_persistent(raw.slots.as_ptr());
        }
        if let Some(raw) = body.as_mut().and_then(|(f, _)| Arc::get_mut(f)) {
            raw.blocks.compact();
            raw.vregs.shrink_to_fit();
            raw.slots.shrink_to_fit();
        }
        // Which bodies may be offered depends on this size alone, never on how the cache keeps them.
        let bytes = body.as_ref().map_or(0, |(f, _)| INLINE_NODE_BYTES + crate::memreport::rir_storage(f, true));
        let limit = self.candidate_bytes;
        let refused = body.as_ref().is_none_or(|(_, attrs)| attrs.is_none()) || bytes > limit;
        let kept = body.filter(|_| bytes <= limit).map(|(f, attrs)| (Arc::new(InlineBody { raw: raw_insts, ..InlineBody::new(f) }), attrs));
        #[cfg(any(test, debug_assertions))]
        if let Some((f, _)) = &kept { assert_persistent(f.body.buffer()); }
        let mut shard = self.shard(id);
        // A sparse switch can dwarf its instruction count. Even transient
        // snapshots must fit an empty shard. Current LRU occupancy must
        // never decide which calls are eligible for a particular worker.
        let room = self.per_shard - shard.rejected.len() as u64 * 8;
        if refused { shard.reject(id); }
        let (raw, attrs) = kept?;
        // Charge both tiers, including the Arc, map and LRU nodes. Reserve
        // at least half the budget for replacement even on a leaf-heavy app.
        let bytes = raw.charge() + simple.as_ref().map_or(0, |s| s.charge());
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
                    && entry.raw.insts_le(32)
                    && !entry.raw.body.view().all_insts().iter().any(|i| matches!(i, any_call!())) {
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
        shard.entries.insert(id, InlineEntry { raw, attrs, simple, bytes, stamp });
        callee
    }

    /// Offer a body over its raw limit when its simplified size is small. One
    /// refused may still need standalone code, which starts at its lowering.
    fn simplify(&self, id: u32, raw: Arc<Func>, attrs: u8, options: &Options) -> Option<InlineCallee> {
        use relax_codegen::opt;
        let mut f = (*raw).clone();
        super::opt_pipeline(options, &mut f, None, &opt::OptCfg::from_options(options), true, false, &|_| false);
        if opt::inst_count(&f) <= if attrs & opt::ATTR_SRC_HINT != 0 { SIMPLIFIED_HINTED } else { SIMPLIFIED } {
            let insts = opt::inst_count(&raw);
            self.keep_source(id, || packed(raw));
            return self.store(id, Some((Arc::new(f), Some(attrs))), insts, None);
        }
        let simple = (self.source_room != 0).then(|| Arc::new(InlineBody::new(Arc::new(f))));
        self.store(id, Some((raw, None)), 0, simple)
    }

    fn candidate(&self, u: &super::Unit, id: u32, mut raw: Func, attrs: u8) -> Option<(Arc<Func>, u8)> {
        if calls_slot(&raw, id) { return None; }
        // Keep a program's own allocator behind a normal slot call. Neither a
        // copy nor a summary of its implementation can enter the snapshot.
        if raw.used_features & rir::IrFeature::AllocatorShim.bit() != 0 && u.session.options.check_target == CheckTarget::Host && u.global_allocator().is_some() {
            return None;
        }
        // Native asm can carry process-local information even when it
        // has no fixups. Only the intrinsic black-box fence and audited leaves may be copied.
        let target = u.session.options.check_target;
        if raw.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(raw.ops.as_call(i), Some(CallRef { callee: Callee::Asm(a), args, rets, .. }) if !raw.ops.asm(a).is_opaque_barrier(&raw, args, rets) && !audited_leaf(raw.ops.asm(a), args, target))) { return None; }
        // A precomputed hash alone never attests portability.
        let digest = checked_digest(u, &raw).ok()?;
        if !digest.syms.is_empty() && crate::gate::Resolver::new(u, &mut crate::gate::Session).first_unresolved(&digest).is_some() {
            return None;
        }
        raw.digest = Some(digest);
        Some((Arc::new(raw), attrs))
    }

    /// What the inliner is offered of a callee just lowered, for calls that take one of up to `room`
    /// instructions (`InlineSnapshot::room`).
    fn classify(&self, u: &super::Unit, id: u32, raw: Func, (attrs, limit): (u8, usize), room: usize) -> Offer {
        self.note_size(id, &raw, attrs);
        let fits = super::rir_insts_le(&raw, limit);
        if !fits && !super::rir_insts_le(&raw, SIMPLIFY_RAW) { return Offer::Large(Arc::new(raw)); }
        if attrs & relax_codegen::opt::ATTR_ALWAYS == 0 && !super::rir_insts_le(&raw, room) { return Offer::Long(Arc::new(raw)); }
        self.candidate(u, id, raw, attrs).map_or(Offer::Never, |(raw, attrs)| Offer::Candidate { raw, attrs, simplify: !fits })
    }

    /// `classify` for a streaming build, which copies nothing it has to simplify first.
    fn classify_tiny(&self, u: &super::Unit, id: u32, raw: Func, attrs: u8) -> Offer {
        if !is_tiny(&raw, attrs) { return Offer::Whole(Arc::new(raw)); }
        self.candidate(u, id, raw, attrs).map_or(Offer::Never, |(raw, attrs)| Offer::Tiny { raw, attrs })
    }

    fn classify_for(&self, u: &super::Unit, id: u32, raw: Func, attrs: (u8, usize), room: usize, tiny: bool) -> Offer {
        if tiny { self.classify_tiny(u, id, raw, attrs.0) } else { self.classify(u, id, raw, attrs, room) }
    }

    /// A body just lowered for other use spares streaming builds another look at it.
    fn note_size(&self, id: u32, raw: &Func, attrs: u8) {
        if !is_tiny(raw, attrs) { self.tiny.mark(id, TinySlots::REFUSED); }
    }

    /// Nothing copies `id`. `tiny`: no streaming build does.
    fn refuse(&self, id: u32, tiny: bool) {
        if tiny { self.tiny.mark(id, TinySlots::REFUSED); } else { self.insert(id, None); }
    }

    fn publish(&self, id: u32, offer: Offer, tiny: bool, options: &Options) -> Option<InlineCallee> {
        match offer {
            Offer::Never => { self.refuse(id, tiny); None }
            Offer::Whole(raw) => {
                self.refuse(id, true);
                self.keep_source(id, || packed(raw));
                None
            }
            Offer::Tiny { raw, attrs } => {
                let raw = Arc::new(InlineBody::new(raw));
                let mut shard = self.shard(id);
                shard.tiny.insert(id, &raw, attrs);
                self.tiny.mark(id, TinySlots::OFFERED);
                Some((raw, attrs))
            }
            Offer::Large(raw) => self.store(id, Some((raw, None)), 0, None),
            Offer::Long(raw) => {
                self.shard(id).long.insert(id, relax_codegen::opt::inst_count(&raw));
                self.keep_source(id, || packed(raw));
                None
            }
            Offer::Candidate { raw, attrs, simplify: true } => self.simplify(id, raw, attrs, options),
            Offer::Candidate { raw, attrs, .. } => self.prepare(id, raw, attrs, options),
        }
    }

    /// Gather a breadth-first prefix in call order. Cache hits and misses
    /// have the same ordering, depth and distinct-slot budget.
    fn snapshot(&self, scope: InlineScope, root: u32, raw: &Func, mut fill: impl FnMut(&mut [(u32, Option<InlineCallee>)])) -> InlineSnap {
        if matches!(scope, InlineScope::Off | InlineScope::Cold) { return InlineSnap::new(); }
        let mut walk = InlineSnapshot::new(root, raw, scope);
        while walk.gather(self, root) {
            if walk.needs_fill(scope) { fill(&mut walk.next); }
            walk.accept(root);
        }
        walk.snap
    }
}

// One caller's breadth-first snapshot. A desktop worker can hand off the
// missing callees between gather and accept and work on another caller.
#[derive(Default)]
struct InlineSnapshot {
    seen: crate::fxhash::HashSet<u32>,
    snap: InlineSnap,
    edges: Vec<u32>,
    frontier: std::ops::Range<usize>,
    setup: std::ops::Range<usize>,
    child_start: usize,
    next: Vec<(u32, Option<InlineCallee>)>,
    in_loop: bool,
    cap: usize,
    depth: usize,
    /// The largest callee offered to a site outside loops, `#[inline(always)]` aside.
    largest: usize,
    /// Callees as they were lowered (`InlineScope::Tiny`).
    tiny: bool,
}

impl InlineSnapshot {
    fn new(root: u32, raw: &Func, scope: InlineScope) -> Self {
        if matches!(scope, InlineScope::Off | InlineScope::Cold) { return Self::default(); }
        let largest = if let InlineScope::Small(n) = scope { n } else { usize::MAX };
        let tiny = scope == InlineScope::Tiny;
        // A streaming build takes the same callees in a loop as outside.
        let depth = (!tiny && super::has_backedge(raw)).then(||
            relax_backend::regalloc::loop_depths(raw, &relax_backend::regalloc::reachable(raw)));
        let mut direct = crate::fxhash::HashSet::default();
        let mut seen = crate::fxhash::HashSet::default();
        let mut edges = Vec::new();
        let mut setup = Vec::new();
        for (i, b) in hot_blocks(raw) {
            let repeated = depth.as_ref().is_some_and(|d| d[i] > 0);
            for id in calls_in(raw, b).filter(|&id| id != root) {
                if direct.insert(id) && !repeated { setup.push(id); }
                if repeated && seen.insert(id) { edges.push(id); }
            }
        }
        let end = edges.len();
        let loops = end != 0;
        if loops { edges.extend(setup); } else { edges = setup; }
        let cap = direct.len() + SNAPSHOT_CALLEES;
        if direct.capacity() > seen.capacity() { seen = direct; }
        seen.clear();
        let child_start = edges.len();
        let frontier = 0..if loops { end } else { child_start };
        Self { seen, snap: Vec::new(), edges, frontier, setup: end..child_start, child_start, next: Vec::new(),
            in_loop: loops, cap, depth: 0, largest, tiny }
    }

    /// The longest callee as lowered that the batch gathered takes, `#[inline(always)]` aside.
    fn room(&self) -> usize {
        if self.in_loop { usize::MAX } else { self.largest.saturating_mul(SHRINK) }
    }

    fn needs_fill(&self, scope: InlineScope) -> bool {
        scope == InlineScope::Core || self.next.iter().any(|(_, f)| f.is_none())
    }

    fn gather(&mut self, inline: &InlineRirCache, root: u32) -> bool {
        // Refused callees take no place, but looking at them must end too.
        let limit = self.cap * 10;
        while self.snap.len() < self.cap && self.seen.len() < limit {
            let room = self.room();
            // Resume this frontier before visiting children. A full batch
            // can still leave room when some of its callees are refused.
            for i in self.frontier.by_ref() {
                let id = self.edges[i];
                if id == root || !self.seen.insert(id) { continue; }
                match inline.find(id, room, self.tiny) {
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
        let room = self.room();
        for (id, callee) in self.next.drain(..) {
            let Some((f, attrs)) = callee else { continue };
            if f.calls_slot(root) { continue; }
            if !self.in_loop && attrs & relax_codegen::opt::ATTR_ALWAYS == 0 && (f.raw > room || !f.insts_le(self.largest)) { continue; }
            self.edges.extend(f.calls.iter().copied());
            self.snap.push((id, f, attrs));
        }
    }
}

#[derive(Clone, Copy, Hash)]
struct TargetPolicy {
    cold: bool,
    /// Use baseline RIR while retaining the pool's promotable O3Baseline rank.
    fast_baseline: bool,
    marked: bool,
    /// Largest straight-line callee for the optimizer, independent of pool rank.
    straight: Option<usize>,
}

const _: () = assert!(std::mem::size_of::<TargetPolicy>() <= 3 * std::mem::size_of::<usize>()
    && !std::mem::needs_drop::<TargetPolicy>());

impl TargetPolicy {
    /// Live patches and precompile share the same source policy.
    fn desktop(u: &super::Unit, slot: u32, raw: &Func, promote: bool) -> (InlineScope, Self) {
        let class = AotClass::of(u, slot);
        let full = promote || class != AotClass::Streaming;
        let limit = if cfg!(feature = "makepados") || promote || class == AotClass::Full { None } else { u.session.options.bounded_straight() };
        let scope = InlineScope::caller(u, slot, raw, !cfg!(feature = "makepados"), full, limit);
        (scope, Self::new(u, slot, scope == InlineScope::Cold, full, limit))
    }

    fn new(u: &super::Unit, slot: u32, cold: bool, full: bool, straight: Option<usize>) -> Self {
        let fast_baseline = !cold && fast_baseline(&u.session.options, full, straight);
        // Explicit inline boundaries also merit optimizing their callees.
        let marked = !cold && !fast_baseline && matches!(u.fns[slot as usize].key(), super::FnKey::Inst(d, _) if
            super::inline_never(&u.prog, *d) || super::inline_attrs(&u.prog, *d) & relax_codegen::opt::ATTR_HINT != 0);
        Self { cold, fast_baseline, marked, straight }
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
    /// `facts` says nothing.
    pub(super) bare: bool,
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
    /// `simple`: `raw` as `InlineRirCache` simplified it for its callers, if it did.
    fn build(opts: &Options, slot: u32, raw: Arc<Func>, simple: Option<&InlineBody>, policy: TargetPolicy, snap: &[(u32, Arc<InlineBody>, u8)],
        mut emit: impl FnMut(&Func) -> Result<rir::Compiled, String>) -> Result<Self, String> {
        // The profiler keeps the name until the outer record closes.
        if relax_codegen::fncost::enabled() || relax_codegen::warm::enabled() {
            crate::zone_alloc::copy_out(|| relax_codegen::fncost::name(slot, raw.name()));
        }
        relax_codegen::fncost::size(true, &raw);
        let cold = policy.cold;
        let recursive = !snap.is_empty() && calls_slot(&raw, slot);
        let mut attempt = |input: Func, candidates: &[_]| {
            let opt = crate::zone_alloc::copy_out(|| relax_codegen::fncost::phase(4));
            let (func, inlined) = if cold || policy.fast_baseline {
                debug_assert!(!cold || candidates.is_empty());
                super::aot_opt::cold_cache_target(opts, slot, input, candidates)?
            } else {
                let name = input.name.clone();
                super::aot_opt::optimize_cache_target(opts, slot, name.as_deref().unwrap_or(""), input, simple.map(|s| &s.body), policy.marked, policy.straight, candidates)?
            };
            crate::zone_alloc::copy_out(|| drop(opt));
            relax_codegen::fncost::size(false, &func);
            let compiled = emit(&func)?;
            let copied = !inlined.is_empty();
            if !frame_fits(compiled.frame_size, recursive || copied && calls_slot(&func, slot), copied) { return Ok(None); }
            let name = func.name();
            if relax_codegen::opt::inline_trace(name) {
                let calls = compiled.relocs.iter().filter(|r| matches!(r.target, Reloc::Call(_) | Reloc::Body(_) | Reloc::Slot(_))).count();
                eprintln!("inline-trace {name}: emitted {calls} direct calls");
            }
            let aux = func.aux();
            let bare = aux.nocapture.is_empty() && aux.call_summaries.is_empty();
            let (facts, nounwind, inlined) = if bare && aux.nounwind_inputs.is_empty() && !copied {
                Default::default()
            } else {
                crate::zone_alloc::copy_out(|| (crate::cache::pool_capture::BuildFacts::lowered(&func),
                    aux.nounwind_inputs.clone(), inlined.clone()))
            };
            let digest = if aux.inl_slots.is_empty() {
                crate::zone_alloc::kept_with(|| Arc::new(crate::gate::CodeDigest {
                    own: func.digest.map_or(crate::gate::Dg::Unknown, crate::gate::Dg::Taken), ctx: Box::default(),
                }))
            } else {
                crate::gate::of_func(&func)
            };
            Ok::<_, String>(Some(Self { slot, cold, compiled, digest, facts, bare, inlined, nounwind }))
        };
        if !snap.is_empty() {
            if let Some(body) = with_unpacked(snap, |snap| attempt((*raw).clone(), snap))? { return Ok(body); }
        }
        attempt(Arc::unwrap_or_clone(raw), &[])?.ok_or_else(|| format!("slot {slot}: unexpected inline copy with inlining disabled"))
    }
}

/// This host's code of an optimised body. `dump`: RELAX_DUMP's files of it.
fn emit_host(options: &Options, cg: &Func, env: &host_isa::Env, dump: impl FnOnce(&str, &rir::Compiled)) -> Result<rir::Compiled, String> {
    let freq = (!cg.baseline() && cg.blocks.len() > 1 && !options.no_block_freq).then(|| super::inline_structural_freqs(cg));
    // A retry without copies writes over the first attempt's dump.
    let base = super::dump_base(cg.name());
    if base.is_some() { host_isa::set_rir_map(true); }
    let mut compiled = super::compile_for_slots(options, cg, env, freq.as_deref())?;
    compiled.pc_map.dedup_by(|a, b| a.0 < relax_backend::dbgloc::PC_VARS && a.1 == b.1);
    if let Some(base) = base { dump(&base, &compiled); }
    Ok(super::copied_out(compiled))
}

/// The fronts of a live edit's builds: each slot lowered on the owner for its own build and for its
/// callers' copies of it, and each callee once for all batches of the edit.
pub(crate) struct PatchFronts {
    inline: InlineRirCache,
    roots: crate::fxhash::HashMap<u32, Arc<Func>>,
}

/// One slot of a live edit, ready to optimise and emit off the owner.
pub(super) struct PatchTarget {
    raw: Arc<Func>,
    snap: InlineSnap,
    env: host_isa::Env,
    policy: TargetPolicy,
}

/// Whether a live edit replaced slot `id`'s body: no new code takes a copy of it.
fn replaced(u: &super::Unit, id: u32) -> bool {
    u.fns[id as usize].is_patched(std::sync::atomic::Ordering::Relaxed) || u.superseded(id) || u.forward_of(id).is_some()
}

impl PatchFronts {
    pub(crate) fn new() -> Self {
        Self { inline: InlineRirCache::new(RESIDENT_INLINE_BYTES), roots: Default::default() }
    }

    /// Lowers `slot`, inside its open build. False: a body the static optimizer does not take.
    pub(super) unsafe fn lower(&mut self, up: *mut super::Unit, slot: u32) -> Result<bool, String> {
        let mut raw = super::source_rir(up, slot)?;
        if raw.naked() || raw.plain_calls() || !raw.aux().pending.is_empty() { return Ok(false); }
        if super::aot_opt::verify_precompile() { raw.verify()?; }
        if raw.digest.is_none() { raw.digest = Some(crate::gate::take(&raw)); }
        let mut calls = Vec::new();
        for c in raw.blocks.iter().flat_map(|b| calls_in(&raw, b)) {
            if c != slot && !calls.contains(&c) { calls.push(c); }
        }
        (&mut *up).fns[slot as usize].meta_mut().calls = crate::zone_alloc::slots_with(|| calls.as_slice().into());
        self.roots.insert(slot, Arc::new(raw));
        Ok(true)
    }

    /// The builds of the lowered `slots`, each with the callees it may copy. The owner lowers the
    /// callees one frontier of all slots at a time; `off_owner` simplifies each frontier's.
    pub(super) unsafe fn targets(&self, up: *mut super::Unit, slots: &[u32], off_owner: &dyn Fn(usize, &(dyn Fn(usize) + Sync))) -> Vec<(u32, PatchTarget)> {
        self.targets_in_turns(up, slots, false, usize::MAX, &|turn| turn(), off_owner)
    }

    /// `targets` for a thread that is not the owner's: what needs the owner runs in turns `on_owner`
    /// takes there, each lowering up to `batch` callees. `full`: the slots are built in full whatever
    /// their class is.
    pub(super) unsafe fn targets_in_turns(&self, up: *mut super::Unit, slots: &[u32], full: bool, batch: usize, on_owner: &dyn Fn(&mut dyn FnMut()),
        off_owner: &dyn Fn(usize, &(dyn Fn(usize) + Sync))) -> Vec<(u32, PatchTarget)> {
        // SAFETY: only `on_owner`'s turns ask, and the caller's Unit lives through them.
        let mut walks = Vec::new();
        let mut session = None;
        on_owner(&mut || {
            walks = slots.iter().map(|&slot| {
                let raw = &self.roots[&slot];
                let (scope, policy) = TargetPolicy::desktop(&*up, slot, raw, full);
                let scope = match scope {
                    InlineScope::Cold => InlineScope::Cold,
                    _ if !(&*up).opt.inline => InlineScope::Off,
                    scope => scope,
                };
                (slot, scope, InlineSnapshot::new(slot, raw, scope), !matches!(scope, InlineScope::Off | InlineScope::Cold), policy)
            }).collect::<Vec<_>>();
            session = Some((&*up).session.clone());
        });
        let Some(options) = session else { return Vec::new() };
        loop {
            let mut fresh: Vec<(u32, usize, bool, Mutex<(Offer, Option<InlineCallee>)>)> = Vec::new();
            let mut index = crate::fxhash::HashMap::default();
            on_owner(&mut || for (slot, scope, walk, open, _) in &mut walks {
                if !*open { continue; }
                *open = walk.gather(&self.inline, *slot);
                let (room, tiny) = (walk.room(), walk.tiny);
                for (id, body) in &mut walk.next {
                    // (an earlier batch may have offered a closure this one replaces)
                    if !scope.allows(&*up, *id) || replaced(&*up, *id) { *body = None; }
                    else if body.is_none() {
                        let k = *index.entry((*id, tiny)).or_insert(fresh.len());
                        if k == fresh.len() { fresh.push((*id, 0, tiny, Mutex::new((Offer::default(), None)))); }
                        fresh[k].1 = fresh[k].1.max(room);
                    }
                }
            });
            if walks.iter().all(|w| !w.3) { break; }
            let mut ahead = Vec::new();
            on_owner(&mut || ahead = fresh.iter().map(|f| f.0).filter(|&id| !self.roots.contains_key(&id) && Self::wanted(&mut *up, id)).collect());
            super::split_front::front_off_owner(up, &ahead, on_owner, off_owner);
            for part in fresh.chunks(batch) {
                on_owner(&mut || for (id, room, tiny, callee) in part {
                    let offer = super::split_front::front_guarded(up, *id, || Ok(self.offer(up, *id, *room, *tiny))).ok().flatten();
                    callee.lock().unwrap().0 = offer.unwrap_or_default();
                });
            }
            let publish = |k: usize| {
                let (id, _, tiny, callee) = &fresh[k];
                let offer = std::mem::take(&mut callee.lock().unwrap().0);
                let body = self.inline.publish(*id, offer, *tiny, &options.options);
                callee.lock().unwrap().1 = body;
            };
            if fresh.len() > 1 { off_owner(fresh.len(), &publish); } else { (0..fresh.len()).for_each(publish); }
            on_owner(&mut || for (slot, scope, walk, open, _) in &mut walks {
                if !*open { continue; }
                let tiny = walk.tiny;
                for (id, body) in &mut walk.next {
                    if let Some(&k) = index.get(&(*id, tiny)).filter(|_| body.is_none() && scope.allows(&*up, *id)) {
                        *body = fresh[k].3.lock().unwrap().1.clone();
                    }
                }
                walk.accept(*slot);
            });
        }
        let mut out = Vec::new();
        on_owner(&mut || {
            let u = &*up;
            out = std::mem::take(&mut walks).into_iter().map(|(slot, _, walk, _, policy)| (slot, PatchTarget {
                raw: self.roots[&slot].clone(), snap: walk.snap, env: super::aot_opt::baseline_env(u),
                policy,
            })).collect();
        });
        out
    }

    /// Whether callers may copy `id` as far as is known before it is lowered, and as what.
    fn copied_as(u: &mut super::Unit, id: u32) -> Option<(u8, usize)> {
        if matches!(u.fns[id as usize].key(), super::FnKey::Inst(d, _) if crate::sandbox::is_wrapper_crate(u, u.prog.def(*d).krate))
            || !super::inline_source_wanted(u, id, true) && super::src_size(u, id) > super::TIER1_SRC_TOKS
            || !u.certified(id) { return None; }
        super::aot_precompile_callee_attrs(u, id)
    }

    /// Whether a build of this edit may copy `id`, as far as is known before `id` is lowered.
    pub(super) fn wanted(u: &mut super::Unit, id: u32) -> bool {
        !replaced(u, id) && Self::copied_as(u, id).is_some()
    }

    /// A callee's body as the edited program has it, if a copy of it may run.
    unsafe fn offer(&self, up: *mut super::Unit, id: u32, room: usize, tiny: bool) -> Option<Offer> {
        use std::sync::atomic::Ordering;
        let u = &mut *up;
        let attrs = Self::copied_as(u, id)?;
        if let Some(raw) = self.roots.get(&id) {
            let raw = unlinked_body(u, id, (**raw).clone());
            return Some(self.inline.classify_for(u, id, raw, attrs, room, tiny));
        }
        // The flag tells of the slot's own code, which this lowering is not.
        let own = u.fns[id as usize].is_d3_lowered(Ordering::Relaxed);
        let raw = unlinked_source(u, id);
        let checked = u.fns[id as usize].is_d3_lowered(Ordering::Relaxed);
        u.fns[id as usize].set_d3_lowered(own, Ordering::Relaxed);
        if !checked && u.disjoint_checks(id).is_some() { return None; }
        Some(self.inline.classify_for(u, id, raw.ok()?, attrs, room, tiny))
    }
}

impl PatchTarget {
    /// Optimises and emits the body. Reads nothing of the unit but, for a dump, source positions.
    pub(super) fn build(self, options: &Options, slot: u32, pos: &dyn Fn(u64) -> String) -> Result<TargetBaseline, String> {
        let Self { raw, snap, env, policy } = self;
        TargetBaseline::build(options, slot, raw, None, policy, &snap, |cg| emit_host(options, cg, &env,
            |base, compiled| super::aot_opt::dump_o3(base, "t1", cg, compiled, pos)))
    }
}

/// How a walk of a whole program shares the process with what else runs in it.
pub struct WalkPace<'a> {
    /// What the walk asks of the compiler's owner is of this class.
    pub class: Class,
    /// The bodies built at once. One request to the owner prepares or records as many.
    pub workers: usize,
    /// Asked before each of those requests, while the owner is free: it comes back when the walk is
    /// to go on. An error ends the walk, which then returns it.
    pub pause: &'a mut dyn FnMut() -> Result<(), String>,
    /// Hears how many bodies are built, and how many are known to be needed.
    pub progress: &'a mut dyn FnMut(usize, usize),
}

impl WalkPace<'_> {
    fn width(&self) -> usize { self.workers.max(1) }

    #[track_caller]
    fn owner<R>(&mut self, f: impl FnOnce() -> Result<R, String>) -> Result<R, String> {
        (self.pause)()?;
        owner::call(self.class, f)
    }
}

/// Slot allocation includes bookkeeping (e.g. closure owners). Only a call,
/// a function value or an initializer reachable from a root adds work.
#[derive(Default)]
struct ProgramWalk {
    slots: Vec<u32>,
    seen: Vec<bool>,
    symbols: crate::fxhash::HashSet<u32>,
    /// Statics a worker reached, whose initializers only the owner can find.
    statics: Vec<Sym>,
}

/// Who follows a body's references.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Follower { Owner, Worker }

/// The bodies the owner captured, those a worker did, and the statics workers left to the owner.
#[cfg(test)]
pub(crate) static FOLLOWED: [std::sync::atomic::AtomicUsize; 3] = [const { std::sync::atomic::AtomicUsize::new(0) }; 3];

impl ProgramWalk {
    fn add(&mut self, slot: u32) {
        let i = slot as usize;
        if self.seen.len() <= i { self.seen.resize(i + 1, false); }
        if !std::mem::replace(&mut self.seen[i], true) { self.slots.push(slot); }
    }

    fn follow_lowered(&mut self, u: &super::Unit, digest: &rir::BodyDigest) {
        let symbols = digest.syms.iter().copied().map(Sym::new).collect();
        self.follow(u, digest.slots.clone(), symbols, Follower::Owner);
    }

    fn follow_emitted(&mut self, u: &super::Unit, body: &TargetBaseline, by: Follower) {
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
        self.follow(u, refs.slots, symbols, by);
    }

    /// The part of `follow_emitted` that reads no initializer: any worker can do it. True: it added work.
    fn follow_calls(&mut self, u: &super::Unit, body: &TargetBaseline) -> bool {
        let known = self.slots.len();
        for r in &body.compiled.relocs {
            match r.target {
                Reloc::Call(to) | Reloc::Body(to) | Reloc::Slot(to) => self.add(to),
                Reloc::Sym(s) => if let Some(slot) = u.syms.tier_slot(s.id) { self.add(slot); },
                _ => {}
            }
        }
        self.slots.len() != known
    }

    // The resident format has no separate desktop symbol dictionary.
    fn follow_resident(&mut self, u: &super::Unit, body: &TargetBaseline) {
        self.follow_emitted(u, body, Follower::Owner);
        for &slot in &body.inlined { self.add(slot); }
        for &(slot, _) in &body.nounwind { self.add(slot); }
    }

    fn follow(&mut self, u: &super::Unit, mut slots: Vec<u32>, mut symbols: Vec<Sym>, by: Follower) {
        let statics = match by {
            Follower::Owner => {
                for s in self.statics.drain(..) {
                    self.symbols.remove(&s.id);
                    symbols.push(s);
                }
                None
            }
            Follower::Worker => Some(&mut self.statics),
        };
        crate::syms::visit_initializer(u, &mut symbols, true, &mut slots, &mut self.symbols, statics, &mut || true);
        for slot in slots { self.add(slot); }
    }

    /// The owner's part of what the workers followed.
    fn follow_statics(&mut self, u: &super::Unit) {
        if !self.statics.is_empty() { self.follow(u, Vec::new(), Vec::new(), Follower::Owner); }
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
    Ok(TargetBaseline { slot, cold: false, compiled, digest, inlined: vec![], nounwind: vec![], facts: Default::default(), bare: true })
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
    Lowered { raw: Arc<Func>, simple: Option<Arc<InlineBody>>, env: host_isa::Env, scope: InlineScope, policy: TargetPolicy },
    Foreign(TargetBaseline),
}

#[derive(Clone, Copy)]
struct InlineMiss {
    index: usize,
    limit: usize,
    id: u32,
    attrs: u8,
    owner: bool,
    /// The owner has yet to make a value its lowering noted.
    awaits: bool,
    /// Lowerings that noted one.
    rounds: u8,
}

const _: () = assert!(std::mem::size_of::<InlineMiss>() <= 24 && !std::mem::needs_drop::<InlineMiss>());

/// The build store of a desktop walk. Off where a debugging option picks functions by name: it is to see each one's build.
fn templates(options: &Options, bytes: usize) -> Option<Templates> {
    let by_name = options.no_layout_fn.is_some() || options.layout_only.is_some()
        || ["RELAX_DUMP", "RELAX_INLINE_TRACE", "RELAX_O1_INLINE_FN"].iter().any(|k| std::env::var_os(k).is_some());
    (!cfg!(feature = "makepados") && !by_name).then(|| Templates::new(bytes))
}

struct DesktopBatch {
    walk: InlineSnapshot,
    /// Reused across frontiers, including handoffs to the owner.
    missing: Vec<InlineMiss>,
    /// What the owner lowered, for the worker to publish.
    fresh: Vec<(usize, u32, Offer)>,
}

enum DesktopSnapshot {
    Ready(InlineSnap),
    Missing(Box<DesktopBatch>),
}

type Receipt = Box<(TargetBaseline, Box<[u32]>)>;

enum OnOwner {
    Lower,
    Values(usize),
    Candidates(Box<DesktopBody>, Box<DesktopBatch>),
    Capture(Receipt),
}

enum OnWorker {
    Front(usize),
    Compile(Box<DesktopBody>, Option<Box<DesktopBatch>>),
    Prepare(Receipt),
    Encode(Box<UnlinkedEncoding>),
    Serve(OnOwner),
    /// Look the discoveries up in the prior images, on the owner.
    Adopt,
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
    /// Workers inside a job: each may still add work.
    active: usize,
    /// Workers asleep until there is work, or none can come.
    waiting: usize,
    /// Slots and hits this round may still grow to.
    capacity: usize,
    /// The requests worth a turn on the owner while other work is ready: each turn is a handoff
    /// between two threads.
    turn: usize,
    /// Discoveries wait for a look at the prior images.
    adopt: bool,
    /// The slots found there. They have no output.
    hits: Vec<u32>,
}

impl Tasks {
    /// The next job for a free worker, if any. The owner serves one worker at a time, and that
    /// worker goes on with the requests queued behind its own.
    fn pick(&mut self) -> Option<DesktopJob> {
        // Its hits lead to most of the bodies left to build.
        if self.can_adopt() {
            self.adopt = false;
            self.serving += 1;
            return Some(DesktopJob { slot: u32::MAX, index: usize::MAX, work: OnWorker::Adopt });
        }
        if self.serving != 0 || self.pending.is_empty() || self.pending.len() < self.turn {
            if let Some((index, work)) = self.ready.pop_front() {
                return Some(DesktopJob { slot: self.slots[index], index, work });
            }
            if self.next < self.slots.len() {
                let index = self.next;
                self.next += 1;
                return Some(DesktopJob { slot: self.slots[index], index, work: OnWorker::Front(0) });
            }
        }
        if self.serving != 0 { return None; }
        let (index, request) = self.request()?;
        self.serving += 1;
        Some(DesktopJob { slot: self.slots[index], index, work: OnWorker::Serve(request) })
    }

    /// The owner's next request. Any worker retries a lost race for the dictionary
    /// (`prepared`), but a non-capture user (the stream writer) can have held it: the owner
    /// drains the final waiters when nothing else is left.
    fn request(&mut self) -> Option<(usize, OnOwner)> {
        self.pending.pop_front().or_else(|| {
            if !self.ready.is_empty() || self.next < self.slots.len() { return None; }
            self.contended.pop_front().map(|(i, r)| (i, OnOwner::Capture(r)))
        })
    }

    fn room(&self) -> usize { self.capacity - self.slots.len() - self.hits.len() }

    fn can_adopt(&self) -> bool { self.adopt && self.serving == 0 && self.room() != 0 }

    fn has_work(&self) -> bool {
        self.can_adopt() || !self.ready.is_empty() || self.next < self.slots.len()
            || self.serving == 0 && !(self.pending.is_empty() && self.contended.is_empty())
    }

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
    /// Signalled when work arrives for a waiting worker, and when the last job ends.
    wake: std::sync::Condvar,
    workers: usize,
    reuse: bool,
}

/// A worker's time inside one job. The team cannot retire before it ends, however it ends.
pub(super) struct DesktopTurn<'a>(&'a DesktopJobs);

impl Drop for DesktopTurn<'_> {
    fn drop(&mut self) {
        let mut tasks = self.0.tasks();
        tasks.active -= 1;
        if tasks.waiting != 0 && tasks.active == 0 { self.0.wake.notify_all(); }
    }
}

/// The owner's turn for one worker. However it ends, the next owner work can start.
struct ServingGuard<'a>(&'a DesktopJobs);

impl Drop for ServingGuard<'_> {
    fn drop(&mut self) {
        let mut tasks = self.0.tasks();
        tasks.serving -= 1;
        self.0.wake_one(&tasks);
    }
}

pub(super) struct DesktopJob {
    slot: u32,
    index: usize,
    work: OnWorker,
}

impl DesktopJob {
    /// The body the job is for. An adoption is for no body in particular.
    pub(super) fn body(&self) -> Option<u32> { (!matches!(self.work, OnWorker::Adopt)).then_some(self.slot) }
}

impl DesktopJobs {
    /// `pending`: discoveries already wait for the walk.
    fn new(slots: Vec<u32>, workers: usize, remaining: usize, reuse: bool, pending: bool) -> Self {
        let capacity = if workers > 1 { remaining } else { slots.len() };
        // Amortize the owner handoff on a broad frontier. A short tail
        // drains immediately when there is no independent work left.
        let turn = if workers > 1 { (workers * 8).min(capacity / workers).max(workers) } else { 1 };
        let tasks = Tasks { slots, capacity, turn, adopt: reuse && workers > 1 && pending, ..Default::default() };
        Self { queue: Mutex::new(tasks), wake: Default::default(), workers, reuse }
    }

    /// The bodies a round can have: the space its outputs take.
    pub(super) fn capacity(&self) -> usize { self.tasks().capacity }

    fn tasks(&self) -> std::sync::MutexGuard<'_, Tasks> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The slots by output position, and those a prior image had.
    pub(super) fn into_slots(self) -> (Vec<u32>, Vec<u32>) {
        let tasks = self.queue.into_inner().unwrap_or_else(|e| e.into_inner());
        (tasks.slots, tasks.hits)
    }

    /// Feed the next emitted edges to a full team while long bodies from
    /// this frontier still run. The walk lock serializes new discoveries.
    fn refill(&self, u: &super::Unit, walk: &mut DesktopOrder, inline: &InlineRirCache, total: &std::sync::atomic::AtomicU64) {
        if walk.discovered.slots.is_empty() && walk.by_size.is_empty() { return; }
        let mut tasks = self.tasks();
        if tasks.retired { return; }
        if self.reuse {
            // Every edge goes through adoption first.
            tasks.adopt = self.workers > 1;
            self.wake_one(&tasks);
            return;
        }
        if tasks.room() == 0 || tasks.slots.len() - tasks.next > self.workers { return; }
        if !walk.discovered.slots.is_empty() {
            // Weighing a large fanout can take time. Let workers drain
            // their current queues without waiting for the heap or cache.
            drop(tasks);
            total.fetch_add(walk.discovered.slots.len() as u64, std::sync::atomic::Ordering::Release);
            walk.enqueue(u, inline);
            tasks = self.tasks();
            if tasks.retired { return; }
        }
        let count = tasks.turn.min(tasks.room());
        tasks.slots.extend(walk.take(count));
        self.wake_one(&tasks);
    }

    /// Run `f` on the owner as the turn that `pick` gave this worker.
    #[track_caller]
    fn serve<R>(&self, f: impl FnOnce() -> R) -> R {
        let serving = ServingGuard(self);
        owner::call(Class::Program, move || {
            let _serving = serving;
            f()
        })
    }

    /// Whoever wakes takes one job and wakes the next worker if there is more.
    fn wake_one(&self, tasks: &Tasks) {
        if tasks.waiting != 0 && tasks.has_work() { self.wake.notify_one(); }
    }

    /// The next job, once there is one. None: the walk stops (`go_on`), or no job is left and none
    /// runs that could add one. The queue's lock is never held around a job or `go_on`.
    pub(super) fn take(&self, go_on: &dyn Fn() -> bool) -> Option<(DesktopJob, DesktopTurn<'_>)> {
        while go_on() {
            let mut tasks = self.tasks();
            if let Some(job) = tasks.pick() {
                tasks.active += 1;
                self.wake_one(&tasks);
                return Some((job, DesktopTurn(self)));
            }
            if tasks.active == 0 {
                // Discoveries past the capacity are the next team's.
                tasks.retired = true;
                self.wake.notify_all();
                break;
            }
            // Every running job ends its turn (`DesktopTurn`), and the last one wakes all.
            let _budget = crate::pool::suspend();
            tasks.waiting += 1;
            tasks = self.wake.wait(tasks).unwrap_or_else(|e| e.into_inner());
            tasks.waiting -= 1;
        }
        crate::zone_alloc::compiler_hand_back_idle();
        None
    }
}

/// A desktop installation walks unlinked references. There is no live
/// dispatch table to scan for call edges and no program to supply hotness.
pub(crate) struct DesktopWalk<'a> {
    recorder: &'a crate::cache::pool_record::PoolRecorder,
    front: std::sync::Arc<super::FrontShared>,
    checks: crate::conc::MemoMap<(u64, crate::program::DefId), Arc<std::sync::OnceLock<()>>>,
    session: std::sync::Arc<crate::Session>,
    walk: std::sync::Mutex<DesktopOrder>,
    inline: InlineRirCache,
    templates: Option<Templates>,
    gate: Option<Arc<crate::cache::TargetGate>>,
    cold: std::sync::atomic::AtomicUsize,
}

impl<'a> DesktopWalk<'a> {
    pub(crate) fn new(u: &super::Unit, recorder: &'a crate::cache::pool_record::PoolRecorder) -> Self {
        let room = DesktopRoom::new(crate::unit_cache::worker_headroom());
        let inline = if cfg!(feature = "makepados") { InlineRirCache::new(RESIDENT_INLINE_BYTES) }
            else { InlineRirCache::with_room(DESKTOP_INLINE_BYTES, room.inline) };
        let gate = u.cache.as_ref().map(|cache| cache.target_gate(u));
        if u.cache_target_only {
            let parents = u.front.desktop_parents.get_or_init(Default::default);
            let epoch = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
            for (&slot, body) in &u.bodies { parents.insert(slot, (epoch, body.clone())); }
        }
        Self { recorder, front: u.front.clone(), session: u.session.clone(), walk: Default::default(), inline, templates: templates(&u.prog.session.options, room.templates), cold: Default::default(), gate,
            checks: Default::default() }
    }

    /// A test's walk that must reach a wave before its last one, however small the program.
    #[cfg(test)]
    pub(super) fn one_body_waves(&self) -> bool { self.recorder.tears_checkpoint() }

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
        once.get_or_init(|| { u.certify_owner(owner); });
    }

    pub(super) fn next(&self, u: &mut super::Unit, roots: &[u32], wave: usize) -> Result<(Vec<u32>, Vec<u32>, usize), String> {
        let mut walk = self.order();
        walk.discovered.follow_statics(u);
        if roots.is_empty() && walk.discovered.slots.is_empty() && walk.by_size.is_empty() {
            self.recorder.follow_initializers(u, |slot| walk.discovered.add(slot))?;
        }
        let (ids, _) = walk.next(u, roots, wave, &self.inline);
        drop(walk);
        let adopted = self.adopt(u, ids);
        // The caller counts these. The round counts only what it finds itself.
        self.order().enqueue(u, &self.inline);
        // No round runs. A wave of hits alone is packed without one.
        self.publish_calls(u);
        adopted
    }

    /// The `ids` left to build, the adopted ones, and how many discoveries wait. A worker can hold
    /// a front read while it waits for the walk, so the walk is not locked beside the adoption.
    fn adopt(&self, u: &super::Unit, mut ids: Vec<u32>) -> Result<(Vec<u32>, Vec<u32>, usize), String> {
        let (mut found, mut calls) = (Vec::new(), Vec::new());
        let adopted = self.recorder.adopt(u, &mut ids, &mut calls, |slot| found.push(slot))?;
        let mut walk = self.order();
        walk.calls.extend(calls);
        for slot in found { walk.discovered.add(slot); }
        Ok((ids, adopted, walk.by_size.len() + walk.discovered.slots.len()))
    }

    fn order(&self) -> std::sync::MutexGuard<'_, DesktopOrder> {
        self.walk.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn jobs(&self, slots: Vec<u32>, workers: usize, remaining: usize) -> DesktopJobs {
        let walk = self.order();
        let pending = !walk.discovered.slots.is_empty() || !walk.by_size.is_empty();
        DesktopJobs::new(slots, workers, remaining, self.recorder.has_reuse(), pending)
    }

    /// One level of the walk through the prior images, beside the builds. The end of the owner's
    /// turn (`DesktopJobs::serve`) wakes a worker for what this adds.
    fn adopt_ready(&self, u: &super::Unit, jobs: &DesktopJobs, total: &std::sync::atomic::AtomicU64) -> Result<(), String> {
        let room = jobs.tasks().room();
        let ids = {
            let mut walk = self.order();
            walk.discovered.follow_statics(u);
            total.fetch_add(walk.discovered.slots.len() as u64, std::sync::atomic::Ordering::Release);
            walk.next(u, &[], room, &self.inline).0
        };
        let (ids, hits, pending) = self.adopt(u, ids)?;
        let mut tasks = jobs.tasks();
        tasks.slots.extend(ids);
        tasks.hits.extend(hits);
        tasks.adopt |= pending != 0;
        Ok(())
    }

    fn discover(&self, u: &super::Unit, jobs: &DesktopJobs, body: &TargetBaseline, calls: Box<[u32]>,
        total: &std::sync::atomic::AtomicU64, by: Follower) {
        let mut walk = self.walk.lock().unwrap_or_else(|e| e.into_inner());
        walk.calls.push((body.slot, calls));
        #[cfg(test)]
        let left = walk.discovered.statics.len();
        walk.discovered.follow_emitted(u, body, by);
        #[cfg(test)]
        {
            FOLLOWED[by as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            FOLLOWED[2].fetch_add(walk.discovered.statics.len().saturating_sub(left), std::sync::atomic::Ordering::Relaxed);
        }
        jobs.refill(u, &mut walk, &self.inline, total);
        if body.cold { self.cold.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
    }

    /// The callees of a body whose record has to wait: they lead to the round's longest builds.
    fn discover_calls(&self, u: &super::Unit, jobs: &DesktopJobs, body: &TargetBaseline, total: &std::sync::atomic::AtomicU64) {
        if jobs.workers == 1 { return; }
        let mut walk = self.order();
        if walk.discovered.follow_calls(u, body) { jobs.refill(u, &mut walk, &self.inline, total); }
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
            let (mut pinned, mut bytes, mut hits, mut misses, mut evicted, mut tiny) = (0, 0, 0, 0, 0, (0, 0));
            for s in &self.inline.shards {
                let s = s.state.lock().unwrap_or_else(|e| e.into_inner());
                pinned += s.pinned;
                bytes += s.bytes;
                hits += s.hits;
                misses += s.misses;
                evicted += s.evicted;
                tiny = (tiny.0 + s.tiny.hits, tiny.1 + s.tiny.misses);
            }
            let (offered, refused) = self.inline.tiny.counts();
            eprintln!("relax precompile: inline RIR {} MiB ({} MiB pinned), {hits} hits, {misses} misses, {evicted} evictions; tiny {} hits, {} misses, {offered} distinct offers, {refused} refusals", bytes >> 20, pinned >> 20, tiny.0, tiny.1);
        }
        let (inline, templates) = (self.inline, self.templates);
        move || drop((inline, templates))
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
        Ok(Self::source(u, slot, raw, None))
    }

    fn source(u: &super::Unit, slot: u32, raw: Arc<Func>, simple: Option<Arc<InlineBody>>) -> DesktopBody {
        let (scope, policy) = TargetPolicy::desktop(u, slot, &raw, false);
        DesktopBody::Lowered { raw, simple, env: super::aot_opt::baseline_env(u), scope, policy }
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
        let (raw, simple) = match cached {
            Some(kept) => kept,
            None => {
                let raw = unlinked_body(u, slot, super::take_desktop_lowered(u, slot, false, self.gate.as_deref())?);
                // Standalone lowering has no callee attributes. Only rule out
                // bodies even an explicit always-inline call cannot copy.
                self.inline.note_size(slot, &raw, relax_codegen::opt::ATTR_ALWAYS);
                (Arc::new(raw), None)
            }
        };
        Some(Self::source(u, slot, raw, simple))
    }

    fn missing(&self, scope: InlineScope, batch: &mut DesktopBatch) {
        let walk = &mut batch.walk;
        debug_assert!(batch.missing.is_empty());
        let read = super::front_read("precompile inline");
        let u = read.unit_of(&self.front);
        for (index, &mut (id, ref mut body)) in walk.next.iter_mut().enumerate() {
            if !scope.allows(u, id) { *body = None; continue; }
            if body.is_some() || walk.tiny && self.inline.tiny.refused(id) { continue; }
            if let Some((attrs, limit)) = super::aot_precompile_callee_attrs(u, id) {
                batch.missing.push(InlineMiss { index, id, attrs, limit, owner: false, awaits: false, rounds: 0 });
            } else {
                self.inline.refuse(id, walk.tiny);
            }
        }
    }

    /// Make the callees that need no owner. One short of a value the owner makes stays in the
    /// batch, and is made here once the value is there.
    fn make(&self, batch: &mut DesktopBatch) {
        let walk = &mut batch.walk;
        let room = walk.room();
        let off_owner = !owner::is_owner();
        let _want = off_owner.then(super::WantConsts::on);
        for miss in &mut batch.missing { miss.awaits = false; }
        // What another worker makes comes last. The owner never waits for one.
        for wait in [false, off_owner] {
            let mut contended = false;
            batch.missing.retain_mut(|miss| {
                if miss.owner || miss.awaits { return true; }
                let id = miss.id;
                let _claim = match self.inline.claim(id, room, walk.tiny, wait) {
                    Claim::Known(hit) => {
                        walk.next[miss.index].1 = hit;
                        return false;
                    }
                    Claim::Taken => { contended = true; return true; }
                    Claim::Mine(claim) => claim,
                };
                let noted = super::want_notes();
                if let Some(offer) = self.make_front(*miss, room, walk.tiny) {
                    walk.next[miss.index].1 = self.inline.publish(id, offer, walk.tiny, &self.session.options);
                    return false;
                }
                miss.awaits = super::want_notes() != noted && usize::from(miss.rounds) < super::WANT_ROUNDS;
                miss.rounds += 1;
                miss.owner = !miss.awaits;
                true
            });
            if !contended { break; }
        }
    }

    /// A callee lowered here and now. None: it takes the owner.
    fn make_front(&self, miss: InlineMiss, room: usize, tiny: bool) -> Option<Offer> {
        let id = miss.id;
        if tiny && self.inline.tiny.refused(id) { return Some(Offer::Never); }
        self.check(id);
        if !super::prefront_slot_once(&self.front, id) { return None; }
        let read = super::front_read("precompile candidate");
        let u = read.unit_of(&self.front);
        if !u.verdict_clean(id) { return None; }
        let raw = super::take_desktop_lowered(u, id, true, self.gate.as_deref())?;
        Some(self.inline.classify_for(u, id, unlinked_body(u, id, raw), (miss.attrs, miss.limit), room, tiny))
    }

    /// The owner's part of a batch: the callees no worker can lower. Any awaited
    /// constants are drained before `&mut Unit` is borrowed for this call.
    fn take_candidates(&self, u: &mut super::Unit, batch: &mut DesktopBatch) {
        let DesktopBatch { walk, missing, fresh } = batch;
        missing.retain(|&InlineMiss { index: i, id, attrs, limit, owner, .. }| {
            if !owner { return true; }
            if let Some(hit) = self.inline.find(id, walk.room(), walk.tiny) {
                walk.next[i].1 = hit;
                return false;
            }
            if !u.verdict_clean(id) { return false; }
            let Ok(raw) = unlinked_source(u, id) else { return false };
            fresh.push((i, id, self.inline.classify_for(u, id, raw, (attrs, limit), walk.room(), walk.tiny)));
            false
        });
    }

    fn publish_candidates(&self, batch: &mut DesktopBatch) {
        // Simplify, shrink, charge and evict immutable bodies outside the owner.
        for (i, id, offer) in batch.fresh.drain(..) {
            batch.walk.next[i].1 = self.inline.publish(id, offer, batch.walk.tiny, &self.session.options);
        }
    }

    fn snapshot(&self, slot: u32, body: &mut DesktopBody, resume: Option<Box<DesktopBatch>>)
        -> Result<DesktopSnapshot, String> {
        let DesktopBody::Lowered { raw, scope, .. } = body else { return Ok(DesktopSnapshot::Ready(InlineSnap::new())) };
        let mut batch = if let Some(mut batch) = resume {
            self.publish_candidates(&mut batch);
            if !batch.missing.is_empty() {
                self.make(&mut batch);
                if !batch.missing.is_empty() { return Ok(DesktopSnapshot::Missing(batch)); }
            }
            batch.walk.accept(slot);
            *batch
        } else {
            if let Some(fresh) = Arc::get_mut(raw) {
                if cfg!(feature = "makepados") || super::aot_opt::verify_precompile() { fresh.verify()?; }
                if fresh.digest.is_none() { fresh.digest = Some(crate::gate::take(fresh)); }
            }
            if matches!(scope, InlineScope::Off | InlineScope::Cold) { return Ok(DesktopSnapshot::Ready(InlineSnap::new())); }
            DesktopBatch { walk: InlineSnapshot::new(slot, raw, *scope), missing: Vec::new(), fresh: Vec::new() }
        };
        while batch.walk.gather(&self.inline, slot) {
            if batch.walk.needs_fill(*scope) {
                self.missing(*scope, &mut batch);
                self.make(&mut batch);
                if !batch.missing.is_empty() { return Ok(DesktopSnapshot::Missing(Box::new(batch))); }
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
        let retry = matches!(job.work, OnWorker::Prepare(_));
        let (mut body, calls) = match job.work {
            OnWorker::Adopt => return jobs.serve(|| self.adopt_ready(&*up, jobs, total)).map(|()| None),
            OnWorker::Serve(mut request) => return jobs.serve(|| -> Result<Option<bool>, String> {
                let (mut i, mut id) = (index, slot);
                loop {
                    let ready = match request {
                        OnOwner::Lower => OnWorker::Compile(Box::new(Self::lower(&mut *up, id).map_err(|why| error(id, why))?), None),
                        OnOwner::Values(attempt) => {
                            super::const_drain_front(&self.front);
                            if attempt < super::WANT_ROUNDS { OnWorker::Front(attempt) }
                            else { OnWorker::Compile(Box::new(Self::lower(&mut *up, id).map_err(|why| error(id, why))?), None) }
                        }
                        OnOwner::Candidates(body, mut batch) => {
                            if batch.missing.iter().any(|miss| miss.awaits) {
                                super::const_drain_front(&self.front);
                            }
                            self.take_candidates(&mut *up, &mut batch);
                            OnWorker::Compile(body, Some(batch))
                        }
                        OnOwner::Capture(body) => {
                            if self.gate.as_ref().is_some_and(|gate| !gate.current(&*up)) {
                                return Err("precompile collection changed during capture".into());
                            }
                            let (body, calls) = *body;
                            self.discover(&*up, jobs, &body, calls, total, Follower::Owner);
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
                    let draining = tasks.next == tasks.slots.len() && tasks.ready.len() < jobs.workers;
                    if tasks.serving == 1 && (draining || !tasks.pending.is_empty()) && !owner::request_waiting() {
                        if let Some(next) = tasks.request() {
                            (i, request) = next;
                            id = tasks.slots[i];
                            jobs.wake_one(&tasks);
                            continue;
                        }
                    }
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
                    DesktopSnapshot::Missing(batch) => {
                        jobs.tasks().pending.push_front((index, OnOwner::Candidates(Box::new(work), batch)));
                        return Ok(None);
                    }
                };
                let _cost = relax_codegen::fncost::Record::new(slot, 1, "O3");
                let start = std::time::Instant::now();
                let body = match work {
                    // This ABI tail jump is the final body of the foreign slot.
                    DesktopBody::Foreign(jump) => jump,
                    DesktopBody::Lowered { raw, simple, env, policy, .. } => {
                        let site = self.templates.as_ref().and_then(|_| {
                            let read = super::front_read("precompile template");
                            Site::new(read.unit_of(&self.front), slot, &raw, policy, env.sym_class, offered(&snap))
                        });
                        let kept = self.templates.as_ref().zip(site.as_ref());
                        let twin = kept.zip(raw.digest.as_ref()).and_then(|((t, site), own)| t.take(site, own, |id| copied_digest(&snap, id)));
                        if let Some(twin) = twin {
                            relax_codegen::fncost::name(slot, raw.name());
                            twin
                        } else {
                            let body = self.optimize(slot, raw, simple.as_deref(), policy, &snap, &env).map_err(fail)?;
                            if let Some((t, site)) = kept { t.keep(site, &body); }
                            body
                        }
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
                    {
                        let mut tasks = jobs.tasks();
                        tasks.prepared();
                        jobs.wake_one(&tasks);
                    }
                    self.discover(u, jobs, &body, calls, total, Follower::Worker);
                    let aux = u.aux;
                    drop(read);
                    encode.finish_front(body, aux, &outputs[first + index]).map_err(fail)?;
                    return self.encoded(outputs, index).map_err(fail);
                }
                FrontRecord::Busy => {
                    if !retry { self.discover_calls(u, jobs, &body, total); }
                    jobs.tasks().contended.push_back((index, Box::new((body, calls))));
                    return Ok(None);
                }
                FrontRecord::Owner => if !retry { self.discover_calls(u, jobs, &body, total); },
            }
        }
        jobs.tasks().pending.push_back((index, OnOwner::Capture(Box::new((body, calls)))));
        Ok(None)
    }

    fn optimize(&self, slot: u32, raw: Arc<Func>, simple: Option<&InlineBody>, policy: TargetPolicy, snap: &InlineSnap, env: &host_isa::Env) -> Result<TargetBaseline, String> {
        // Only the optimizer and emitter use scratch. Snapshots,
        // the inline cache and the packed output outlive this job.
        let _arena = crate::zone_alloc::job("O3Baseline", self.session.runtime.burst_arena);
        let options = &self.session.options;
        TargetBaseline::build(options, slot, raw, simple, policy, snap, |cg| emit_host(options, cg, env, |base, compiled| {
            let read = super::front_read("precompile dump");
            let u = read.unit_of(&self.front);
            super::aot_opt::dump_o3(base, "pre", cg, compiled, &|pos| u.pos_str(rir::pos_file(pos), pos as u32));
        })).map_err(|why| crate::zone_alloc::copy_out(|| why.clone()))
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
        let keep_front = !flush && memory_to_spare(crate::memstat::resident(), super::aot_opt::precompile_headroom(),
            crate::stack::physical_memory() as u64);
        // Release optimizer scratch on the joined workers before allocating
        // the next set of journal and compression buffers.
        crate::pool::retire_idle();
        crate::pool::scope(|scope| {
            scope.spawn(|| self.inline.finish_wave(flush, keep_front));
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

fn offered(snap: &InlineSnap) -> impl Iterator<Item = Offered<'_>> + Clone {
    snap.iter().map(|(slot, f, attrs)| Offered { slot: *slot, attrs: *attrs, body: &f.body, layout: *f.layout.get_or_init(|| layout_of(&f.body)) })
}

/// The source digest of the body offered for `slot`.
fn copied_digest(snap: &InlineSnap, slot: u32) -> Option<&Arc<rir::BodyDigest>> {
    snap.iter().find(|x| x.0 == slot)?.1.body.digest.as_ref()
}

// Only immutable, address-free inputs cross into the optimization pool.
struct Work {
    slot: u32,
    raw: Arc<Func>,
    policy: TargetPolicy,
    snap: InlineSnap,
    classes: crate::fxhash::HashMap<u32, SymClass>,
}

impl Work {
    fn take(u: &super::Unit, slot: u32, raw: Arc<Func>, snap: InlineSnap) -> Result<Self, String> {
        let mut classes = crate::fxhash::HashMap::default();
        // Inline copies add references that the root's own lowering cannot
        // see. Classify them before leaving u.
        for digest in std::iter::once(&raw.digest).chain(snap.iter().map(|(_, f, _)| &f.body.digest)) {
            let syms = &digest.as_ref().ok_or("missing source digest")?.syms;
            for id in syms.iter().copied() {
                classes.insert(id, crate::syms::class_of(u.syms.kind_ref(id).ok_or("unclassified source symbol")?));
            }
        }
        let policy = TargetPolicy::new(u, slot, super::skip_cold_o3(u, slot), true, None);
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
        std::fs::create_dir_all(dir).unwrap();
        // Keep the boot file present through check_for_cache's edit detection.
        let path = dir.join("graph.rs");
        std::fs::write(&path, source).unwrap();
        self.test_load(|_| {}, |prog, cfg| {
            prog.load_crate("pool_graph", path.to_str().unwrap(), 2021, cfg(&[]), vec![]).unwrap();
        })
    }

    /// Each crate is `dir`'s file of its name. The last one is the app's.
    #[cfg(test)]
    pub(crate) fn test_crates(self, dir: &std::path::Path, crates: &[TestCrate], options: impl FnOnce(&mut Options)) -> crate::serve::Session {
        std::fs::create_dir_all(dir).unwrap();
        self.test_load(options, |prog, cfg| {
            for krate in crates {
                let path = dir.join(krate.name).with_extension("rs");
                std::fs::write(&path, krate.text).unwrap();
                let deps = krate.deps.iter().map(|&k| (prog.crates[k as usize].name, k)).collect();
                prog.load_crate(krate.name, path.to_str().unwrap(), 2021, cfg(krate.features), deps).unwrap();
            }
            prog.resolve_imports();
            assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        })
    }

    #[cfg(test)]
    fn test_load(self, options: impl FnOnce(&mut Options),
        load: impl FnOnce(&mut crate::program::Program, &dyn Fn(&[&str]) -> crate::cfg::CfgSet)) -> crate::serve::Session {
        let (prog, tcx) = self.test_program(options, load);
        let root = prog.crates.len() as u32 - 1;
        let mut loaded = self.snapshot_session(prog, tcx, 0, root).unwrap();
        loaded.unit.retired = true;
        loaded
    }

    #[cfg(test)]
    fn test_program(self, options: impl FnOnce(&mut Options),
        load: impl FnOnce(&mut crate::program::Program, &dyn Fn(&[&str]) -> crate::cfg::CfgSet)) -> (crate::program::Program, crate::tcx::Tcx) {
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.live = false;
        self.configure(&mut session.options);
        options(&mut session.options);
        let session = std::sync::Arc::new(session);
        let mut prog = crate::program::Program::new(&session);
        load(&mut prog, &|features| crate::cfg::CfgSet::host(&session, &features.iter().map(|f| f.to_string()).collect::<Vec<_>>()));
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        (prog, tcx)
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
    /// graph, whose crates `facts` describes. The private lowering Unit is
    /// never used to enter an application.
    pub fn prepare_target_pool(self, session: &mut crate::serve::Session, facts: &crate::codedb::GraphFacts, scratch: std::path::PathBuf,
        seal: AppSeal, symbols: &BTreeSet<String>, optional: &[&str]) -> Result<TargetPool, String> {
        self.check_partition(&seal)?;
        if facts.root != session.root { return Err("crate facts of another root".into()); }
        self.check_unit(&mut session.unit)?;
        session.check_for_cache()?;
        self.record_program(&mut session.unit, facts, scratch, seal, symbols, optional, &mut WalkPace {
            class: Class::Program, workers: makepad_cpu_budget::pool_cores() as usize, pause: &mut || Ok(()), progress: &mut |_, _| {} })
    }

    /// As [`Self::prepare_target_pool`], beside a program that runs, at `pace`. `u` is an auxiliary
    /// Unit ([`super::Unit::new_aux`]) of a program that passed its checks. Only the walk uses it, and the
    /// caller retires it, also after an error or a cancelled request's unwind. The running program's Unit
    /// and the settings of the process stay as they are, and no code is installed.
    #[allow(clippy::too_many_arguments)]
    pub fn record_aux_o3(self, u: &mut super::Unit, facts: &crate::codedb::GraphFacts, scratch: std::path::PathBuf,
        seal: AppSeal, symbols: &BTreeSet<String>, optional: &[&str], pace: &mut WalkPace<'_>) -> Result<TargetPool, String> {
        self.check_partition(&seal)?;
        if !u.aux { return Err("a recording beside a program needs an auxiliary unit".into()); }
        if facts.root as usize >= u.prog.crates.len() { return Err("crate facts of another root".into()); }
        self.check_unit(u)?;
        if let Some(why) = u.prog.errors.iter().chain(&u.tcx.errors).next() { return Err(why.clone()); }
        // The process's root crate is the running program's, and an auxiliary Unit links no allocator by itself.
        u.aot_root_crate = Some(facts.root);
        let mut pool = self.record_program(u, facts, scratch, seal, symbols, optional, pace)?;
        pool.mark_prewarmed();
        Ok(pool)
    }

    #[allow(clippy::too_many_arguments)]
    fn record_program(self, u: &mut super::Unit, facts: &crate::codedb::GraphFacts, scratch: std::path::PathBuf,
        seal: AppSeal, symbols: &BTreeSet<String>, optional: &[&str], pace: &mut WalkPace<'_>) -> Result<TargetPool, String> {
        use crate::cache::{Cache, Mode, OpenFrom};
        let mut walk = ProgramWalk::default();
        let entries = self.walk_program(u, facts.root, &mut walk, pace)?;
        let inline = InlineRirCache::new(RESIDENT_INLINE_BYTES);
        let mut bodies = self.walk_bodies(u, &mut walk, 0, &inline, pace)?;
        let mut from = OpenFrom::of(u);
        if u.aux {
            // (it has no tiers and links no allocator for itself, but what it records is the app's)
            from.tier1 = super::Tier1Cfg::from_options(&u.prog.session.options).is_some();
            from.global_allocator = u.global_allocator_static();
        }
        let mut cache = Cache::open_from(&from, Mode::ReadOnly, scratch, None)?;
        // Lowering can read a file or variable no parse did. Measure after the walk.
        let recipe = crate::codedb::AppRecipe::of_program(&u.prog, facts).map_err(|e| format!("pool crate inputs: {e:?}"))?;
        let recorder = pace.owner(|| cache.target_capture(u, self, seal, symbols, optional, Some(&recipe)))?;
        loop {
            // The baseline recorder only accepts O3. Give cold bodies the
            // desktop encoder's first-tier verdict, using the same dictionary.
            let (mut cold, mut refused) = (Vec::new(), Vec::new());
            let mut ready = bodies.into_iter();
            while ready.len() != 0 {
                let n = pace.width();
                pace.owner(|| {
                    for item in ready.by_ref().take(n) {
                        if item.body.cold {
                            cold.push(item.body);
                        } else if let Err(why) = cache.capture_target_baseline(u, &recorder, &item.body) {
                            refused.push(why);
                        }
                    }
                    Ok(())
                })?;
            }
            if !refused.is_empty() { return Err(refused.join("\n")); }
            if !cold.is_empty() {
                let mut outputs = Vec::with_capacity(cold.len());
                let mut cold = cold.into_iter();
                while cold.len() != 0 {
                    let n = pace.width();
                    let (returned, done) = pace.owner(|| {
                        let previous = u.cache.replace(Box::new(crate::cache::CacheCell::new(cache)));
                        let done = cold.by_ref().take(n).try_for_each(|body| {
                            let output = UnlinkedOutput::default();
                            recorder.prepare_unlinked(u, body, false)?.finish(&output)?;
                            outputs.push(output);
                            Ok::<_, String>(())
                        });
                        Ok((std::mem::replace(&mut u.cache, previous).unwrap().into_inner(), done))
                    })?;
                    cache = returned;
                    done?;
                }
                recorder.pack_wave(u, &[], &mut outputs, false)?;
            }
            let image = pace.owner(|| recorder.finish(u, entries.main, entries.lang, &entries.ctors, &[]))?;
            let missing = recorder.unbuilt_targets(&image)?;
            if missing.is_empty() {
                // A later wave must not have read an input its crate's revision lacks.
                recipe.certify(&u.prog).map_err(|e| format!("pool crate inputs changed: {e:?}"))?;
                return Ok(image);
            }
            drop(image);
            // Initializers and proof dependencies can name functions with no
            // surviving machine relocation. A child needs every binding ready.
            let start = walk.slots.len();
            for slot in missing { walk.add(slot); }
            if start == walk.slots.len() { return Err("unresolved target bindings".into()); }
            bodies = self.walk_bodies(u, &mut walk, start, &inline, pace)?;
        }
    }

    fn walk_program(self, u: &mut super::Unit, root: u32, walk: &mut ProgramWalk, pace: &mut WalkPace<'_>)
        -> Result<super::BootSlots, String> {
        pace.owner(|| {
            let def = crate::run::find_main(&u.prog, root).ok_or("root has no main function")?;
            let id = u.new_pool_slots(&["main"], &NeverCancel)?;
            if !u.name_slot_as(id, super::FnKey::Inst(def, Vec::new()), None) {
                return Err("ambiguous pool entry".into());
            }
            Ok(())
        })?;
        let entries = pace.owner(|| super::BootSlots::resolve(u, root))?;
        for id in entries.ctors.iter().copied().chain(entries.lang).chain([entries.main]) { walk.add(id); }
        Ok(entries)
    }

    fn walk_bodies(self, u: &mut super::Unit, walk: &mut ProgramWalk, offset: usize, inline: &InlineRirCache, pace: &mut WalkPace<'_>)
        -> Result<Vec<TargetCompiledSlot>, String> {
        let session = u.prog.session.clone();
        let width = pace.width();
        let mut bodies = Vec::new();
        while offset + bodies.len() < walk.slots.len() {
            let start = offset + bodies.len();
            let end = walk.slots.len().min(start.saturating_add(width));
            let work = pace.owner(|| {
                walk.slots[start..end].iter().map(|&id| {
                    let f = &u.fns[id as usize];
                    if let super::FnKey::Inst(d, _) = *f.key() {
                        if u.prog.def(d).kind == crate::program::DefKind::ForeignFn {
                            return self.foreign(u, id, d).map(TargetJob::Foreign);
                        }
                    }
                    self.work(u, id, inline).map(TargetJob::Lowered).map_err(|why|
                        format!("target slot {id} {}: {why} {:?} {:?}", u.fns[id as usize].name(), u.errors.first(), u.tcx.errors.first()))
                }).collect::<Result<Vec<_>, _>>()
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
            pace.owner(|| {
                for body in &batch {
                    walk.follow_resident(u, &body.body);
                }
                Ok(())
            })?;
            bodies.extend(batch);
            (pace.progress)(offset + bodies.len(), walk.slots.len());
        }
        if u.fns.iter().any(|f| f.is_compiled()) { return Err("target walk installed executable code".into()); }
        Ok(bodies)
    }

    /// Has the fresh Unit `u` lower for this target only.
    fn check_unit(self, u: &mut super::Unit) -> Result<(), String> {
        self.validate(&u.prog.session.options)?;
        if u.cache.is_some() || u.fns.iter().any(|f| f.is_compiled()) || u.aot_target || u.web_target {
            return Err("target cache generation requires a fresh check session".into());
        }
        u.cache_target_only = true;
        Ok(())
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
        // A slab holds no offset into the receiver's fixed reserve (`slab_tls_for`).
        if !options.opt.iter().any(|s| s == "-statictls") { options.opt.push("-statictls".into()); }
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
                    if super::aot_opt::verify_precompile() { raw.verify()?; }
                    walk.follow_lowered(u, &crate::gate::take(&raw));
                }
                return Err(reason);
            }
        });
        Ok(raw)
    }

    fn work(self, u: &mut super::Unit, slot: u32, inline: &InlineRirCache) -> Result<Work, String> {
        let raw = match inline.source(slot) {
            Some((raw, _)) => raw,
            None => Arc::new(self.lower_body(u, slot, None)?),
        };
        let scope = InlineScope::caller(u, slot, &raw, false, false, None);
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
                *body = inline.insert(*id, None);
            }
        });
        Work::take(u, slot, raw, snap)
    }

    fn optimize(self, opts: &Options, work: Work) -> Result<TargetBaseline, String> {
        let Work { slot, raw, policy, snap, classes } = work;
        TargetBaseline::build(opts, slot, raw, None, policy, &snap, |cg| {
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
        if func.blocks.is_empty() || func.plain_calls() || func.naked() || (func.baseline() && !pool) || !func.aux().pending.is_empty() || func.vregs.iter().any(|v| v.cls() == rir::Cls::V256) || func.vregs.iter().any(|v| v.cls() == rir::Cls::V512) {
            return Err(format!("{} is not a complete native JIT function", func.name()));
        }
        if super::aot_opt::verify_precompile() { func.verify()?; }
        let conv = match self {
            Self::Arm64Llsc | Self::Arm64Lse => CConv::Aapcs64,
            Self::X86_64 => CConv::SysV64,
        };
        let mut f = Cow::Borrowed(func);
        let normalize = |sig: &rir::CSig| match sig.conv {
            CConv::Host => Ok(true),
            c if c == conv => Ok(false),
            c => Err(format!("{} uses incompatible C ABI {c:?} for {}", func.name(), self.tag())),
        };
        if let Some(sig) = &func.aux().cabi {
            if normalize(sig)? { f.to_mut().aux_mut().cabi.as_mut().unwrap().conv = conv; }
        }
        let mut addresses = Vec::new();
        let mut tls_block = false;
        let mut tls_fixed = false;
        for (bi, b) in func.blocks.iter().enumerate() {
            if b.pos().len() != b.insts.len() { return Err(format!("{} has incomplete source positions", func.name())); }
            for (ii, inst) in b.insts.iter().enumerate() {
                match inst {
                    _ if let Some(CallRef { callee: Callee::Host(s) | Callee::CHost(s, _), .. }) = func.ops.as_call(inst) && classify(s) == Some(SymClass::Domain) =>
                        return Err(format!("{} calls a domain offset", func.name())),
                    _ if let Some(CallRef { callee: Callee::CHost(_, sig) | Callee::CFn(_, sig) | Callee::CIndirect(_, sig), .. }) = func.ops.as_call(inst) => {
                        if normalize(func.ops.csig(sig))? {
                            let f = f.to_mut();
                            f.ops.edit_csig(&mut *f.blocks.at_mut(bi).inst_mut(ii), |s| { s.conv = conv; Ok::<(), String>(()) })?;
                        }
                    }
                    Inst::Addr(_, s) => {
                        let Some(class) = classify(*s) else {
                            return Err(format!("{} needs target address classification for {:?}", func.name(), s));
                        };
                        if s.id as usize >= crate::syms::SYM_CAP {
                            return Err(format!("{} has an unsupported target address {s:?}", func.name()));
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
                            return Err(format!("{} needs a target TLS offset for {s:?}", func.name()));
                        }
                        tls_block |= !fixed;
                        tls_fixed |= fixed;
                    }
                    _ if let Some(CallRef { callee: Callee::Asm(a), args, rets, .. }) = func.ops.as_call(inst) && func.digest.is_some() && func.ops.asm(a).is_opaque_barrier(func, args, rets) => {}
                    _ if let Some(CallRef { callee: Callee::Asm(a), args, .. }) = func.ops.as_call(inst) && func.digest.is_some() && audited_leaf(func.ops.asm(a), args, self.check_target()) => {}
                    _ if snapshot && func.digest.is_some() && target_instruction(func, inst, self.check_target()) => {}
                    _ if matches!(func.ops.as_call(inst), Some(CallRef { callee: Callee::Asm(_) | Callee::Part(_), .. })) =>
                        return Err(format!("{} requires device-local emission", func.name())),
                    Inst::Coverage(..) | Inst::FpEnv(..) | Inst::Cpuid(..) | Inst::Xgetbv(..) =>
                        return Err(format!("{} requires device-local emission", func.name())),
                    _ => {}
                }
            }
        }
        tls_block |= addresses.iter().any(|&(_, class)| class == SymClass::Domain);
        let freq = (!f.baseline() && f.blocks.len() > 1 && !options.no_block_freq).then(|| super::inline_structural_freqs(&f));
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
                        return Err(format!("{} has inconsistent classes for symbol {id}", func.name()));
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
            return Err(format!("{} bypasses immutable target dispatch", f.name()));
        }
        let split = rir::split_unwind_info(&c.code);
        if split.host.is_none() || split.part.is_some() || !c.part_calls.is_empty() || c.text_len == 0 || c.text_len as usize > split.code_len {
            return Err(format!("{} needs one native function with an unwind trailer", f.name()));
        }
        for r in &c.relocs {
            match r.target {
                Reloc::TlsKey if tls_block && r.kind == if *self == Self::X86_64 { RelocKind::Imm32 } else { RelocKind::Pool64 } => {}
                Reloc::TlsSlow if tls_block && r.kind == if *self == Self::X86_64 { RelocKind::X64Branch32 } else { RelocKind::A64Branch26 } => {}
                Reloc::Value(_) | Reloc::TlsKey | Reloc::TlsSlow =>
                    return Err(format!("{} has a device-local relocation", f.name())),
                _ => {}
            }
            if r.kind == RelocKind::Pool64 {
                let at = r.at as usize;
                if c.code[..split.code_len].get(at..at + 8) != Some(&[0; 8][..]) {
                    return Err(format!("{} has a bound or invalid pool word", f.name()));
                }
            }
        }
        // Match native::compile_freq. Both the inline stack and symbol dependencies
        // travel with the code when a cache row is loaded by a different process.
        c.relocs.extend(f.aux().notes.iter().map(|&s| RelocAt { at: 0, kind: RelocKind::Note, target: Reloc::Sym(s) }));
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
                host: &host, facts: &*facts, callbacks: &[], workers: 1, cancel: &NeverCancel, slabs: None };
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
            raw.blocks.at_mut(0).set_insts(vec![Inst::Iconst(v, 1); 798], 0);
            raw.blocks[0].term = Term::Ret0;
            let cold = |slot, raw: &Func| InlineScope::caller(&u, slot, raw, true, crate::jit::is_full(&u, slot), None) == InlineScope::Cold;
            assert!(!cold(ids[0], &raw));
            raw.blocks.at_mut(0).push(Inst::Iconst(v, 2), 0);
            assert!(cold(ids[0], &raw));
            assert!(InlineScope::caller(&u, ids[0], &raw, false, false, None) != InlineScope::Cold);
            for &id in &ids[1..] { assert!(!cold(id, &raw)); }
            raw.blocks[0].term = Term::Jump(0);
            assert!(!cold(ids[0], &raw));
        });
    }

    /// Folding leaves the block of `if false { read a static }` in place. The emitter must not set
    /// up its thread-local access: no code would use it. (`if true` keeps the read and its access.)
    #[test]
    fn a_cold_body_drops_the_static_read_of_a_dead_block() {
        let raw = |taken: bool| {
            let mut raw = Func::new("cold".into(), 1);
            let (cond, p) = (raw.vreg(Cls::I), raw.vreg(Cls::I));
            raw.set_rets([Cls::I]);
            for _ in 0..3 { raw.block(); }
            raw.blocks.at_mut(0).set_insts(vec![Inst::Iconst(cond, taken as i64)], 0);
            raw.blocks[0].term = Term::Branch(cond, 1, 2);
            raw.blocks.at_mut(1).set_insts(vec![Inst::Addr(p, Sym::new(5))], 0);
            raw.blocks[1].term = Term::Ret1(p);
            raw.blocks[2].term = Term::Ret1(cond);
            Arc::new(raw)
        };
        // the desktop's emit, by the host's quick emitter
        let (opts, classes) = (Options::default(), [SymClass::Domain as u8; 6]);
        for taken in [false, true] {
            let policy = TargetPolicy { cold: true, ..PLAIN };
            let env = host_isa::Env { sym_class: classes.as_ptr() as u64, ..host_isa::Env::standalone(true) };
            let body = TargetBaseline::build(&opts, 0, raw(taken), None, policy, &[], |f| {
                assert!(f.baseline());
                relax_codegen::native::compile_freq(&opts, f, &env, None)
            }).unwrap();
            let tls = body.compiled.relocs.iter().any(|r| matches!(r.target, Reloc::TlsKey | Reloc::TlsSlow));
            assert_eq!(tls, taken, "{:?}", body.compiled.relocs);
        }
    }

    /// A caller of `slots[0]` (offered: `offer`), `slots[1]` and `slots[2]` that names the data `syms`.
    fn caller(slots: [u32; 3], syms: [u32; 2]) -> Func {
        let mut f = Func::new("caller".into(), 1);
        let v: Vec<_> = (0..7).map(|_| f.vreg(Cls::I)).collect();
        f.params.push(v[0].into());
        f.push_ret(Cls::I);
        f.block();
        let calls = [f.ops.call(Callee::Fn(slots[0]), [v[0]], [v[2]]), f.ops.call(Callee::Fn(slots[1]), [v[1], v[2]], [v[4]]),
            f.ops.call(Callee::Fn(slots[2]), [v[3], v[5], v[4]], [v[6]])];
        let [first, second, third] = calls;
        let insts = [first, Inst::Addr(v[1], Sym { id: syms[0], off: 8 }), second, Inst::Addr(v[3], Sym::new(syms[1])), Inst::FnAddr(v[5], slots[1]), third];
        for (k, i) in insts.into_iter().enumerate() { f.blocks.at_mut(0).push(i, 1 << 32 | (k as u64 + 1)); }
        f.blocks[0].term = Term::Ret1(v[6]);
        f.blocks.set_term_pos(0, 1 << 32 | 9);
        f
    }

    fn digested(mut f: Func) -> Arc<Func> {
        f.digest = Some(crate::gate::take(&f));
        Arc::new(f)
    }

    /// What a caller copies: it names a datum and calls a function nobody offers.
    fn offer_of(slot: u32, calls: u32, sym: u32) -> (u32, Arc<InlineBody>, u8) {
        let mut f = Func::new("callee".into(), 1);
        let (p, a, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(p.into());
        f.push_ret(Cls::I);
        f.block();
        let call = f.ops.call(Callee::Fn(calls), [a, p], [r]);
        f.blocks.at_mut(0).push(Inst::Addr(a, Sym::new(sym)), 1 << 32 | 20);
        f.blocks.at_mut(0).push(call, 1 << 32 | 21);
        f.blocks[0].term = Term::Ret1(r);
        (slot, Arc::new(InlineBody::new(digested(f))), relax_codegen::opt::ATTR_HINT)
    }

    const PLAIN: TargetPolicy = TargetPolicy { cold: false, fast_baseline: false, marked: false, straight: None };

    fn site(slot: u32, f: &Func, policy: TargetPolicy, snap: &InlineSnap, kind: impl Fn(u32) -> (u8, u32)) -> Option<Site> {
        Site::of(slot, f, policy, 0, offered(snap), |id| Some(kind(id)))
    }

    fn built(slot: u32, f: &Arc<Func>, policy: TargetPolicy, snap: &InlineSnap) -> TargetBaseline {
        let (opts, classes) = (Options::default(), [SymClass::Near as u8; 64]);
        let env = host_isa::Env { sym_class: classes.as_ptr() as u64, ..host_isa::Env::standalone(true) };
        TargetBaseline::build(&opts, slot, f.clone(), None, policy, snap, |cg| relax_codegen::native::compile_freq(&opts, cg, &env, None)).unwrap()
    }

    fn assert_same_build(a: &TargetBaseline, b: &TargetBaseline) {
        let (c, d) = (&a.compiled, &b.compiled);
        assert!(c.code == d.code && c.pc_map == d.pc_map, "code or line table");
        assert_eq!(c.relocs, d.relocs);
        assert_eq!((c.used_features, c.frame_size, c.text_len, c.alloc_sig), (d.used_features, d.frame_size, d.text_len, d.alloc_sig));
        assert_eq!((a.slot, a.cold, a.bare, &a.inlined, &a.nounwind), (b.slot, b.cold, b.bare, &b.inlined, &b.nounwind));
        assert_eq!(format!("{:?}", a.digest), format!("{:?}", b.digest));
    }

    /// A twin gets the code of the first build, and its own functions, data, certificate and digests.
    #[test]
    fn a_template_binds_to_the_functions_and_data_of_its_twin() {
        for cold in [false, true] {
            let policy = TargetPolicy { cold, ..PLAIN };
            let snap = |slot, calls, sym| if cold { InlineSnap::new() } else { vec![offer_of(slot, calls, sym)] };
            let (one, one_snap) = (digested(caller([20, 21, 22], [30, 31])), snap(20, 23, 32));
            // the twin's ids run the other way: its sorted lists have another order
            let (two, two_snap) = (digested(caller([44, 43, 42], [53, 52])), snap(44, 41, 51));
            let (a, b) = (site(10, &one, policy, &one_snap, |_| (1, 0)).unwrap(), site(45, &two, policy, &two_snap, |_| (1, 0)).unwrap());
            assert_eq!(a.key(), b.key());
            let templates = Templates::new(DESKTOP_TEMPLATE_BYTES);
            let take = |s: &Site, f: &Arc<Func>, snap: &InlineSnap| templates.take(s, f.digest.as_ref().unwrap(), |id| copied_digest(snap, id));
            assert!(take(&b, &two, &two_snap).is_none());
            let (first, second) = (built(10, &one, policy, &one_snap), built(45, &two, policy, &two_snap));
            assert_eq!(first.inlined.len(), !cold as usize);
            templates.keep(&a, &first);
            let twin = take(&b, &two, &two_snap).unwrap();
            assert_same_build(&twin, &second);
            assert_same_build(&take(&a, &one, &one_snap).unwrap(), &first);
            assert!(twin.compiled.code == first.compiled.code && twin.compiled.relocs != first.compiled.relocs);
            assert!(twin.compiled.relocs.iter().all(|r| match r.target {
                Reloc::Sym(s) => (51..=53).contains(&s.id),
                Reloc::Call(s) | Reloc::Body(s) | Reloc::Thunk(s) | Reloc::Slot(s) => (41..=44).contains(&s),
                _ => true,
            }), "{:?}", twin.compiled.relocs);
        }
    }

    /// Whatever could change the code, its line table or its certificate keeps two bodies apart.
    #[test]
    fn a_template_serves_only_equal_bodies() {
        let data = |_: u32| (1u8, 0u32);
        let offers = || vec![offer_of(20, 23, 32)];
        let base = || caller([20, 21, 22], [30, 31]);
        let key = |f: Func| site(10, &digested(f), PLAIN, &offers(), data).unwrap().key();
        let same = key(base());
        assert_eq!(same, key(base()));
        let edited = |edit: &dyn Fn(&mut Func)| { let mut f = base(); edit(&mut f); key(f) };
        let sig = |unwinds| rir::CSig { conv: CConv::Host, args: vec![], ret: None, n_fixed: 0, ret_narrow: None, unwinds, math: false };
        let foreign = |unwinds: bool| edited(&move |f| {
            let sig = f.ops.new_csig(sig(unwinds));
            let call = f.ops.call(Callee::CFn(21, sig), [], []);
            f.blocks.at_mut(0).push(call, 0);
        });
        let all = [same,
            // one function where the other calls two, and the caller itself
            key(caller([20, 21, 21], [30, 31])), key(caller([20, 21, 20], [30, 31])), key(caller([20, 21, 10], [30, 31])),
            key(caller([20, 21, 23], [30, 31])), key(caller([20, 21, 22], [30, 30])), key(caller([20, 21, 22], [32, 31])),
            foreign(false), foreign(true),
            edited(&|f| { let mut b = f.blocks.at_mut(0); let mut i = b.insts()[2].clone(); f.ops.set_call_flags(&mut i, rir::CALL_SRET); b.set(2, i); }),
            edited(&|f| f.blocks.at_mut(0).set(1, Inst::Addr(rir::VReg(1), Sym { id: 30, off: 16 }))),
            edited(&|f| { let p = f.params[0].vreg; f.set_sret(Some(p)); }),
            edited(&|f| { let p = f.params[0].vreg; f.mark(p, rir::NOALIAS); }),
            edited(&|f| { let v = f.vreg(Cls::I); f.params.push(v.into()); }),
            edited(&|f| f.push_ret(Cls::I)),
            edited(&|f| { f.slot(8, 8); }), edited(&|f| { f.slot(8, 16); }),
            edited(&|f| f.blocks.set_term_pos(0, 1 << 32 | 10)),
            edited(&|f| f.used_features |= rir::IrFeature::TailCall.bit()),
            edited(&|f| f.file = 2),
            edited(&|f| f.set_full(true)), edited(&|f| f.set_baseline(true)),
        ];
        let one = digested(base());
        let with = |policy: TargetPolicy, snap: InlineSnap, kind: &dyn Fn(u32) -> (u8, u32)| site(10, &one, policy, &snap, kind).unwrap().key();
        let (slot, body, attrs) = offer_of(20, 23, 32);
        let moved = { let mut f = body.body.thaw(); f.blocks.set_term_pos(0, 7); InlineBody::new(Arc::new(f)) };
        let more = [
            with(TargetPolicy { cold: true, ..PLAIN }, offers(), &data), with(TargetPolicy { marked: true, ..PLAIN }, offers(), &data),
            with(TargetPolicy { straight: Some(5), ..PLAIN }, offers(), &data),
            with(TargetPolicy { fast_baseline: true, straight: Some(5), ..PLAIN }, offers(), &data),
            // nothing offered, other attributes, another line table, a callee the caller calls too
            with(PLAIN, vec![], &data), with(PLAIN, vec![(slot, body.clone(), attrs | relax_codegen::opt::ATTR_ALWAYS)], &data),
            with(PLAIN, vec![(slot, Arc::new(moved), attrs)], &data), with(PLAIN, vec![offer_of(20, 21, 32)], &data),
            // a static, and a runtime symbol and another one
            with(PLAIN, offers(), &|id| if id == 30 { (2, 0) } else { (1, 0) }), with(PLAIN, offers(), &|id| if id == 30 { (0, 30) } else { (1, 0) }),
            with(PLAIN, offers(), &|id| if id == 30 { (0, 33) } else { (1, 0) }),
        ];
        let keys: BTreeSet<_> = all.iter().chain(&more).collect();
        assert_eq!(keys.len(), all.len() + more.len());
        // how the back end encodes a symbol
        let classed = |class: SymClass| {
            let mut classes = [SymClass::Near as u8; 64];
            classes[30] = class as u8;
            Site::of(10, &one, (false, false, None::<u32>), classes.as_ptr() as u64, offered(&offers()), |id| Some(data(id))).unwrap().key()
        };
        let classes: BTreeSet<_> = [SymClass::Near, SymClass::Far, SymClass::Imm, SymClass::Domain].map(classed).into();
        assert_eq!(classes.len(), 4);
        // the inliner knows a function by name where a body has a numeric hint
        let offered_as = |name: &str, hints| {
            let mut f = body.body.thaw();
            f.name = Some(name.into());
            let mut caller = base();
            caller.aux_mut().hints = hints;
            site(10, &digested(caller), PLAIN, &vec![(slot, Arc::new(InlineBody::new(Arc::new(f))), attrs)], data).unwrap().key()
        };
        let (none, fast) = (relax_base::hints::RelaxHints::NONE, relax_base::hints::RelaxHints::SIMD_FAST);
        assert_eq!(offered_as("a", none), offered_as("b", none));
        assert_ne!(offered_as("a", fast), offered_as("b", fast));
        // no digest, or facts of one callee by its slot
        assert!(site(10, &base(), PLAIN, &offers(), data).is_none());
        let mut f = base();
        f.aux_mut().nocapture.push((Callee::Fn(21), 0, false, None));
        assert!(site(10, &digested(f), PLAIN, &offers(), data).is_none());
        // copies already in the body, by their slots or their digests
        for by_slot in [true, false] {
            let mut f = base();
            if by_slot { f.aux_mut().inl_slots.push(21); } else { f.aux_mut().inl_digest.push(None); }
            assert!(site(10, &digested(f), PLAIN, &offers(), data).is_none());
        }
        // a build that holds a value of this process
        let site = site(10, &one, PLAIN, &InlineSnap::new(), data).unwrap();
        let mut body = built(10, &one, PLAIN, &InlineSnap::new());
        let templates = Templates::new(DESKTOP_TEMPLATE_BYTES);
        let kept = |templates: &Templates| templates.take(&site, one.digest.as_ref().unwrap(), |_| None).is_some();
        let target = std::mem::replace(&mut body.compiled.relocs[0].target, Reloc::Value(1));
        templates.keep(&site, &body);
        assert!(!kept(&templates));
        body.compiled.relocs[0].target = target;
        templates.keep(&site, &body);
        assert!(kept(&templates));
    }

    /// Only an instance with type arguments can have a twin, and a slot past the table has none.
    #[test]
    fn a_slot_without_a_twin_has_no_template_site() {
        isolated_test!(a_slot_without_a_twin_has_no_template_site);
        let (u, ids) = crate::jit::tests::unit_of("template_site", "#![no_std] pub fn plain() {}", &["plain"], false);
        owner::call(Class::Program, || {
            let f = digested(caller([20, 21, 22], [30, 31]));
            for slot in [ids[0], u.fns.len() as u32, u32::MAX] {
                assert!(Site::new(&u, slot, &f, (false, false, None::<u32>), 0, offered(&InlineSnap::new())).is_none());
            }
        });
    }

    /// The store keeps to its size, and what is still asked for outlives what is not.
    #[test]
    fn templates_leave_in_the_order_of_their_last_use() {
        let one = digested(caller([20, 21, 22], [30, 31]));
        let (snap, body) = (InlineSnap::new(), built(10, &one, PLAIN, &InlineSnap::new()));
        // bodies apart by policy alone, so one build does for all
        let sites: Vec<_> = (0..4096).map(|n| site(10, &one, TargetPolicy { straight: Some(n), ..PLAIN }, &snap, |_| (1, 0)).unwrap()).collect();
        let templates = Templates::new(1 << 20);
        let take = |s: &Site| templates.take(s, one.digest.as_ref().unwrap(), |id| copied_digest(&snap, id)).is_some();
        for s in &sites {
            templates.keep(s, &body);
            assert!(take(&sites[0]), "in use");
        }
        let kept = sites.iter().filter(|s| take(s)).count();
        assert!(kept > 256 && kept < 4096, "{kept}");
        let none = Templates::new(0);
        none.keep(&sites[0], &body);
        assert!(none.take(&sites[0], one.digest.as_ref().unwrap(), |id| copied_digest(&snap, id)).is_none());
    }

    /// Bounded O3 still takes what loops reach and small callees outside them.
    #[test]
    fn hot_sources_remove_the_straight_limit_even_in_bounded_builds() {
        isolated_test!(hot_sources_remove_the_straight_limit_even_in_bounded_builds);
        let src = "#![no_std] pub fn callee() {} pub fn plain() { callee() } #[relax(hot)] pub fn marked() { callee() } #[cold] pub fn slow() { callee() } #[relax(O3, always)] pub fn forced() { callee() }";
        let (u, ids) = crate::jit::tests::unit_of_opt("aot_scope", src, &["plain", "marked", "slow", "callee", "forced"], false, &["+aot=o3bounded"]);
        owner::call(Class::Program, || {
            let mut raw = Func::new("caller".into(), 1);
            raw.block();
            raw.blocks.at_mut(0).set_insts(vec![raw.ops.call(Callee::Fn(ids[3]), [], [])], 0);
            raw.blocks[0].term = Term::Ret0;
            let scope = |slot| TargetPolicy::desktop(&u, slot, &raw, false).0;
            assert!(scope(ids[0]) == InlineScope::Small(relax_session::aot::STRAIGHT));
            assert!(scope(ids[1]) == InlineScope::All);
            assert!(scope(ids[4]) == InlineScope::All);
            assert!(scope(ids[2]) == InlineScope::Cold);
            assert!(InlineScope::caller(&u, ids[0], &raw, true, false, Some(5)) == InlineScope::Small(5));
            // only the source's marks count for a mark: a giant one is not emitted quickly
            let v = raw.vreg(Cls::I);
            raw.blocks.at_mut(0).extend(vec![Inst::Iconst(v, 1); 800], 0);
            let scope = |slot| TargetPolicy::desktop(&u, slot, &raw, false).0;
            assert!(scope(ids[0]) == InlineScope::Cold && scope(ids[1]) == InlineScope::All);
        });
    }

    #[cfg(not(feature = "makepados"))]
    #[test]
    fn desktop_marks_distinguish_hot_from_o2_and_live_promotion() {
        isolated_test!(desktop_marks_distinguish_hot_from_o2_and_live_promotion);
        let src = "#![no_std] pub fn plain() {} #[relax(hot)] pub fn hot() {} #[relax(O3)] pub fn o3() {} #[relax(O3, always)] pub fn always() {} #[relax(O2)] pub fn o2() {}";
        let (u, ids) = crate::jit::tests::unit_of("desktop_hot", src, &["plain", "hot", "o3", "always", "o2"], false);
        owner::call(Class::Program, || {
            let raw = caller([ids[1], ids[2], ids[3]], [0, 1]);
            let (scope, policy) = TargetPolicy::desktop(&u, ids[0], &raw, false);
            assert!(policy.fast_baseline && scope == InlineScope::Tiny);
            let (scope, policy) = TargetPolicy::desktop(&u, ids[4], &raw, false);
            assert!(!policy.fast_baseline && !policy.cold);
            assert_eq!(policy.straight, Some(relax_session::aot::STRAIGHT));
            assert!(scope == InlineScope::Small(relax_session::aot::STRAIGHT));
            for (id, promote) in [(ids[0], true), (ids[1], false), (ids[2], false), (ids[3], false)] {
                let (scope, policy) = TargetPolicy::desktop(&u, id, &raw, promote);
                assert!(!policy.fast_baseline && !policy.cold && scope == InlineScope::All);
                assert_eq!(policy.straight, None);
            }
        });
    }

    /// A streaming build copies short callees as they were lowered, and theirs. A full build finds
    /// none of them in the cache, and a refusal for one kind of build is none for the other.
    #[test]
    fn a_streaming_build_copies_tiny_callees_as_lowered() {
        let options = Options::default();
        let calls = |name: &str, callees: &[u32], work: usize| {
            let mut f = Func::new(name.into(), 1);
            f.block();
            for &c in callees { f.blocks.at_mut(0).push(f.ops.call(Callee::Fn(c), [], []), 0); }
            for n in 0..work {
                let v = f.vreg(Cls::I);
                f.blocks.at_mut(0).push(Inst::Iconst(v, n as i64), 0);
            }
            f.blocks[0].term = Term::Ret0;
            digested(f)
        };
        use relax_codegen::opt::InlineLimits;
        let always = relax_codegen::opt::ATTR_ALWAYS;
        const TINY: usize = InlineLimits::TINY_INSTS;
        assert!(is_tiny(&calls("always", &[], InlineLimits::TINY_ALWAYS_INSTS), always));
        assert!(!is_tiny(&calls("oversize", &[], InlineLimits::TINY_ALWAYS_INSTS + 1), always));
        // A forced wrapper keeps the cleanup edge of the call it makes.
        let mut guarded = Func::new("guarded".into(), 1);
        for _ in 0..3 { guarded.block(); }
        guarded.blocks.at_mut(0).push(guarded.ops.call(Callee::Fn(2), [], []), 0);
        guarded.blocks[0].term = Term::Invoke(1, 2);
        guarded.blocks[1].term = Term::Ret0;
        guarded.blocks[2].term = Term::Resume;
        assert!(is_tiny(&guarded, always) && !is_tiny(&guarded, 0));
        for term in [Term::Jump(0), Term::Invoke(1, 2), Term::Resume] {
            let mut f = Func::new("not_tiny".into(), 1);
            for _ in 0..3 { f.block(); }
            f.blocks[0].term = term;
            f.blocks[1].term = Term::Ret0;
            f.blocks[2].term = Term::Ret0;
            assert!(!is_tiny(&f, always));
        }
        let cache = InlineRirCache::new(1 << 20);
        let offer = |id: u32, f: Arc<Func>| {
            let offer = if is_tiny(&f, 0) { Offer::Tiny { raw: f, attrs: 0 } } else { Offer::Whole(f) };
            cache.publish(id, offer, true, &options)
        };
        assert!(offer(1, calls("wrapper", &[2], 0)).is_some() && offer(2, calls("leaf", &[], TINY)).is_some());
        assert!(offer(3, calls("large", &[], TINY + 1)).is_none());
        let root = calls("root", &[1, 3], 0);
        let snap = cache.snapshot(InlineScope::Tiny, 0, &root, |_| panic!("all three are known"));
        assert_eq!(snap.iter().map(|s| s.0).collect::<Vec<_>>(), [1, 2]);
        let policy = TargetPolicy { fast_baseline: true, straight: Some(5), ..PLAIN };
        let build = |f: &Arc<Func>, snap: &InlineSnap| TargetBaseline::build(&options, 0, f.clone(), None, policy, snap, |cg| {
            assert!(cg.baseline());
            assert_eq!((calls_slot(cg, 1), calls_slot(cg, 3)), (snap.is_empty(), true));
            emit_host(&options, cg, &host_isa::Env::standalone(true), |_, _| {})
        }).unwrap();
        assert_eq!(build(&root, &snap).inlined, [1, 2]);
        assert!(!build(&root, &snap).cold && build(&root, &Vec::new()).inlined.is_empty());
        for id in 1..4 { assert!(cache.get(id, usize::MAX).is_none(), "a full build still asks for {id}"); }
        assert_eq!(cache.source(2).unwrap().0.name(), "leaf");
        // Raw callees and refusals survive both unused waves and full-cache flushes.
        cache.finish_wave(false, false);
        cache.finish_wave(false, false);
        cache.finish_wave(true, false);
        assert!(matches!(cache.find(1, usize::MAX, true), Some(Some(_))));
        assert!(matches!(cache.find(3, usize::MAX, true), Some(None)));
        let mut shard = cache.shard(1);
        let tiny = &mut shard.tiny;
        let (raw, attrs) = tiny.get(1).unwrap();
        let refused = 1 + (1 << 14) * INLINE_SHARDS as u32;
        cache.refuse(refused, true);
        assert_eq!(allocations(|| {
            for _ in 0..32 {
                assert!(tiny.get(1 + INLINE_SHARDS as u32).is_none());
                assert!(tiny.get(1).is_some());
                assert!(cache.tiny.refused(refused));
                tiny.insert(1, &raw, attrs);
            }
        }), 0);
        let count = TINY_BYTES_PER_SHARD / raw.charge();
        for n in 1..=count {
            tiny.insert(1 + n as u32 * INLINE_SHARDS as u32, &raw, attrs);
        }
        assert_eq!(tiny.kept.len(), count as usize);
        assert_eq!(tiny.order.len(), tiny.kept.len());
        assert_eq!(tiny.bytes, count * raw.charge());
        assert!(tiny.kept.contains_key(&1), "a hit earns a second chance");
        assert!(tiny.get(1 + INLINE_SHARDS as u32).is_none());
        drop(shard);
        assert!(matches!(cache.find(refused, usize::MAX, true), Some(None)));
        assert!(matches!(cache.claim(refused, usize::MAX, true, false), Claim::Known(None)));
        assert_eq!(allocations(|| {
            for id in [31, 32, u32::MAX - 1, u32::MAX] {
                assert!(cache.find(id, usize::MAX, true).is_none());
            }
        }), 0);
        cache.refuse(u32::MAX, true);
        assert!(cache.tiny.refused(u32::MAX));
        assert_eq!(cache.tiny.state(u32::MAX - 1), 0);
        assert_eq!(cache.tiny.state(1), TinySlots::OFFERED);
        assert_eq!(cache.tiny.counts(), (2, 3));
        assert!(cache.get(u32::MAX, usize::MAX).is_none());
    }

    #[cfg(all(unix, not(feature = "makepados")))]
    #[test]
    fn a_streamed_baseline_can_be_promoted_to_full() {
        isolated_test!(a_streamed_baseline_can_be_promoted_to_full);
        use crate::jit;
        use relax_pool_wire::TierRank;
        let src = r#"#![no_std]
            #[inline(always)] fn leaf(x: u64) -> u64 { x ^ 3 }
            #[relax(hot)] #[inline(never)] fn marked(x: u64) -> u64 { x + 1 }
            #[inline(never)] fn work(x: u64) -> u64 { marked(leaf(x)) }
            pub extern "C" fn main(x: u64) -> u64 { work(x) }
        "#;
        crate::cache::pool_runtime::with_precompiled_desktop(src, |mut out, boot| {
            let up = &mut *out.unit as *mut jit::Unit;
            let entry = out.unit.entry(out.main);
            // SAFETY: the unit stays pinned through both calls and the joined sampler. This is main's C ABI.
            let run: extern "C" fn(u64) -> u64 = unsafe {
                jit::set_runtime_unit(up);
                crate::domain::enter((*up).syms.dom0());
                std::mem::transmute(entry as usize)
            };
            assert_eq!(run(7), 5);
            let gate = out.unit.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            let named = |name| (0..bridge.slot_count() as u32).find(|&id| bridge.slot_binding(id).unwrap().name.ends_with(name)).unwrap();
            let id = named("::work");
            let baseline = out.unit.pool_verdict(id).unwrap();
            assert_eq!(baseline.rank, TierRank::O3Baseline);
            // The streaming caller holds a copy of its leaf, which needs no code of its own.
            assert!((0..bridge.slot_count() as u32).all(|id| !bridge.slot_binding(id).is_some_and(|b| b.name.ends_with("::leaf"))));
            assert_eq!(out.unit.pool_verdict(named("::marked")).unwrap().rank, TierRank::O3Full);
            let session = out.unit.session.clone();
            let pc = out.unit.fns[id as usize].code;
            gate.request(jit::HydrateDemand::Host);
            // SAFETY: the pinned unit owns this gate and no other thread is running in it.
            let _live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
            std::thread::scope(|s| s.spawn(move || jit::promote_at(pc)).join().unwrap());
            assert_ne!(out.unit.fns[id as usize].code, pc);
            assert_eq!(run(7), 5);
            // SAFETY: the sampler has stopped.
            unsafe { jit::clear_runtime_unit_for_test(up); }
            let promoted = out.unit.pool_verdict(id).unwrap();
            assert_eq!(promoted.rank, TierRank::O3Full);
            assert!(jit::pool_promotes(promoted, Some(baseline)));
            assert!(!jit::pool_promotes(baseline, Some(promoted)));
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
            raw.blocks.at_mut(0).set_insts(vec![raw.ops.call(Callee::Fn(ids[0]), [], [])], 0);
            raw.blocks[0].term = Term::Ret0;
            let scope = |slot| InlineScope::caller(&u, slot, &raw, true, crate::jit::is_full(&u, slot), None);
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
            let call = ready.ops.call(Callee::Fn(b), [], []);
            ready.blocks.at_mut(0).push(call, 0);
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
            let go = || true;
            let jobs = DesktopJobs::new(roots.clone(), 2, 3, false, false);
            let (first, turn) = jobs.take(&go).unwrap();
            assert_eq!((first.slot, first.index), (roots[0], 0));
            for id in [d, a, c, c] { walk.discovered.add(id); }
            jobs.refill(&u, &mut walk, &cache, &total);
            let (second, _) = jobs.take(&go).unwrap();
            assert_eq!((second.slot, second.index), (roots[1], 1));
            let (third, _) = jobs.take(&go).unwrap();
            assert_eq!((third.slot, third.index), (c, 2));
            jobs.refill(&u, &mut walk, &cache, &total);
            drop(turn);
            assert!(jobs.take(&go).is_none());
            assert_eq!(total.load(Ordering::Acquire), 4);
            assert_eq!(jobs.into_slots().0, [roots[0], roots[1], c]);

            let (next, _) = walk.next(&u, &[b, e], 3, &cache);
            assert_eq!(next.len(), 2);
            assert!(next.contains(&d) && next.contains(&e));
            for (workers, reuse, retire) in [(2, true, false), (1, false, false), (2, false, true)] {
                let jobs = DesktopJobs::new(roots.clone(), workers, 3, reuse, false);
                let mut pending = DesktopOrder::default();
                pending.discovered.add(c);
                if retire {
                    for _ in 0..2 { assert!(jobs.take(&go).is_some()); }
                    assert!(jobs.take(&go).is_none());
                }
                jobs.refill(&u, &mut pending, &cache, &total);
                assert_eq!(jobs.tasks().adopt, reuse);
                assert_eq!(jobs.into_slots().0, roots);
                assert_eq!(pending.next(&u, &[], 3, &cache), (vec![c], 0));
            }
        });
    }

    /// The owner can have followed a static under one symbol and a worker reach it under another,
    /// by itself or through immutable data. Only the owner looks its initializer up.
    #[test]
    fn a_worker_leaves_every_static_it_reaches_to_the_owner() {
        isolated_test!(a_worker_leaves_every_static_it_reaches_to_the_owner);
        crate::borrowck::lazy::disable_gandalf();
        use crate::syms::{DataKind, SymKind};
        let source = "#![no_std] pub fn hooked() {} pub static HOOK: u64 = 1; pub static OUTER: u64 = 2;";
        let (mut u, slots) = crate::jit::tests::unit_of_session("worker_statics", source, &["hooked"], crate::Session::default());
        u.cache_target_only = true;
        owner::call(Class::Program, || {
            let object = |u: &crate::jit::Unit, to: Sym| u.data(&u.syms.addr(to).to_le_bytes(), 8, DataKind::Relocs(vec![(0, to)]));
            // OUTER starts as a pointer to HOOK, and HOOK as one to the function.
            let mut to = u.syms.intern(SymKind::Thunk(slots[0]), 0);
            let [hook, outer] = ["HOOK", "OUTER"].map(|name| {
                let def = crate::cache::tests::snapshot_def(&u, 0, name);
                let at = u.static_addr(def);
                let initial = object(&u, to);
                u.rt_static_initials.insert(def, initial);
                to = u.static_sym_at(at).unwrap();
                (to, u.syms.intern(SymKind::StaticAddr(def), at))
            });
            let table = |to| u.data_sym(object(&u, to));
            for (known, reached) in [(None, hook.0), (None, outer.0), (None, table(hook.0)), (None, table(table(outer.0))), (Some(hook.1), hook.0)] {
                let mut walk = ProgramWalk::default();
                walk.follow(&u, vec![], known.into_iter().collect(), Follower::Owner);
                let found = walk.slots.len();
                assert_eq!(found, known.iter().count());
                for _ in 0..2 {
                    walk.follow(&u, vec![], vec![reached], Follower::Worker);
                    assert_eq!((walk.slots.len(), walk.statics.len()), (found, 1), "a worker read an initializer");
                }
                walk.follow_statics(&u);
                assert_eq!(walk.slots, slots);
                assert!(walk.statics.is_empty());
                walk.follow(&u, vec![], vec![reached], Follower::Worker);
                assert!(walk.statics.is_empty(), "the owner has followed it");
            }
        });
    }

    /// A turn on the owner waits for a team's worth of requests, but never for one that cannot come.
    #[test]
    fn the_owner_takes_small_requests_together() {
        let jobs = DesktopJobs::new((0..12).collect(), 4, 12, false, false);
        let served = |jobs: &DesktopJobs| {
            let mut tasks = jobs.tasks();
            let job = tasks.pick().unwrap();
            if matches!(job.work, OnWorker::Serve(_)) { tasks.serving -= 1; return Some(job.index); }
            None
        };
        jobs.tasks().pending.push_back((0, OnOwner::Lower));
        for _ in 0..3 { assert_eq!(served(&jobs), None, "bodies are left to start"); }
        jobs.tasks().pending.extend((1..4).map(|i| (i, OnOwner::Lower)));
        assert_eq!(served(&jobs), Some(0), "enough for a turn");
        for _ in 3..12 { assert_eq!(served(&jobs), None); }
        assert_eq!([(); 3].map(|_| served(&jobs)), [Some(1), Some(2), Some(3)], "nothing else to do");
        assert!(jobs.tasks().pick().is_none());
        // A broad frontier defers small groups of requests while fresh work exists.
        let broad = DesktopJobs::new((0..1024).collect(), 4, 1024, false, false);
        broad.tasks().pending.extend((0..4).map(|i| (i, OnOwner::Lower)));
        assert_eq!(served(&broad), None);
        broad.tasks().pending.extend((4..32).map(|i| (i, OnOwner::Lower)));
        assert_eq!(served(&broad), Some(0));
        // a lone worker keeps its order
        let jobs = DesktopJobs::new(vec![7, 8], 1, 2, false, false);
        jobs.tasks().pending.push_back((0, OnOwner::Lower));
        assert_eq!(served(&jobs), Some(0));
    }

    #[test]
    fn a_free_worker_stays_while_a_running_job_can_add_work() {
        let new = |slots: Vec<u32>| DesktopJobs::new(slots, 4, 1000, false, false);
        // One job runs at first, and each adds others: no worker may leave before the last ends.
        let jobs = new(vec![0]);
        let (seen, together) = (Mutex::new(Vec::new()), std::sync::Barrier::new(4));
        std::thread::scope(|scope| for _ in 0..4 {
            scope.spawn(|| while let Some((job, _turn)) = jobs.take(&|| true) {
                let n = job.slot;
                if n < 200 {
                    let mut tasks = jobs.tasks();
                    tasks.slots.extend([2 * n + 1, 2 * n + 2]);
                    jobs.wake_one(&tasks);
                }
                // Only a team that is still whole gets past these four.
                if (3..7).contains(&n) { together.wait(); }
                seen.lock().unwrap().push(n);
            });
        });
        let mut seen = seen.into_inner().unwrap();
        seen.sort_unstable();
        assert_eq!(seen, (0..=400).collect::<Vec<_>>());

        // A stopped walk, or a worker that unwinds, leaves nobody asleep.
        for unwind in [false, true] {
            let jobs = new(vec![0]);
            let stop = std::sync::atomic::AtomicBool::new(false);
            let go = || !stop.load(std::sync::atomic::Ordering::Acquire);
            std::thread::scope(|scope| {
                let (job, turn) = jobs.take(&go).unwrap();
                assert_eq!(job.slot, 0);
                let waiter = scope.spawn(|| jobs.take(&go).is_none());
                while jobs.tasks().waiting == 0 { std::thread::yield_now(); }
                stop.store(!unwind, std::sync::atomic::Ordering::Release);
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let _turn = turn;
                    if unwind { std::panic::resume_unwind(Box::new(())); }
                }));
                assert_eq!(ended.is_err(), unwind);
                assert!(waiter.join().unwrap());
            });
        }
    }

    #[test]
    fn an_owner_turn_that_fails_or_unwinds_lets_the_next_one_start() {
        for (workers, reuse, pending) in [(2, true, false), (2, false, true), (1, true, true)] {
            assert!(!DesktopJobs::new(vec![0], workers, 8, reuse, pending).tasks().adopt);
        }
        for unwind in [false, true] {
            // Discoveries that wait at the start are looked up beside the first builds.
            let jobs = DesktopJobs::new(vec![7], 2, 8, true, true);
            let (job, turn) = jobs.take(&|| true).unwrap();
            assert_eq!((job.body(), jobs.tasks().serving), (None, 1));
            let (front, _front) = jobs.take(&|| true).unwrap();
            assert_eq!(front.body(), Some(7));
            jobs.tasks().pending.push_back((0, OnOwner::Lower));
            std::thread::scope(|scope| {
                // The owner is taken: this worker sleeps until the guard wakes it.
                let waiter = scope.spawn(|| jobs.take(&|| true).map(|(job, _turn)| matches!(job.work, OnWorker::Serve(OnOwner::Lower))));
                while jobs.tasks().waiting == 0 { std::thread::yield_now(); }
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), String> {
                    let _serving = ServingGuard(&jobs);
                    if unwind { std::panic::resume_unwind(Box::new(())); }
                    Err("failed".into())
                }));
                assert_eq!(ended.is_err(), unwind);
                assert_eq!(waiter.join().unwrap(), Some(true));
            });
            // Only the waiter's own turn, which no guard ended here, is left.
            assert_eq!(jobs.tasks().serving, 1);
            drop(ServingGuard(&jobs));
            assert_eq!(jobs.tasks().serving, 0);
            drop(turn);
        }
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
                let from_fn = caller.blocks.iter().flat_map(|b| b.insts).find_map(|i| {
                    let Some(CallRef { callee: Callee::Fn(id), .. }) = caller.ops.as_call(i) else { return None };
                    let FnKey::Inst(d, _) = u.fns[id as usize].key() else { return None };
                    (u.prog.def(*d).krate == core && u.prog.name(*d) == "from_fn").then_some(id)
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
            assert!(target.prepare_target_pool(&mut loaded, &Default::default(), dir.join("bad"), bad, &BTreeSet::new(), &[]).is_err());
            for wrong in [AppSeal { std_digest: seal.abi, ..seal }, AppSeal { codegen_id: seal.abi, ..seal }] {
                assert!(target.check_partition(&wrong).is_err());
            }
            let pool = target.prepare_target_pool(&mut loaded, &Default::default(), dir.join("rows"), seal, &BTreeSet::new(), &[]).unwrap();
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
            let pool = target.prepare_target_pool(&mut loaded, &Default::default(), cold_dir.join("rows"), seal, &BTreeSet::new(), &[]).unwrap();
            let cold: Vec<_> = pool.verdicts().map(Result::unwrap).filter(|v| v.rank == relax_pool_wire::TierRank::O1).collect();
            assert!(matches!(&cold[..], [v] if v.verified && !v.provisional && v.counting_eligible && !v.capped));
            pool.check_link(&cold_dir, target);
            codegen_id::set_target_key_override(old);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_recording_beside_a_live_program_leaves_it_alone() {
        isolated_test!(a_recording_beside_a_live_program_leaves_it_alone);
        use crate::{codegen_id::{self, TargetKeyOverride}, jit::{compile_slot, Unit, COMPILE_ERRORS_FATAL}, syms};
        use std::sync::atomic::Ordering;
        crate::borrowck::lazy::disable_gandalf();
        let target = if cfg!(target_arch = "x86_64") { X86_64 } else { Arm64Llsc };
        let dir = std::env::temp_dir().join(format!("relax-pool-aux-{}", std::process::id()));
        let mut loaded = target.test_graph(&dir, r#"#![no_std]
            static STEPS: [fn(u64) -> u64; 2] = [one, two];
            #[inline(never)] fn one(x: u64) -> u64 { x ^ 1 }
            #[inline(never)] fn two(x: u64) -> u64 { three(x) ^ 2 }
            #[inline(never)] fn three(x: u64) -> u64 { x ^ 4 }
            #[inline(never)] fn step(i: usize, x: u64) -> u64 { STEPS[i & 1](x) }
            pub fn main() { let _x = step(1, two(3)); }"#);
        let keys = TargetKeyOverride::for_prewarm(&loaded.unit.session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let (seal, facts, none) = (target.test_seal(), crate::codedb::GraphFacts::default(), BTreeSet::new());
        let rows = |pool: &TargetPool| pool.functions.iter().map(|f| (f.sym, f.family, f.object_id)).collect::<BTreeSet<_>>();
        let alone = rows(&target.prepare_target_pool(&mut loaded, &facts, dir.join("alone"), seal, &none, &[]).unwrap());

        // The program that runs: one body is installed, and a thread of it asks for another meanwhile.
        let (mut live, ids) = crate::jit::tests::unit_of("aux_live", "#![no_std] pub fn first(x: u64) -> u64 { x ^ 1 } pub fn later(x: u64) -> u64 { x ^ 2 }", &["first", "later"], false);
        let at = &mut *live as *mut Unit as usize;
        let compile = move |id: u32| owner::call(Class::Program, || unsafe { compile_slot(at as *mut Unit, id) });
        syms::set_unit(at as *mut Unit);
        COMPILE_ERRORS_FATAL.store(true, Ordering::Relaxed);
        compile(ids[0]);
        // SAFETY: synchronized on the owner thread so concurrent `compile(ids[1])` cannot race.
        let installed = || owner::call(Class::Program, || { let u = unsafe { &*(at as *const Unit) }; (u.fns[ids[0] as usize].is_compiled(), unsafe { *(u.slots.body(ids[0]) as *const u64) }) });
        let body = installed();
        assert!(body.0);
        let untouched = || assert_eq!((syms::unit().map(|u| u as *const Unit as usize), COMPILE_ERRORS_FATAL.load(Ordering::Relaxed), installed()), (Some(at), true, body));

        let aux = || {
            let (prog, tcx) = target.test_program(|_| {}, |prog, cfg| {
                prog.load_crate("pool_graph", dir.join("graph.rs").to_str().unwrap(), 2021, cfg(&[]), vec![]).unwrap();
            });
            let mut u = Unit::new_aux(prog, tcx, 0);
            u.retired = true;
            u
        };
        let mut u = aux();
        let (mut asked, mut built) = (0, Vec::new());
        let pool = std::thread::scope(|s| {
            let (begun, begins) = std::sync::mpsc::channel();
            let id = ids[1];
            s.spawn(move || { begins.recv().unwrap(); compile(id) });
            target.record_aux_o3(&mut u, &facts, dir.join("aux"), seal, &none, &[], &mut WalkPace { class: Class::Background, workers: 2,
                pause: &mut || { asked += 1; if asked == 2 { begun.send(()).unwrap(); } untouched(); Ok(()) },
                progress: &mut |done, known| { assert!(done <= known); built.push(done); } }).unwrap()
        });
        untouched();
        assert!(live.fns[ids[1] as usize].is_compiled());
        assert!(u.fns.iter().all(|f| !f.is_compiled()));
        assert!(asked > built.len() && built.windows(2).all(|w| w[0] < w[1] && w[1] - w[0] <= 2), "{asked} {built:?}");
        assert_eq!(built.last(), Some(&pool.functions.len()));
        assert!(pool.verdicts().all(|v| v.unwrap().rank == relax_pool_wire::TierRank::O3Baseline));
        assert!(pool.is_prewarmed());
        assert_eq!(rows(&pool), alone);

        // The walk ends where the program wants the machine back.
        let mut u = aux();
        let mut turns = 3;
        let ended = target.record_aux_o3(&mut u, &facts, dir.join("ended"), seal, &none, &[], &mut WalkPace { class: Class::Background, workers: 1,
            pause: &mut || { turns -= 1; if turns == 0 { Err("memory is short".into()) } else { Ok(()) } }, progress: &mut |_, _| {} });
        assert_eq!((ended.err().as_deref(), turns), (Some("memory is short"), 0));
        assert!(u.fns.iter().all(|f| !f.is_compiled()));
        untouched();
        // The program's own unit is never the one that records.
        assert!(target.record_aux_o3(&mut live, &facts, dir.join("live"), seal, &none, &[], &mut WalkPace { class: Class::Background, workers: 1,
            pause: &mut || Ok(()), progress: &mut |_, _| {} }).is_err());
        untouched();
        live.retired = true;
        syms::set_unit(std::ptr::null_mut());
        codegen_id::set_target_key_override(old);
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
            target.prepare_target_pool(&mut loaded, &Default::default(), dir.join("rows"), target.test_seal(), &symbols, optional)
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

    fn asm_call<'a>(blocks: &'a mut rir::InstSlab, ops: &rir::OpPool) -> rir::InstMut<'a> {
        let is_asm = |i: &Inst| matches!(ops.as_call(i), Some(CallRef { callee: Callee::Asm(_), .. }));
        let (b, k) = blocks.iter().enumerate().find_map(|(b, x)| Some((b, x.insts.iter().position(is_asm)?))).unwrap();
        blocks.inst_mut(b, k)
    }

    /// Replaces the block of the `asm!` call `i` by an edited copy.
    fn edit_asm(ops: &mut rir::OpPool, i: &mut Inst, edit: impl FnOnce(&mut rir::AsmBlock)) {
        let Some(CallRef { callee: Callee::Asm(a), .. }) = ops.as_call(i) else { unreachable!() };
        let mut block = ops.asm(a).clone();
        edit(&mut block);
        let a = ops.new_asm(block);
        ops.set_callee(i, Callee::Asm(a));
    }

    fn call() -> Func {
        let mut f = Func::new("cached".into(), 1);
        let x = f.vreg(Cls::I);
        let y = f.vreg(Cls::I);
        f.params.push(x.into());
        f.push_ret(Cls::I);
        f.block();
        let call = f.ops.call(Callee::Host(Sym::new(1)), [x], [y]);
        f.blocks.at_mut(0).push(call, 11);
        f.blocks[0].term = Term::Ret1(y);
        f.blocks.set_term_pos(0, 12);
        f.aux_mut().notes.push(Sym::new(2));
        f.aux_mut().inl.push((21, 22));
        f
    }

    fn offer(f: Func) -> Option<InlineCallee> {
        Some((Arc::new(InlineBody::new(Arc::new(f))), 0))
    }

    #[test]
    fn oversized_inline_front_can_only_be_taken_for_standalone_code() {
        let cache = InlineRirCache::new(1 << 20);
        let initial = cache.shard(7).bytes;
        assert!(cache.store(7, Some((Arc::new(call()), None)), 0, None).is_none());
        assert!(cache.shard(7).bytes > initial);
        assert!(matches!(cache.get(7, usize::MAX), Some(None)));
        let (mut raw, _) = cache.source(7).unwrap();
        assert!(Arc::get_mut(&mut raw).is_some());
        assert_eq!(cache.shard(7).bytes, initial);
        assert!(cache.source(7).is_none());
        assert!(matches!(cache.get(7, usize::MAX), Some(None)));
    }

    fn simplified(raw: &Func, options: &Options) -> Func {
        let mut f = raw.clone();
        super::super::opt_pipeline(options, &mut f, None, &relax_codegen::opt::OptCfg::from_options(options), true, false, &|_| false);
        f
    }

    /// The desktop walk builds a candidate's own code from the lowering its offer came from, in
    /// this wave or the next.
    #[test]
    fn a_candidate_leaves_its_lowering_for_its_own_code() {
        let cache = InlineRirCache::new(DESKTOP_INLINE_BYTES);
        let options = Options::default();
        let mut raw = call();
        raw.digest = Some(crate::gate::take(&raw));
        for waves in 0..3 {
            assert!(cache.prepare(7, Arc::new(raw.clone()), 0, &options).is_some());
            for _ in 0..waves { cache.finish_wave(false, false); }
            let kept = cache.source(7);
            assert_eq!(kept.as_ref().map(|(f, _)| f.dump()), (waves < 2).then(|| raw.dump()));
            // and what it simplified to
            if waves == 0 { assert_eq!(kept.unwrap().1.unwrap().body.thaw().dump(), simplified(&raw, &options).dump()); }
            assert!(cache.source(7).is_none() && cache.shard(7).source_bytes == 0);
        }
        // another worker's lowering replaced the one the offer was made of
        assert!(cache.prepare(9, Arc::new(raw.clone()), 0, &options).is_some());
        let mut other = raw.clone();
        other.digest = Some(crate::gate::take(&other));
        cache.keep_source(9, || other.freeze());
        assert!(cache.source(9).unwrap().1.is_none(), "halves of two lowerings do not pair");
        // too long for the calls that asked: a loop's may still take it
        assert!(cache.publish(8, Offer::Long(Arc::new(raw.clone())), false, &options).is_none());
        assert!(matches!(cache.get(8, 1), Some(None)) && cache.get(8, usize::MAX).is_none());
        let (long, simple) = cache.source(8).unwrap();
        assert!(long.dump() == raw.dump() && simple.is_none(), "nothing simplified it");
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
            f.params.push(p.into());
            for _ in 0..3 { f.block(); }
            f.blocks.at_mut(0).set_insts(vec![if constant { Inst::Iconst(c, 0) } else { Inst::Mov(c, p) }, Inst::Mov(x, p)], 0);
            f.blocks[0].term = Term::Branch(c, 1, 2);
            f.blocks.at_mut(1).set_insts((0..work).map(|k| Inst::IBinI(if k % 2 == 0 { IOp::Mul } else { IOp::Xor }, I64, x, x, 2 * k as i64 + 3)).collect::<Vec<_>>(), 0);
            f.blocks.at_mut(1).push(Inst::Store(Mem::Int(8, false), p, 0, x), 0);
            f.blocks[1].term = Term::Jump(2);
            f.blocks[2].term = Term::Ret0;
            Arc::new(f)
        };
        let (options, hinted) = (Options::default(), ATTR_HINT | ATTR_SRC_HINT);
        for (constant, work, attrs, offered) in [(true, 400, 0, true), (false, 400, hinted, false),
            (false, 40, 0, true), (false, 90, ATTR_HINT, false), (false, 90, hinted, true)] {
            let cache = InlineRirCache::new(1 << 20);
            let raw = body(constant, work);
            let got = cache.simplify(7, raw.clone(), attrs, &options);
            assert_eq!(got.is_some(), offered, "constant {constant} work {work} attrs {attrs}");
            assert_eq!(cache.get(7, usize::MAX).unwrap().is_some(), offered);
            if let Some((f, a)) = got {
                assert!(a == attrs && inst_count(&f.body.thaw()) <= SIMPLIFIED_HINTED);
                assert!(cache.source(7).is_none());
            } else {
                let (own, simple) = cache.source(7).unwrap();
                assert_eq!(own.dump(), raw.dump());
                assert!(simple.is_none(), "a resident's small cache keeps one body");
                let desktop = InlineRirCache::new(DESKTOP_INLINE_BYTES);
                assert!(desktop.simplify(7, raw.clone(), attrs, &options).is_none());
                let (own, simple) = desktop.source(7).unwrap();
                assert_eq!(own.dump(), raw.dump());
                assert_eq!(simple.unwrap().body.thaw().dump(), simplified(&raw, &options).dump());
            }
        }
    }

    #[test]
    fn a_packed_body_shows_every_call() {
        let vregs = [rir::VReg(0); 9];
        for args in [0, 1, 2, 3, 9] {
            let mut f = Func::new("f".into(), 0);
            f.block();
            let call = f.ops.call(Callee::Fn(7), &vregs[..args], []);
            f.blocks.at_mut(0).push(call, 0);
            f.blocks[0].term = rir::Term::Ret0;
            let packed = InlineBody::new(Arc::new(f.clone()));
            assert!(packed.calls_slot(7) && !packed.calls_slot(8), "{args} operands, none pooled: {}", f.ops.is_empty());
            assert_eq!(*packed.calls, [7]);
        }
    }

    #[test]
    fn inline_rir_cache_enforces_hard_byte_cap() {
        let desktop = InlineRirCache::new(DESKTOP_INLINE_BYTES);
        let big = Arc::new(Func::new("x".repeat(desktop.candidate_bytes as usize / 2), 1));
        assert!(desktop.insert(2, Some((big, 0))).is_some());
        assert!(desktop.get(2, usize::MAX).is_none());
        let leaf = Arc::new(Func::new("leaf".into(), 1));
        // Three of them leave room for the table of refused slots.
        let mut f = Func::new("wrapper".repeat(100), 1);
        f.block();
        let call = f.ops.call(Callee::Fn(0), [], []);
        f.blocks.at_mut(0).push(call, 0);
        let f = Arc::new(f);
        let unit = InlineBody::new(f.clone()).charge();
        let cache = InlineRirCache::new(3 * unit * INLINE_SHARDS as u64);
        let id = |n: u32| n * INLINE_SHARDS as u32;
        assert!(cache.insert(id(0), Some((leaf, 0))).is_some());
        assert_eq!(cache.shard(id(0)).pinned, 0);
        assert!(cache.get(id(0), usize::MAX).unwrap().is_some());
        assert!(cache.insert(id(1), Some((f.clone(), 0))).is_some());
        assert!(cache.insert(id(2), Some((f.clone(), 0))).is_some());
        assert!(cache.get(id(1), usize::MAX).is_some());
        assert!(cache.insert(id(3), Some((f.clone(), 0))).is_some());
        assert!(cache.get(id(2), usize::MAX).is_none(), "the least recently used wrapper was evicted");
        assert!(cache.get(id(1), usize::MAX).is_some());
        for n in 2..40 {
            assert!(cache.insert(id(n), Some((f.clone(), 0))).is_some());
            assert!(cache.shard(id(n)).bytes <= cache.per_shard);
        }
        assert!(cache.get(id(0), usize::MAX).is_some(), "tiny leaf was evicted");
        assert!(cache.insert(id(2), Some((f.clone(), 0))).is_some());
        assert!(cache.get(id(2), usize::MAX).flatten().is_some(), "an evicted slot can return");
        let huge = Func::new("x".repeat(cache.candidate_bytes as usize), 1);
        assert!(cache.insert(id(40), Some((Arc::new(huge), 0))).is_none());
        assert!(matches!(cache.get(id(40), usize::MAX), Some(None)));
        let mut switch = (*f).clone();
        let table = rir::SwitchTable::new(0, vec![0; cache.candidate_bytes as usize / 4], 0);
        switch.blocks[0].term = rir::Term::Switch(rir::VReg(0), switch.ops.new_switch(table));
        let mut caller = (*f).clone();
        caller.blocks[0].term = rir::Term::Ret0;
        caller.blocks.at_mut(0).set(0, caller.ops.call(Callee::Fn(id(41)), [], []));
        let switch = Arc::new(switch);
        let snap = cache.snapshot(InlineScope::All, 1, &caller, |batch| {
            for (id, body) in batch { *body = cache.insert(*id, Some((switch.clone(), 0))); }
        });
        assert!(snap.is_empty(), "oversized tables must stay out of worker snapshots");
        assert!(matches!(cache.get(id(41), usize::MAX), Some(None)), "a small block can still own a large switch");
    }

    /// Neither the shards nor the memory of a machine may change what a caller copies.
    #[test]
    fn what_is_offered_does_not_depend_on_the_room_to_keep_it() {
        let nominal = DESKTOP_INLINE_BYTES / 16;
        for gib in [0, 8, 16, 512] {
            let room = DesktopRoom::new(gib << 30);
            assert!(room.inline >= 192 << 20 && room.templates >= DESKTOP_TEMPLATE_BYTES);
            assert_eq!(InlineRirCache::with_room(DESKTOP_INLINE_BYTES, room.inline).candidate_bytes, nominal - nominal / 256);
        }
        assert_eq!(InlineRirCache::new(RESIDENT_INLINE_BYTES).candidate_bytes, (2 << 20) - (8 << 10));
        // too large to keep, and still offered to the caller that asked
        let small = InlineRirCache::with_room(DESKTOP_INLINE_BYTES, 8 << 20);
        let body = Arc::new(Func::new("x".repeat(1 << 20), 1));
        assert!(small.insert(3, Some((body.clone(), 0))).is_some() && small.get(3, usize::MAX).is_none());
        let large = InlineRirCache::with_room(DESKTOP_INLINE_BYTES, 1 << 30);
        assert!(large.insert(3, Some((body, 0))).is_some());
        for _ in 0..3 { large.finish_wave(false, true); }
        assert!(large.get(3, usize::MAX).flatten().is_some(), "with memory to spare a wave drops nothing");
    }

    #[test]
    fn one_worker_makes_a_callee_and_the_others_take_it() {
        let cache = InlineRirCache::new(1 << 20);
        let made = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| for _ in 0..8 {
            scope.spawn(|| for id in 0..200 {
                let callee = match cache.claim(id, usize::MAX, false, true) {
                    Claim::Known(callee) => callee,
                    Claim::Mine(_claim) => {
                        made.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        cache.insert(id, (id % 3 != 0).then(|| (Arc::new(Func::new("leaf".into(), 1)), 0)))
                    }
                    Claim::Taken => unreachable!("it waits"),
                };
                assert_eq!(callee.is_some(), id % 3 != 0);
            });
        });
        assert_eq!(made.into_inner(), 200);
        assert!((0..200).all(|id| cache.shard(id).building.is_empty()));
    }

    #[test]
    fn workers_share_tiny_refusals_across_a_page_boundary() {
        let cache = InlineRirCache::new(1 << 20);
        let boundary = TinySlots::WORDS as u32 * 32;
        let made = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| for worker in 0..4 {
            let (cache, made) = (&cache, &made);
            scope.spawn(move || for i in 0..64 {
                let id = boundary - 32 + (i + worker * 17) % 64;
                if matches!(cache.find(id, 0, true), Some(None)) { continue; }
                match cache.claim(id, 0, true, true) {
                    Claim::Mine(_claim) => {
                        made.fetch_add(1, Ordering::Relaxed);
                        cache.refuse(id, true);
                    }
                    Claim::Known(None) => {}
                    _ => panic!("a streaming caller must see the refusal"),
                }
            });
        });
        assert_eq!(made.into_inner(), 64);
        assert_eq!(cache.tiny.counts(), (0, 64));
        assert!((boundary - 32..boundary + 32).all(|id| cache.tiny.refused(id)));
    }

    #[test]
    fn a_claim_that_makes_nothing_lets_the_next_worker_try() {
        for unwind in [false, true] {
            let cache = InlineRirCache::new(1 << 20);
            let Claim::Mine(claim) = cache.claim(7, usize::MAX, false, true) else { panic!("nobody has it") };
            assert!(matches!(cache.claim(7, usize::MAX, false, false), Claim::Taken));
            // another callee of the same shard is free
            assert!(matches!(cache.claim(7 + INLINE_SHARDS as u32, usize::MAX, false, false), Claim::Mine(_)));
            std::thread::scope(|scope| {
                let waiter = scope.spawn(|| matches!(cache.claim(7, usize::MAX, false, true), Claim::Mine(_)));
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let _claim = claim;
                    if unwind { std::panic::resume_unwind(Box::new(())); }
                }));
                assert_eq!(ended.is_err(), unwind);
                assert!(waiter.join().unwrap());
            });
            assert!(cache.shard(7).building.is_empty());
        }
    }

    #[test]
    fn a_thread_unpacks_a_callee_once_for_builds_in_a_row() {
        let body = |n: usize| {
            let mut f = Func::new(format!("f{n}"), 1);
            f.block();
            f.blocks.at_mut(0).push(f.ops.call(Callee::Fn(n as u32), [], []), 0);
            f.blocks[0].term = Term::Ret0;
            f
        };
        let snap = |ids: std::ops::Range<usize>| ids.map(|n| (n as u32, Arc::new(InlineBody::new(Arc::new(body(n)))), 0)).collect::<InlineSnap>();
        let read = |s: &InlineSnap| with_unpacked(s, |got| {
            for ((id, f, _), (want, packed, _)) in got.iter().zip(s) { assert!(id == want && f.dump() == packed.body.thaw().dump()); }
            got.iter().map(|(_, f, _)| Arc::as_ptr(f) as usize).collect::<Vec<_>>()
        });
        let first = snap(0..4);
        let pinned = |s: &InlineSnap| s.iter().any(|(_, f, _)| Arc::strong_count(f) != 1);
        // elsewhere only the last build's emptied bodies stay
        read(&snap(0..9));
        read(&first);
        THAWED.with_borrow(|t| assert!(t.bodies.is_empty() && t.bytes == 0 && t.spare.len() == 4));
        assert!(!pinned(&first));
        let kept = KeepUnpacked::enter();
        let at = read(&first);
        assert_eq!(read(&first), at);
        // equal slots with other bodies are other callees
        assert!(read(&snap(0..4)).iter().all(|a| !at.contains(a)));
        // a build that unwinds takes the kept bodies with it, and the next unpacks again
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| with_unpacked(&first, |_| std::panic::resume_unwind(Box::new(()))))).is_err());
        assert!(THAWED.with_borrow(|t| t.bodies.is_empty()) && !pinned(&first));
        drop(kept);
        let kept = KeepUnpacked::enter();
        read(&first);
        for n in 1..40 { read(&snap(100 * n..100 * n + 100)); }
        THAWED.with_borrow(|t| {
            assert!(t.bodies.len() <= THAWED_KEPT + 100 * THAWED_TURNS as usize && t.spare.len() <= THAWED_KEPT);
            assert!(!t.bodies.contains_key(&(Arc::as_ptr(&first[0].1) as usize)));
        });
        read(&first);
        assert!(pinned(&first));
        // few bodies can be large: the bytes bound them too
        let large = |n: usize| {
            let mut f = body(n);
            f.slots = vec![rir::Slot::new(8, 8); THAWED_BYTES as usize / 8 / std::mem::size_of::<rir::Slot>()];
            vec![(n as u32, Arc::new(InlineBody::new(Arc::new(f))), 0)]
        };
        for n in 0..12 {
            read(&large(n));
            THAWED.with_borrow(|t| {
                assert!(t.bytes <= THAWED_BYTES && t.spare_bytes <= THAWED_SPARE_BYTES);
                assert_eq!(t.bytes, t.bodies.values().map(|b| b.bytes).sum::<u64>());
                assert_eq!(t.spare_bytes, t.spare.iter().map(|s| s.1).sum::<u64>());
            });
        }
        read(&first);
        drop(kept);
        let empty = || THAWED.with_borrow(|t| t.bodies.is_empty() && t.spare.is_empty() && !t.keep);
        assert!(empty() && !pinned(&first));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _kept = KeepUnpacked::enter();
            read(&first);
            assert!(pinned(&first));
            std::panic::resume_unwind(Box::new(()));
        })).is_err());
        assert!(empty() && !pinned(&first));
    }

    /// The blocks `f` allocates on this thread.
    fn allocations(f: impl FnOnce()) -> usize {
        thread_local! { static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
        static ONE: Mutex<()> = Mutex::new(());
        /// The whole process shares the tracker: it goes also when `f` panics, before `ONE` is free.
        struct Tracked;
        impl Drop for Tracked {
            fn drop(&mut self) { crate::memstat::set_tracker(None); }
        }
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let _tracked = Tracked;
        crate::memstat::set_tracker(Some((|_, _| _ = COUNT.try_with(|c| c.set(c.get() + 1)), |_| {})));
        let before = COUNT.get();
        f();
        COUNT.get() - before
    }

    /// A worker's next build of the same callees takes no memory for them.
    #[test]
    fn kept_callees_are_read_without_an_allocation() {
        let snap: InlineSnap = (0..40).map(|n| {
            let mut f = Func::new(format!("f{n}"), 1);
            f.block();
            f.blocks[0].term = Term::Ret0;
            (n, Arc::new(InlineBody::new(Arc::new(f))), 0)
        }).collect();
        let _kept = KeepUnpacked::enter();
        let read = |n: usize| with_unpacked(&snap[..n], |got| assert!(got.len() == n && got.iter().zip(&snap).all(|(a, b)| a.0 == b.0)));
        read(40);
        assert_eq!(allocations(|| drop(std::hint::black_box(vec![1u8]))), 1);
        assert_eq!(allocations(|| { read(40); read(7); read(40); }), 0);
    }

    /// A name is cold by what is left of it when its formatting parts are gone, one kind after the
    /// other: what a part leaves behind can make one of the next kind, or none of its own.
    #[test]
    fn formatting_parts_are_cut_from_a_name_in_place() {
        let cut = |name: &str| ["::fmt", "fmt::", "::exact_to_string", "StackBuf::finish"].iter().fold(name.to_string(), |n, f| n.replace(f, "::"));
        let parts = ["::", ":", "fmt", "f", "t", "::fmt", "::exact_to_string", "StackBuf::finish", "finish", "raw_vec", "handle_error",
            "slice_error_fail", "panic", "std::thread", "panicking", "abort", "_failed", "\u{e9}"];
        let (mut cold, mut names) = (0, 0);
        let mut check = |name: &str| {
            let mut got = false;
            assert_eq!(allocations(|| got = is_cold_unformatted(name)), 0, "{name}");
            assert_eq!(got, crate::jit::is_cold_name(&cut(name)), "{name}");
            cold += usize::from(got);
            names += 1;
        };
        let mut name = String::new();
        for k in 0..parts.len().pow(4) {
            name.clear();
            for at in 0..4 { name.push_str(parts[k / parts.len().pow(at) % parts.len()]); }
            check(&name);
        }
        for name in ["", "core::fmt::Write::write_fmt", "<a::B as core::fmt::Debug>::fmt", "core::fmt::float::exact_to_string", "a::fmtfmt::b",
            "::::exact_to_stringfmt", "std::fmtthread::panicking", "core::heap::alloc_or_abort", "core::fmtheap::alloc_or_abort"] { check(name); }
        assert!(cold > names / 10 && cold < names * 9 / 10, "{cold} of {names}");
        // past the stack buffer
        for (end, want) in [("::fmt", false), ("::fmt::panic", true)] {
            for pad in [1000, 1024, 5000] { assert_eq!(is_cold_unformatted(&("x".repeat(pad) + end)), want, "{pad} {end}"); }
        }
    }

    /// Std code as its walk lowers it: a build that starts from the body the inline cache keeps for
    /// its callers makes the RIR and the machine code one from the lowering does, also after an early
    /// round that had nothing to copy.
    #[test]
    fn simplified_starts_change_no_std_body() {
        isolated_test!(simplified_starts_change_no_std_body);
        use crate::cache::tests::{snapshot_def, snapshot_dir};
        crate::borrowck::lazy::disable_gandalf();
        let target = if cfg!(target_arch = "x86_64") { X86_64 } else { Arm64Llsc };
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let dir = snapshot_dir("simplified-start", r#"
            use std::collections::{BTreeMap, HashMap, VecDeque};
            pub fn root(text: &str) -> String {
                let mut words: HashMap<String, usize> = HashMap::new();
                for w in text.split_whitespace() { *words.entry(w.to_lowercase()).or_default() += 1; }
                let mut order: Vec<(String, usize)> = words.into_iter().collect();
                order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let tree: BTreeMap<usize, String> = order.iter().map(|(w, n)| (*n, w.clone())).collect();
                let mut queue: VecDeque<u64> = text.lines().filter_map(|l| l.trim().parse().ok()).collect();
                queue.rotate_left(queue.len() / 2);
                let sum = queue.iter().fold(0u64, |a, b| a.wrapping_mul(31) ^ b);
                format!("{sum:x} {:?} {}", tree, text.replace("a", "bc").chars().rev().filter(|c| c.is_alphanumeric()).collect::<String>())
            }
        "#);
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.live = false;
        target.configure(&mut session.options);
        let (prog, core, app) = crate::load_with_std(&Arc::new(session), dir.join("app.rs").to_str().unwrap(), "simplified_start", false).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut loaded = target.snapshot_session(prog, tcx, core, app).unwrap();
        let u = &mut *loaded.unit;
        u.retired = true;
        let work = owner::call(Class::Program, || {
            let cache = InlineRirCache::new(RESIDENT_INLINE_BYTES);
            let mut slots = vec![u.fn_id(crate::jit::FnKey::Inst(snapshot_def(u, app, "root"), vec![]))];
            let (mut at, mut work) = (0, Vec::new());
            while at < slots.len() && work.len() < 120 {
                let slot = slots[at];
                at += 1;
                let Ok(w) = target.work(u, slot, &cache) else { continue };
                for c in w.raw.blocks.iter().flat_map(|b| calls_in(&w.raw, b)) { if !slots.contains(&c) { slots.push(c); } }
                work.push(w);
            }
            work
        });
        assert!(work.len() == 120, "{} bodies", work.len());
        let options = &u.prog.session.options;
        let cache = InlineRirCache::new(DESKTOP_INLINE_BYTES);
        // of a slot nothing calls
        let uncalled: InlineSnap = vec![offer_of(u.fns.len() as u32, u.fns.len() as u32 + 1, 0)];
        let same = |a: &Func, b: &Func| a.name() == b.name() && a.same_body_mapped(&mut |s| s, b, &mut |s| s);
        let (mut emitted, mut idle_rounds) = (0, 0);
        for w in &work {
            assert!(cache.prepare(w.slot, w.raw.clone(), 0, options).is_some(), "{}", w.raw.name());
            let (raw, simple) = cache.source(w.slot).unwrap();
            let simple = simple.unwrap();
            assert!(same(&raw, &w.raw), "{}", raw.name());
            for (snap, marked, straight) in [(&w.snap, false, None), (&w.snap, true, Some(relax_session::aot::STRAIGHT)),
                (&uncalled, true, Some(relax_session::aot::STRAIGHT))] {
                let build = |simple| {
                    let mut rir = None;
                    let built = TargetBaseline::build(options, w.slot, raw.clone(), simple, TargetPolicy { marked, straight, ..PLAIN }, snap, |f| {
                        rir = Some(f.clone());
                        target.emit_body(options, f, |s| w.classes.get(&s.id).copied(), true, true)
                    });
                    (rir.unwrap(), built)
                };
                let ((a, from_simple), (b, from_raw)) = (build(Some(&*simple)), build(None));
                assert!(same(&a, &b), "{} marked {marked} straight {straight:?}", raw.name());
                match (from_simple, from_raw) {
                    (Ok(a), Ok(b)) => {
                        assert_same_build(&a, &b);
                        emitted += 1;
                        // a marked body of this size has an early round
                        idle_rounds += usize::from(std::ptr::eq(snap, &uncalled) && a.inlined.is_empty() && !crate::jit::rir_insts_le(&raw, 69));
                    }
                    (a, b) => assert_eq!(a.err(), b.err(), "{}", raw.name()),
                }
            }
        }
        assert!(emitted > 2 * work.len() && idle_rounds > 10, "{emitted} {idle_rounds}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_wave_keeps_its_state_only_with_memory_to_spare() {
        let gib = |n: u64| n << 30;
        assert!(memory_to_spare(gib(9), gib(40), gib(64)));
        // a 4 GiB cgroup on a large host, and a laptop whose memory others use
        assert!(!memory_to_spare(gib(3), gib(1), gib(32)));
        assert!(!memory_to_spare(gib(5), gib(4), gib(16)));
        // half the machine, and a host below its reserve
        assert!(!memory_to_spare(gib(33), gib(40), gib(64)));
        assert!(!memory_to_spare(1, 0, gib(64)));
    }

    #[test]
    fn snapshot_budget_is_shared_by_the_whole_tree() {
        let cap = 24;
        let budget = cap + SNAPSHOT_CALLEES as u32;
        let calls = |start, count| {
            let mut f = Func::new("batch".into(), 1);
            f.block();
            f.blocks[0].term = rir::Term::Ret0;
            f.blocks.at_mut(0).set_insts((start..start + count).map(|id| f.ops.call(Callee::Fn(id), [], [])).collect::<Vec<_>>(), 0);
            f
        };
        let cache = InlineRirCache::new(1 << 20);
        for id in 1..cap { assert!(cache.insert(id, None).is_none()); }
        assert!(matches!(cache.get(1, usize::MAX), Some(None)));
        assert!(cache.insert(u32::MAX, None).is_none());
        assert!(cache.get(u32::MAX, usize::MAX).is_none());
        // One wrapper names more callees than the caller's whole budget.
        assert!(cache.insert(cap, Some((Arc::new(calls(cap + 1, 2 * budget)), relax_codegen::opt::ATTR_ALWAYS))).is_some());
        let mut loop_root = calls(1, cap);
        loop_root.blocks[0].term = rir::Term::Jump(0);
        let snap = cache.snapshot(InlineScope::All, 0, &loop_root, |batch| {
            assert_eq!(batch.len(), budget as usize - 1);
            for (_, entry) in batch { *entry = offer(Func::new("leaf".into(), 1)); }
        });
        assert_eq!(snap.iter().map(|s| s.0).collect::<Vec<_>>(), (cap..cap + budget).collect::<Vec<_>>());

        let flat = cache.snapshot(InlineScope::All, 0, &calls(1, cap), |batch| {
            assert_eq!(batch.len(), budget as usize - 1);
            for (_, entry) in batch { *entry = offer(Func::new("leaf".into(), 1)); }
        });
        assert_eq!(flat.len(), budget as usize);

        // A loop call is gathered ahead of the setup before it, and every
        // distinct callee of the body itself still has a place.
        let mut root = calls(cap + 1, cap);
        root.block();
        root.blocks[0].term = rir::Term::Jump(1);
        root.blocks.at_mut(1).push(root.ops.call(Callee::Fn(2 * cap + 1), [], []), 0);
        root.blocks[1].term = rir::Term::Jump(1);
        let snap = cache.snapshot(InlineScope::All, 0, &root, |batch| {
            for (_, entry) in batch { *entry = offer(Func::new("leaf".into(), 1)); }
        });
        assert_eq!(snap.len(), cap as usize + 1);
        assert_eq!(snap[0].0, 2 * cap + 1);

        // The loop's subtree is complete before the one-time setup.
        let wrapper = 2 * cap + 1;
        let snap = cache.snapshot(InlineScope::All, 0, &root, |batch| {
            for (id, entry) in batch {
                let mut f = calls(wrapper + 1, cap);
                f.blocks.at_mut(0).truncate(if *id == wrapper { 2 } else { 0 });
                *entry = offer(f);
            }
        });
        assert_eq!(snap.len(), cap as usize + 3);
        assert_eq!(snap[..3].iter().map(|x| x.0).collect::<Vec<_>>(), [wrapper, wrapper + 1, wrapper + 2]);

        // A chain is followed for a bounded number of calls.
        let chain = cache.snapshot(InlineScope::All, 0, &calls(1000, 1), |batch| {
            for (id, entry) in batch { *entry = offer(calls(*id + 1, 1)); }
        });
        assert_eq!(chain.len(), SNAPSHOT_DEPTH);
    }

    #[test]
    fn snapshot_resumes_a_wide_loop_before_following_its_accessors() {
        let body = |ids: std::ops::Range<u32>| {
            let mut f = Func::new("calls".into(), 1);
            f.block();
            f.blocks.at_mut(0).set_insts(ids.map(|id| f.ops.call(Callee::Fn(id), [], [])).collect::<Vec<_>>(), 0);
            f.blocks[0].term = Term::Ret0;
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
        f.params.push(c.into());
        for _ in 0..4 { f.block(); }
        let call = f.ops.call(Callee::Fn(1), [], []);
        f.blocks.at_mut(0).push(call, 0);
        f.blocks[0].term = rir::Term::Invoke(1, 2);
        f.blocks[1].term = rir::Term::Ret0;
        let call1 = f.ops.call(Callee::Fn(2), [], []);
        f.blocks.at_mut(2).push(call1, 0);
        f.blocks[2].term = rir::Term::Branch(c, 2, 3);
        f.blocks[3].term = rir::Term::Resume;
        assert!(calls_slot(&f, 2));
        let cache = InlineRirCache::new(1 << 20);
        let snap = cache.snapshot(InlineScope::All, 0, &f, |batch| {
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].0, 1);
            batch[0].1 = offer(Func::new("leaf".into(), 1));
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
            f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(v, 1); work], 0);
            f.blocks.at_mut(0).extend(children.iter().map(|&c| f.ops.call(Callee::Fn(c), [], [])), 0);
            f.blocks[0].term = Term::Ret0;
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

    /// A bounded function's limit binds at every depth of a call outside its loops, but
    /// `#[inline(always)]`; what a loop reaches has none.
    #[test]
    fn a_small_scope_offers_only_small_or_forced_callees_outside_loops() {
        let body = |children: std::ops::Range<u32>, work: usize| {
            let mut f = Func::new("node".into(), 1);
            let v = f.vreg(Cls::I);
            f.block();
            f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(v, 1); work], 0);
            f.blocks.at_mut(0).extend(children.map(|c| f.ops.call(Callee::Fn(c), [], [])), 0);
            f.blocks[0].term = Term::Ret0;
            Arc::new(f)
        };
        let cache = InlineRirCache::new(1 << 20);
        for (id, children, work, attrs) in [(1, 4..6, 5, 0), (2, 6..7, 30, 0), (3, 0..0, 30, relax_codegen::opt::ATTR_ALWAYS),
            (4, 0..0, 5, 0), (5, 0..0, 30, 0), (6, 0..0, 5, 0)] {
            assert!(cache.insert(id, Some((body(children, work), attrs))).is_some());
        }
        let ids = |scope| cache.snapshot(scope, 0, &body(1..4, 0), |_| unreachable!()).iter().map(|s| s.0).collect::<Vec<_>>();
        assert_eq!(ids(InlineScope::Small(25)), [1, 3, 4]);
        assert_eq!(ids(InlineScope::All), [1, 2, 3, 4, 5, 6]);
        // block 0 calls 3 and 5, then block 1 calls 2 again and again
        let mut looped = Arc::unwrap_or_clone(body(3..4, 0));
        let calls: Vec<Inst> = [5, 2].map(|c| looped.ops.call(Callee::Fn(c), [], [])).into();
        looped.blocks.at_mut(0).push(calls[0], 0);
        looped.block();
        looped.blocks.at_mut(1).push(calls[1], 0);
        looped.blocks[0].term = Term::Jump(1);
        looped.blocks[1].term = Term::Jump(1);
        let taken: Vec<u32> = cache.snapshot(InlineScope::Small(25), 0, &looped, |_| unreachable!()).iter().map(|s| s.0).collect();
        assert_eq!(taken, [2, 6, 3], "5 is large and runs once");
        // What a callee was before it was simplified counts outside loops, whoever asked first.
        let cache = InlineRirCache::new(1 << 20);
        for id in [2, 3, 5] { assert!(cache.store(id, Some((body(0..0, 5), Some(0))), if id == 3 { 25 * SHRINK } else { 25 * SHRINK + 1 }, None).is_some()); }
        let taken: Vec<u32> = cache.snapshot(InlineScope::Small(25), 0, &looped, |_| unreachable!()).iter().map(|s| s.0).collect();
        assert_eq!(taken, [2, 3]);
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
            assert_eq!(calls_slot(&raw, slots[3]), i != 0, "{} {:?}", raw.name(), raw.blocks.iter().flat_map(|b| calls_in(&raw, b)).collect::<Vec<_>>());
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
            assert!(cache.get(slot, usize::MAX).flatten().is_some());
            calls
        };
        let before = lower();
        assert_eq!(before.len(), 1);
        let wrapper = cache.get(slot, usize::MAX).unwrap().unwrap();
        cache.finish_wave(false, false);
        assert!(cache.get(slot, usize::MAX).flatten().is_some());
        cache.finish_wave(false, false);
        assert!(cache.shard(slot).entries.contains_key(&slot));
        cache.finish_wave(false, false);
        assert!(cache.get(slot, usize::MAX).is_none());
        assert_eq!(*wrapper.0.calls, before[..]);
        assert_eq!(lower(), before);
        for n in 1..=32 { assert!(cache.insert(slot + n * INLINE_SHARDS as u32, Some((Arc::new(wrapper.0.body.thaw()), wrapper.1))).is_some()); }
        assert!(cache.get(slot, usize::MAX).is_none());
        assert_eq!(lower(), before);
        cache.finish_wave(true, false);
        assert_eq!(cache.shard(slot).bytes, (128 << 10) / INLINE_SHARDS as u64 / 256);
    }

    /// A worker makes a shim, a constructor and drop glue as the owner does, its temporary callees resolved.
    #[test]
    fn a_worker_makes_shims_and_glue_as_the_owner_does() {
        isolated_test!(a_worker_makes_shims_and_glue_as_the_owner_does);
        use super::super::{FnKey, ShimInstance, ShimKind, SlotSource, GLUE_DROP};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = super::super::tests::unit_of("made_bodies", r#"#![no_std]
            #[lang = "drop"] pub trait Drop { fn drop(&mut self); }
            pub struct D(pub u32);
            impl Drop for D { fn drop(&mut self) {} }
            pub struct Pair(pub D, pub D);
            pub fn pair(a: Pair) -> u32 { a.0.0 }"#, &["pair"], false);
        u.cache_target_only = true;
        u.front.desktop_parents.get_or_init(Default::default);
        let slots = owner::call(Class::Program, || {
            let FnKey::Inst(def, _) = *u.fns[ids[0] as usize].key() else { unreachable!() };
            let pair = u.tcx.fn_sig(&u.prog, def).unwrap().params(&u.tcx.tys)[0];
            let &crate::types::TyKind::Adt(adt, ..) = u.tcx.tys.kind(pair) else { unreachable!() };
            let shim = ShimInstance { kind: ShimKind::Reify(def, Some(crate::instance::ReifyReason::FnPtr)), args: vec![] };
            let made = [FnKey::Shim(shim), FnKey::Glue(GLUE_DROP, pair)].map(|key| u.create_named_slot(key, SlotSource::Demand));
            [made[0], made[1], u.fn_id(FnKey::Inst(adt, vec![]))]
        });
        for slot in slots {
            assert!(super::super::prefront_slot_once(&u.front, slot), "{}", u.fns[slot as usize].name());
            let worker = super::super::take_desktop_lowered(&u, slot, true, None).unwrap();
            let owner = owner::call(Class::Program, || unlinked_source(&mut u, slot)).unwrap();
            assert_eq!(worker.dump(), owner.dump());
            let (own, other) = (worker.digest.clone().unwrap(), crate::gate::take(&owner));
            assert_eq!((own.raw, &own.slots, &own.syms), (other.raw, &other.slots, &other.syms));
        }
    }

    /// A contended capture waits while worker work remains and drains on the owner once empty.
    #[test]
    fn contended_capture_drains_after_worker_queues() {
        let mut tasks = Tasks { slots: vec![7], next: 0, capacity: 1, turn: 1, ..Default::default() };
        let compiled = rir::Compiled {
            used_features: 0, text_len: 0, code: vec![], pc_map: vec![], frame_size: 0, alloc_sig: 0,
            relocs: vec![], part_calls: vec![], rir_map: vec![], rir_emitted: String::new(),
        };
        let digest = crate::gate::of_func(&Func::new("contended_test".into(), 0));
        let body = Box::new((
            TargetBaseline {
                slot: 7,
                cold: false,
                compiled,
                digest,
                inlined: Vec::new(),
                nounwind: Vec::new(),
                facts: Default::default(),
                bare: true,
            },
            Vec::new().into_boxed_slice(),
        ));
        tasks.contended.push_back((0, body));
        assert!(tasks.request().is_none(), "contended capture must wait while slots remain");
        tasks.next = 1;
        assert!(tasks.has_work());
        assert!(matches!(tasks.pick(), Some(DesktopJob { slot: 7, index: 0, work: OnWorker::Serve(OnOwner::Capture(_)) })));
        assert!(tasks.contended.is_empty());
    }

    /// A program's allocation calls the host allocator from its own body, which is then bound to
    /// the default allocator. A `#[global_allocator]` and a MakepadOS target stay behind a slot.
    #[test]
    fn allocation_calls_the_host_allocator_only_for_a_desktop_default() {
        isolated_test!(allocation_calls_the_host_allocator_only_for_a_desktop_default);
        crate::borrowck::lazy::disable_gandalf();
        let core = r#"#![no_std]
            pub mod intrinsics_rt { extern "relax-intrinsic" { pub fn rust_dealloc(p: usize, size: usize, align: usize); } }
            pub mod heap {
                mod sys { extern "C" { pub fn relax_dealloc(p: usize, size: usize, align: usize); } }
                pub trait Free { fn free(&self, p: usize); }
                pub fn __rdl_dealloc(p: usize, size: usize, align: usize) { unsafe { sys::relax_dealloc(p, size, align) } }
                #[inline(never)] pub fn __rg_dealloc<A: Free>(a: &A, p: usize, size: usize, align: usize) { a.free(p) }
                #[inline] pub fn dealloc(p: usize) { unsafe { crate::intrinsics_rt::rust_dealloc(p, 8, 8) } }
            }
            pub fn release(p: usize) { heap::dealloc(p) }"#;
        let custom = format!("{core}
            pub struct Own; impl heap::Free for Own {{ fn free(&self, p: usize) {{}} }}
            #[global_allocator] static OWN: Own = Own;");
        let bit = rir::IrFeature::AllocatorShim.bit();
        let cases: [(_, _, _, &[&str]); 3] = [("default", core, false, &[]), ("custom", &custom, false, &["__rg_dealloc"]), ("os", core, true, &["__rdl_dealloc"])];
        for (case, source, os, route) in cases {
            let mut session = crate::Session::default();
            session.options.live = false;
            if os { Arm64Llsc.configure(&mut session.options); }
            let (mut u, slots) = super::super::tests::unit_of_session("allocator_route", source, &["dealloc", "release"], session);
            u.cache_target_only = true;
            // The owner's panic hook is silent: check what it saw out here.
            let (raw_ok, callees, kept, copied) = owner::call(Class::Program, || {
                let cache = InlineRirCache::new(RESIDENT_INLINE_BYTES);
                let lower = |u: &mut super::super::Unit, slot| if os { Arm64Llsc.lower_body(u, slot, None) } else { unlinked_source(u, slot) };
                let names = |u: &super::super::Unit, f: &Func| calls(f).map(|id| u.fns[id as usize].name().to_string()).collect::<Vec<_>>();
                let raw = lower(&mut u, slots[0])?;
                raw.verify()?;
                let (raw_ok, callees) = (raw.used_features & bit != 0, names(&u, &raw));
                let callee = cache.candidate(&u, slots[0], raw, relax_codegen::opt::ATTR_SRC_HINT);
                let kept = callee.is_some();
                let Some(callee) = callee.filter(|_| case == "default") else { return Ok((raw_ok, callees, kept, None)) };
                let mut caller = lower(&mut u, slots[1])?;
                let before = (calls_slot(&caller, slots[0]), caller.used_features & bit != 0);
                let get = |id| (id == slots[0]).then(|| (Arc::as_ptr(&callee.0), callee.1));
                let lim = super::super::o1_inline_limits(&u.prog.session.options, "release");
                relax_codegen::opt::inline_calls(&u.prog.session.options, &mut caller, slots[1], &get, &|_| false, &lim);
                caller.verify()?;
                Ok::<_, String>((raw_ok, callees, true, Some((before, names(&u, &caller), caller.used_features & bit != 0))))
            }).unwrap_or_else(|e| panic!("{case}: {e}"));
            assert!(raw_ok, "{case} depends on the program's allocator");
            assert_eq!(kept, case != "custom", "{case}");
            assert_eq!(callees.len(), route.len(), "{case}: {callees:?}");
            assert!(callees.iter().zip(route).all(|(c, r)| c.contains(r)), "{case}: {callees:?}");
            // The caller that takes the body calls the host allocator too, and depends on it.
            assert_eq!(copied, (case == "default").then(|| ((true, false), vec![], true)), "{case}");
        }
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
            pub fn recurse(x: u64) -> u64 { if x < 2 { x } else { recurse(x >> 1) ^ recurse(x >> 2) } }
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
            walk.follow_emitted(&u, &body, Follower::Owner);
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
                for i in raw.blocks.iter().flat_map(|b| b.insts) {
                    let Some(CallRef { callee: Callee::Asm(a), args, rets, .. }) = raw.ops.as_call(i) else { continue };
                    let a = raw.ops.asm(a);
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
                let mut i = asm_call(&mut raw.blocks, &raw.ops);
                edit_asm(&mut raw.ops, &mut i, |a| a.code.extend_from_slice(&0xd65f_03c0u32.to_le_bytes())); // RET
                drop(i);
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
                    let mut i = asm_call(&mut raw.blocks, &raw.ops);
                    assert_eq!(raw.ops.as_call(&i).unwrap().args.len(), n);
                    edit_asm(&mut raw.ops, &mut i, |asm| {
                        asm.code = bytes;
                        asm.writes = writes;
                    });
                    drop(i);
                    assert!(Arm64Llsc.emit(&u.prog.session.options, &raw).is_err());
                }
            }
        });
        assert!(!u.fns.iter().any(|f| f.is_compiled()));
    }

    #[test]
    fn target_baseline_inlines_the_repeated_calls_of_a_loop() {
        isolated_test!(target_baseline_inlines_the_repeated_calls_of_a_loop);
        rir::force_verify_passes();
        let mut opts = options(Arm64Lse);
        opts.live = true;
        let mut leaf = Func::new("step".into(), 0);
        let (x, y) = (leaf.vreg(Cls::I), leaf.vreg(Cls::I));
        leaf.params.push(x.into());
        leaf.push_ret(Cls::I);
        leaf.block();
        leaf.blocks.at_mut(0).push(Inst::IBinI(rir::IOp::Add, rir::I64, y, x, 1), 1);
        leaf.blocks[0].term = Term::Ret1(y);
        let attrs = relax_codegen::opt::ATTR_ALWAYS | relax_codegen::opt::ATTR_PATCHABLE;
        let mut f = Func::new("repeat".into(), 0);
        let (again, v) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(again.into());
        f.push_ret(Cls::I);
        for _ in 0..3 { f.block(); }
        f.blocks.at_mut(0).push(Inst::Iconst(v, 0), 9);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).replace(&vec![f.ops.call(Callee::Fn(1), [v], [v]); 3], &vec![10, 11, 12]);
        f.blocks[1].term = Term::Branch(again, 1, 2);
        f.blocks[2].term = Term::Ret1(v);
        let snap = [(1, Arc::new(InlineBody::new(Arc::new(leaf))), attrs)];
        let policy = TargetPolicy { marked: true, ..PLAIN };
        let body = TargetBaseline::build(&opts, 0, Arc::new(f), None, policy, &snap, |cg| {
            assert!(!calls_slot(cg, 1), "the loop must actually inline the calls");
            cg.verify()?;
            Arm64Lse.emit_body(&opts, cg, |_| Some(SymClass::Far), true, true)
        }).unwrap();
        assert_eq!(body.inlined, [1]);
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
                let body = TargetBaseline::build(opts, slot, raw, None, policy, &snap, |cg| {
                    let c = Arm64Llsc.emit_body(opts, cg, |s| classes.get(&s.id).copied(), true, true)?;
                    frames.push((cg.aux().inl_slots.contains(&helper), c.frame_size));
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
                let recursive = raw.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(raw.ops.as_call(i), Some(CallRef { callee: Callee::Fn(c), .. }) if c == slot));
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
            let (x, y) = (f.params[0].vreg, rir::VReg(1));
            let r = PReg::int(0);
            let audited = rir::AsmMemContract { present: true, bounded: true, ..Default::default() };
            let leaf = |code: &[u8], mem| rir::AsmBlock { code: code.to_vec(), ins: vec![r], outs: vec![r], regs: 1 << r.bit(), writes: 1 << r.bit(), mem, ..rir::AsmBlock::opaque(vec![]) };
            let mut portable = |a: rir::AsmBlock| {
                let a = f.ops.new_asm(a);
                f.blocks.at_mut(0).set(0, f.ops.call(Callee::Asm(a), [x], [y]));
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
            let x = f.params[0].vreg;
            let y = rir::VReg(1);
            // (one argument and one result: held in the instruction)
            let invoke = |c| rir::OpPool::default().call(c, [x], [y]);
            let host = |f: &mut Func, s| f.ops.call(Callee::Host(s), [x], [y]);
            let call = host(&mut f, u.rs.panic_site);
            f.blocks.at_mut(0).set(0, call);
            assert!(checked_digest(&u, &f).is_ok());
            let storage = u.syms.intern(crate::syms::SymKind::Provided("static:test".into()), 0);
            for s in [u.lit_sym(b"data"), storage, u.rs.tls_base, u.rs.coverage_disabled] {
                let call = host(&mut f, s);
                f.blocks.at_mut(0).set(0, call);
                assert!(checked_digest(&u, &f).is_err());
            }
            let target = f.vreg(Cls::I);
            let addr = f.vreg(Cls::I);
            f.blocks.at_mut(0).set_insts(vec![Inst::Mov(addr, x), Inst::Mov(target, addr), invoke(Callee::Indirect(target))], 11);
            assert!(checked_digest(&u, &f).is_ok());
            f.blocks.at_mut(0).set(0, Inst::Iconst(addr, 42));
            assert!(f.verify().is_ok());
            assert!(checked_digest(&u, &f).is_err());
            // a block no path from the entry reaches (a diverging arm's) defines no called pointer
            f.blocks.at_mut(0).set_insts(vec![Inst::Mov(addr, x), Inst::Mov(target, addr)], 11);
            let join = f.block();
            let dead = f.block();
            f.blocks.at_mut(join as usize).set_insts(vec![invoke(Callee::Indirect(target))], 11);
            f.blocks[join as usize].term = std::mem::replace(&mut f.blocks[0].term, Term::Jump(join));
            f.blocks.at_mut(dead as usize).set_insts(vec![Inst::Iconst(addr, 0), Inst::Mov(target, addr)], 11);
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
            assert!(raw.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(raw.ops.as_call(i), Some(CallRef { callee: Callee::Indirect(_), .. }))));
            let reach = relax_backend::regalloc::reachable(&raw);
            for (b, _) in raw.blocks.iter().zip(&reach).filter(|(_, r)| !**r) {
                assert!(b.insts.iter().all(|i| { let mut defs = false; i.defs(&raw.ops, |_| defs = true); !defs }), "a dead block writes: {:?}", b.insts);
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
        f.blocks.at_mut(0).set(0, f.ops.call(Callee::Fn(7), [f.params[0].vreg], [rir::VReg(1)]));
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
        f.params.push(value.into());
        f.blocks.at_mut(0).set(0, Inst::AtomicRmw(RmwOp::Add, Mem::Int(8, false), AtomOrd::Relaxed, rir::VReg(1), f.params[0].vreg, value));
        for t in [Arm64Llsc, Arm64Lse] {
            let c = t.emit(&options(t), &f).unwrap();
            assert_ne!(c.used_features & rir::IrFeature::Atomics.bit(), 0);
            let ldadd = c.code[..c.text_len as usize].chunks_exact(4).any(|w| u32::from_le_bytes(w.try_into().unwrap()) & 0xffe0_fc00 == 0xf820_0000);
            assert_eq!(ldadd, t == Arm64Lse);
        }
    }

    /// A caller that holds a future is lowered from the future's size, which a lowering of its poll
    /// function finds: with the caller reached first (another app's stored bodies change what is),
    /// that lowering is still made of the checked body, since it is the one the walk compiles.
    #[test]
    fn a_future_sized_before_its_body_is_reached_is_lowered_as_checked_code() {
        isolated_test!(a_future_sized_before_its_body_is_reached_is_lowered_as_checked_code);
        use crate::jit::{CHECK_FIRST, FnKey};
        CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
        let source = r#"#![no_std]
            #[lang = "ResumeTy"] pub struct ResumeTy;
            #[lang = "Poll"] pub enum Poll<T> { #[lang = "Ready"] Ready(T), #[lang = "Pending"] Pending }
            #[inline(never)] fn both(a: &mut u32, b: &mut u32) -> u32 { *a = 1; *b = 2; *a }
            async fn step(a: &mut u32, b: &mut u32) -> u32 { both(a, b) }
            pub fn start(a: &mut u32, b: &mut u32) { let _f = step(a, b); }"#;
        let (mut u, slots) = super::super::tests::unit_of("future_first", source, &["start"], false);
        crate::borrowck::event::set_app_scope(vec![u.prog.file_paths[0].clone()]);
        u.cache_target_only = true;
        crate::syms::set_unit(&mut *u);
        owner::call(Class::Program, || {
            let start = slots[0];
            u.certify_owner(start);
            assert!(u.verdict_clean(start));
            unlinked_source(&mut u, start).unwrap();
            let kept: Vec<u32> = (0..u.fns.len() as u32).filter(|id| u.coro_rir.get(id).is_some()).collect();
            let [poll] = kept[..] else { panic!("one future was sized: {kept:?}") };
            let DesktopBody::Lowered { raw, .. } = DesktopWalk::lower(&mut u, poll).unwrap() else { panic!("a poll function is no import") };
            assert!(!raw.plain_calls());
            let twins: Vec<_> = (0..u.fns.len()).filter(|&i| matches!(u.fns[i].key(), FnKey::Plain(_))).map(|i| u.fns[i].name().to_string()).collect();
            assert!(twins.is_empty(), "nothing certifies {twins:?}");
        });
        std::mem::forget(u);
    }

    /// Both arm64 partitions take a dot product as the legaliser's expansion, never sdot / udot,
    /// and refuse a CPU with them; that CPU's code of the same body is one sdot.
    #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
    #[test]
    fn dot_products_stay_portable() {
        let mut f = Func::new("dot".into(), 1);
        let p = f.vreg(Cls::I);
        f.params.push(p.into());
        let [acc, a, b, d] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.block();
        f.blocks.at_mut(0).set_insts(vec![Inst::VLoad(acc, p, 0), Inst::VLoad(a, p, 16), Inst::VLoad(b, p, 32), Inst::VX3(rir::VX::SDot, d, acc, a, b), Inst::VStore(p, 0, d)], 11);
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
        f.aux_mut().cabi = Some(sig.clone());
        let sig = f.ops.new_csig(*sig);
        f.blocks.at_mut(0).set(0, f.ops.call(Callee::CHost(Sym::new(1), sig), [f.params[0].vreg], [rir::VReg(1)]));
        for (t, conv) in [(Arm64Llsc, CConv::Aapcs64), (X86_64, CConv::SysV64)] {
            let c = t.emit(&options(t), &f).unwrap();
            let mut explicit = f.clone();
            explicit.aux_mut().cabi.as_mut().unwrap().conv = conv;
            let set = |f: &mut Func, conv| f.ops.edit_csig(&mut *f.blocks.at_mut(0).inst_mut(0), |s| { s.conv = conv; Ok::<(), String>(()) }).unwrap();
            set(&mut explicit, conv);
            assert_eq!(c.code, t.emit(&options(t), &explicit).unwrap().code);
            assert_eq!(f.aux().cabi.as_ref().unwrap().conv, CConv::Host);
            set(&mut explicit, CConv::Win64);
            assert!(t.emit(&options(t), &explicit).is_err());
            let mut wrong = f.clone();
            wrong.aux_mut().cabi.as_mut().unwrap().conv = CConv::Win64;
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
        f.blocks.at_mut(0).set_insts(vec![
            Inst::Addr(d, domain.plus(8)), Inst::Addr(p, pool),
            Inst::Store(Mem::Int(8, false), p, 0, d), Inst::Addr(q, domain.plus(-8)),
        ], 11);
        f.blocks[0].term = Term::Ret1(q);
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
        f.blocks.at_mut(0).set(0, Inst::Addr(d, Sym::new(u32::MAX)));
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
        let barrier = f.ops.new_asm(rir::AsmBlock::opaque(vec![]));
        for i in [Inst::TlsAddr(y, addr), Inst::TlsStatic(y, addr), Inst::Addr(y, addr),
            f.ops.call(Callee::Asm(barrier), [], []),
            f.ops.call(Callee::Part(None), [], []), Inst::Coverage(f.ops.new_coverage(0, 1, addr))] {
            f.blocks.at_mut(0).set(0, i);
            assert!(t.emit(&o, &f).is_err());
        }
        f.blocks.at_mut(0).set(0, Inst::Addr(y, addr));
        let domain = X86_64.emit_with_symbols(&options(X86_64), &f, |_| Some(SymClass::Domain)).unwrap();
        assert!(domain.relocs.iter().any(|r| r.target == Reloc::Sym(addr) && r.kind == RelocKind::Imm32));
        let c = t.emit_with_symbols(&o, &f, |_| Some(SymClass::Near)).unwrap();
        let r = c.relocs.iter().find(|r| r.kind == RelocKind::Pool64 && r.target == Reloc::Sym(addr)).unwrap();
        assert_eq!(&c.code[r.at as usize..][..8], &[0; 8]);
        f.aux_mut().pending.push(1);
        assert!(t.emit_with_symbols(&o, &f, |_| Some(SymClass::Near)).is_err());
    }
}
