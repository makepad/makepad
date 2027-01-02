// SPDX-License-Identifier: MIT OR Apache-2.0
//! Reconstruct the verified election of a release image for the regular
//! sparse writer. Data stays in its baked form until the new ordinals exist.
#![forbid(unsafe_code)]

use super::*;
use crate::cache::pool_data::{BakedRefs, PoolSymDesc};
use crate::cache::pool_index::{self, MappedImage};
use crate::cache::pool_symbols::SymArena;
use crate::jit::pool_link::{dictionary, image_desc};
use pool_pack::{AppModel, BindingModel, RecipeSpec};
use relax_pool_wire::fast::FastTag;
use relax_pool_wire::image::{self, DescLookup, Slot};
use relax_pool_wire::index::{FunctionEntry, Identity, PackEntry};
use relax_pool_wire::page::PageEntry;
use relax_pool_wire::{FrameLocator, LoweringMode, MappedBytes};

pub(super) enum Prior {
    Tables(MappedAppPage),
    Image(Box<MappedImage>, FxHashSet<Digest32>, BakedRefs, FxHashMap<Digest32, Vec<Digest32>>),
}

impl Prior {
    pub(super) fn open<B: LiveBackend>(reader: &B, lease: &B::Lease, entry: &PageEntry,
        candidate: &crate::jit::cache_target::TargetPool, cancel: &dyn Cancel)
        -> Result<Self, PoolOpError> {
        if pool_index::open_image_launch(reader, lease, entry, cancel)?.is_none() {
            if !candidate.checked.baked.is_empty() { return Err(PoolOpError::SourceMoved); }
            return Ok(Self::Tables(MappedAppPage::open_image(reader, lease, entry, cancel)?));
        }
        let file = PoolFile { kind: PoolFileKind::Index, id: entry.file };
        let map = reader.map_file(lease, file)?.ok_or(PoolError::NotFound)?;
        let bytes = map.as_ref().as_ref();
        image::check_image(bytes, Some(entry), &mut image::SliceSource(bytes), &WireSha, cancel)?;
        let image = Box::new(MappedImage::open(&map, entry)?);
        let mut symbols = FxHashSet::default();
        let baked = &candidate.checked.baked;
        if !baked.is_empty() {
            let mut found = 0;
            let bytes = image.columns()?.data_map.range(0..image.columns()?.data_map.stored_len(), &WireSha)?;
            for row in relax_pool_wire::fast::FastRows::<image::FastDataMap>::decode(bytes)?.iter() {
                let mut row = row?;
                if let Some(old) = baked.get(&row.data_id) {
                    row.offset = 0;
                    if row != old.row { return Err(PoolOpError::SourceMoved); }
                    found += 1;
                }
            }
            if found != baked.len() { return Err(PoolOpError::SourceMoved); }
        }
        for b in candidate.bindings.iter().filter(|b| b.fn_code_key.is_zero()) {
            let id = Identity::decode(&b.identity)?;
            if id.tag != dictionary::SYMBOL { continue; }
            symbols.insert(id.namespace);
            if baked.is_empty() { continue; }
            let desc = PoolSymDesc::decode(id.payload)?;
            if desc.storage().is_some_and(|id| baked.contains_key(&id)) {
                if matches!(desc, PoolSymDesc::ThreadLocal(_)) {
                    // A template has exactly one definition and one order.
                    let old = image.columns()?.descriptors.descriptor(&id.namespace, &WireSha)?
                        .filter(|t| t.tag == FastTag::Tls).ok_or(invalid("duplicate TLS storage"))?;
                    if image.payload(old)? != id.payload { return Err(PoolOpError::SourceMoved); }
                    continue;
                }
                let old = image_desc(&image, id.namespace, false).map_err(|_| invalid("baked declaration"))?;
                if old.as_ref() != Some(&desc) && !matches!(desc, PoolSymDesc::Static(s) | PoolSymDesc::StaticAddr(s)
                    if image.boot.statics.contains(&s)) { return Err(PoolOpError::SourceMoved); }
            }
        }
        Ok(Self::Image(image, symbols, baked.clone(), candidate.checked.makers.clone()))
    }
}

fn metadata(tag: u16, namespace: Digest32, payload: &[u8]) -> Result<BindingModel, WireError> {
    let identity = Identity { namespace, tag, payload };
    let mut bytes = Vec::with_capacity(identity.encoded_len());
    identity.encode(&mut bytes)?;
    BindingModel::new(bytes, Digest32::ZERO, LoweringMode::Normal, None)
}

