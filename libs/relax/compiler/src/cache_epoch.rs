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
pub const CORRECTNESS_EPOCH_COMMON: u32 = 6;
pub const CORRECTNESS_EPOCH_X86_64: u32 = 2;
pub const CORRECTNESS_EPOCH_AARCH64: u32 = 1;
pub const OPT_EPOCH_COMMON: u32 = 5;
pub const OPT_EPOCH_X86_64: u32 = 1;
pub const OPT_EPOCH_AARCH64: u32 = 3;
pub const FRONT_LAYOUT_EPOCH: u32 = 2;
/// The global function pool's (v2) producer contract: the immutable dispatch its bodies are built
/// for, the checked code publication its receivers run them after, and the pool wire schemas.
/// Every v2 family key and app seal names it (codegen_id::pool_abi).
pub const POOL_ABI_EPOCH: u32 = 9;
/// The MakepadOS kernel PAL a v2 producer and receiver for MakepadOS are built against (os/abi
/// KERNEL_PAL_VERSION; v20 added checked code publication and the pool's Store protocol, v21
/// the digest of the resident image, v22 vm_mincore page-residency queries, v23 streamed pool file
/// staging, v24 the network card's link speed, v25 source-patch answers with text).
pub const MAKEPADOS_PAL_VERSION: u32 = 25;

/// Indexed by IrFeature. Keep these out of the global codegen identity. A
/// producer and consumer compare only the bits actually used by each body.
pub const FEATURE_EPOCHS_COMMON: [u16; 64] = [1; 64];
pub const FEATURE_EPOCHS_X86_64: [u16; 64] = {
    let mut epochs = [1; 64];
    epochs[IrFeature::SimdV256 as usize] = 2;
    epochs
};
pub const FEATURE_EPOCHS_AARCH64: [u16; 64] = [1; 64];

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
// 2026-12-22  OPT_EPOCH_COMMON 4 -> 5 for deep inlining in precompiled O3 bodies.
