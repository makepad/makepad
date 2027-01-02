//! Semantic cache epochs for Relax JIT code and front images.
//!
//! AI and engineer decision guide for developer machines, Devhub and MakepadOS:
//! - Leave all epochs unchanged for linker speed, cache I/O, diagnostics, CLI,
//!   logging, CodePool/exec.rs, makepad-remote, comments, tests or scheduling.
//! - When better passes or register allocation leave old O3 code correct, bump
//!   the relevant OPT_EPOCH_* for background work. Keep old code runnable.
//! - For a fix confined to one recorded feature, bump its FEATURE_EPOCHS_*
//!   entry for the affected backend or COMMON. CoreAbi covers every code row.
//!   Use CORRECTNESS_EPOCH_* for changes to other artifacts or key semantics,
//!   including base proc-macro semantics in COMMON.
//! - Bump STORE_FORMAT_VERSION for incompatible stores, RUNTIME_ABI_EPOCH for
//!   runtime ABI breaks and FRONT_LAYOUT_EPOCH for parser or mapped image changes.
//! - Bump POOL_ABI_EPOCH when the global function pool's producer contract
//!   changes: its wire schemas, the immutable dispatch contract or the checked
//!   code publication it relies on. Bump MAKEPADOS_PAL_VERSION with the kernel
//!   PAL a MakepadOS pool is built against. Neither touches v1 code keys.
//!   Record each bump with its date and reason below.

pub use relax_backend::rir::{IrFeature, IrFeatureMask};

pub const STORE_FORMAT_VERSION: u32 = 3;
pub const RUNTIME_ABI_EPOCH: u32 = 1;
pub const CORRECTNESS_EPOCH_COMMON: u32 = 12;
pub const CORRECTNESS_EPOCH_X86_64: u32 = 2;
pub const CORRECTNESS_EPOCH_AARCH64: u32 = 1;
pub const OPT_EPOCH_COMMON: u32 = 34;
pub const OPT_EPOCH_X86_64: u32 = 4;
pub const OPT_EPOCH_AARCH64: u32 = 5;
pub const FRONT_LAYOUT_EPOCH: u32 = 2;
/// The global function pool's (v2) producer contract: the immutable dispatch its bodies are built
/// for, the checked code publication its receivers run them after, and the pool wire schemas.
/// Every v2 family key and app seal names it (codegen_id::pool_abi).
pub const POOL_ABI_EPOCH: u32 = 18;
/// The MakepadOS kernel PAL a v2 producer and receiver for MakepadOS are built against (os/abi
/// KERNEL_PAL_VERSION; v20 added checked code publication and the pool's Store protocol, v21
/// the digest of the resident image, v22 vm_mincore page-residency queries, v23 streamed pool file
/// staging, v24 the network card's link speed, v25 source-patch answers with text,
/// v26 platform interrupts, lent pool slots, the clock page and Hard-RT channels).
pub const MAKEPADOS_PAL_VERSION: u32 = 27;

/// Indexed by IrFeature. Keep these out of the global codegen identity. A
/// producer and consumer compare only the bits actually used by each body.
pub const FEATURE_EPOCHS_COMMON: [u16; 64] = {
    let mut epochs = [1; 64];
    // indexed vector and atomic accesses count as reads and writes of the stack slots they reach
    epochs[IrFeature::SimdV128 as usize] = 2;
    epochs[IrFeature::SimdV256 as usize] = 2;
    epochs[IrFeature::SimdAvx512 as usize] = 2;
    epochs[IrFeature::Atomics as usize] = 2;
    epochs[IrFeature::AllocatorShim as usize] = 2;
    epochs
};
pub const FEATURE_EPOCHS_X86_64: [u16; 64] = {
    let mut epochs = [1; 64];
    epochs[IrFeature::SimdV256 as usize] = 2;
    epochs
};
pub const FEATURE_EPOCHS_AARCH64: [u16; 64] = {
    let mut epochs = [1; 64];
    epochs[IrFeature::IntArith as usize] = 2;
    epochs[IrFeature::SimdV128 as usize] = 2;
    epochs
};

pub fn feature_epoch_digest(used_mask: IrFeatureMask, arch: &str) -> u64 {
    let target = match arch {
        "x86_64" => &FEATURE_EPOCHS_X86_64,
        "aarch64" => &FEATURE_EPOCHS_AARCH64,
        _ => &FEATURE_EPOCHS_COMMON,
    };
    digest_with_epochs(used_mask, &FEATURE_EPOCHS_COMMON, target)
}

