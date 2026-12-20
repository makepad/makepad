//! Compatibility of stored code and mapped front images. Binary diagnostics use
//! RELAX_PROVENANCE separately. See [crate::cache_epoch] before changing semantics.
//! A function's own inputs, including provided-crate bindings, remain in its key.
use crate::cache_epoch;
use crate::sip::Sip128;
use std::env::consts::ARCH;
use std::mem::{align_of, offset_of, size_of};
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "../../base/src/sip.rs"]
mod const_sip;

pub const CFG_RELAX: bool = cfg!(relax);
#[cfg(not(relax))]
pub const RUSTC_VERSION: &str = env!("RELAX_RUSTC_VERSION");
#[cfg(relax)]
pub const RUSTC_VERSION: &str = crate::RUSTC_VERSION;

/// The four little-endian words of cache_epoch::correctness_id_for_arch(ARCH).
pub const CORRECTNESS_ID: u128 = {
    use crate::cache_epoch::*;
    let target = if cfg!(target_arch = "aarch64") { CORRECTNESS_EPOCH_AARCH64 }
        else if cfg!(target_arch = "x86_64") { CORRECTNESS_EPOCH_X86_64 }
        else { 0 };
    STORE_FORMAT_VERSION as u128 | (RUNTIME_ABI_EPOCH as u128) << 32
        | (CORRECTNESS_EPOCH_COMMON as u128) << 64 | (target as u128) << 96
};

/// Front images map native arrays of AST nodes (relax-base image::Pod). Equal
/// sizes can hide different field offsets after a rustc upgrade. The layout epoch
/// also covers changes to the meaning of fields and enum discriminants.
pub const FRONT_ID_FULL: u128 = {
    use crate::ast::{Expr, FnSig, Item, Pat, Ty};
    let mut h = const_sip::Sip128::new();
    h.str("relax-front-epoch-v1");
    // Relax lays out its own types when running itself. Its in-process
    // build script answer (unitgraph::relax_compiler_answer) has no rustc.
    if CFG_RELAX { h.str("relax"); }
    h.str(RUSTC_VERSION);
    h.u32(cache_epoch::FRONT_LAYOUT_EPOCH);
    let words = [
        size_of::<FnSig>(), align_of::<FnSig>(), offset_of!(FnSig, params),
        offset_of!(FnSig, ret), offset_of!(FnSig, lazy_body),
        size_of::<Item>(), offset_of!(Item, kind), offset_of!(Item, name),
        size_of::<Expr>(), size_of::<Pat>(), size_of::<Ty>(),
    ];
    let mut i = 0;
    while i < words.len() {
        h.u64(words[i] as u64);
        i += 1;
    }
    h.finish128()
};

pub const FRONT_ID: u64 = FRONT_ID_FULL as u64;
pub fn front_id() -> u128 { target_keys().map_or(FRONT_ID_FULL, |k| k.front) }

/// The first run store is created by a parser worker, before snapshot_session
/// constructs the cache_target_only unit. Require that same explicit target here.
#[derive(Clone, Copy)]
pub struct TargetKeyOverride {
    codegen: u128,
    front: u128,
    tag: &'static str,
}

impl TargetKeyOverride {
    pub fn for_prewarm(session: &crate::Session, target: crate::jit::cache_target::MakepadOsTarget,
        codegen: u128, front: u128) -> Result<Self, String> {
        let opts = &session.options;
        if opts.check_target != target.check_target() || opts.cpu != target.cpu()
            || opts.target != target.check_target().triple() || opts.live || opts.no_codegen
            || opts.ctfe != crate::options::Ctfe::On || !opts.cfgs.iter().any(|s| s == "makepad_os") {
            return Err("target cache keys require a configured MakepadOS prewarm session".into());
        }
        Ok(Self { codegen, front, tag: target.tag() })
    }
}

static TARGET_KEYS: std::sync::RwLock<Option<TargetKeyOverride>> = std::sync::RwLock::new(None);
static HAS_TARGET_KEYS: AtomicBool = AtomicBool::new(false);

/// A dedicated cache producer sets this before parsing and restores it after
/// the writers finish. Never initialize the native key with a target tag.
pub fn set_target_key_override(target: Option<TargetKeyOverride>) -> Option<TargetKeyOverride> {
    let mut slot = TARGET_KEYS.write().unwrap_or_else(|e| e.into_inner());
    let old = std::mem::replace(&mut *slot, target);
    HAS_TARGET_KEYS.store(slot.is_some(), Ordering::Release);
    old
}

