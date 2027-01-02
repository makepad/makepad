//! [`Model::encode`]: numbers a model's content canonically, lays every section out and seals it.

use super::model::insn;
use super::*;
use crate::frame::{lz4_encode, Sha256};
use alloc::collections::BTreeMap;

/// Appends one LZ4 block holding exactly its input ([`crate::frame::lz4_decode`]'s rules, no
/// dictionary). The choice changes an archive's size, never its content.
pub type Lz4Encoder<'a> = &'a dyn Fn(&[u8], &mut Vec<u8>) -> Result<(), WireError>;

/// The fast encoder live recording uses.
pub const GREEDY: Lz4Encoder<'static> = &|src, out| lz4_encode(src, &[], out).map(|_| ());

/// Every section before compression: its decoded blocks end to end, and where each ends.
pub(super) struct Plain {
    pub counts: [u64; SECTIONS],
    pub bytes: [Vec<u8>; SECTIONS],
    pub ends: [Vec<usize>; SECTIONS],
}

impl Plain {
    pub fn block(&self, section: Section, i: usize) -> Option<&[u8]> {
        let ends = &self.ends[section as usize];
        self.bytes[section as usize].get(if i == 0 { 0 } else { *ends.get(i - 1)? }..*ends.get(i)?)
    }

    fn raw(&mut self, section: Section, count: usize, bytes: Vec<u8>) {
        self.counts[section as usize] = count as u64;
        self.bytes[section as usize] = bytes;
    }

    fn stream(&mut self, section: Section, bytes: Vec<u8>) {
        self.ends[section as usize] = (0..bytes.len()).step_by(BLOCK as usize).map(|at| bytes.len().min(at + BLOCK as usize)).collect();
        self.raw(section, bytes.len(), bytes);
    }

    /// Items `per` to a block: the lengths, then the bytes.
    fn items(&mut self, section: Section, items: &[Vec<u8>]) -> Result<(), WireError> {
        let Shape::Items(per) = section.shape() else { return Err(WireError::Invalid { field: "item section" }) };
        let mut out = Vec::new();
        for group in items.chunks(per as usize) {
            for item in group { put_uint(&mut out, item.len() as u64)?; }
            for item in group { out.put(item)?; }
            self.ends[section as usize].push(out.len());
        }
        self.raw(section, items.len(), out);
        Ok(())
    }
}

/// `items` in ascending order without repeats, and each input's place there.
fn rank<T: Ord>(items: Vec<T>) -> Result<(Vec<T>, Vec<u32>), WireError> {
    len32(items.len(), "archive elements")?;
    let mut order: Vec<u32> = (0..items.len() as u32).collect();
    order.sort_unstable_by(|&a, &b| items[a as usize].cmp(&items[b as usize]));
    let mut ids = alloc::vec![0; items.len()];
    let mut keep: Vec<u32> = Vec::new();
    for &i in &order {
        if keep.last().is_none_or(|&last| items[last as usize] != items[i as usize]) { keep.push(i); }
        ids[i as usize] = keep.len() as u32 - 1;
    }
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    Ok((keep.iter().filter_map(|&i| slots[i as usize].take()).collect(), ids))
}

/// Renumbers `ids` so that the `first` elements come first, both parts in the order they had.
/// Returns that order and each old number's new one.
fn move_first(first: &[bool], ids: &mut [u32]) -> (Vec<u32>, Vec<u32>) {
    let part = |want: bool| (0..first.len() as u32).filter(move |&i| first[i as usize] == want);
    let order: Vec<u32> = part(true).chain(part(false)).collect();
    let mut to = alloc::vec![0; first.len()];
    for (new, &old) in order.iter().enumerate() { to[old as usize] = new as u32; }
    for id in ids { *id = to[*id as usize]; }
    (order, to)
}

fn at(map: &[u32], i: u32, field: &'static str) -> Result<u32, WireError> {
    map.get(i as usize).copied().ok_or(WireError::OutOfBounds { field })
}

/// From the model's indexes to the archive's ordinals.
struct Remap {
    strings: Vec<u32>,
    nodes: Vec<u32>,
    stamps: Vec<u32>,
    /// Each function's symbol, by rank.
    syms: Vec<u32>,
    /// What a reference to each function says: its symbol's rank while variants are ordered, then
    /// its symbol's first row.
    fns: Vec<u32>,
    descs: Vec<u32>,
    data: Vec<u32>,
}

