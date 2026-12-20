//! Gate 4: verified code into a live JIT slot.
//!
//! On a slot's O3 install the hook keys the slot (canonical path, body text, ABI of its
//! signature, host CPU, float policy) and looks in the hard cache. A hit is linked (layer 2, or
//! layer 1 assembled now) and installed as the slot's code through the unit's own install path:
//! W^X placement, the thunk and slot word moved in one store, the O3 code kept as the slot's
//! previous version, so [`rollback_slot`] (and `RELAX_SUPEROPT=off` on the next run) gives it
//! back at once. A miss in `RELAX_SUPEROPT=bg` queues a hot leaf fn for the background worker.
//!
//! Slots keyed here are monomorphic fns whose parameters and result are integers, floats or
//! pointers, or (parameters only) `&[T]`, `&mut [T]` of a number type and `&str`, each passed as
//! its pointer and its length in two argument registers, with no symbol references (leaf code):
//! a body without unwind information must never have a panic unwind through it.

use super::key::{compute_superopt_key, host_arch, AbiClass, AbiContract, CpuFeatures, Elem, FloatPolicy, KeyHasher, SuperoptKey};
use super::{manager, trace, HardCache, HardCacheEntry, OptDossier, SuperoptMode};
use crate::jit::{FnKey, Unit};
use crate::program::DefId;
use crate::types::{TyId, TyKind};

/// What keys a slot.
#[derive(Clone, Debug)]
pub struct SlotFacts {
    pub canonical_fn: String,
    pub rust_source: String,
    pub source_hash: u128,
    pub abi: AbiContract,
    pub key: SuperoptKey,
}

/// A Rust type as the contract classes it (None: an aggregate, which no slot is keyed with).
fn classify(ty: &str) -> Option<AbiClass> {
    Some(match ty {
        "u8" | "bool" => AbiClass::Int { bits: 8, signed: false },
        "u16" => AbiClass::Int { bits: 16, signed: false },
        "u32" | "char" => AbiClass::Int { bits: 32, signed: false },
        "u64" | "usize" => AbiClass::Int { bits: 64, signed: false },
        "i8" => AbiClass::Int { bits: 8, signed: true },
        "i16" => AbiClass::Int { bits: 16, signed: true },
        "i32" => AbiClass::Int { bits: 32, signed: true },
        "i64" | "isize" => AbiClass::Int { bits: 64, signed: true },
        "f32" => AbiClass::F32,
        "f64" => AbiClass::F64,
        // thin pointers (a slice or `dyn` reference is two words: not keyed)
        t if (t.starts_with("*const ") || t.starts_with("*mut ") || t.starts_with('&')) && !t.contains('[') && !t.contains("dyn ") && !t.contains("str") => AbiClass::Opaque,
        _ => return None,
    })
}

/// The element and mutability of a slice or `str` reference the verifier can make buffers for.
fn slice_of(u: &Unit, t: TyId, name: impl Fn(TyId) -> String) -> Option<(Elem, bool)> {
    let TyKind::Ref(mutable, inner, _) = *u.tcx.tys.kind(t) else { return None };
    match *u.tcx.tys.kind(inner) {
        TyKind::Slice(e) => Elem::parse(&name(e)).map(|elem| (elem, mutable)),
        // (`&mut str` would let the inputs stop being UTF-8)
        TyKind::Str => (!mutable).then_some((Elem::U8, false)),
        _ => None,
    }
}

