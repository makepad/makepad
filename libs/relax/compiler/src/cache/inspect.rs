//! One-shot inspection opens the run's stores separately from the check session.
//! The checker never installs the cache or publishes the inspected function.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tier { O1, O3 }

pub(crate) struct StoredCode {
    pub tier: &'static str,
    pub ir_tier: Tier,
    pub used_features: u64,
    pub body: LinkedCode,
    pub inlined: Vec<u32>,
}

/// The semantic body used by the JIT (or by the checker for interface bodies).
/// A macro-generated item without a separate verdict still has its own tokens.
pub(crate) fn sem_hash(u: &Unit, def: DefId) -> u128 {
    let def = u.prog.def(def);
    let pf = &u.prog.files[def.file as usize];
    let digest = file_digest(pf);
    if let Some(hash) = items::body_hash(pf, &digest, def.item) { return hash; }
    if let Some(body) = owner_body_hash(pf, &digest, def.item) { return body.hash; }
    let item = pf.ast.item(def.item);
    let mut h = Sip128::new();
    h.str("item");
    crate::reload::hash_tokens(&mut h, pf, item.lo, item.hi);
    h.finish128()
}

/// Working-tree runs enable live edits by default. A test or --no-live run
/// has its own keys. Both disable the checker's const-evaluation fuel limit.
/// Only the store probe uses these options; the checker keeps its own policy.
pub(crate) fn lookup(u: &mut Unit, id: u32, requested: Option<Tier>) -> Option<StoredCode> {
    let mut options = u.prog.session.options.clone();
    if options.check_target != crate::options::CheckTarget::Host || mode_from_env(&options).is_none()
        || u.prog.has_edit_versions() || u.cache_target_only { return None; }
    let root = crate::dirs::relax_dir();
    if !root.join("cache").is_dir() { return None; }
    options.const_fuel = false;
    for live in [true, false] {
        options.live = live;
        let Ok(mut cache) = Cache::open_from_with_options(&OpenFrom::of(u), Mode::ReadOnly, root.clone(), None, None, &options) else { continue };
        if !cache.has_code_entries() { continue; }
        let Some(key) = cache.slot_key(u, id) else { continue };
        // SAFETY: the owner holds the one-shot unit exclusively. This local cache
        // outlives the read and none of its mapped data escapes the closure.
        let mut link = unsafe { Linker::new(&mut cache) };
        if let Some(row) = read_row(&mut link, u, id, key, requested, false) { return Some(row); }
        // A caller built before the verdict can have stored only the plain
        // twin. Mirror Linker::lookup's rules for borrowing that code.
        if u.fns[id as usize].is_borrowed() || u.fns[id as usize].meta().build_err.is_some() { continue; }
        let Some((key, _, _)) = link.cache().code_key_bytes(u, &FnKey::Plain(id)) else { continue };
        if let Some(row) = read_row(&mut link, u, id, key, requested, true) { return Some(row); }
    }
    None
}

fn read_row(link: &mut Linker, u: &mut Unit, id: u32, key: u128, requested: Option<Tier>, twin: bool) -> Option<StoredCode> {
    link.with_stored_code(key, |link, payload, pc| {
        let mut d = D { b: payload, p: 0 };
        if d.u32()? != PENDING_VERSION { return None; }
        let used_features = read_features(&mut d)?;
        d.str()?;
        let level = d.u8()?;
        if twin && level == (TIER_O3 | TIER_PROVISIONAL) { return None; }
        let (tier, ir_tier) = match (level & !TIER_PROVISIONAL, level & TIER_PROVISIONAL != 0) {
            (TIER_O1, false) => ("O1", Tier::O1),
            (TIER_O1, true) => ("O1-provisional", Tier::O1),
            (TIER_O3, false) => ("O3", Tier::O3),
            (TIER_O3, true) => ("O3-baseline", Tier::O3),
            (TIER_BASE, _) if requested.is_none() => ("baseline", Tier::O1),
            (TIER_O2, _) if requested.is_none() => ("O2", Tier::O3),
            _ => return None,
        };
        if requested.is_some_and(|want| want != ir_tier) || link.cert_valid(u, payload) != Some(true) { return None; }
        // Use the ordinary identity, relocation and PC-map reader. It leaves
        // the text unrelocated and returns no executable memory.
        let (text, pc, relocs) = link.link_entry(u, id, payload, None, pc, None)?;
        if relax_codegen::interp::blob::is_blob(&text.bytes) || text.bytes.is_empty() { return None; }
        let mut inlined = Vec::new();
        for _ in 0..d.u32()? { inlined.push(link.slot_of_bytes(u, d.bytes()?)?); }
        Some(StoredCode { tier, ir_tier, used_features, body: (text.bytes.into_owned(), pc.entries(), relocs), inlined })
    }).flatten()
}
