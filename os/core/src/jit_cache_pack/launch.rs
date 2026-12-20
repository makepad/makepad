//! Check a mapped launch against the canonical tables of the same authenticated
//! image. All ordinals, including those in the pack directory, are page-local.
use super::{alloc_bytes, app_rows, check_cancel, invalid, push, wire_sha, ArchiveError};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use crate::ota::Sha256;
use crate::pool_wire::fast::{self, BindingBlocks, FastBindings, FastColdRow, FastDataItem, FastLaunch, FastRows, FastStartupFn};
use crate::pool_wire::index::{DataKind, Identity, Index, Section};
use crate::pool_wire::recipe::AppRecipe;
use crate::pool_wire::{to_usize, Cancel, Digest32, FileId16, FrameLocator, PoolFeatureFlags, WireReader};

pub(super) type PackHeads = BTreeMap<FileId16, Digest32>;

fn check_blocks<'a>(index: &Index<'a>, launch: &FastLaunch<'_>, cancel: &dyn Cancel)
    -> Result<BindingBlocks<'a>, ArchiveError> {
    let spans = BindingBlocks::decode(index.bytes(Section::FastBindings), launch.header.bindings, index.bytes(Section::ColdHydration))?;
    for (block, hash) in spans.blocks() {
        check_cancel(cancel)?;
        fast::verify_block(block, hash?, &wire_sha)?;
    }
    for (section, hashes) in [(Section::FastColdIndex, launch.cold_hashes), (Section::FastNames, launch.name_hashes)] {
        let blocks = index.bytes(section).chunks(fast::BLOCK_SIZE);
        if blocks.len() != hashes.len() { return Err(invalid("fast block count")); }
        for (block, hash) in blocks.zip(hashes.iter()) {
            check_cancel(cancel)?;
            fast::verify_block(block, hash?, &wire_sha)?;
        }
    }
    Ok(spans)
}

pub(super) fn check(index: &Index<'_>, heads: &mut PackHeads, cancel: &dyn Cancel) -> Result<(), ArchiveError> {
    if !index.features().contains(PoolFeatureFlags::FAST_LINK) { return Ok(()); }
    check_cancel(cancel)?;
    let h = FastLaunch::decode(index.bytes(Section::FastLaunch))?;
    h.check()?;
    let cold = FastRows::<FastColdRow>::decode(index.bytes(Section::FastColdIndex))?;
    let startup = FastRows::<FastStartupFn>::decode(index.bytes(Section::FastStartupFns))?;
    let data = FastRows::<FastDataItem>::decode(index.bytes(Section::FastDataPlan))?;
    if index.count(Section::Apps) != 1 || h.pack_heads.len() as u64 != index.count(Section::Packs)
        || cold.is_empty() || cold.len() != h.header.total_syms as usize || h.header.frontier_slots != h.header.total_syms
        || startup.len() != h.header.startup_fns as usize || data.len() != h.header.data_items as usize
        || data.len() as u64 != index.count(Section::Data) { return Err(invalid("launch projection")); }
    let app = app_rows(index).next().ok_or(invalid("missing launch app"))??;
    let recipe = index.recipe(&app)?;
    let spans = check_blocks(index, &h, cancel)?;
    // The external spans cannot address the adjacent certificate tail.
    let prefix = &index.bytes(Section::FastBindings)[..spans.index.len() + spans.plan.len()];
    let bindings = FastBindings::decode(prefix, h.header.bindings)?;
    bindings.check_direct_count(h.header.total_syms)?;

    // Dictionary rows can occur between any two slots after a promotion.
    let mut ordinals = Vec::new();
    let mut dictionary = BTreeMap::new();
    let projected = cold.get(0)?.flags != 0;
    let mut slot = 0;
    for ordinal in 0..app.binding_count {
        check_cancel(cancel)?;
        let b = index.binding(&app, ordinal)?;
        let item = index.identity(&b)?;
        if item.namespace.is_zero() { return Err(invalid("fast namespace")); }
        if b.fn_code_key.is_zero() {
            if item.tag < Identity::CERT || b.selected.is_some()
                || dictionary.insert((item.tag, item.namespace), item.payload).is_some() {
                return Err(invalid("fast metadata"));
            }
            push(&mut ordinals, None)?;
            continue;
        }
        let row = cold.get(slot as usize)?;
        if item.tag >= Identity::CERT || row.sym.is_zero() || row.family != b.fn_code_key
            || (row.flags != 0) != projected || bindings.direct_slot(&row.sym)? != Some(slot)
            || (row.alias_target != u32::MAX) != (item.tag == Identity::ALIAS)
            || ordinal == recipe.main && item.namespace != h.header.root_crate {
            return Err(invalid("fast slot binding"));
        }
        if row.alias_target != u32::MAX {
            let physical = cold.get(row.alias_target as usize)?;
            if row.raw_len != 0 || physical.raw_len == 0 || physical.alias_target != u32::MAX || physical.family != row.family
                || b.selected.is_none_or(|s| s.object_id != physical.object_id || s.cert_digest != physical.cert_digest) {
                return Err(invalid("fast slot alias"));
            }
        } else if let Some(selected) = b.selected {
            let f = index.lookup_function(b.fn_code_key, selected.cert_digest)?;
            if row.object_id.is_zero() || row.object_id != selected.object_id || row.cert_digest != selected.cert_digest
                || f.cert_locator.is_some() || f.dep_summary_digest != row.dep_summary_digest || f.verdict != row.verdict()?
                || !matches_locator(index, f.locator, row.pack_idx, row.frame_id, row.raw_off, row.raw_len)? {
                return Err(invalid("fast selected slot"));
            }
        } else if row.raw_len != 0 { return Err(invalid("fast unselected slot")); }
        push(&mut ordinals, Some(slot))?;
        slot += 1;
    }
    if slot != h.header.total_syms { return Err(invalid("fast slot count")); }

    check_proofs(cold, index.bytes(Section::FastNames), spans.proofs, &mut dictionary, cancel)?;
    let mut plan = WireReader::new(spans.plan);
    check_startup(&h, cold, startup, &recipe, &ordinals, &mut plan, cancel)?;
    check_data(index, &h, data, &recipe, bindings, plan, &mut dictionary, cancel)?;
    for (i, hash) in h.pack_heads.iter().enumerate() {
        check_cancel(cancel)?;
        let id = index.pack(i as u64)?.pack_id;
        let hash = hash?;
        if heads.insert(id, hash).is_some_and(|prior| prior != hash) {
            return Err(ArchiveError::Conflict("fast pack header"));
        }
    }
    Ok(())
}