/// What the key takes from the source: the semantic body, and the item's tokens (a swap of two
/// parameter names changes neither the body nor the ABI). Comments and layout are in neither.
/// The installed O3 version keeps the root lowering and every inline context, including
/// folded constants, even on a warm link. A missing digest must never match verified code.
/// Before compilation a separate provisional key is useful for source inspection only.
fn key_source_hash(u: &Unit, id: u32, d: DefId) -> Option<u128> {
    use crate::gate::{self, Resolver};
    // Identities for references in fresh lowerings must survive slot renumbering.
    struct Names;
    impl gate::Ids for Names {
        fn slot(&mut self, u: &Unit, x: u32) -> Option<u128> {
            ((x as usize) < u.fns.len()).then(|| super::key::source_hash(&u.fns[x as usize].name()))
        }
        fn def(&mut self, u: &Unit, d: DefId) -> Option<u128> {
            Some(super::key::source_hash(&u.prog.def_path(d)))
        }
    }
    let def = u.prog.def(d);
    let pf = &u.prog.files[def.file as usize];
    let item = pf.ast.item(def.item);
    let mut tokens = crate::sip::Sip128::new();
    crate::reload::hash_tokens(&mut tokens, pf, item.lo, item.hi);
    let mut h = KeyHasher::new("relax-superopt-source-v3");
    h.field("sem", &crate::cache::inspect::sem_hash(u, d).to_le_bytes());
    h.field("item", &tokens.finish128().to_le_bytes());
    let f = &u.fns[id as usize];
    if !f.is_compiled() {
        h.field("unbuilt", &[]);
    } else {
        let digest = gate::running(u, id).or_else(|| {
            // A plain initial build may retain only the lowering. Never substitute
            // pre-inline RIR for missing O3 contexts.
            let tier = u.code.read().unwrap_or_else(|e| e.into_inner()).kind_of(f.code).tier;
            if !matches!(tier, crate::jit::tier::O1 | crate::jit::tier::BASELINE) { return None; }
            let rir = f.meta().rir.as_ref()?;
            Some(gate::of_func(rir))
        })?;
        let mut names = Names;
        let mut resolver = Resolver::new(u, &mut names);
        h.field("lowering", &resolver.resolve(&digest.own)?.to_le_bytes());
        for (_, body, _) in &digest.ctx {
            h.field("inline", &resolver.resolve(body)?.to_le_bytes());
        }
    }
    Some(h.finish128())
}

/// The key parts of slot `id` (None: a slot this tier does not key).
pub fn slot_facts(u: &Unit, id: u32) -> Option<SlotFacts> {
    facts_for(u, id, FloatPolicy::from_env())
}