/// The catalog and the launch each authenticate the pack identities. The
/// startup projection is derived. Always elect the canonical cold rows.
pub(super) fn election(image: &MappedImage, catalog: &pool_index::CatalogModel, seal: &relax_pool_wire::recipe::AppSeal,
    abi: Digest32, cancel: &dyn Cancel) -> Result<(IndexModel, CheckedSymbols), PoolOpError> {
    let launch = image.launch()?;
    let env = crate::cache::pool_runtime::AppFactEnv::new(seal, abi).map_err(|_| invalid("image inputs"))?;
    if &launch.head.seal != seal || launch.head.sealed_inputs != env.environment { return Err(PoolOpError::SourceMoved); }
    let dict = image.columns()?.dict.range(0..image.columns()?.dict.stored_len(), &WireSha)?;
    let global = SymArena::desktop_global(dict).map_err(|_| invalid("image dictionary header"))?;
    let arena = SymArena::decode_with_workers(dict, crate::cache::image_workers()).map_err(|_| invalid("image dictionary"))?;
    let mut model = IndexModel::default();
    for p in &image.packs {
        if catalog.packs.get(&p.entry.pack_id) != Some(&p.entry) { return Err(invalid("image catalog packs").into()); }
        if p.entry.pack_flags != PackEntry::STARTUP { model.packs.insert(p.entry.pack_id, p.entry); }
    }
    let slots = image.total_syms();
    let mut bindings = Vec::with_capacity(slots as usize);
    let mut extra = Vec::new();
    let mut scratch = Vec::new();
    for id in 0..slots {
        check_cancel(cancel)?;
        let row = image.row(id)?;
        let r = arena.lookup(&row.sym).ok_or(invalid("missing image symbol"))?;
        let mode = arena.mode(r);
        if image.boot.traits[id as usize] & image::FastBootPlan::MODE != mode as u8 {
            return Err(invalid("image symbol mode").into());
        }
        let identity = arena.identity(arena.krate(r), r, &mut scratch);
        let mut bytes = Vec::with_capacity(identity.encoded_len());
        identity.encode(&mut bytes)?;
        let selected = if row.raw_len == 0 { None } else {
            let proof = image.certificate(&row)?;
            let cert = crate::cache::pool_cert::CertRecord::open(&proof, &row.cert_digest)
                .map_err(|_| invalid("image election certificate"))?;
            let pack = image.packs.get(row.pack_idx as usize).ok_or(invalid("image function pack"))?;
            if pack.entry.pack_flags == PackEntry::STARTUP { return Err(invalid("noncanonical image body").into()); }
            let entry = FunctionEntry {
                fn_code_key: row.family, cert_digest: row.cert_digest, object_id: row.object_id, verdict: row.verdict()?,
                dep_summary_digest: cert.summary_digest(), cert_locator: None,
                locator: FrameLocator { pack_id: pack.entry.pack_id, frame_id: row.frame_id.into(),
                    raw_offset: row.raw_off.into(), raw_len: row.raw_len },
            };
            if model.functions.insert((row.family, row.cert_digest), entry).is_some() {
                return Err(invalid("duplicate image winner").into());
            }
            extra.push(metadata(dictionary::CERT, row.cert_digest, &proof)?);
            if image.meta(id)?.shared_len != 0 { model.shared.insert(row.object_id); }
            Some(entry.selection())
        };
        bindings.push(BindingModel::new(bytes, row.family, mode, selected)?);
        extra.push(metadata(dictionary::NAME, row.sym, image.name(&row)?.as_bytes())?);
    }
    let lookup = DescLookup::decode(image.columns()?.descriptors.range(0..image.columns()?.descriptors.stored_len(), &WireSha)?)?;
    for i in 0..lookup.len() {
        check_cancel(cancel)?;
        let (key, target) = lookup.row(i)?;
        let row = match target.tag {
            FastTag::StaticDef => metadata(dictionary::DEF, key, &image.payload(target)?)?,
            FastTag::TlsSpec => metadata(dictionary::FILE, key, &image.payload(target)?)?,
            FastTag::Slot | FastTag::TierRec => {
                let desc = image_desc(image, key, false).map_err(|_| invalid("image code descriptor"))?
                    .ok_or(invalid("missing code descriptor"))?;
                scratch.clear();
                desc.encode(&mut scratch)?;
                metadata(dictionary::SYMBOL, key, &scratch)?
            }
            _ => metadata(dictionary::SYMBOL, key, &image.payload(target)?)?,
        };
        extra.push(row);
    }
    bindings.append(&mut extra);
    drop(extra);
    let roots = launch.roots.iter().collect::<Result<Vec<_>, _>>()?;
    let [entry, main, rest @ ..] = roots.as_slice() else { return Err(invalid("image launch roots").into()) };
    if rest.len() > 1 || !launch.callbacks.is_empty() { return Err(invalid("extra image roots").into()); }
    let ctors = launch.ctors.iter().map(|n| n.map(u64::from)).collect::<Result<Vec<_>, _>>()?;
    let startup: Vec<_> = (0..launch.head.startup_slot_count).chain(image.boot.startup.iter().copied()).map(u64::from).collect();
    let mut seen = FxHashSet::default();
    let order = startup.iter().copied().chain(image.boot.order.iter().copied().map(u64::from))
        .chain((0..slots).map(u64::from)).filter(|n| seen.insert(*n)).collect();
    let mut recipe = RecipeSpec { seal: *seal, entry: (*entry).into(), main: (*main).into(), lang_item: rest.first().copied().map(u64::from),
        startup, order, ctors, cold: Vec::new(), statics: Vec::new(), data: Vec::new(), vtables: Vec::new() };
    let hot: FxHashSet<_> = recipe.startup_slots().collect();
    recipe.cold = (0..slots).map(u64::from).filter(|n| !hot.contains(n)).collect();
    model.apps.insert(seal.key, AppModel { recipe, bindings });
    Ok((model, CheckedSymbols { arena: arena.into(), global, ..Default::default() }))
}