type Dictionary<'a> = BTreeMap<(u16, Digest32), &'a [u8]>;

fn check_proofs(cold: FastRows<'_, FastColdRow>, names: &[u8], tail: &[u8], dictionary: &mut Dictionary<'_>,
    cancel: &dyn Cancel) -> Result<(), ArchiveError> {
    // Every physical winner owns one contiguous span of the binding tail.
    let labels = fast::FastExterns(names);
    let mut names = WireReader::new(names);
    let mut spans = Vec::new();
    let mut proofs = WireReader::new(tail);
    let mut order = Vec::new();
    for (slot, row) in cold.iter().enumerate() {
        check_cancel(cancel)?;
        let row = row?;
        let label = dictionary.remove(&(Identity::NAME, row.sym)).unwrap_or_default();
        // A shared name must refer to a complete earlier label. Older
        // images can also repeat the bytes at the current cursor.
        let span = (row.name_off, row.name_len);
        let name = if row.name_off == names.position() as u64 {
            if row.name_len != 0 { push(&mut spans, span)?; }
            names.take(row.name_len as usize)?
        } else {
            if spans.binary_search(&span).is_err() { return Err(invalid("fast name span")); }
            labels.bytes(row.name_off, row.name_len)?
        };
        if name != label || core::str::from_utf8(label).is_err() { return Err(invalid("fast name")); }
        if row.raw_len == 0 {
            if row.proof_len != 0 || row.proof_off != 0 || !row.object_id.is_zero() || !row.cert_digest.is_zero()
                || !row.dep_summary_digest.is_zero() { return Err(invalid("unexpected fast winner")); }
            continue;
        }
        push(&mut order, (row.proof_off, slot))?;
    }
    names.finish()?;
    drop(spans);
    // Accept both binding and first-use order. In physical order every
    // byte must still belong to exactly one authenticated winner.
    order.sort_unstable();
    // Several winners can share one certificate row. Each keeps its own
    // copy, which must equal the first one checked against the row.
    let mut verified = BTreeMap::new();
    for (offset, slot) in order {
        check_cancel(cancel)?;
        let row = cold.get(slot)?;
        if offset != proofs.position() as u64 || row.proof_len == 0 { return Err(invalid("fast certificate span")); }
        let proof = proofs.take(row.proof_len as usize)?;
        if let Some(&first) = verified.get(&row.cert_digest) {
            if first != proof { return Err(ArchiveError::Digest("fast certificate")); }
            continue;
        }
        let mut sha = Sha256::new();
        sha.update(Identity::CERT_DOMAIN);
        for block in proof.chunks(fast::BLOCK_SIZE) {
            check_cancel(cancel)?;
            sha.update(block);
        }
        if dictionary.remove(&(Identity::CERT, row.cert_digest)) != Some(proof) || Digest32(sha.finalize()) != row.cert_digest {
            return Err(ArchiveError::Digest("fast certificate"));
        }
        verified.insert(row.cert_digest, proof);
    }
    proofs.finish()?;
    Ok(())
}