fn target_keys() -> Option<TargetKeyOverride> {
    if !HAS_TARGET_KEYS.load(Ordering::Acquire) { return None; }
    *TARGET_KEYS.read().unwrap_or_else(|e| e.into_inner())
}

/// Layout certificate for the raw arrays in mapped front images. Keep this
/// list in step with image::Pod and the store and collected index records.
pub const POD_LAYOUT_HASH_FULL: u128 = {
    use crate::ast::*;
    use crate::lexer::Tok;
    use crate::store::Ix;

    let mut h = const_sip::Sip128::new();
    h.str("relax-pod-layout-v1");
    macro_rules! layout {
        ($($ty:ty $(=> [$($field:ident),*])?),* $(,)?) => {$(
            h.u64(size_of::<$ty>() as u64);
            h.u64(align_of::<$ty>() as u64);
            $($(h.u64(offset_of!($ty, $field) as u64);)*)?
        )*};
    }
    layout! {
        u8, u16, u32, u64, (u32, u32, u32), Tok => [kind, lo, hi],
        Arm => [attrs, pat, guard, body], AsmOp => [name, dir, reg, explicit, input, output],
        Attr => [inner, toks], Block => [lo, hi], Bound, ClosureParam => [attrs, pat, ty],
        Expr => [lo], SpanOverflow => [id, hi], ExprId, FieldExpr => [name, expr],
        FieldPat => [name, pat], FnPtr => [hrtb, unsafe_, abi, params, ret, variadic],
        GenericArg, GenericArgs, GenericParam => [attrs, name, kind], Ident => [lo, hi],
        ItemId, MacArgs => [exprs, repeat, pat, guard, asm], Pat, PatId, PathSeg,
        PathSegOverflow => [name, kind_args], QSelf => [ty, trait_path], Stmt, Ty, TyId,
        Item => [ranges, attrs, name, kind, lo, hi],
        FnSig => [konst, asyncness, unsafe_, abi, generics, self_param, self_param_pos, params, variadic, ret, lazy_body],
        Param => [attrs, pat, ty], FieldDef => [attrs, vis, name, ty, default, ty_span],
        Variant => [attrs, name, data, disc], UseTree, WherePred, MethodCallRow => [seg, args],
        ForRow => [pat, iter, body, label], ClosureRow => [is_move, is_async, is_static, params, ret, body, inherit_overflow_checks],
        StructRow => [path, base], TupleStructPatRow => [path, fields], StructPatRow => [path],
        MacCall => [path, delim, toks, args], WhileRow => [cond, body, label],
        LetStmt => [pat, ty, init, else_], AttrsStmt => [expr], UseItem => [global, tree],
        StructItem => [generics, data], UnionItem => [generics, fields], EnumItem => [generics, variants],
        TypeAliasItem => [generics, bounds, ty], TraitItem => [unsafe_, auto, generics, supers, items],
        TraitAliasItem => [generics, bounds],
        ImplItem => [unsafe_, builtin_derive, default_, generics, negative, trait_, self_ty, items],
        ForeignModItem => [abi, items, unsafe_], Path => [segs, lo], Vis,
        GenericBindingRow => [name, args, ty], GenericConstraintRow => [name, args, bounds],
        ParenArgsRow => [inputs, ret], BlockAttrsRow => [block, attrs],
        crate::front::FileDir, Ix => [key, off, len, kind, sum],
        // collected's private repr(C) pairs MappedKey, Location and FileLocation.
        [u64; 2], [u32; 2], [u32; 2],
    }
    h.finish128()
};

pub const POD_LAYOUT_HASH: u64 = POD_LAYOUT_HASH_FULL as u64;

/// The target a stored code entry runs on: `<arch>-<os>`, and on arm64 the atomics the backend
/// emits (`lse` on ARMv8.1+, `llsc` exclusive-access loops without it) and, off MakepadOS, `-dot`
/// where it emits sdot / udot (FEAT_DotProd, RELAX_NO_DOTPROD unset): code stored on one CPU class
/// must never be loaded on another (a cache seed shipped in an APK, a copied home).
pub fn target_tag() -> String {
    if let Some(keys) = target_keys() { return keys.tag.into(); }
    native_tag()
}