impl Remap {
    fn target(&self, target: Ref) -> Result<Ref, WireError> {
        Ok(match target {
            Ref::Fn(i) => Ref::Fn(at(&self.fns, i, "function reference")?),
            Ref::Desc(i) => Ref::Desc(at(&self.descs, i, "descriptor reference")?),
            Ref::Data(i) => Ref::Data(at(&self.data, i, "data reference")?),
            Ref::Own => Ref::Own,
        })
    }

    fn relocs(&self, relocs: &[Reloc]) -> Result<Vec<Reloc>, WireError> {
        let mut out = relocs.iter().map(|r| Ok(Reloc { target: r.target.map(|t| self.target(t)).transpose()?, ..*r })).collect::<Result<Vec<_>, WireError>>()?;
        out.sort_unstable_by_key(Reloc::key);
        Ok(out)
    }

    fn node(&self, node: Option<u32>) -> Result<Option<u32>, WireError> { node.map(|n| at(&self.nodes, n, "identity node")).transpose() }

    fn edges(&self, edges: &[Edge]) -> Result<Vec<Edge>, WireError> {
        edges.iter().map(|e| {
            let subject = match e.subject {
                Subject::Fn(i) => Subject::Fn(at(&self.fns, i, "function reference")?),
                Subject::Node(n) => Subject::Node(at(&self.nodes, n, "identity node")?),
                Subject::Data(n) => Subject::Data(at(&self.data, n, "data reference")?),
                Subject::Own => Subject::Own,
            };
            Ok(Edge { subject, context: self.node(e.context)?, ..*e })
        }).collect()
    }
}

/// One function's bytes, its body not placed yet.
struct Encoded {
    row: FnRow,
    /// Its bytes in FRAMES.
    record: Vec<u8>,
    edges: Vec<u8>,
    lines: Vec<u8>,
}

impl Encoded {
    fn new(f: &Function, i: usize, arch: TargetArch, map: &Remap) -> Result<Self, WireError> {
        let mut record = Vec::new();
        let mut text_len = 0;
        let place = match &f.body {
            Body::Absent => FnPlace::Absent,
            Body::Alias(target) => {
                require(at(&map.syms, *target, "alias target")? != map.syms[i], "alias target")?;
                FnPlace::Alias(at(&map.fns, *target, "alias target")?)
            }
            Body::Code(c) => {
                c.verdict.validate()?;
                let relocs = map.relocs(&c.relocs)?;
                let part = c.part.as_ref().map(|p| p.offset);
                check_code(arch, &c.code, c.text_len, c.entry, c.align, part, &relocs)?;
                text_len = c.text_len;
                record.put_u32(c.text_len)?;
                record.put_u32(part.unwrap_or(0))?;
                record.put_u32(len32(c.part.as_ref().map_or(0, |p| p.unwind.len()), "part unwind")?)?;
                record.put(&c.code)?;
                record.put(&c.unwind)?;
                if let Some(p) = &c.part { record.put(&p.unwind)?; }
                Reloc::put_all(&relocs, &mut record)?;
                FnPlace::Code { verdict: c.verdict, stamp: at(&map.stamps, c.stamp, "stamp index")?, align: c.align, frame_size: c.frame_size, entry: c.entry,
                    offset: 0, record_len: len32(record.len(), "record length")?, code_len: len32(c.code.len(), "code length")?,
                    unwind_len: len32(c.unwind.len(), "unwind length")? }
            }
        };
        let (mut edges, mut lines) = (Vec::new(), Vec::new());
        Edge::put_all(map.edges(&f.edges)?, &mut edges)?;
        f.lines.check(arch, text_len, map.strings.len() as u32)?;
        f.lines.canonical(|s| map.strings[s as usize]).encode(arch, &mut lines)?;
        let row = FnRow { node: at(&map.nodes, f.node, "identity node")?, name: at(&map.strings, f.name, "function name")?, place, edge_off: 0,
            edge_len: len32(edges.len(), "edge length")?, line_off: 0, line_len: len32(lines.len(), "line length")? };
        Ok(Encoded { row, record, edges, lines })
    }

    /// Everything that tells two variants of a symbol apart.
    fn content(&self) -> Result<Vec<u8>, WireError> {
        let mut v = Vec::new();
        FnRow::encode_block(&[self.row], &mut v)?;
        for part in [&self.record, &self.edges, &self.lines] { v.put(part)?; }
        Ok(v)
    }
}