fn check_startup(h: &FastLaunch<'_>, cold: FastRows<'_, FastColdRow>, startup: FastRows<'_, FastStartupFn>,
    recipe: &AppRecipe<'_>, ordinals: &[Option<u32>], plan: &mut WireReader<'_>, cancel: &dyn Cancel) -> Result<(), ArchiveError> {
    let slot_for = |n: u64| ordinals.get(to_usize(n, "launch ordinal")?).copied().flatten().ok_or(invalid("launch ordinal"));
    let roots = [recipe.entry, recipe.main].into_iter().chain(recipe.lang_item);
    if h.roots.len() != 2 + usize::from(recipe.lang_item.is_some()) || h.ctors.len() != recipe.ctors.iter().count() {
        return Err(invalid("fast launch roots"));
    }
    const ROOT: u8 = 1;
    const HINT: u8 = 2;
    const STARTUP: u8 = 4;
    const ORDER: u8 = 8;
    const COLD: u8 = 16;
    let mut flags = alloc_bytes(u64::from(h.header.total_syms))?;
    for (id, ordinal) in h.roots.iter().chain(h.ctors.iter()).zip(roots.chain(recipe.ctors.iter())) {
        check_cancel(cancel)?;
        let id = id?;
        let row = cold.get(id as usize)?;
        if id != slot_for(ordinal)? || row.alias_target == u32::MAX && row.raw_len == 0 {
            return Err(invalid("fast launch roots"));
        }
        flags[id as usize] = ROOT;
    }
    for row in startup.iter() {
        check_cancel(cancel)?;
        let r = row?;
        let f = cold.get(r.slot_id as usize)?;
        if f.alias_target != u32::MAX || f.raw_len == 0 || r.code_len == 0 || r.object_id != f.object_id || r.verdict_packed != f.verdict_packed
            || (r.pack_idx, r.frame_id, r.raw_off, r.raw_len) != (f.pack_idx, f.frame_id, f.raw_off, f.raw_len)
            || (r.code_len, r.unwind_len) != (f.code_len, f.unwind_len) || !f.code_align.is_power_of_two()
            || r.exec_off % u64::from(f.code_align) != 0
            || r.exec_off.checked_add(u64::from(r.code_len) + u64::from(r.unwind_len)).is_none_or(|end| end > h.header.exec_len) {
            return Err(invalid("fast startup winner"));
        }
        let seen = &mut flags[r.slot_id as usize];
        if *seen & HINT != 0 { return Err(invalid("duplicate fast startup winner")); }
        *seen |= HINT;
    }

    plan.take(fast::FAST_FORMAT.len())?;
    let len = to_usize(plan.u64()?, "fast dictionary")?;
    plan.take(len)?;
    for (bit, stream) in [(STARTUP, recipe.startup), (ORDER, recipe.order)] {
        let count = plan.u32()?;
        if count > h.header.total_syms || count as usize != stream.iter().count() { return Err(invalid("fast order count")); }
        for ordinal in stream.iter() {
            check_cancel(cancel)?;
            let id = slot_for(ordinal)?;
            let seen = &mut flags[id as usize];
            if plan.u32()? != id || *seen & bit != 0 { return Err(invalid("fast order slot")); }
            *seen |= bit;
        }
    }
    for ordinal in recipe.cold.iter() {
        check_cancel(cancel)?;
        let seen = &mut flags[slot_for(ordinal)? as usize];
        if *seen & (ROOT | STARTUP | COLD) != 0 { return Err(invalid("fast cold slot")); }
        *seen |= COLD;
    }
    Ok(())
}