/// Per-body epochs follow the prewarm target even when it differs from the host.
pub fn target_arch() -> &'static str {
    target_keys().and_then(|k| k.tag.split_once('-')).map_or(ARCH, |(arch, _)| arch)
}

fn native_tag() -> String {
    let t = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    #[cfg(target_arch = "aarch64")]
    let t = t + if relax_backend::arm64::lse_atomics() { "-lse" } else { "-llsc" };
    // MakepadOS names its pool partitions by the tags above (MakepadOsTarget::tag); there each
    // pool record's ABI_A64_DOTPROD flag keeps sdot / udot bodies off receivers without them
    #[cfg(all(target_arch = "aarch64", not(feature = "makepados")))]
    let t = if relax_backend::arm64::dotprod() { t + "-dot" } else { t };
    t
}

/// Optimization quality requested by background work. A change keeps code runnable.
pub fn opt_epoch() -> (u32, u32) {
    cache_epoch::opt_epoch_for_arch(ARCH)
}

/// The hard compatibility key for stored code, with all target inputs explicit.
/// Macro sets are non-BASE sets sorted by name, as in relax_native_macros::sets.
pub fn id_for_target(correctness_id: u128, is_relax: bool, target_tag: &str, std_digest: &str, macro_sets: &[(&str, u128)]) -> u128 {
    let mut h = Sip128::new();
    h.str("relax-codegen-epoch-v1");
    h.u128(correctness_id);
    // A runtime built by Relax uses a two-load TLS fetch.
    h.u8(is_relax as u8);
    h.str(target_tag);
    h.str(std_digest);
    for &(name, stamp) in macro_sets {
        h.str(name);
        h.u128(stamp);
    }
    h.finish128()
}

pub fn id() -> u128 {
    if let Some(keys) = target_keys() { return keys.codegen; }
    static ID: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
    *ID.get_or_init(|| {
        // The first read freezes registration. Host sets can change the expanded
        // tree under the same name, so keep their source stamps.
        let sets: Vec<_> = relax_native_macros::sets().iter()
            .filter(|s| !std::ptr::eq(**s, &relax_native_macros::BASE))
            .map(|s| (s.name, s.stamp)).collect();
        id_for_target(CORRECTNESS_ID, CFG_RELAX, &native_tag(), env!("RELAX_STD_DIGEST"), &sets)
    })
}

/// The dispatch contract v2 bodies for `arch` are built for: the backend's `Dispatch::Immutable`,
/// whose arm64 receivers synchronise with an `isb` (`ReceiverSync::Isb`).
fn pool_dispatch(arch: &str) -> &'static str {
    if arch == "aarch64" { "immutable+isb" } else { "immutable" }
}

/// The global function pool's ABI for code keyed by `codegen` (an `id()`) for `target_tag` on
/// `arch`, built against the MakepadOS kernel PAL `pal` (None off MakepadOS): what every v2 family
/// key (pool_cert::fn_code_key) and app seal take as `abi`. It folds the hard v1 identity
/// (correctness epochs, target, std, macro sets) together with the pool's own producer contract
/// (cache_epoch::POOL_ABI_EPOCH, the dispatch contract, the wire schemas, the PAL), so no producer
/// of another contract or target configuration names the same families.
pub fn pool_abi_for(codegen: u128, target_tag: &str, arch: &str, pal: Option<u32>) -> crate::cache::pool_identity::AbiId {
    pool_abi_with(cache_epoch::POOL_ABI_EPOCH, codegen, target_tag, arch, pal)
}

fn pool_abi_with(epoch: u32, codegen: u128, target_tag: &str, arch: &str, pal: Option<u32>) -> crate::cache::pool_identity::AbiId {
    let mut contract = b"relax-pool-abi-v1\0".to_vec();
    let words = [epoch, relax_pool_wire::record::RECORD_SCHEMA as u32,
        relax_pool_wire::record::StampedFnRecord::SCHEMA as u32, relax_pool_wire::SELECTOR_VERSION, pal.unwrap_or(0)];
    for w in words { contract.extend_from_slice(&w.to_le_bytes()); }
    contract.extend_from_slice(pool_dispatch(arch).as_bytes());
    crate::cache::pool_identity::AbiId::new(target_tag.as_bytes(), &contract, &codegen.to_le_bytes())
}