/// The rules of a body that relocation sites do not cover.
pub(super) fn check_code(arch: TargetArch, code: &[u8], text_len: u32, entry: u32, align: u32, part: Option<u32>, relocs: &[Reloc]) -> Result<(), WireError> {
    let unit = insn(arch);
    require(align.is_power_of_two() && align >= unit, "code align")?;
    require(text_len != 0 && text_len as usize <= code.len() && entry < text_len && part.is_none_or(|p| p != 0 && p < text_len), "code layout")?;
    if [text_len, entry, part.unwrap_or(0)].iter().any(|n| n % unit != 0) { return Err(WireError::Misaligned { field: "code layout" }); }
    Reloc::check_all(relocs, code, Some(arch))
}

impl Model {
    /// The archive holding this content: the same bytes for any order of the lists, with
    /// repeated elements merged. Elements of one key must agree, except functions, whose
    /// different bodies become variants.
    pub fn encode(&self, sha: &impl Sha256, lz4: Lz4Encoder<'_>) -> Result<Vec<u8>, WireError> {
        let plain = self.plain()?;
        let mut stored = Vec::new();
        let mut rows = [SectionRow::default(); SECTIONS];
        let mut packed = Vec::new();
        for section in Section::ALL {
            let start = stored.len();
            if let Shape::Raw(_) = section.shape() {
                stored.put(&plain.bytes[section as usize])?;
            } else {
                let blocks = plain.ends[section as usize].len();
                stored.put_zeros(blocks * 8)?;
                let data = stored.len();
                for i in 0..blocks {
                    let block = plain.block(section, i).ok_or(WireError::OutOfBounds { field: "section block" })?;
                    if let Shape::Items(_) = section.shape() { stored.put_u32(len32(block.len(), "block length")?)?; }
                    packed.clear();
                    lz4(block, &mut packed)?;
                    stored.put(if packed.len() < block.len() { &packed } else { block })?;
                    let end = (stored.len() - data) as u64;
                    stored[start + i * 8..][..8].copy_from_slice(&end.to_le_bytes());
                }
            }
            rows[section as usize] = SectionRow { len: (stored.len() - start) as u64, count: plain.counts[section as usize] };
        }
        seal(Header { arch: self.arch, domain: self.domain, rows, root: Digest32::ZERO }, &stored, sha)
    }

    /// Numbers and lays out the content.
    pub(super) fn plain(&self) -> Result<Plain, WireError> {
        let mut plain = Plain { counts: [0; SECTIONS], bytes: Default::default(), ends: Default::default() };

        // What a startup reads is together, so that it decodes no more than it needs.
        let (strings, mut string_ids) = rank(self.strings.iter().map(|s| s.as_bytes()).collect())?;
        let mut first = alloc::vec![false; strings.len()];
        for f in self.startup() { first[at(&string_ids, f?.name, "function name")? as usize] = true; }
        let (order, _) = move_first(&first, &mut string_ids);
        plain.items(Section::Strings, &order.iter().map(|&i| strings[i as usize].to_vec()).collect::<Vec<_>>())?;

        let (nodes, node_ids) = self.rank_nodes()?;
        plain.items(Section::Dict, &nodes)?;

        let encoded = self.stamps.iter().map(|s| { let mut v = Vec::new(); s.encode(self.arch, &mut v)?; Ok(v) }).collect::<Result<Vec<_>, WireError>>()?;
        let (stamps, stamp_ids) = rank(encoded)?;
        plain.raw(Section::Stamps, stamps.len(), stamps.concat());

        let (desc_keys, desc_ids) = rank(self.descs.iter().map(|d| d.key).collect())?;
        let (data_keys, data_ids) = rank(self.data.iter().map(|d| d.key).collect())?;
        let (sym_keys, syms) = rank(self.functions.iter().map(|f| f.key).collect())?;
        let mut map = Remap { strings: string_ids, nodes: node_ids, stamps: stamp_ids, fns: syms.clone(), syms, descs: desc_ids, data: data_ids };

        let rows = self.order_functions(sym_keys.len(), &mut map)?;
        self.functions_out(&rows, &map, &mut plain)?;

        // Items of one key that agree after renumbering are one item.
        let mut descs = alloc::vec![Vec::new(); desc_keys.len()];
        for (d, &id) in self.descs.iter().zip(&map.descs) {
            let mut v = Vec::new();
            Desc { target: d.target.map(|t| map.target(t)).transpose()?, node: map.node(d.node)?, ..d.clone() }.encode(&mut v)?;
            merge(&mut descs[id as usize], v, "descriptors of one key differ")?;
        }
        plain.items(Section::Descs, &descs)?;
        plain.raw(Section::DescKeys, desc_keys.len(), desc_keys.iter().flat_map(|k| k.0).collect());

        let mut order: Vec<Option<&Data>> = alloc::vec![None; data_keys.len()];
        let renumbered = self.data.iter().map(|d| Ok(Data { node: map.node(d.node)?, relocs: map.relocs(&d.relocs)?, ..d.clone() })).collect::<Result<Vec<_>, WireError>>()?;
        for (d, &id) in renumbered.iter().zip(&map.data) {
            require(order[id as usize].is_none_or(|first| first == d), "data of one key differ")?;
            order[id as usize] = Some(d);
        }
        let (mut data, mut image) = (Vec::new(), Vec::new());
        for d in order.into_iter().flatten() {
            let mut v = Vec::new();
            d.encode(image.len() as u64, &mut v)?;
            data.push(v);
            image.put(&d.init)?;
        }
        plain.items(Section::Data, &data)?;
        plain.raw(Section::DataKeys, data_keys.len(), data_keys.iter().flat_map(|k| k.0).collect());
        plain.stream(Section::DataImage, image);
        Ok(plain)
    }