fn check_data(index: &Index<'_>, h: &FastLaunch<'_>, data: FastRows<'_, FastDataItem>, recipe: &AppRecipe<'_>,
    bindings: FastBindings<'_>, mut plan: WireReader<'_>, dictionary: &mut Dictionary<'_>, cancel: &dyn Cancel)
    -> Result<(), ArchiveError> {
    let mut descriptors = 0;
    for _ in 0..plan.u32()? {
        check_cancel(cancel)?;
        let tag = plan.u16()?;
        let key = Digest32(plan.array()?);
        let len = plan.u32()?;
        if tag == Identity::SYMBOL {
            bindings.check_descriptor(&key, plan.position())?;
            descriptors += 1;
        }
        if matches!(tag, Identity::CERT | Identity::NAME | Identity::DATA)
            || dictionary.remove(&(tag, key)) != Some(plan.take(len as usize)?) { return Err(invalid("fast descriptor")); }
    }

    bindings.check_descriptor_count(h.header.total_syms, descriptors)?;

    // Data records are fetched in pack order. Their descriptors and the
    // read-only and writable storage cursors follow recipe order.
    let mut order = Vec::new();
    for (i, row) in data.iter().enumerate() {
        check_cancel(cancel)?;
        push(&mut order, (row?.static_def_off, i))?;
    }
    order.sort_unstable();
    let mut rows = order.into_iter();
    let (mut ro, mut rw) = (0u64, 0u64);
    let statics = recipe.statics.iter().map(|n| (n, Some(DataKind::Static)));
    let vtables = recipe.vtables.iter().map(|n| (n, Some(DataKind::Vtable)));
    for (ordinal, role) in statics.chain(vtables).chain(recipe.data.iter().map(|n| (n, None))) {
        check_cancel(cancel)?;
        let r = data.get(rows.next().ok_or(invalid("fast data count"))?.1)?;
        let d = index.data(ordinal)?;
        let (offset, cursor, flags) = match d.kind {
            DataKind::Immutable => (r.ro_off, &mut ro, 0),
            DataKind::Vtable => (r.ro_off, &mut ro, FastDataItem::VTABLE),
            DataKind::Static => (r.rw_off, &mut rw, FastDataItem::STATIC),
            DataKind::Bss => (r.rw_off, &mut rw, FastDataItem::BSS),
            DataKind::Mutable | DataKind::Tls => (r.rw_off, &mut rw, FastDataItem::PRIVATE),
        };
        if role.is_some_and(|kind| d.kind != kind) || r.static_def_off != plan.position() as u64 || r.flags != flags || r.tls_off != 0
            || r.ro_off.checked_add(r.rw_off) != Some(offset) || cursor.checked_next_multiple_of(d.align) != Some(offset) {
            return Err(invalid("fast data layout"));
        }
        *cursor = offset.checked_add(d.size).ok_or(invalid("fast data length"))?;
        let mut meta = WireReader::new(plan.take(r.static_def_len as usize)?);
        if (d.data_id, d.size, d.align, d.kind as u8) != (Digest32(meta.array()?), meta.u64()?, meta.u64()?, meta.u8()?)
            || dictionary.remove(&(Identity::DATA, d.data_id)) != Some(meta.take(meta.remaining())?)
            || !matches_locator(index, d.locator, r.pack_idx, r.frame_id, r.raw_off, r.raw_len)? {
            return Err(invalid("fast data item"));
        }
    }
    if rows.len() != 0 || (ro, rw) != (h.header.ro_len, h.header.rw_len) { return Err(invalid("fast data extent")); }
    plan.finish()?;
    Ok(())
}

fn matches_locator(index: &Index<'_>, loc: FrameLocator, pack: u32, frame: u32, off: u32, len: u64) -> Result<bool, ArchiveError> {
    Ok((loc.pack_id, loc.frame_id, loc.raw_offset, loc.raw_len) == (index.pack(pack.into())?.pack_id, frame.into(), off.into(), len))
}

#[test]
fn startup_proofs_can_precede_lower_slot_numbers_but_cannot_overlap_or_leave_gaps() {
    let check = |offset, tail: &[u8]| {
        let mut bytes = Vec::new();
        let mut dictionary = Dictionary::new();
        for (i, (proof_off, proof)) in [(offset, &b"345"[..]), (0, &b"123"[..])].into_iter().enumerate() {
            let cert_digest = wire_sha(&[Identity::CERT_DOMAIN, proof].concat());
            dictionary.insert((Identity::CERT, cert_digest), proof);
            let row = FastColdRow { sym: Digest32([i as u8 + 1; 32]), raw_len: 20,
                cert_digest, proof_len: 3, proof_off, ..Default::default() };
            row.encode(&mut crate::jit_manifest::VecWriter(&mut bytes)).unwrap();
        }
        let cold = FastRows::decode(&bytes).unwrap();
        check_proofs(cold, &[], tail, &mut dictionary, &crate::pool_wire::NeverCancel)
    };
    assert_eq!(check(3, b"123345"), Ok(()));
    assert!(check(2, b"12345").is_err());
    assert!(check(4, b"123_345").is_err());
}

#[test]
fn winners_sharing_one_certificate_each_carry_an_identical_copy() {
    let cert_digest = wire_sha(&[Identity::CERT_DOMAIN, b"proof"].concat());
    let check = |tail: &[u8], second: FastColdRow| {
        let first = FastColdRow { sym: Digest32([1; 32]), raw_len: 20, cert_digest, proof_len: 5, ..Default::default() };
        let mut rows = Vec::new();
        first.encode(&mut rows).unwrap();
        second.encode(&mut rows).unwrap();
        let mut dictionary = Dictionary::new();
        dictionary.insert((Identity::CERT, cert_digest), b"proof");
        let result = check_proofs(FastRows::decode(&rows).unwrap(), &[], tail, &mut dictionary, &crate::pool_wire::NeverCancel);
        result.map(|()| dictionary.is_empty())
    };
    let second = FastColdRow { sym: Digest32([2; 32]), raw_len: 20, cert_digest, proof_len: 5, proof_off: 5, ..Default::default() };
    assert_eq!(check(b"proofproof", second), Ok(true));
    assert_eq!(check(b"proofprooF", second), Err(ArchiveError::Digest("fast certificate")));
    assert!(check(b"proofproo", FastColdRow { proof_len: 4, ..second }).is_err());
    assert!(check(b"proof", FastColdRow { proof_off: 0, ..second }).is_err());
    assert!(check(b"proof", second).is_err());
    let other = wire_sha(&[Identity::CERT_DOMAIN, b"other"].concat());
    assert_eq!(check(b"proofother", FastColdRow { cert_digest: other, ..second }), Err(ArchiveError::Digest("fast certificate")));
}

#[test]
fn repeated_names_share_only_complete_preceding_labels() {
    let check = |names: &[u8], offset: u64, repeated: &[u8]| {
        let first = FastColdRow { sym: Digest32([1; 32]), name_len: 4, ..Default::default() };
        let next = FastColdRow { sym: Digest32([2; 32]), name_len: repeated.len() as u32, name_off: offset, ..first };
        let mut rows = Vec::new();
        first.encode(&mut rows).unwrap();
        next.encode(&mut rows).unwrap();
        let mut dictionary = Dictionary::new();
        dictionary.insert((Identity::NAME, first.sym), b"main");
        dictionary.insert((Identity::NAME, next.sym), repeated);
        check_proofs(FastRows::decode(&rows).unwrap(), names, &[], &mut dictionary, &crate::pool_wire::NeverCancel)
    };
    assert_eq!(check(b"mainmain", 4, b"main"), Ok(()));
    assert_eq!(check(b"main", 0, b"main"), Ok(()));
    assert_eq!(check(b"main", 4, b""), Ok(()));
    assert!(check(b"main", 0, b"ma").is_err());
    assert!(check(b"main", 1, b"ain").is_err());
    assert!(check(b"main", 0, b"else").is_err());
    assert!(check(b"mainextra", 0, b"main").is_err());
    assert!(check(b"main main", 5, b"main").is_err());
}

#[test]
fn proof_tail_matches_the_dictionary_and_the_selected_digest() {
    let cert_digest = wire_sha(&[Identity::CERT_DOMAIN, b"proof"].concat());
    let row = FastColdRow { sym: Digest32([1; 32]), raw_len: 20, cert_digest, proof_len: 5, name_len: 4, ..Default::default() };
    let mut bytes = Vec::new();
    row.encode(&mut crate::jit_manifest::VecWriter(&mut bytes)).unwrap();
    let cold = FastRows::decode(&bytes).unwrap();
    let check = |cert: &[u8], tail: &[u8], name: &[u8]| {
        let mut dictionary = Dictionary::new();
        dictionary.insert((Identity::CERT, cert_digest), cert);
        dictionary.insert((Identity::NAME, row.sym), b"main");
        check_proofs(cold, name, tail, &mut dictionary, &crate::pool_wire::NeverCancel)
    };
    assert_eq!(check(b"proof", b"proof", b"main"), Ok(()));
    assert_eq!(check(b"proof", b"prior", b"main"), Err(ArchiveError::Digest("fast certificate")));
    assert!(check(b"prior", b"prior", b"main").is_err());
    assert!(check(b"proof", b"proof!", b"main").is_err());
    assert!(check(b"proof", b"proof", b"else").is_err());
}
