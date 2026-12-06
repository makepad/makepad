//! Gate 4: verified code into a live JIT slot.
//!
//! On a slot's O3 install the hook keys the slot (canonical path, body text, ABI of its
//! signature, host CPU, exact floats) and looks in the hard cache. A hit is linked (layer 2, or
//! layer 1 assembled now) and installed as the slot's code through the unit's own install path:
//! W^X placement, the thunk and slot word moved in one store, the O3 code kept as the slot's
//! previous version, so [`rollback_slot`] (and `RELAX_SUPEROPT=off` on the next run) gives it
//! back at once. A miss in `RELAX_SUPEROPT=bg` queues a hot leaf fn for the background worker.
//!
//! Slots keyed here are monomorphic fns whose parameters and result are integers, floats or
//! pointers, with no symbol references (leaf code): a body without unwind information must
//! never have a panic unwind through it.

use super::key::{compute_superopt_key, host_arch, source_hash, AbiClass, AbiContract, CpuFeatures, FloatPolicy, SuperoptKey};
use super::{manager, trace, HardCache, HardCacheEntry, OptDossier, SuperoptMode};
use crate::jit::{FnKey, Unit};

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

/// The key parts of slot `id` (None: a slot this tier does not key).
pub fn slot_facts(u: &Unit, id: u32) -> Option<SlotFacts> {
    if id as usize >= u.fns.len() {
        return None;
    }
    let FnKey::Inst(d, args) = &u.fns[id as usize].key else { return None };
    if !args.is_empty() {
        return None;
    }
    let sig = u.tcx.fn_sig(&u.prog, *d)?;
    if sig.n_generics > 0 {
        return None;
    }
    let ty = |t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, t);
    let mut params: Vec<(String, String, AbiClass)> = Vec::new();
    for (i, t) in sig.params(&u.tcx.tys).iter().enumerate() {
        let s = ty(*t);
        let c = classify(&s)?;
        params.push((format!("arg{}", i), s, c));
    }
    let rs = ty(sig.ret);
    let ret = if rs == "()" { None } else { Some((rs.clone(), classify(&rs)?)) };
    let body = crate::cache::superopt_body_text(&u.prog, *d)?;
    let canonical_fn = u.prog.def_path(*d);
    let p: Vec<(&str, &str, AbiClass)> = params.iter().map(|(n, t, c)| (n.as_str(), t.as_str(), c.clone())).collect();
    let abi = AbiContract::host(&p, ret.as_ref().map(|(t, c)| (t.as_str(), c.clone())), Vec::new()).ok()?;
    let sig_text = params.iter().map(|(n, t, _)| format!("{}: {}", n, t)).collect::<Vec<_>>().join(", ");
    let rust_source = format!("fn {}({}){} {}", u.prog.name(*d), sig_text, if rs == "()" { String::new() } else { format!(" -> {}", rs) }, body.trim());
    let source_hash = source_hash(&body);
    let cpu = CpuFeatures::host();
    let key = compute_superopt_key(&canonical_fn, source_hash, abi.sig_hash(), host_arch(), &cpu.canonical(), FloatPolicy::ExactIeee);
    Some(SlotFacts { canonical_fn, rust_source, source_hash, abi, key })
}

/// The dossier of slot `id` as its O3 code and RIR are now (None: no key or no RIR).
pub fn slot_dossier(u: &Unit, id: u32) -> Option<OptDossier> {
    let facts = slot_facts(u, id)?;
    let f = &u.fns[id as usize];
    let rir = f.rir.as_ref()?;
    let blocks = OptDossier::pgo_blocks_of(rir);
    let code = if f.code != 0 && f.code_len > 0 { unsafe { std::slice::from_raw_parts(f.code as *const u8, f.code_len as usize) } } else { &[] };
    let mut remarks: Vec<String> = Vec::new();
    remarks.extend(crate::inspect::remarks::loops_of(id).iter().map(|r| format!("loop: {:?}", r)));
    remarks.extend(crate::inspect::remarks::spills_of(id).iter().map(|r| format!("spill: {:?}", r)));
    remarks.extend(crate::inspect::remarks::inline_of(id).iter().map(|r| format!("inline: {:?}", r)));
    Some(OptDossier {
        fn_name: f.name.to_string(),
        canonical_fn: facts.canonical_fn,
        rust_source: facts.rust_source,
        orig_source_hash: facts.source_hash,
        rir_pgo: OptDossier::rir_with_pgo(rir, &blocks),
        hot_calls: blocks.first().map_or(0, |b| b.count.max(0.0) as u64),
        pgo_blocks: blocks,
        o3_disasm: OptDossier::disasm(code, 0),
        remarks,
        abi: facts.abi,
        cpu: CpuFeatures::host(),
        float_policy: FloatPolicy::ExactIeee,
    })
}

/// Installs entry `e` as slot `id`'s code. Ok: the code's address.
pub(crate) fn link_entry(u: &mut Unit, id: u32, cache: &HardCache, e: &HardCacheEntry) -> Result<u64, String> {
    if !CpuFeatures::host().covers(&e.required_features) {
        return Err(format!("needs CPU features {} this host lacks", e.required_features.join(",")));
    }
    if !e.allowed_syms.is_empty() {
        return Err("an entry naming symbols is not linked into a JIT slot".to_string());
    }
    let l = cache.link(e)?;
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

/// Looks slot `id` up in `cache` and installs a hit. Ok(None): a miss (or a slot not keyed).
pub fn link_slot(u: &mut Unit, id: u32, cache: &HardCache) -> Result<Option<u64>, String> {
    let Some(facts) = slot_facts(u, id) else { return Ok(None) };
    match cache.get(facts.key) {
        Some(e) => link_entry(u, id, cache, &e).map(Some),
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
    let bg = m.cfg.mode == SuperoptMode::Background && m.cfg.cmd.is_some();
    if !lookup && !bg {
        return;
    }
    let Some(cache) = m.cache.as_ref() else { return };
    let u = &mut *up;
    let Some(facts) = slot_facts(u, id) else { return };
    if lookup {
        if let Some(e) = cache.get(facts.key) {
            match link_entry(u, id, cache, &e) {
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
    let Some(rir) = f.rir.as_ref() else { return };
    let calls = rir.blocks.first().map_or(0.0, |b| b.count.max(0.0) as f64) as u64;
    if calls < m.cfg.hot_calls || !leaf(rir) || !facts.abi.verifiable() {
        return;
    }
    let Some(mut dossier) = slot_dossier(u, id) else { return };
    // (an integer that bounds a loop cannot be told from its type: the background gates try
    // integers in a bounded domain; boundary values of narrower types still all come in it)
    for i in 0..dossier.abi.params.len() {
        if matches!(dossier.abi.params[i].class, AbiClass::Int { .. }) {
            dossier.abi.params[i].range = Some((-65536, 65536));
        }
    }
    let baseline = u.fns[id as usize].code;
    if super::enqueue(super::BgJob { dossier, baseline }) && trace() {
        eprintln!("relax superopt: #{} {} queued ({} calls)", id, facts.canonical_fn, calls);
    }
}