    /// The functions placed before an app's first call.
    fn startup(&self) -> impl Iterator<Item = Result<&Function, WireError>> {
        self.apps.iter().flat_map(|a| &a.startup).map(|&i| self.functions.get(i as usize).ok_or(WireError::OutOfBounds { field: "app function" }))
    }

    /// The identities a launch reads itself: its startup functions' and those its boot plan names.
    fn startup_nodes(&self) -> Result<Vec<u32>, WireError> {
        let mut out = self.startup().map(|f| Ok(f?.node)).collect::<Result<Vec<_>, WireError>>()?;
        for target in self.apps.iter().flat_map(|a| &a.boot).flat_map(|b| &b.refs) {
            out.extend(match *target {
                Ref::Desc(i) => self.descs.get(i as usize).ok_or(WireError::OutOfBounds { field: "descriptor reference" })?.node,
                Ref::Data(i) => self.data.get(i as usize).ok_or(WireError::OutOfBounds { field: "data reference" })?.node,
                Ref::Fn(_) | Ref::Own => None,
            });
        }
        Ok(out)
    }

    /// The encoded nodes: those a startup reads and all below them, then the others, each part
    /// ordered by height over their leaves, then by content.
    fn rank_nodes(&self) -> Result<(Vec<Vec<u8>>, Vec<u32>), WireError> {
        let mut levels: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let mut heights: Vec<usize> = Vec::with_capacity(self.nodes.len());
        for (i, node) in self.nodes.iter().enumerate() {
            let mut height = 0;
            for &child in &node.children {
                height = height.max(1 + *heights.get(child as usize).ok_or(WireError::Invalid { field: "node order" })?);
            }
            heights.push(height);
            levels.entry(height).or_default().push(i);
        }
        let mut ids = alloc::vec![0; self.nodes.len()];
        let mut out: Vec<Node> = Vec::new();
        for level in levels.values() {
            let mapped = level.iter().map(|&i| {
                let children = self.nodes[i].children.iter().map(|&c| ids[c as usize]).collect();
                Node { bytes: self.nodes[i].bytes.clone(), children }
            }).collect();
            let base = len32(out.len(), "identity nodes")?;
            let (nodes, places) = rank(mapped)?;
            for (&i, place) in level.iter().zip(places) { ids[i] = base + place; }
            out.extend(nodes);
        }
        let mut first = alloc::vec![false; out.len()];
        for n in self.startup_nodes()? { first[at(&ids, n, "identity node")? as usize] = true; }
        // A child is before its parents.
        for n in (0..out.len()).rev() {
            if first[n] { for &child in &out[n].children { first[child as usize] = true; } }
        }
        let (order, to) = move_first(&first, &mut ids);
        let encoded = order.iter().enumerate().map(|(i, &old)| {
            let node = &out[old as usize];
            let mut v = Vec::new();
            Node { bytes: node.bytes.clone(), children: node.children.iter().map(|&c| to[c as usize]).collect() }.encode(i as u32, &mut v)?;
            Ok(v)
        }).collect::<Result<_, WireError>>()?;
        Ok((encoded, ids))
    }