fn digest_with_epochs(used_mask: IrFeatureMask, common: &[u16; 64], target: &[u16; 64]) -> u64 {
    let mut bits = used_mask | IrFeature::CoreAbi.bit();
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    while bits != 0 {
        let i = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let pair = ((common[i] as u64) << 16) | target[i] as u64;
        h = (h ^ ((i as u64) << 32 | pair)).wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn target_epoch(arch: &str, x86_64: u32, aarch64: u32) -> u32 {
    match arch {
        "x86_64" => x86_64,
        "aarch64" => aarch64,
        _ => 0,
    }
}

/// Four little-endian words in the code key. The target tag identifies the CPU
/// even when both backends have the same epoch.
pub fn correctness_id_for_arch(arch: &str) -> u128 {
    correctness_id(arch, CORRECTNESS_EPOCH_X86_64, CORRECTNESS_EPOCH_AARCH64)
}

fn correctness_id(arch: &str, x86_64: u32, aarch64: u32) -> u128 {
    let target = target_epoch(arch, x86_64, aarch64);
    STORE_FORMAT_VERSION as u128
        | (RUNTIME_ABI_EPOCH as u128) << 32
        | (CORRECTNESS_EPOCH_COMMON as u128) << 64
        | (target as u128) << 96
}

/// Background optimization quality, independent of stored code validity.
pub fn opt_epoch_for_arch(arch: &str) -> (u32, u32) {
    (OPT_EPOCH_COMMON, target_epoch(arch, OPT_EPOCH_X86_64, OPT_EPOCH_AARCH64))
}

#[cfg(test)]
#[path = "../tests/unit/codegen_id.rs"]
mod codegen_id_tests;

// Epoch history:
// 2026-12-13  All epochs start at 1 for the first semantic cache keys.
// 2026-12-13  STORE_FORMAT_VERSION 1 -> 2: STORE_FORMAT 5 -> 6 and ENTRY_VERSION 47 -> 48 (store-local identity tables, compressed locals/inlines, mapped PC index).
// 2026-12-13  STORE_FORMAT_VERSION 2 -> 3: semantic keys, item-local locations and per-body feature epochs.
// 2026-12-14  POOL_ABI_EPOCH 1, MAKEPADOS_PAL_VERSION 20: the v2 pool's producer contract (immutable dispatch, PAL v20 checked code publication, record schema 1, selector 2). v1 epochs unchanged: no v1 key semantics changed.
// 2026-12-15  MAKEPADOS_PAL_VERSION 20 -> 21: the kernel hands over the digest of the resident image it unpacked.
// 2026-12-15  MAKEPADOS_PAL_VERSION 21 -> 22: add vm_mincore page-residency query for honest mem_valid accounting.
// 2026-12-16  POOL_ABI_EPOCH 1 -> 2: canonical executable records, per-body feature epochs,
//             DiagTail symbolication and installed-version ReloadDeps certificates.
// 2026-12-17  OPT_EPOCH_COMMON 1 -> 2: share large stack slots on mutually exclusive control-flow paths.
// 2026-12-17  FRONT_LAYOUT_EPOCH 1 -> 2: fixed ItemKind tag and deterministic unused bytes in front images.
// 2026-12-17  CORRECTNESS_EPOCH_COMMON 1 -> 2: preserve slice addresses and lengths in evaluated startup tables.
// 2026-12-18  POOL_ABI_EPOCH 2 -> 3: crate-closure input proofs, lexical definition paths,
//             projected desktop dictionaries, content-addressed initializers and stable storage and TLS identities.
// 2026-12-18  POOL_ABI_EPOCH 3 -> 4: FastPages on every paged store (RLXFAST4, dispatch-ABI facts), writable
//             storage named per lowering tier, offset-ordered object pointers and recaptured private initializers.
// 2026-12-18  POOL_ABI_EPOCH 4 -> 5: allocator-specific dispatch proofs, proof-only inline dependencies and shared desktop CodeDB segments.
// 2026-12-18  POOL_ABI_EPOCH 5 -> 6: interned desktop dictionary crate IDs and catalog-pinned desktop index deltas.
// 2026-12-18  MAKEPADOS_PAL_VERSION 22 -> 23: store_stage_open/write/close stream pool files into the store in
//             bounded chunks. POOL_ABI_EPOCH unchanged: the pool's bytes are the same.
// 2026-12-18  CORRECTNESS_EPOCH_X86_64 1 -> 2: fix x64 ibin_imm emitting xor instead of div/idiv/mul/imul for
//             IBinI(Div|Rem|MulHi) outside loops and record their rdx:rax clobbers.
// 2026-12-18  POOL_ABI_EPOCH 6 -> 7: add ABI_A64_DOTPROD (bit 1) to aarch64 pool_wire abi_flags for ARM64 sdot/udot.
// 2026-12-19  POOL_ABI_EPOCH 7 -> 8: a body's feature stamp names the instruction-set extensions its code uses
//             (IrFeature IsaExact .. A64DotProd, bits 21-33, which an epoch-7 receiver refuses as unknown), and
//             its FnRecord::abi_flags are those alone, not the producer's; x86-64 seals add AVX-512BW/DQ.
// 2026-12-19  FEATURE_EPOCHS_X86_64[SimdV256] 1 -> 2: fix x64 emit_lane_pair emitting 128-bit vmovddup instead
//             of 256-bit vbroadcastsd when splatting an f64 into Cls::V256.
// 2026-12-19  CORRECTNESS_EPOCH_COMMON 2 -> 3: O3 full unroll (unroll_const_loops) no longer restarts at its initial
//             value a counter that an enclosing loop carries into the next entry of the unrolled loop.
// 2026-12-20  MAKEPADOS_PAL_VERSION 23 -> 24: net_link_mbps gives the network card's link speed, which
//             paces TCP. POOL_ABI_EPOCH unchanged: the pool's bytes are the same.
// 2026-12-21  CORRECTNESS_EPOCH_COMMON 3 -> 4 for destination forwarding across conditional copies
//             and accesses through retained pointers. These copies carry no dedicated feature bit.
// 2026-12-21  OPT_EPOCH_COMMON 2 -> 3 for switch frequencies and transitive O3 cache preparation.
// 2026-12-21  MAKEPADOS_PAL_VERSION 24 -> 25: ota_patch_reply answers a source patch with text (the
//             edit's diagnostics). POOL_ABI_EPOCH unchanged: the pool's bytes are the same.
// 2026-12-21  CORRECTNESS_EPOCH_COMMON 4 -> 5 for signed overflow tests with mixed-width masks.
//             The arithmetic and bitwise operations have no separate feature bit.
// 2026-12-21  OPT_EPOCH_COMMON 3 -> 4 for frame coloring and word overflow selection.
// 2026-12-21  OPT_EPOCH_AARCH64 1 -> 2 for field extraction, shifted logic and paired copies.
// 2026-12-22  OPT_EPOCH_AARCH64 2 -> 3 for paired save cells and late frames.
// 2026-12-21  CORRECTNESS_EPOCH_COMMON 5 -> 6: core accessors, iterator loops and visible closures lower
//             directly in their caller, raw Vec/VecDeque and pointer operations share one slot, and drop
//             glue names closed TyKind::Shape types structurally. The slots a key reaches and the RIR it
//             lowers to change. POOL_ABI_EPOCH unchanged: no wire schema changed and shape keys are not
//             stored; pool_abi takes this epoch through the codegen id.
// 2026-12-22  POOL_ABI_EPOCH 8 -> 9: function records no longer repeat the name and reload edges their page
//             and certificate hold, and an image page (schema 4) can name a record stored for another
//             function that matches in everything but its identity digests.
// 2026-12-22  POOL_ABI_EPOCH 9 -> 10: function records hold no source rows or inlined calls. A pack (schema 2)
//             keeps its functions' line tables in a LINES section, outside every object's identity.
// 2026-12-22  POOL_ABI_EPOCH 10 -> 11: a release image keys its functions by the build domain and their crates,
//             as a desktop pool does, and lists the crate scopes its certificates hold in. Imports are named
//             under the pool ABI, and an optional one is an input of the crate that declares it.
// 2026-12-22  OPT_EPOCH_COMMON 4 -> 5 for deep inlining in precompiled O3 bodies.
// 2026-12-22  CORRECTNESS_EPOCH_COMMON 6 -> 7: a call from unverified code sees a pointer in an array nested
//             four or more types deep and calls the callee's twin. Stored unverified code may hold the
//             direct call. POOL_ABI_EPOCH unchanged: no wire schema changed.
// 2026-12-23  POOL_ABI_EPOCH 11 -> 12: a function's certificate names each const folded into its body, also
//             those its values were computed from. A live edit of a const could not find an older record.
// 2026-12-23  OPT_EPOCH_COMMON 5 -> 6: a precompiled O3 body without a loop runs the full pass list unless it
//             is tiny, and slot copies are joined in large bodies too.
// 2026-12-23  FEATURE_EPOCHS_COMMON[AllocatorShim] 1 -> 2: a program on the default allocator calls the host
//             allocator from the body that allocates, and no longer through the slot of core's shim.
// 2026-12-23  OPT_EPOCH_X86_64 1 -> 2: x86-64 makes a frame late (x64/late.rs), compares with 0 read the flags of
//             the op that made the value, and a switch indexes its table with the value's own register.
// 2026-12-23  OPT_EPOCH_AARCH64 3 -> 4 for threaded test edges and rounding converts.
// 2026-12-24  POOL_ABI_EPOCH 12 -> 13: a coroutine's dictionary row holds the size, alignment, shape and type
//             digest of its frame, so a front built from sources lays it out as the running code does.
// 2026-12-25  MAKEPADOS_PAL_VERSION 25 -> 26: eight entries for platform interrupts, lent pool slots, the
//             shared clock page and Hard-RT channels end the kernel's table (-ENODEV until a kernel has them).
//             A pool built against PAL 25 is refused: ship pools built with 26 beside the kernel.
//             POOL_ABI_EPOCH unchanged: no wire schema changed.
// 2026-12-27  OPT_EPOCH_COMMON 6 -> 7: merge_lagging_counters removes dual lagging induction counters after
//             loop rotation and unswitch_loops budgets by added instructions across all branches on the condition.
// 2026-12-27  OPT_EPOCH_COMMON 7 -> 8: backend tail::self_loops (wired in tier1_optimize_body_with), ARM64 late
//             frames with caller-saved stand-ins, cold shared epilogues, trap-free noreturn calls, and ARM64 peepholes.
// 2026-12-27  OPT_EPOCH_COMMON 8 -> 9: room for the calls of small bodies, zipped byte loops as vectors,
//             range lengths of loop indices, merged store constants beside their stores.
// 2026-12-27  OPT_EPOCH_COMMON 9 -> 10: precompiled O3 straight-line copy and repeated drop-glue limits in opt.rs.
// 2026-12-27  OPT_EPOCH_COMMON 10 -> 11: ranges.rs chained order search, counting-down loop intervals, and needless
//             mask/sign-extension narrowing.
// 2026-12-27  OPT_EPOCH_COMMON 11 -> 12: compact cold fast_emit (copy coalescing, single-pred reg carry,
//             leaf caller-saved regs, compare fusion, tail jumps, 16-byte micro-SROA, shorter frames).
// 2026-12-27  OPT_EPOCH_COMMON 12 -> 13: x64 scaled LEA / memory ALU / compact imul-test / literal fstore,
//             ARM64 UBFX / sign-bit branch / scalar pair scheduling, and join-branch elision.
// 2026-12-28  OPT_EPOCH_COMMON 13 -> 14: switch.rs packed register LUTs, two-word ASCII bitmasks, and late
//             integer if-conversion.
// 2026-12-28  OPT_EPOCH_COMMON 14 -> 15: regalloc.rs coalesced ABI hints, scalar FP ABI hints, repeat-copy
//             coalescing, call-crossing spill cost, direct imm/pool remat, and O(log n) spill-slot reuse.
// 2026-12-28  POOL_ABI_EPOCH 13 -> 14: FastPages store section 15 certificates as a compact ProofColumn
//             (RLXFAST4 -> RLXFAST5), and precompile packs share identical baseline O3 records per batch.
// 2026-12-28  OPT_EPOCH_COMMON 15 -> 16: vectorize.rs constant/shift u8 & u64 loops, ARM64 paired byte
//             vectors, and loops.rs constant/f32 field store merging.
// 2026-12-28  OPT_EPOCH_COMMON 16 -> 17: passes.rs cross-block/V128 load forwarding, opt.rs repeated-decision
//             threading, early empty-loop exits, load-chain sinking, and loop #[inline(always)] step allowance.
// 2026-12-28  OPT_EPOCH_COMMON 17 -> 18: switch.rs hot-arm retention and folded-range ordering, ARM64 CCMP
//             equality pairing and CSET flag reuse, x64 BMI2 memory shifts and proven u32 high-word compares.
// 2026-12-28  OPT_EPOCH_COMMON 18 -> 19: switch.rs Planner::lead keeps a majority leading range/folded-range
//             test ahead of two-word bitmasks and trees.
// 2026-12-28  OPT_EPOCH_COMMON 19 -> 20: regalloc.rs CallHomes weighs actual reload-before-read sites and
//             path frequencies instead of summing mutually-exclusive branch call weights.
// 2026-12-28  CORRECTNESS_EPOCH_COMMON 7 -> 8: passes.rs forward_loads intersects Func::nonnull and Func::ranged
//             marks when forwarding loads into unmarked raw loads (fixes nonnull_pointers O3 miscompile).
// 2026-12-28  OPT_EPOCH_COMMON 20 -> 21: relax std in-place Vec/VecDeque/slice fills, word-at-a-time ASCII
//             UTF-8/is_ascii scans, and o3_baseline.rs whole-call-tree inlining room (TREE_ROOM = 2500).
// 2026-12-28  OPT_EPOCH_COMMON 21 -> 22: vectorize.rs integer/compare/fixed-block reductions and entry load
//             hoisting, loops.rs cold-call header load sharing and ARM64 shared record field bases.
// 2026-12-28  OPT_EPOCH_X86_64 2 -> 3: x64.rs out-of-line aligned jump tables (-jtpool), RIP-relative 64-bit
//             literal pools (-ipool), BMI1 BEXTR bitfield extraction (-bextr), MOVABS far thunk heads (-thunkimm),
//             and skipping loop-head padding on call-heavy headers (-callpad).
// 2026-12-28  OPT_EPOCH_COMMON 22 -> 23: opt.rs late drop-flag branch folding, post-call private slot load
//             sinking, and packed word-pair splitting.
// 2026-12-29  POOL_ABI_EPOCH 14 -> 15: remove superopt and +guard mid-frame hot-swap wire tags,
//             InlineCopy wait context, and MKPPOOL3 patch-offset edges (v3::EPOCH 1 -> 2).
// 2026-12-29  CORRECTNESS_EPOCH_COMMON 8 -> 9: a panicking drop unwinds through its own frame's cleanup, and
//             std destructors that call user code (BufWriter, Splice, PeekMut, Waker, io::Error, an
//             allocator other than Global) may unwind.
//             OPT_EPOCH_COMMON 23 -> 24: nounwind.rs proves whole call chains and cycles.
// 2026-12-29  OPT_EPOCH_COMMON 24 -> 25: ahead-of-time bodies copy only call-sized callees outside their loops,
//             but for functions marked #[relax(hot)] / O2 / O3 or promoted by a live run (aot_class.rs).
// 2026-12-29  POOL_ABI_EPOCH 15 -> 16: TierRank::O3Full (stored as 5) and v3 Tier::O3Full record which
//             baseline O3 bodies were built in full (v3::EPOCH 2 -> 3); a fast page offers
//             PoolFeatureFlags::SETTLED where its O1 bodies are the precompile's cold decisions.
// 2026-12-29  OPT_EPOCH_COMMON 25 -> 26: a bounded body its inlining round left alone is not optimized again, and
//             calls outside loops take no callee over 7 times their size limit as lowered.
// 2026-12-31  OPT_EPOCH_AARCH64 4 -> 5: arm64.rs copies merged into their definition, narrow logical immediates
//             and right shifts of extended values.
//             OPT_EPOCH_AARCH64 4 -> 5, OPT_EPOCH_X86_64 3 -> 4: ahead-of-time bodies pair a sin and a cos of one
//             value into the combined libm call, as a run's own do (code_mem.rs note_sincos).
// 2026-12-31  FEATURE_EPOCHS_AARCH64[IntArith] 1 -> 2: fix arm64 selects that read a compare's flags under the
//             condition as written, not as emitted (x <= 8191 compares with 8192), and a branch that took the
//             overflow of an add or sub which had overwritten its own operand.
// 2026-12-31  CORRECTNESS_EPOCH_COMMON 9 -> 10: a Rust-ABI result of at most two words that lives in memory (an
//             enum with a payload) returns in registers (lower/ret.rs), and extern "C" trait methods called
//             through a trait object or a reify shim follow their C signature: bodies of either side do not mix.
// 2026-12-31  CORRECTNESS_EPOCH_COMMON 10 -> 11: loads that become one (local_cse, forward_loads) keep a value
//             range (Func::ranged) only where both promised it, for every width.
//             OPT_EPOCH_COMMON 26 -> 27: if_convert makes a branch around one cheap integer operation a select.
// 2026-12-31  OPT_EPOCH_COMMON 27 -> 28: version loops with fixed-array bounds, multi-slice loops and loops
//             whose index is copied in the header.
// 2026-12-31  OPT_EPOCH_COMMON 28 -> 29: a precompiled loop takes in the one #[inline] dispatch body it calls,
//             and longer explicit #[inline] bodies are offered to the inliner.
// 2026-12-31  CORRECTNESS_EPOCH_COMMON 11 -> 12: a panic in a closure capture's drop, or in what a struct update
//             leaves of its base, still drops the rest; the base's leftovers drop at the end of the statement;
//             a value moved out of a Box in a temporary drops once, and a packed capture drops aligned.
// 2026-12-31  FEATURE_EPOCHS_AARCH64[SimdV128] 1 -> 2: fix arm64 vector builds (lane insert, select, fused
//             multiply-add) that overwrote an operand held in a spill window ending at the instruction.
// 2027-01-01  POOL_ABI_EPOCH 16 -> 17: a coroutine's state digest (CoroFrame.shape) names every slot, value and drop
//             flag it saves by its place in the source and its type. An older digest matches no lowering, so each live
//             edit of a pooled coroutine would ask for a restart. Certificates also name consts read through
//             statics, promoted values and coroutines, which an older record leaves out.
// 2027-01-01  POOL_ABI_EPOCH 17 -> 18: a body's proof names every vtable the body makes (ReadKind::VtableMaker),
//             one it reaches only through a promoted constant too. Resume and adoption drop a vtable's own list
//             of makers and rely on those proofs, so a pool whose proofs leave such makers out is not reused.
// 2027-01-01  FEATURE_EPOCHS_COMMON[SimdV128, SimdV256, SimdAvx512, Atomics] 1 -> 2: slot forwarding sees indexed
//             vector, gather, table and atomic accesses (opt.rs forward_slot_dests, promote_dyn_read_slots). Before,
//             a copied slot could keep a value from before such a write.
// 2027-01-01  OPT_EPOCH_COMMON 29 -> 30: pool bodies of more than 1,200 values that have a loop split the live
//             ranges their loops spill, as smaller bodies do; bodies of any size split a value only where its loop's
//             references outweigh the copies, and keep the split only when it costs less. Old code stays correct.
// 2027-01-01  MAKEPADOS_PAL_VERSION 26 -> 27: FaultContext ends with ARM64's link register. The table is that of 26;
//             a kernel and an image of different versions refuse each other as ever. POOL_ABI_EPOCH unchanged.
// 2027-01-01  OPT_EPOCH_COMMON 30 -> 31: a bounded ahead-of-time body is optimized once, behind its copies, and a
//             large one grows by at most half of itself and skips the whole-graph passes. Old code stays correct.
// 2027-01-02  OPT_EPOCH_COMMON 31 -> 32: explicit #[relax(hot)]/O3 bodies keep unbounded inlining while unmarked
//             cold/streaming bodies use bounded tiny inlining (18/32/140), six-field SROA, leaf-loop FP pinning,
//             destination forwarding and x64 rep movsb copy compaction. Old code stays ABI-compatible and correct.
// 2027-01-02  OPT_EPOCH_COMMON 32 -> 33: streamed bodies inline forced wrappers with cleanup edges, forward large
//             aggregate results, sink checked-branch FP fallbacks, and retain FP registers / share cells in FastEmit;
//             x64 shortens proven unsigned range checks after narrow loads (canonical on bare metal). Old code stays correct.
// 2027-01-02  OPT_EPOCH_COMMON 33 -> 34: core marked generics narrow to streaming unless a marked caller or scalar/hot
//             payload applies; Vec/IntoIter/RawTable/Box share layout-driven drop and release helpers. Old code stays correct.