fn facts_for(u: &Unit, id: u32, float_policy: FloatPolicy) -> Option<SlotFacts> {
    if id as usize >= u.fns.len() {
        return None;
    }
    let FnKey::Inst(d, args) = u.fns[id as usize].key() else { return None };
    if !args.is_empty() {
        return None;
    }
    let sig = u.tcx.fn_sig(&u.prog, *d)?;
    if sig.n_generics > 0 {
        return None;
    }
    let ty = |t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, t);
    let mut params: Vec<(String, String, AbiClass)> = Vec::new();
    // the prompt's account of where each source parameter arrives: (its type, its first ABI one)
    let mut sources: Vec<(String, usize)> = Vec::new();
    for (i, t) in sig.params(&u.tcx.tys).iter().enumerate() {
        let s = ty(*t);
        sources.push((s.clone(), params.len()));
        match slice_of(u, *t, ty) {
            Some((elem, mutable)) => {
                let buf = u8::try_from(params.len()).ok()?;
                params.push((format!("arg{}_ptr", i), s, AbiClass::Buf { elem, mutable }));
                params.push((format!("arg{}_len", i), "usize".to_string(), AbiClass::LenOf(buf)));
            }
            None => {
                let c = classify(&s)?;
                params.push((format!("arg{}", i), s, c));
            }
        }
    }
    let rs = ty(sig.ret);
    let ret = if rs == "()" { None } else { Some((rs.clone(), classify(&rs)?)) };
    let body = crate::cache::superopt_body_text(&u.prog, *d)?;
    let canonical_fn = u.prog.def_path(*d);
    let p: Vec<(&str, &str, AbiClass)> = params.iter().map(|(n, t, c)| (n.as_str(), t.as_str(), c.clone())).collect();
    let mut abi = AbiContract::host(&p, ret.as_ref().map(|(t, c)| (t.as_str(), c.clone())), Vec::new()).ok()?;
    for (t, (_, at)) in sig.params(&u.tcx.tys).iter().zip(&sources) {
        abi.params[*at].is_str = matches!(*u.tcx.tys.kind(*t), TyKind::Ref(false, inner, _) if matches!(u.tcx.tys.kind(inner), TyKind::Str));
    }
    let mut rust_source = String::new();
    for (i, (s, at)) in sources.iter().enumerate() {
        let p = &abi.params[*at];
        match p.class {
            AbiClass::Buf { .. } => {
                let len = &abi.params[*at + 1];
                rust_source += &format!("// parameter {} `{}`: `{}` in {} (data pointer), `{}` in {} (element count)\n", i, s, p.name, p.reg, len.name, len.reg);
            }
            _ => rust_source += &format!("// parameter {} `{}`: `{}` in {}\n", i, s, p.name, p.reg),
        }
    }
    // the item as written (it names the parameters); the body alone where its text is elsewhere
    let def = u.prog.def(*d);
    let pf = &u.prog.files[def.file as usize];
    let item = pf.ast.item(def.item);
    let written = String::from_utf8_lossy(pf.bytes(item.lo, item.hi));
    if written.contains(body.trim()) {
        rust_source += &written;
    } else {
        let sig_text = sources.iter().enumerate().map(|(i, (s, _))| format!("arg{}: {}", i, s)).collect::<Vec<_>>().join(", ");
        rust_source += &format!("fn {}({}){} {}", u.prog.name(*d), sig_text, if rs == "()" { String::new() } else { format!(" -> {}", rs) }, body.trim());
    }
    let source_hash = key_source_hash(u, id, *d)?;
    let cpu = CpuFeatures::host();
    let key = compute_superopt_key(&canonical_fn, source_hash, abi.sig_hash(), host_arch(), &cpu.canonical(), float_policy);
    Some(SlotFacts { canonical_fn, rust_source, source_hash, abi, key })
}

/// The dossier of slot `id` as its O3 code and RIR are now (None: no key or no RIR).
pub fn slot_dossier(u: &Unit, id: u32) -> Option<OptDossier> {
    let policy = FloatPolicy::from_env();
    dossier_for(u, id, facts_for(u, id, policy)?, policy)
}

fn dossier_for(u: &Unit, id: u32, facts: SlotFacts, float_policy: FloatPolicy) -> Option<OptDossier> {
    let f = &u.fns[id as usize];
    let rir = f.meta().rir.as_ref()?;
    let blocks = OptDossier::pgo_blocks_of(rir);
    let code = if f.code != 0 && f.code_len > 0 { unsafe { std::slice::from_raw_parts(f.code as *const u8, f.code_len as usize) } } else { &[] };
    let mut remarks: Vec<String> = Vec::new();
    remarks.extend(crate::inspect::remarks::loops_of(id).iter().map(|r| format!("loop: {:?}", r)));
    remarks.extend(crate::inspect::remarks::spills_of(id).iter().map(|r| format!("spill: {:?}", r)));
    remarks.extend(crate::inspect::remarks::inline_of(id).iter().map(|r| format!("inline: {:?}", r)));
    let cpu = CpuFeatures::host();
    Some(OptDossier {
        fn_name: f.name().to_string(),
        canonical_fn: facts.canonical_fn,
        rust_source: facts.rust_source,
        orig_source_hash: facts.source_hash,
        rir_pgo: OptDossier::rir_with_pgo(rir, &blocks),
        hot_calls: blocks.first().map_or(0, |b| b.count.max(0.0) as u64),
        pgo_blocks: blocks,
        o3_disasm: OptDossier::disasm(code, 0),
        remarks,
        abi: facts.abi,
        microarch: super::microarch::MicroarchCard::host(&cpu),
        cpu,
        baseline: None,
        attempts: Vec::new(),
        best_asm: None,
        float_policy,
        baseline_rir: Some(rir.clone()),
    })
}