    /// The functions in row order, each with a model index and the variants merged into it.
    /// `map.fns` holds symbol ranks on entry and first rows on return.
    fn order_functions(&self, syms: usize, map: &mut Remap) -> Result<Vec<Vec<usize>>, WireError> {
        let mut by_sym: Vec<Vec<usize>> = alloc::vec![Vec::new(); syms];
        for (i, &sym) in map.syms.iter().enumerate() { by_sym[sym as usize].push(i); }
        let mut rows = Vec::with_capacity(self.functions.len());
        let mut heads = Vec::with_capacity(syms);
        for group in by_sym {
            heads.push(rows.len() as u32);
            if group.len() == 1 {
                rows.push(group);
                continue;
            }
            let node = |i: usize| at(&map.nodes, self.functions[i].node, "identity node");
            let mut variants: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
            for &i in &group {
                require(node(i)? == node(group[0])?, "two symbols share a key")?;
                variants.entry(Encoded::new(&self.functions[i], i, self.arch, map)?.content()?).or_default().push(i);
            }
            rows.extend(variants.into_values());
        }
        for head in &mut map.fns { *head = heads[*head as usize]; }
        Ok(rows)
    }

    /// FN_KEYS, FNS, EDGES, LINES, FRAMES and APPS.
    fn functions_out(&self, rows: &[Vec<usize>], map: &Remap, plain: &mut Plain) -> Result<(), WireError> {
        let mut row_of = alloc::vec![0u32; self.functions.len()];
        let mut encoded = Vec::with_capacity(rows.len());
        let mut keys = Vec::new();
        for (n, members) in rows.iter().enumerate() {
            for &i in members { row_of[i] = n as u32; }
            encoded.push(Encoded::new(&self.functions[members[0]], members[0], self.arch, map)?);
            keys.put(&self.functions[members[0]].key.0)?;
        }
        for e in &encoded {
            let FnPlace::Alias(target) = e.row.place else { continue };
            let sym = &keys[target as usize * KEY_LEN..][..KEY_LEN];
            let mut variants = (target as usize..encoded.len()).take_while(|&n| keys[n * KEY_LEN..][..KEY_LEN] == *sym);
            require(!variants.any(|n| matches!(encoded[n].row.place, FnPlace::Alias(_))), "alias of an alias")?;
        }

        let mut apps = Vec::with_capacity(self.apps.len());
        for app in &self.apps {
            let list = |list: &[u32]| list.iter().map(|&i| at(&row_of, i, "app function")).collect::<Result<Vec<_>, _>>();
            let mut slots = list(&app.slots)?;
            slots.sort_unstable();
            slots.dedup();
            require(slots.windows(2).all(|w| map.syms[rows[w[0] as usize][0]] != map.syms[rows[w[1] as usize][0]]), "two variants in one app")?;
            let boot = app.boot.iter().map(|item| Ok(BootItem { refs: item.refs.iter().map(|&t| map.target(t)).collect::<Result<_, _>>()?, ..item.clone() }))
                .collect::<Result<_, WireError>>()?;
            apps.push(App { id: app.id, seal: app.seal, label: at(&map.strings, app.label, "app label")?, entry: at(&row_of, app.entry, "app function")?,
                main: at(&row_of, app.main, "app function")?, lang_item: app.lang_item.map(|i| at(&row_of, i, "app function")).transpose()?, ctors: list(&app.ctors)?,
                callbacks: list(&app.callbacks)?, startup: list(&app.startup)?,
                data: app.data.iter().map(|&i| at(&map.data, i, "app data")).collect::<Result<_, _>>()?, boot, slots });
        }
        apps.sort_by(|a, b| a.id.cmp(&b.id));
        require(apps.is_sorted_by(|a, b| a.id < b.id), "repeated app")?;

        // Startup functions first, as they are placed; the rest by name, which keeps one crate's
        // and one generic's together. Equal bodies are stored once, and so are equal edges and
        // equal line tables.
        let mut order: Vec<u32> = (0..encoded.len() as u32).collect();
        order.sort_by_key(|&n| encoded[n as usize].row.name);
        let (mut frames, mut offsets) = (Vec::new(), alloc::vec![None; encoded.len()]);
        let mut bodies: BTreeMap<(Vec<u8>, &[u8]), u64> = BTreeMap::new();
        let (mut edges, mut lines) = (Spans::default(), Spans::default());
        let mut spans = alloc::vec![None; encoded.len()];
        for n in apps.iter().flat_map(|a| a.startup.iter()).chain(&order) {
            let e = &encoded[*n as usize];
            if spans[*n as usize].is_none() { spans[*n as usize] = Some((edges.put(&e.edges)?, lines.put(&e.lines)?)); }
            if offsets[*n as usize].is_some() || !matches!(e.row.place, FnPlace::Code { .. }) { continue; }
            let mut columns = Vec::new();
            FnRow::encode_block(&[FnRow { place: e.row.place, ..NO_ROW }], &mut columns)?;
            let offset = match bodies.entry((columns, &e.record)) {
                alloc::collections::btree_map::Entry::Occupied(o) => *o.get(),
                alloc::collections::btree_map::Entry::Vacant(v) => {
                    let offset = *v.insert(frames.len() as u64);
                    frames.put(&e.record)?;
                    offset
                }
            };
            offsets[*n as usize] = Some(offset);
        }
        let out: Vec<FnRow> = encoded.iter().zip(&offsets).zip(&spans).map(|((e, at), span)| {
            let mut row = e.row;
            (row.edge_off, row.line_off) = span.unwrap_or_default();
            if let (FnPlace::Code { offset, .. }, Some(at)) = (&mut row.place, at) { *offset = *at; }
            row
        }).collect();

        let mut blocks = Vec::new();
        for block in out.chunks(FN_ROWS as usize) {
            FnRow::encode_block(block, &mut blocks)?;
            plain.ends[Section::Fns as usize].push(blocks.len());
        }
        plain.raw(Section::Fns, out.len(), blocks);
        plain.raw(Section::FnKeys, out.len(), keys);
        plain.stream(Section::Edges, edges.bytes);
        plain.stream(Section::Lines, lines.bytes);
        plain.stream(Section::Frames, frames);
        let apps = apps.iter().map(|a| { let mut v = Vec::new(); a.encode(&mut v)?; Ok(v) }).collect::<Result<Vec<_>, WireError>>()?;
        plain.items(Section::Apps, &apps)
    }
}