/// `pool_abi_for` this process's code, or the prewarm target's while its keys are set: both are
/// MakepadOS's when the keys are (TargetKeyOverride::for_prewarm), so the PAL goes with them.
pub fn pool_abi() -> crate::cache::pool_identity::AbiId {
    let makepados = cfg!(feature = "makepados") || target_keys().is_some();
    pool_abi_for(id(), &target_tag(), target_arch(), makepados.then_some(cache_epoch::MAKEPADOS_PAL_VERSION))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn const_and_runtime_hashes_match() {
        let bytes = b"relax-front-epoch-v1: arbitrary chunk boundaries";
        for n in 0..=bytes.len() {
            let mut c = const_sip::Sip128::new();
            let mut h = Sip128::new();
            c.str("relax");
            h.str("relax");
            c.u32(n as u32);
            h.u32(n as u32);
            c.write(&bytes[..n]);
            h.write(&bytes[..n]);
            c.u64(0xfedc_ba98_7654_3210);
            h.u64(0xfedc_ba98_7654_3210);
            assert_eq!(c.finish128(), h.finish128());
        }
        assert_eq!(CORRECTNESS_ID, cache_epoch::correctness_id_for_arch(ARCH));
        assert_eq!(FRONT_ID, front_id() as u64);
        assert_ne!(POD_LAYOUT_HASH, 0);
    }

    #[test]
    fn codegen_key_uses_explicit_target_inputs() {
        let id = |tag, relax, std, sets: &[(&str, u128)]| id_for_target(9, relax, tag, std, sets);
        let tag = "aarch64-linux-lse";
        let sets = &[("a", 1), ("b", 2)];
        let key = id(tag, false, "std", sets);
        assert_ne!(key, id("aarch64-linux-llsc", false, "std", sets));
        assert_ne!(key, id("aarch64-linux-lse-dot", false, "std", sets));
        assert_ne!(key, id(tag, true, "std", sets));
        assert_ne!(key, id(tag, false, "changed", sets));
        assert_ne!(key, id(tag, false, "std", &[("b", 2), ("a", 1)]));
        assert_ne!(key, id_for_target(10, false, tag, "std", sets));
    }

    /// Off MakepadOS, code with sdot / udot is keyed apart from code without (RELAX_NO_DOTPROD=1 on
    /// a dot-product CPU) as LSE code is from LL/SC code; MakepadOS keeps its partitions' tags.
    #[test]
    fn native_tag_names_the_cpu_class() {
        let tag = native_tag();
        let class = tag.strip_prefix(&format!("{ARCH}-{}", std::env::consts::OS)).unwrap_or_else(|| panic!("{tag}"));
        let dot = cfg!(all(target_arch = "aarch64", not(feature = "makepados"))) && relax_backend::arm64::dotprod();
        let atomics = if !cfg!(target_arch = "aarch64") { "" } else if relax_backend::arm64::lse_atomics() { "-lse" } else { "-llsc" };
        assert_eq!(class, format!("{atomics}{}", if dot { "-dot" } else { "" }));
    }

    #[test]
    fn pool_abi_changes_with_every_producer_contract_input() {
        let tag = "x86_64-linux";
        let base = pool_abi_for(9, tag, "x86_64", Some(20));
        assert_eq!(base, pool_abi_for(9, tag, "x86_64", Some(20)));
        // the v1 identity, the target, the dispatch contract, the PAL and the pool epoch each count
        for other in [pool_abi_for(10, tag, "x86_64", Some(20)), pool_abi_for(9, "aarch64-linux-lse", "x86_64", Some(20)),
            pool_abi_for(9, tag, "aarch64", Some(20)), pool_abi_for(9, tag, "x86_64", Some(19)), pool_abi_for(9, tag, "x86_64", None),
            pool_abi_with(cache_epoch::POOL_ABI_EPOCH + 1, 9, tag, "x86_64", Some(20))] {
            assert_ne!(other, base);
        }
        // the process's own pool ABI follows its codegen identity and target; the v1 key never
        // takes the pool's epoch (opt_epoch_does_not_invalidate_codegen_id rebuilds it without)
        let pal = cfg!(feature = "makepados").then_some(cache_epoch::MAKEPADOS_PAL_VERSION);
        assert_eq!(pool_abi(), pool_abi_for(id(), &target_tag(), target_arch(), pal));
        assert_ne!(pool_abi().0, relax_pool_wire::Digest32::ZERO);
    }
}