/// Installs entry `e` as slot `id`'s code if `mode` admits it. Ok: the code's address.
pub(crate) fn link_entry(u: &mut Unit, id: u32, cache: &HardCache, e: &HardCacheEntry, mode: SuperoptMode) -> Result<u64, String> {
    let l = cache.link_for_jit(e, mode)?;
    if !l.assembled.fixups.is_empty() {
        return Err("symbol fixups in a leaf entry".to_string());
    }
    let at = u.install_superopt(id, &l.assembled.code)?;
    if trace() {
        eprintln!(
            "relax superopt: #{} {} linked from the hard cache ({}, {:.2}x by {})",
            id,
            e.fn_name,
            if l.from_layer2 { "layer 2".to_string() } else { format!("assembled in {} us", l.assemble_ns / 1000) },
            e.provenance.speedup_x,
            e.provenance.model
        );
    }
    Ok(at)
}

/// Looks slot `id` up in `cache` and installs a hit `mode` admits. Ok(None): a miss (or a slot
/// not keyed).
pub fn link_slot(u: &mut Unit, id: u32, cache: &HardCache, mode: SuperoptMode) -> Result<Option<u64>, String> {
    if mode == SuperoptMode::Off { return Ok(None); }
    if id as usize >= u.fns.len() || !u.fns[id as usize].is_compiled() { return Ok(None); }
    let Some(facts) = slot_facts(u, id) else { return Ok(None) };
    match cache.get(facts.key) {
        Some(e) => link_entry(u, id, cache, &e, mode).map(Some),
        None => Ok(None),
    }
}

/// Gives slot `id` back the code its superoptimised code replaced. False: it had none.
pub fn rollback_slot(u: &mut Unit, id: u32) -> bool {
    u.superopt_rollback(id)
}

/// Whether the slot's RIR calls nothing (a leaf: no panic can unwind through its code).
fn leaf(rir: &relax_backend::rir::Func) -> bool {
    !rir.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, relax_backend::rir::Inst::Call(..))))
}

/// The O3 hook: slot `id` just got O3 code (on the owner, the unit lock held).
pub(crate) unsafe fn on_o3_installed(up: *mut Unit, id: u32) {
    let m = manager();
    if m.cfg.mode == SuperoptMode::Off {
        return;
    }
    let lookup = m.maybe_entries.load(std::sync::atomic::Ordering::Acquire);
    let bg = m.cfg.mode == SuperoptMode::Background && m.cfg.has_oracle();
    if !lookup && !bg {
        return;
    }
    let Some(cache) = m.cache.as_ref() else { return };
    crate::jit::flush_link_code();
    let u = &mut *up;
    // The background dossier can outlive the unit that supplied its facts.
    let _kept = crate::zone_alloc::kept();
    let Some(facts) = facts_for(u, id, m.cfg.float_policy) else { return };
    if lookup {
        if let Some(e) = cache.get(facts.key) {
            match link_entry(u, id, cache, &e, m.cfg.mode) {
                Ok(_) => return,
                Err(err) => {
                    if trace() {
                        eprintln!("relax superopt: #{} {}: entry not linked: {}", id, facts.canonical_fn, err);
                    }
                }
            }
        }
    }
    if !bg {
        return;
    }
    let f = &u.fns[id as usize];
    let Some(rir) = f.meta().rir.as_ref() else { return };
    let calls = rir.blocks.first().map_or(0.0, |b| b.count.max(0.0) as f64) as u64;
    if calls < m.cfg.hot_calls || !leaf(rir) || !facts.abi.verifiable() {
        return;
    }
    let Some(dossier) = dossier_for(u, id, facts, m.cfg.float_policy) else { return };
    let baseline = u.fns[id as usize].code;
    if super::enqueue(super::BgJob { dossier, baseline }) && trace() {
        eprintln!("relax superopt: #{} {} queued ({} calls)", id, f.name(), calls);
    }
}