/// A stream that holds equal pieces once.
#[derive(Default)]
struct Spans<'a> { bytes: Vec<u8>, at: BTreeMap<&'a [u8], u64> }

impl<'a> Spans<'a> {
    /// Where `piece` is. An empty one is nowhere: at 0.
    fn put(&mut self, piece: &'a [u8]) -> Result<u64, WireError> {
        if piece.is_empty() { return Ok(0); }
        if let Some(&at) = self.at.get(piece) { return Ok(at); }
        let at = self.bytes.len() as u64;
        self.bytes.put(piece)?;
        self.at.insert(piece, at);
        Ok(at)
    }
}

const NO_ROW: FnRow = FnRow { node: 0, name: 0, place: FnPlace::Absent, edge_off: 0, edge_len: 0, line_off: 0, line_len: 0 };

fn merge(slot: &mut Vec<u8>, item: Vec<u8>, field: &'static str) -> Result<(), WireError> {
    require(slot.is_empty() || *slot == item, field)?;
    *slot = item;
    Ok(())
}

/// The file: the header, the stored sections, the block hashes, and the root over them.
pub(super) fn seal(mut header: Header, stored: &[u8], sha: &impl Sha256) -> Result<Vec<u8>, WireError> {
    let mut out = Vec::new();
    header.encode(&mut out)?;
    out.put(stored)?;
    let body = out.len();
    require(header.hashes_at()? == body as u64, "archive length")?;
    for i in 0..header.block_count()? {
        let r = header.block(i)?;
        let hash = sha.sha256(&out[r.start as usize..r.end as usize]);
        out.put(&hash.0)?;
    }
    header.root = sha.sha256(&root_input(&out[..HEAD_LEN], &out[body..])?);
    out[ROOT_AT..HEAD_LEN].copy_from_slice(&header.root.0);
    Ok(out)
}
