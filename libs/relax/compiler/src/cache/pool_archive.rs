// SPDX-License-Identifier: MIT OR Apache-2.0
//! The release archive: every app of a published generation as one [`relax_pool_wire::v3`] file.
//!
//! Functions, data, descriptors, identities and strings are the archive's. An app is its seal, its
//! roots, its boot plan and the list of rows it runs. What an app-scoped digest used to repeat is an
//! ordinal here, so this module is also where the compiler's tags and payloads of the generic
//! elements ([`v3::Desc`], [`v3::BootItem`], leaf [`v3::Node`]s) are defined.
#![forbid(unsafe_code)]

use super::pool_cert::{self, CertRead, CertRecord, Coverage, Fact, ReadKind, Subject};
use super::pool_data::{ImageObjects, PoolSymDesc};
use super::pool_index::{self, MappedImage};
use super::pool_io::check_cancel;
use super::pool_pack::{read_root, PackRecord, PackStream, PoolOpError, WireSha};
use super::pool_symbols::{SymArena, SymRef};
use crate::fxhash::HashMap;
use relax_pool_wire::fast::{FastColdRow, FastTag};
use relax_pool_wire::image::{FastBootPlan, FastDataReloc};
use relax_pool_wire::index::FunctionEntry;
use relax_pool_wire::lines::FunctionLines;
use relax_pool_wire::page::{Catalog, PageEntry, PageKind};
use relax_pool_wire::recipe::AppSeal;
use relax_pool_wire::record::{DataKind, FnRecord, StampedFnRecord, TargetArch, SELF_SYM};
use relax_pool_wire::v3::{self, Body, BootItem, Code, Data, Desc, Edge, EdgeFact, Function, Key, Model, Node, Part, Ref, Reloc, Stamp, Tier, Verdict};
use relax_pool_wire::{Cancel, Digest32 as Id, FrameLocator, MappedBytes, PoolError, PoolFile, PoolFileKind, PoolLease, PoolReader, RelocField,
    RelocRole, TierRank, TierVerdict, WireError, WireReloc};
use std::sync::Arc;

type Result<T> = std::result::Result<T, PoolOpError>;