/// A sparse release write can carry forward the ordinary function records
/// without copying their packs. Pack 0 and the root declarations depend on
/// new ordinals and require the canonical records of the selected prefix.
pub(super) struct Base<'a> {
    pub image: Box<MappedImage>,
    pub map: &'a dyn Fn(FileId16) -> Result<Arc<dyn MappedBytes>, PoolError>,
    pub symbols: FxHashSet<Digest32>,
    pub baked: BakedRefs,
    /// New makers of its vtables, by table.
    pub makers: FxHashMap<Digest32, Vec<Digest32>>,
}

impl Base<'_> {
    pub(super) fn records(&self, cold: &[Slot], prefix: u32, roots: &[u32], ctors: &[u32], batch: &MergeBatch<'_>,
        model: &IndexModel, cancel: &dyn Cancel) -> Result<Vec<(FunctionEntry, Vec<u8>)>, PoolOpError> {
        let submitted: FxHashSet<_> = batch.functions.iter().map(|f| f.record.object_id).collect();
        let packs: FxHashMap<_, _> = self.image.packs.iter().map(|p| (p.entry.pack_id, p)).collect();
        let mut slots: std::collections::BTreeSet<_> = (0..prefix).chain(roots.iter().chain(ctors).copied()).collect();
        slots.extend(cold.iter().filter_map(|s| (s.meta.alias_target != u32::MAX).then_some(s.meta.alias_target)));
        let mut missing = Vec::new();
        let mut bytes = 0u64;
        for id in slots {
            let Slot { digest, meta } = cold.get(id as usize).ok_or(invalid("startup slot"))?;
            if !meta.placed() || submitted.contains(&digest.object_id) { continue; }
            let f = model.functions.get(&(digest.family, digest.cert_digest))
                .filter(|f| f.object_id == digest.object_id).ok_or(invalid("missing startup election"))?;
            bytes = bytes.checked_add(f.locator.raw_len).ok_or(PoolError::NoSpace)?;
            missing.push(*f);
        }
        if missing.is_empty() { return Ok(Vec::new()); }
        staging_room(bytes)?;
        let room = crate::jit::available_ram().unwrap_or(0);
        let mut room = to_usize(room, "startup memory")?;
        missing.sort_unstable_by_key(|f| (f.locator.pack_id, f.locator.frame_id, f.locator.raw_offset));
        let mut out = Vec::with_capacity(missing.len());
        let mut reader = None;
        for f in missing {
            check_cancel(cancel)?;
            let id = f.locator.pack_id;
            if !matches!(reader, Some((idx, _)) if idx == id) {
                let proof = *packs.get(&id).ok_or(invalid("missing source pack"))?;
                let pack = pool_gc::startup::SourcePack::open((self.map)(id)?, *proof)?;
                reader = Some((id, pack));
            }
            let record = reader.as_mut().unwrap().1.read(f.object_id, f.locator, room, cancel)?;
            room = room.checked_sub(record.len()).ok_or(PoolError::NoSpace)?;
            out.push((f, record));
        }
        Ok(out)
    }
}

pub(super) fn include<'a>(batch: &MergeBatch<'a>, records: &'a [(FunctionEntry, Vec<u8>)]) -> Result<MergeBatch<'a>, WireError> {
    let mut functions = Vec::with_capacity(batch.functions.len() + records.len());
    functions.extend_from_slice(&batch.functions);
    for (f, bytes) in records {
        let record = StampedFnRecord::decode_as(bytes, f.object_id, f.fn_code_key, f.cert_digest, crate::cache::pool_cert::sha)?.body;
        if record.verdict != f.verdict {
            return Err(invalid("startup record election"));
        }
        functions.push(FnCandidate { record, dep_summary_digest: f.dep_summary_digest });
    }
    Ok(MergeBatch { functions, data: batch.data.clone(), apps: Vec::new() })
}