fn invalid(field: &'static str) -> WireError { WireError::Invalid { field } }

fn num(n: impl TryInto<u32>, field: &'static str) -> std::result::Result<u32, WireError> { n.try_into().map_err(|_| WireError::Overflow { field }) }

/// The descriptor tags are [`FastTag`]'s. A `TierRec` has its field in `aux` and its function as
/// target; a `StaticAddr` or `Made` its object; a `Site` its file as node and its position and
/// message as payload; a TLS key its initializer. The payload of the others, and of a TLS key, is
/// the encoded [`PoolSymDesc`]; the node of an import or a TLS key is its definition.
pub(crate) mod boot {
    /// Slots whose traits are the payload's byte: [`super::FastBootPlan`]'s, [`PLACED`] and
    /// [`MEASURED`]. No slots: all others.
    pub const TRAITS: u8 = 1;
    /// What is expected to run after the startup bodies, in order.
    pub const ORDER: u8 = 2;
    /// The imports to resolve, in order.
    pub const IMPORTS: u8 = 3;
    /// The descriptors to bind beside the imports.
    pub const DECLARE: u8 = 4;
    /// The app's statics. The node of each is its definition.
    pub const STATICS: u8 = 5;
    /// A vtable, then the functions that make it. The vtable's node is its name.
    pub const VTABLE: u8 = 6;
    /// Constants of which the app needs a private writable copy.
    pub const PRIVATE: u8 = 7;
    /// The slots that run another's body. Their rows name it.
    pub const ALIASES: u8 = 8;
    /// One call site in each source file the app's sites name.
    pub const FILES: u8 = 9;
    pub const COMPLETE: u8 = super::BootItem::COMPLETE;
    /// The app's seal. A receiver with another build says which field differs.
    pub const SEAL: u8 = super::BootItem::SEAL;

    /// A trait of a slot with a body of its own.
    pub const PLACED: u8 = 16;
    /// A trait of a slot whose body was built from a profile.
    pub const MEASURED: u8 = 32;
}

/// What an app must match beyond its archive's build domain.
pub(crate) fn app_seal(seal: &AppSeal) -> std::result::Result<Id, WireError> { pool_index::seal_id(seal) }

/// The build every body of an archive was made by and for.
pub(crate) fn domain(seal: &AppSeal) -> Id {
    pool_cert::key_of(b"relax-pool-domain-v3", &[&v3::EPOCH.to_le_bytes(), &seal.key.target_triple_digest.0, &seal.key.profile_digest.0, &seal.std_digest.0,
        &seal.abi.0, &seal.codegen_id.0, &seal.profile_flags.to_le_bytes()])
}

/// A generation's apps as one archive: the same bytes whatever order they were published in.
pub fn release_archive<R: PoolReader>(reader: &R, cancel: &dyn Cancel) -> Result<Vec<u8>> {
    let lease = reader.pin_generation()?.ok_or(PoolError::NotFound)?;
    let tuple = lease.selector().current;
    let root = read_root(reader, &lease, tuple, cancel)?;
    let mut writer = ArchiveWriter::default();
    for page in Catalog::decode(&root, tuple, &WireSha)?.pages() {
        let page = page?;
        if page.kind != PageKind::Image { continue; }
        writer.add(&page, &|file| Ok(reader.map_file(&lease, file)?.ok_or(PoolError::NotFound)?), cancel)?;
    }
    writer.finish()
}

/// A symbol some app names: its identity node and the functions built for it.
struct Symbol { node: u32, functions: Vec<u32> }

/// Collects apps into one model. Until [`ArchiveWriter::finish`], [`Ref::Fn`], [`v3::Subject::Fn`]
/// and [`Body::Alias`] count `symbols`, since an app can name a function only a later one holds.
#[derive(Default)]
pub(crate) struct ArchiveWriter {
    model: Option<Model>,
    strings: HashMap<Box<str>, u32>,
    nodes: HashMap<(Vec<u8>, Vec<u32>), u32>,
    /// Digests that name neither a symbol nor, so far, a data object, with their leaf node.
    leaves: HashMap<Id, u32>,
    symbols: Vec<Symbol>,
    by_sym: HashMap<Id, u32>,
    descs: HashMap<Id, u32>,
    data: HashMap<Id, u32>,
}

type MapFile<'a> = &'a dyn Fn(PoolFile) -> std::result::Result<Arc<dyn MappedBytes>, PoolError>;

impl ArchiveWriter {
    fn model(&mut self) -> &mut Model { self.model.as_mut().expect("an app was opened") }

    fn string(&mut self, s: &str) -> std::result::Result<u32, WireError> {
        if let Some(&id) = self.strings.get(s) { return Ok(id); }
        let id = num(self.model().strings.len(), "archive strings")?;
        self.model().strings.push(s.into());
        self.strings.insert(s.into(), id);
        Ok(id)
    }

    fn node(&mut self, bytes: Vec<u8>, children: Vec<u32>) -> std::result::Result<u32, WireError> {
        let next = num(self.model().nodes.len(), "archive nodes")?;
        let key = (bytes, children);
        if let Some(&id) = self.nodes.get(&key) { return Ok(id); }
        self.model().nodes.push(Node { bytes: key.0.clone(), children: key.1.clone() });
        self.nodes.insert(key, next);
        Ok(next)
    }

    fn leaf(&mut self, id: Id) -> std::result::Result<u32, WireError> {
        if let Some(&n) = self.leaves.get(&id) { return Ok(n); }
        let n = self.node(id.0.into(), Vec::new())?;
        self.leaves.insert(id, n);
        Ok(n)
    }

    pub(crate) fn add(&mut self, page: &PageEntry, map: MapFile<'_>, cancel: &dyn Cancel) -> Result<()> {
        let index = map(PoolFile { kind: PoolFileKind::Index, id: page.file })?;
        let image = MappedImage::open(&index, page)?;
        let launch = image.launch()?;
        let seal = launch.head.seal;
        let arch = launch.feature_stamps.iter().next().transpose()?.ok_or(invalid("app without code"))?.0;
        let domain = domain(&seal);
        let model = self.model.get_or_insert_with(|| Model { arch, domain, strings: vec![], nodes: vec![], stamps: vec![], functions: vec![], descs: vec![],
            data: vec![], apps: vec![] });
        if model.arch != arch || model.domain != domain { return Err(invalid("apps of two builds").into()); }
        let dict = image.columns()?.dict.range(0..image.columns()?.dict.stored_len(), &WireSha)?;
        let arena = SymArena::decode_with_workers(dict, crate::cache::image_workers()).map_err(|_| invalid("image dictionary"))?;
        let objects = ImageObjects::read(&image)?;
        let nodes = vec![u32::MAX; arena.len()];
        AppPass { out: self, image: &image, arena, objects, nodes, syms: Vec::new(), rows: Vec::new(), refs: HashMap::default(), files: Default::default(), arch }.run(app_seal(&seal)?, seal, map, cancel)
    }

    /// Numbers what the apps left open and writes the archive.
    pub(crate) fn finish(self) -> Result<Vec<u8>> {
        let packer = std::cell::RefCell::new(relax_pool_wire::frame::Lz4Optimal::default());
        Ok(self.into_model()?.encode(&WireSha, &|src, out| packer.borrow_mut().encode(src, &[], out).map(|_| ()))?)
    }

    pub(crate) fn into_model(self) -> std::result::Result<Model, WireError> {
        let mut model = self.model.ok_or(invalid("archive without apps"))?;
        let symbols = self.symbols;
        let first = |sym: u32| symbols[sym as usize].functions.first().copied().ok_or(invalid("reference to an unlisted function"));
        let target = |t: &mut Ref| -> std::result::Result<(), WireError> {
            if let Ref::Fn(n) = t { *n = first(*n)?; }
            Ok(())
        };
        // A digest one app cannot place may be another's object: every body then names the object.
        let objects: HashMap<u32, u32> = self.leaves.iter().filter_map(|(id, &node)| Some((node, *self.data.get(id)?))).collect();
        for f in &mut model.functions {
            match &mut f.body {
                Body::Absent => {}
                Body::Alias(n) => *n = first(*n)?,
                Body::Code(c) => for r in &mut c.relocs { r.target.as_mut().map(target).transpose()?; },
            }
            for e in &mut f.edges {
                e.subject = match e.subject {
                    v3::Subject::Fn(n) => {
                        let s = &symbols[n as usize];
                        s.functions.first().map_or(v3::Subject::Node(s.node), |&f| v3::Subject::Fn(f))
                    }
                    v3::Subject::Node(n) => objects.get(&n).map_or(v3::Subject::Node(n), |&d| v3::Subject::Data(d)),
                    s => s,
                };
            }
        }
        for d in &mut model.descs { d.target.as_mut().map(target).transpose()?; }
        for r in model.data.iter_mut().flat_map(|d| &mut d.relocs) { r.target.as_mut().map(target).transpose()?; }
        for t in model.apps.iter_mut().flat_map(|a| &mut a.boot).flat_map(|b| &mut b.refs) { target(t)?; }
        drop_unused_nodes(&mut model);
        Ok(model)
    }
}

/// Every node that something names, by the functions, descriptors and objects of `model`.
fn node_uses(model: &mut Model) -> impl Iterator<Item = &mut u32> {
    let functions = model.functions.iter_mut().flat_map(|f| std::iter::once(&mut f.node).chain(f.edges.iter_mut().flat_map(|e| {
        let subject = if let v3::Subject::Node(n) = &mut e.subject { Some(n) } else { None };
        subject.into_iter().chain(&mut e.context)
    })));
    functions.chain(model.descs.iter_mut().filter_map(|d| d.node.as_mut())).chain(model.data.iter_mut().filter_map(|d| d.node.as_mut()))
}

fn drop_unused_nodes(model: &mut Model) {
    let mut used = vec![false; model.nodes.len()];
    for &mut n in node_uses(model) { used[n as usize] = true; }
    // Children precede their users.
    for i in (0..used.len()).rev() {
        if used[i] { for &c in &model.nodes[i].children { used[c as usize] = true; } }
    }
    let mut ids = Vec::with_capacity(used.len());
    let mut kept = 0;
    for &u in &used {
        ids.push(kept);
        kept += u32::from(u);
    }
    let mut i = 0;
    model.nodes.retain_mut(|n| {
        for c in &mut n.children { *c = ids[*c as usize]; }
        i += 1;
        used[i - 1]
    });
    for n in node_uses(model) { *n = ids[*n as usize]; }
}

/// One app on its way into the archive.
struct AppPass<'a> {
    out: &'a mut ArchiveWriter,
    image: &'a MappedImage,
    arena: SymArena,
    objects: ImageObjects,
    /// Each arena node's archive node, once it has one.
    nodes: Vec<u32>,
    /// Each slot's symbol.
    syms: Vec<u32>,
    /// Each slot's function.
    rows: Vec<u32>,
    /// What each descriptor became.
    refs: HashMap<Id, Ref>,
    /// Of each source file the site with the lowest key.
    files: std::collections::BTreeMap<Id, (Id, Ref)>,
    arch: TargetArch,
}

impl AppPass<'_> {
    fn run(mut self, seal_id: Id, seal: AppSeal, map: MapFile<'_>, cancel: &dyn Cancel) -> Result<()> {
        let image = self.image;
        let launch = image.launch()?;
        let boot = &image.boot;
        let count = image.total_syms();
        let cold = (0..count).map(|i| image.row(i)).collect::<std::result::Result<Vec<_>, _>>()?;
        for row in &cold {
            let sym = self.symbol(&row.sym)?.ok_or(invalid("slot without an identity"))?;
            self.syms.push(sym);
        }
        let imports = boot.imports.iter().map(|(id, _)| self.desc(id)).collect::<Result<Vec<_>>>()?;
        let data = self.add_data(&imports)?;
        self.add_functions(&cold, map, cancel)?;

        let slots = |ids: &mut dyn Iterator<Item = u32>| ids.map(|id| self.rows.get(id as usize).copied().ok_or(invalid("app slot"))).collect::<std::result::Result<Vec<_>, _>>();
        let roots = slots(&mut launch.roots.iter().collect::<std::result::Result<Vec<_>, _>>()?.into_iter())?;
        let [entry, main, rest @ ..] = roots.as_slice() else { return Err(invalid("image launch roots").into()) };
        if rest.len() > 1 { return Err(invalid("extra image roots").into()); }
        let ctors = slots(&mut launch.ctors.iter().collect::<std::result::Result<Vec<_>, _>>()?.into_iter())?;
        let callbacks = slots(&mut launch.callbacks.iter().collect::<std::result::Result<Vec<_>, _>>()?.into_iter())?;
        let startup = slots(&mut (0..launch.head.startup_slot_count))?;
        let mut listed = slots(&mut (0..count))?;
        listed.sort_unstable();

        let sym = |slot: u32| self.syms.get(slot as usize).map(|&s| Ref::Fn(s)).ok_or(invalid("app slot"));
        let object = |id: &Id| self.out.data.get(id).map(|&d| Ref::Data(d)).ok_or(invalid("app object"));
        let mut plan = Vec::new();
        let mut item = |tag, refs, payload| plan.push(BootItem { tag, refs, payload });
        let mut traits: std::collections::BTreeMap<u8, Vec<Ref>> = Default::default();
        for ((slot, &t), row) in boot.traits.iter().enumerate().zip(&cold) {
            let placed = if row.raw_len != 0 { boot::PLACED } else { 0 };
            let measured = if row.profile_gen != 0 { boot::MEASURED } else { 0 };
            traits.entry(t | placed | measured).or_default().push(sym(slot as u32)?);
        }
        let common = traits.iter().max_by_key(|(_, slots)| slots.len()).map(|(&t, _)| t);
        for (t, slots) in traits { item(boot::TRAITS, if Some(t) == common { Vec::new() } else { slots }, vec![t]); }
        item(boot::ORDER, boot.startup.iter().chain(&boot.order).map(|&s| sym(s)).collect::<std::result::Result<_, _>>()?, vec![]);
        if image.complete_o3() { item(boot::COMPLETE, vec![], vec![]); }
        let mut stated = Vec::with_capacity(AppSeal::LEN);
        seal.encode(&mut stated)?;
        item(boot::SEAL, vec![], stated);
        item(boot::ALIASES, boot.aliases.iter().map(|a| sym(a.slot_id)).collect::<std::result::Result<_, _>>()?, vec![]);
        item(boot::FILES, self.files.values().map(|f| f.1).collect(), vec![]);
        item(boot::STATICS, boot.statics.iter().map(object).collect::<std::result::Result<_, _>>()?, vec![]);
        for (id, _, makers) in &boot.vtables {
            item(boot::VTABLE, std::iter::once(object(id)).chain(makers.iter().map(|&s| sym(s))).collect::<std::result::Result<_, _>>()?, vec![]);
        }
        item(boot::PRIVATE, self.objects.rows.iter().filter(|r| r.slab == FastDataReloc::RW)
            .map(|r| object(&r.data_id)).filter(|r| matches!(r, Ok(Ref::Data(d)) if self.out.model.as_ref().is_some_and(|m| m.data[*d as usize].kind == DataKind::Rodata)))
            .collect::<std::result::Result<_, _>>()?, vec![]);
        plan.push(BootItem { tag: boot::IMPORTS, refs: imports, payload: vec![] });
        let declared = boot.declarations.iter().filter(|(tag, ..)| *tag == crate::jit::pool_link::dictionary::SYMBOL)
            .map(|(_, id, _)| self.desc(id)).collect::<Result<Vec<_>>>()?;
        plan.push(BootItem { tag: boot::DECLARE, refs: declared, payload: vec![] });
        let label = self.out.model().functions[*main as usize].name;
        self.out.model().apps.push(v3::App { id: seal.key.app_id_digest, seal: seal_id, label, entry: *entry, main: *main, lang_item: rest.first().copied(),
            ctors, callbacks, startup, data, boot: plan, slots: listed });
        Ok(())
    }

    fn arena_node(&mut self, r: SymRef) -> std::result::Result<u32, WireError> {
        let known = self.nodes[r.index()];
        if known != u32::MAX { return Ok(known); }
        let (bytes, children) = self.arena.archive_node(r);
        // Nesting is bounded by the dictionary's own depth limit on expanded identities.
        let children = children.into_iter().map(|c| self.arena_node(c)).collect::<std::result::Result<_, _>>()?;
        let id = self.out.node(bytes, children)?;
        self.nodes[r.index()] = id;
        Ok(id)
    }

    /// The symbol `sym`, None if the app's dictionary does not have it.
    fn symbol(&mut self, sym: &Id) -> std::result::Result<Option<u32>, WireError> {
        if let Some(&n) = self.out.by_sym.get(sym) { return Ok(Some(n)); }
        let Some(r) = self.arena.lookup(sym) else { return Ok(None) };
        let node = self.arena_node(r)?;
        let n = num(self.out.symbols.len(), "archive symbols")?;
        self.out.symbols.push(Symbol { node, functions: Vec::new() });
        self.out.by_sym.insert(*sym, n);
        Ok(Some(n))
    }

    /// The payload of a definition or file row, empty if the image does not state it.
    fn text(&self, key: &Id, tag: FastTag) -> std::result::Result<Vec<u8>, WireError> {
        match self.image.columns()?.descriptors.descriptor(key, &WireSha)? {
            None => Ok(Vec::new()),
            Some(t) if t.tag == tag => self.image.payload(t),
            Some(_) => Err(invalid("descriptor text")),
        }
    }

    fn definition(&mut self, def: &Id) -> std::result::Result<u32, WireError> {
        let bytes = self.text(def, FastTag::StaticDef)?;
        if bytes.is_empty() { return Err(invalid("missing definition")); }
        self.out.node(bytes, Vec::new())
    }

    fn object(&self, id: &Id) -> std::result::Result<Ref, WireError> { self.out.data.get(id).map(|&d| Ref::Data(d)).ok_or(invalid("descriptor object")) }

    /// What the descriptor `key` names. Functions and objects stand for themselves.
    fn desc(&mut self, key: &Id) -> Result<Ref> {
        if let Some(&r) = self.refs.get(key) { return Ok(r); }
        let Some(t) = self.image.columns()?.descriptors.descriptor(key, &WireSha)? else {
            // A body names a prepared function by its symbol alone.
            let slot = self.image.slot(key)?.ok_or(invalid("missing descriptor"))?;
            let found = Ref::Fn(*self.syms.get(slot as usize).ok_or(invalid("descriptor slot"))?);
            self.refs.insert(*key, found);
            return Ok(found);
        };
        let slot = |id: u32| self.syms.get(id as usize).map(|&s| Ref::Fn(s)).ok_or(invalid("descriptor slot"));
        let mut site = None;
        let mut row = Desc { key: Key::of(key), tag: t.tag as u8, flags: 0, aux: 0, target: None, node: None, payload: Vec::new() };
        let found = match t.tag {
            FastTag::Slot => slot(t.a)?,
            FastTag::TierRec => {
                (row.target, row.aux) = (Some(slot(t.a)?), t.aux);
                self.push_desc(*key, row)?
            }
            _ => {
                let bytes = self.image.payload(t)?;
                let desc = PoolSymDesc::decode(&bytes)?;
                if super::pool_capture::sym_desc_id(&desc)? != *key { return Err(invalid("descriptor identity").into()); }
                match desc {
                    PoolSymDesc::Data(id) | PoolSymDesc::Static(id) | PoolSymDesc::Rw(id) => self.object(&id)?,
                    desc => {
                        match desc {
                            PoolSymDesc::StaticAddr(id) | PoolSymDesc::Made(id) => row.target = Some(self.object(&id)?),
                            PoolSymDesc::Site { file, pos, line, col, msg } => {
                                site = Some(file);
                                let mut path = file.0.to_vec();
                                path.extend(self.text(&file, FastTag::TlsSpec)?);
                                row.node = Some(self.out.node(path, Vec::new())?);
                                for v in [pos, line, col] { row.payload.extend_from_slice(&v.to_le_bytes()); }
                                row.payload.extend_from_slice(msg.as_bytes());
                            }
                            PoolSymDesc::ThreadLocal(t) => {
                                (row.target, row.node, row.payload) = (Some(self.object(&t.initializer)?), Some(self.definition(&t.def)?), bytes);
                            }
                            PoolSymDesc::Foreign(i) | PoolSymDesc::Missing(i) => (row.node, row.payload) = (Some(self.definition(&i.def)?), bytes),
                            PoolSymDesc::Rt { .. } | PoolSymDesc::Provided { .. } | PoolSymDesc::Note(_) => row.payload = bytes,
                            _ => return Err(invalid("release descriptor").into()),
                        }
                        self.push_desc(*key, row)?
                    }
                }
            }
        };
        if let Some(file) = site {
            let first = self.files.entry(file).or_insert((*key, found));
            if *key < first.0 { *first = (*key, found); }
        }
        self.refs.insert(*key, found);
        Ok(found)
    }

    fn push_desc(&mut self, key: Id, row: Desc) -> std::result::Result<Ref, WireError> {
        let model = self.out.model.as_mut().expect("an app was opened");
        if let Some(&n) = self.out.descs.get(&key) {
            return if model.descs[n as usize] == row { Ok(Ref::Desc(n)) } else { Err(invalid("two descriptors of one identity")) };
        }
        let n = num(model.descs.len(), "archive descriptors")?;
        model.descs.push(row);
        self.out.descs.insert(key, n);
        Ok(Ref::Desc(n))
    }

    /// The app's objects, listed in placement order.
    fn add_data(&mut self, imports: &[Ref]) -> Result<Vec<u32>> {
        let image = self.image;
        let vtables: HashMap<Id, &str> = image.boot.vtables.iter().map(|(id, name, _)| (*id, name.as_str())).collect();
        let mut statics = HashMap::default();
        for (tag, id, bytes) in &image.boot.declarations {
            if *tag == FastBootPlan::DEF { statics.insert(*id, &**bytes); }
        }
        let mut locals = HashMap::default();
        for (tag, _, bytes) in &image.boot.declarations {
            if *tag != crate::jit::pool_link::dictionary::SYMBOL { continue; }
            if let PoolSymDesc::ThreadLocal(t) = PoolSymDesc::decode(bytes)? { locals.insert(t.initializer, t.def); }
        }
        // Every object has its number before any pointer names one.
        let rows = std::mem::take(&mut self.objects.rows);
        let mut fresh = Vec::new();
        let mut order: Vec<_> = rows.iter().map(|r| {
            let next = self.out.data.len() as u32;
            let n = *self.out.data.entry(r.data_id).or_insert(next);
            if n == next { fresh.push(n); }
            ((r.slab, r.offset), n)
        }).collect();
        self.objects.rows = rows;
        order.sort_unstable();
        let mut fresh = fresh.into_iter().peekable();
        for i in 0..self.objects.rows.len() {
            let r = self.objects.rows[i];
            let n = self.out.data[&r.data_id];
            let (kind, node) = if let Some(name) = vtables.get(&r.data_id) { (DataKind::Vtable, Some(self.out.node(name.as_bytes().into(), Vec::new())?)) }
                else if let Some(def) = locals.get(&r.data_id) { (DataKind::Tls, Some(self.definition(def)?)) }
                else if image.boot.statics.contains(&r.data_id) {
                    (DataKind::Data, Some(self.out.node(statics.get(&r.data_id).ok_or(invalid("static without a definition"))?.to_vec(), Vec::new())?))
                } else { (DataKind::Rodata, None) };
            let init = self.objects.init(&r)?;
            let kind = match (kind, init) {
                (DataKind::Tls, None) => DataKind::TlsBss,
                (DataKind::Vtable, None) => return Err(invalid("vtable without words").into()),
                (_, None) => DataKind::Bss,
                (kind, _) => kind,
            };
            let init = init.unwrap_or_default().to_vec();
            let mut relocs = Vec::new();
            for p in self.objects.patches(&r) {
                let (target, role, addend) = match p.target_kind {
                    FastDataReloc::RO | FastDataReloc::RW => {
                        let to = self.objects.at(p.target_kind, p.target_idx)?;
                        (Ref::Data(self.out.data[&to.data_id]), RelocRole::Sym, i64::from(p.target_idx - to.offset))
                    }
                    FastDataReloc::SLOT => (Ref::Fn(*self.syms.get(p.target_idx as usize).ok_or(invalid("data thunk"))?), RelocRole::Thunk, 0),
                    FastDataReloc::IMPORT => {
                        (*imports.get(p.target_idx as usize).ok_or(invalid("data import"))?, RelocRole::Sym, 0)
                    }
                    _ => return Err(invalid("data pointer").into()),
                };
                relocs.push(Reloc { off: p.dst_off - r.offset, field: RelocField::Pool64, role, target: Some(target), addend });
            }
            let row = Data { key: Key::of(&r.data_id), kind, align: r.align, size: r.size, node, init, relocs };
            if fresh.next_if_eq(&n).is_some() { self.out.model().data.push(row); }
            else if self.out.model().data[n as usize] != row { return Err(invalid("two objects of one identity").into()); }
        }
        Ok(order.into_iter().map(|(_, n)| n).collect())
    }

    /// Every slot's function, `rows` in slot order.
    fn add_functions(&mut self, cold: &[FastColdRow], map: MapFile<'_>, cancel: &dyn Cancel) -> Result<()> {
        self.rows = vec![u32::MAX; cold.len()];
        // Bodies in the order of their packs, so that one pack is open at a time.
        let mut order: Vec<u32> = (0..cold.len() as u32).collect();
        order.sort_unstable_by_key(|&i| { let r = &cold[i as usize]; (r.raw_len != 0, r.pack_idx, r.frame_id, r.raw_off, i) });
        let mut next = order.into_iter().peekable();
        while let Some(&i) = next.peek() {
            check_cancel(cancel)?;
            let row = &cold[i as usize];
            if row.raw_len == 0 {
                next.next();
                let body = if row.alias_target == u32::MAX { Body::Absent } else {
                    Body::Alias(*self.syms.get(row.alias_target as usize).ok_or(invalid("alias target"))?)
                };
                self.push_function(i, row, body, Vec::new(), v3::Lines::default())?;
                continue;
            }
            let entry = self.image.packs.get(row.pack_idx as usize).ok_or(invalid("function pack"))?.entry;
            let file = map(PoolFile { kind: PoolFileKind::Pack, id: entry.pack_id })?;
            let pack = PackStream::open(file.as_ref().as_ref(), &entry)?;
            while let Some(i) = next.next_if(|&i| cold[i as usize].pack_idx == row.pack_idx) {
                let row = &cold[i as usize];
                let cert = CertRecord::open(&self.image.certificate(row)?, &row.cert_digest).map_err(|_| invalid("function certificate"))?;
                let locator = FrameLocator { pack_id: entry.pack_id, frame_id: row.frame_id.into(), raw_offset: row.raw_off.into(), raw_len: row.raw_len };
                let f = FunctionEntry { fn_code_key: row.family, cert_digest: row.cert_digest, object_id: row.object_id, verdict: row.verdict()?,
                    dep_summary_digest: cert.summary_digest(), cert_locator: None, locator };
                let PackRecord::Stamped(record) = pack.function(&f)? else { return Err(invalid("unstamped function").into()) };
                if record.body.verdict != f.verdict || record.body.target_arch != self.arch { return Err(invalid("function verdict").into()); }
                let body = self.code(&record)?;
                // The edge of the body's own lowering says that its edges are all it read.
                let exact = cert.coverage() == Coverage::Exact;
                let edges = cert.reads().iter().filter(|r| exact || r.kind != ReadKind::OwnLowering).map(|r| self.edge(r)).collect::<std::result::Result<_, _>>()?;
                let table = FunctionLines::decode(&pack.lines(&locator, &row.object_id)?, self.arch, record.body.text_len)?;
                let strings = table.strings.iter().map(|s| self.out.string(s)).collect::<std::result::Result<Vec<_>, _>>()?;
                self.push_function(i, row, Body::Code(body), edges, table.lines.canonical(|s| strings[s as usize]))?;
            }
        }
        Ok(())
    }

    fn push_function(&mut self, slot: u32, row: &FastColdRow, body: Body, edges: Vec<Edge>, lines: v3::Lines) -> std::result::Result<(), WireError> {
        let sym = self.syms[slot as usize] as usize;
        let name = self.out.string(&self.image.name(row)?)?;
        let f = Function { key: Key::of(&row.sym), node: self.out.symbols[sym].node, name, body, edges, lines };
        let model = self.out.model.as_mut().expect("an app was opened");
        let held = &mut self.out.symbols[sym].functions;
        self.rows[slot as usize] = match held.iter().find(|&&i| model.functions[i as usize] == f) {
            Some(&i) => i,
            None => {
                let i = num(model.functions.len(), "archive functions")?;
                model.functions.push(f);
                held.push(i);
                i
            }
        };
        Ok(())
    }

    fn code(&mut self, record: &StampedFnRecord<'_>) -> Result<Code> {
        let r: &FnRecord<'_> = &record.body;
        let mut refs = Vec::with_capacity(r.syms.len());
        for key in r.syms.iter() { refs.push(if key == SELF_SYM { Ref::Own } else { self.desc(&key)? }); }
        let mut used = vec![false; refs.len()];
        let mut relocs = Vec::with_capacity(r.relocs.len());
        for p in r.relocs.iter() {
            let target = if p.local == WireReloc::NO_LOCAL { None } else {
                *used.get_mut(p.local as usize).ok_or(invalid("relocation symbol"))? = true;
                Some(refs[p.local as usize])
            };
            relocs.push(Reloc { off: p.off, field: p.field, role: p.role, target, addend: p.addend });
        }
        // What the body depends on without naming it in its bytes.
        relocs.extend(refs.iter().zip(&used).filter(|(_, used)| !**used)
            .map(|(&target, _)| Reloc { off: 0, field: RelocField::Note, role: RelocRole::Sym, target: Some(target), addend: 0 }));
        relocs.sort_by_key(|r| r.off);
        let stamp = Stamp { abi_flags: r.abi_flags, features: record.stamp };
        let stamps = &mut self.out.model().stamps;
        let stamp = match stamps.iter().position(|s| *s == stamp) {
            Some(i) => i as u32,
            None => { stamps.push(stamp); stamps.len() as u32 - 1 }
        };
        let part = r.part.map(|p| Ok::<_, WireError>(Part { offset: num(p.offset, "part offset")?, unwind: p.unwind.into() })).transpose()?;
        Ok(Code { verdict: verdict(&r.verdict), stamp, align: r.code_align.into(), frame_size: r.frame_size, entry: num(r.entry_off, "entry")?,
            text_len: num(r.text_len, "text length")?, code: r.code.into(), unwind: r.unwind.into(), part, relocs })
    }

    /// A certificate's read without what the reader recomputes: the fact, except the one an edge
    /// carries, and the context, except that of a summarised source file. A vtable is the subject
    /// of its own edge; its makers are in the boot plan.
    fn edge(&mut self, r: &CertRead) -> std::result::Result<Edge, WireError> {
        let subject = if r.kind == ReadKind::VtableMaker { Subject::Key(r.context) } else { r.subject };
        let subject = match subject {
            Subject::SelfRef => v3::Subject::Own,
            Subject::Code(id) | Subject::InlineOnly(id) | Subject::Symbolic(id) | Subject::Key(id) => match self.symbol(&id)? {
                Some(sym) => v3::Subject::Fn(sym),
                None => v3::Subject::Node(self.out.leaf(id)?),
            },
        };
        let summary = r.kind == ReadKind::Source && r.context == pool_cert::summary_file_context();
        let context = if summary { Some(self.out.leaf(r.context)?) } else { None };
        let fact = match (r.kind, r.fact) {
            (ReadKind::AddressTaken, Fact::Bool(taken)) => EdgeFact::AddressTaken(taken),
            (ReadKind::AddressTaken, _) => return Err(invalid("address-taken fact")),
            _ => EdgeFact::None,
        };
        Ok(Edge { kind: r.kind as u8, subject, context, fact })
    }
}

fn verdict(v: &TierVerdict) -> Verdict {
    let tier = match v.rank {
        TierRank::InternalBase => Tier::Base,
        TierRank::O1 => Tier::O1,
        TierRank::O2 => Tier::O2,
        TierRank::O3Baseline => Tier::O3,
        TierRank::O3Full => Tier::O3Full,
        TierRank::O3Pgo => Tier::O3Pgo,
    };
    Verdict { tier, mode: v.mode, verified: v.verified, provisional: v.provisional, counting: v.counting_eligible, capped: v.capped, profile_gen: v.profile_gen }
}
