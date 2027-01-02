//! Generated archives through the writer, the reader and every kind of damage.

use super::*;
use crate::census::SoftSha;
use crate::record::{BodyFeatureStamp, DataKind};
use crate::types::{LoweringMode, RelocField, RelocRole};
use alloc::format;
use alloc::string::String;
use alloc::vec;

/// A deterministic generator (xorshift64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize { (self.next() >> 8) as usize % n.max(1) }

    fn chance(&mut self, one_in: usize) -> bool { self.below(one_in) == 0 }

    fn pick(&mut self, n: usize) -> u32 { self.below(n) as u32 }

    /// A random order of `n`.
    fn order(&mut self, n: usize) -> Vec<usize> {
        let mut v: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() { v.swap(i, self.below(i + 1)); }
        v
    }
}

/// A digest for tests that damage files on purpose and seal them again: fast, not secure.
fn quick(bytes: &[u8]) -> Digest32 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ bytes.len() as u64;
    for &b in bytes { h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3); }
    let mut out = [0; 32];
    for (i, word) in out.chunks_exact_mut(8).enumerate() { word.copy_from_slice(&h.rotate_left(i as u32 * 13).to_le_bytes()); }
    Digest32(out)
}

/// Compresses nothing, so damage lands in the structures rather than in LZ4 sequences.
const STORE: Lz4Encoder<'static> = &|src, out| out.put(src);

fn key(rng: &mut Rng) -> Key { Key(core::array::from_fn(|_| rng.next() as u8)) }

fn code(rng: &mut Rng, arch: TargetArch, fns: usize, descs: usize, data: usize, stamps: usize) -> Code {
    let unit = model::insn(arch);
    let words = 3 + rng.below(12) as u32;
    let text_len = words * 4;
    let mut code: Vec<u8> = (0..text_len).map(|i| if i % 4 == 3 { 0x94 } else { rng.next() as u8 & 0x1f }).collect();
    // A pointer word in the constant pool and a call in the text.
    code.extend_from_slice(&[0; 8]);
    let target = match rng.below(4) {
        0 => Ref::Desc(rng.pick(descs)),
        1 => Ref::Data(rng.pick(data)),
        2 => Ref::Own,
        _ => Ref::Fn(rng.pick(fns)),
    };
    let call = if arch == TargetArch::Aarch64 { RelocField::A64Branch26 } else { RelocField::X64Branch32 };
    if arch == TargetArch::X86_64 { code[4..8].fill(0); }
    let mut relocs = vec![
        Reloc { off: text_len, field: RelocField::Pool64, role: RelocRole::Sym, target: Some(target), addend: rng.next() as i64 >> rng.below(64) },
        Reloc { off: 4, field: call, role: RelocRole::Call, target: Some(Ref::Fn(rng.pick(fns))), addend: 0 },
    ];
    if rng.chance(4) { relocs.push(Reloc { off: 0, field: RelocField::Note, role: RelocRole::TlsSlow, target: None, addend: -1 }); }
    let tier = Tier::ALL[rng.below(Tier::ALL.len())];
    let verdict = Verdict { tier, mode: LoweringMode::Normal, verified: true, provisional: rng.chance(9), counting: rng.chance(3), capped: rng.chance(5),
        profile_gen: if tier == Tier::O3Pgo { 1 + rng.next() % 9 } else { 0 } };
    Code { verdict, stamp: rng.pick(stamps), align: unit.max(1 << rng.below(7)), frame_size: 16 * rng.pick(20), entry: if rng.chance(8) { 4 } else { 0 }, text_len,
        code, unwind: (0..rng.below(9)).map(|_| rng.next() as u8 & 3).collect(),
        part: rng.chance(5).then(|| Part { offset: 8, unwind: vec![7; rng.below(3)] }), relocs }
}

fn lines(rng: &mut Rng, arch: TargetArch, text_len: u32, strings: usize) -> Lines {
    let mut out = Lines::default();
    for i in 0..rng.below(4) as u32 {
        out.sites.push(Site { parent: rng.pick(i as usize + 1), function: rng.pick(strings), file: rng.pick(strings), line: 1 + rng.pick(500), column: rng.pick(90) });
    }
    for pc in (0..text_len).step_by(model::insn(arch) as usize) {
        if rng.chance(3) { continue; }
        out.rows.push(LineRow { pc, site: rng.pick(out.sites.len() + 1), file: rng.pick(strings), line: 1 + rng.pick(3000), column: rng.pick(200) });
    }
    out
}

fn sample_edges(rng: &mut Rng, fns: usize, nodes: usize, data: usize) -> Vec<Edge> {
    (0..rng.below(9)).map(|_| {
        let kind = [1, 3, 9, 9, 10, Edge::ADDRESS_TAKEN, 24][rng.below(7)];
        let subject = match rng.below(6) {
            0 => Subject::Node(rng.pick(nodes)),
            1 => Subject::Data(rng.pick(data)),
            2 => Subject::Own,
            _ => Subject::Fn(rng.pick(fns)),
        };
        let fact = match kind {
            Edge::ADDRESS_TAKEN => EdgeFact::AddressTaken(rng.chance(2)),
            _ => EdgeFact::None,
        };
        Edge { kind, subject, context: (kind == 24 || rng.chance(7)).then(|| rng.pick(nodes)), fact }
    }).collect()
}

/// A generated archive of `syms` symbols: variants, shared bodies with lines of their own,
/// aliases, functions not built, data that points at itself, and three apps over them.
fn sample(seed: u64, syms: usize, arch: TargetArch) -> Model {
    let mut rng = Rng(seed | 1);
    let rng = &mut rng;
    let strings: Vec<String> = (0..6 + syms / 2).map(|i| if i % 3 == 0 { format!("libs/thing_{}/src/part{i}.rs", i % 5) } else { format!("<thing::Kind{} as Draw>::step::<{i}>", i % 7) }).collect();
    // Node `i` below `syms` is symbol `i`'s; the rest are read by edges alone.
    let nodes: Vec<Node> = (0..syms + 5).map(|i| Node { bytes: format!("node {}", i ^ 5).into_bytes(),
        children: (0..rng.below(3).min(i)).map(|_| rng.pick(i)).collect() }).collect();
    let stamps: Vec<Stamp> = (0..3u8).map(|i| Stamp { abi_flags: arch.abi_flags() & 0x101 * u32::from(i % 2),
        features: BodyFeatureStamp { ir_feature_mask: 1 | u64::from(i) << 9, feature_epoch: Digest32([i + 1; 32]), core_abi: 3 } }).collect();
    let (n_descs, n_data) = (3 + syms / 8, 4 + syms / 8);
    let mut functions: Vec<Function> = Vec::new();
    let mut variants = Vec::new();
    for sym in 0..syms {
        let body = match rng.below(12) {
            0 if sym > 8 => Body::Absent,
            _ => Body::Code(code(rng, arch, syms, n_descs, n_data, stamps.len())),
        };
        let text_len = if let Body::Code(c) = &body { c.text_len } else { 0 };
        functions.push(Function { key: key(rng), node: sym as u32, name: rng.pick(strings.len()), body, edges: sample_edges(rng, syms, nodes.len(), n_data),
            lines: lines(rng, arch, text_len, strings.len()) });
    }
    for sym in 9..syms {
        let from = rng.below(8);
        match rng.below(8) {
            0 => {
                // The same body as another function's, with lines of its own.
                let body = functions[from].body.clone();
                let text_len = if let Body::Code(c) = &body { c.text_len } else { 0 };
                functions[sym].lines = lines(rng, arch, text_len, strings.len());
                functions[sym].body = body;
            }
            1 => {
                functions[sym].body = Body::Alias(from as u32);
                functions[sym].lines = Lines::default();
            }
            2 => {
                // A second body of the same symbol.
                let body = code(rng, arch, syms, n_descs, n_data, stamps.len());
                variants.push((sym, functions.len() as u32));
                let lines = lines(rng, arch, body.text_len, strings.len());
                functions.push(Function { body: Body::Code(body), lines, ..functions[sym].clone() });
            }
            _ => {}
        }
    }
    let descs = (0..n_descs).map(|i| Desc { key: key(rng), tag: 1 + i as u8 % 16, flags: rng.next() as u8, aux: rng.next() as u16,
        target: rng.chance(2).then(|| Ref::Fn(rng.pick(syms))), node: rng.chance(2).then(|| rng.pick(nodes.len())), payload: vec![i as u8; rng.below(20)] }).collect();
    let data = (0..n_data).map(|i| {
        let zero = i % 4 == 3;
        let mut init = vec![i as u8; if zero { 0 } else { 32 }];
        if !zero { init[8..16].fill(0); }
        let relocs = if zero { vec![] } else { vec![Reloc { off: 8, field: RelocField::Pool64, role: RelocRole::Sym, target: Some(Ref::Data(rng.pick(n_data))), addend: 8 }] };
        Data { key: key(rng), kind: if zero { DataKind::Bss } else { [DataKind::Rodata, DataKind::Vtable, DataKind::Data][i % 3] }, align: 16, size: 32,
            node: rng.chance(3).then(|| rng.pick(nodes.len())), init, relocs }
    }).collect();
    let apps = (0..3u8).map(|a| {
        // Every app has the first nine symbols and most others, and its own choice of variants.
        let mut slots: Vec<u32> = (0..syms as u32).filter(|&s| s < 9 || !rng.chance(4)).collect();
        for slot in &mut slots {
            if let Some(&(_, other)) = variants.iter().find(|v| v.0 == *slot as usize) { if rng.chance(2) { *slot = other; } }
        }
        let startup: Vec<u32> = rng.order(slots.len()).into_iter().take(slots.len() / 3).map(|i| slots[i]).collect();
        App { id: quick(&[a]), seal: quick(&[a, 1]), label: rng.pick(strings.len()), entry: 0, main: 1, lang_item: (a == 1).then_some(2), ctors: vec![3, 4, 3],
            callbacks: vec![], startup, data: rng.order(n_data).into_iter().take(3).map(|i| i as u32).collect(),
            boot: vec![BootItem { tag: 4, refs: vec![Ref::Data(1), Ref::Fn(2), Ref::Desc(0)], payload: vec![a; 5] }, BootItem { tag: 9, refs: vec![], payload: vec![] }], slots }
    }).collect();
    Model { arch, domain: Digest32([9; 32]), strings, nodes, stamps, functions, descs, data, apps }
}

/// A mid-sized generated archive for tests beside this module.
pub(crate) fn sample_archive() -> Model { sample(61, 80, TargetArch::Aarch64) }

/// The same content in another order, with some of it repeated.
fn shuffled(m: &Model, rng: &mut Rng) -> Model {
    /// A new order of `n` elements, the first one twice, and where each went.
    fn deal(rng: &mut Rng, n: usize) -> (Vec<usize>, Vec<u32>) {
        let mut order = rng.order(n);
        order.extend((n > 0).then_some(0));
        let mut to = vec![0; n];
        for (new, &old) in order.iter().enumerate() { to[old] = new as u32; }
        (order, to)
    }
    let (strings, s) = deal(rng, m.strings.len());
    let (stamps, st) = deal(rng, m.stamps.len());
    let (functions, f) = deal(rng, m.functions.len());
    let (descs, d) = deal(rng, m.descs.len());
    let (data, da) = deal(rng, m.data.len());
    // Children stay before their parents: a random element among those whose children are out.
    let (mut nodes, mut n) = (Vec::new(), vec![u32::MAX; m.nodes.len()]);
    while nodes.len() < m.nodes.len() {
        let i = rng.below(m.nodes.len());
        if n[i] == u32::MAX && m.nodes[i].children.iter().all(|&c| n[c as usize] != u32::MAX) {
            n[i] = nodes.len() as u32;
            nodes.push(Node { bytes: m.nodes[i].bytes.clone(), children: m.nodes[i].children.iter().map(|&c| n[c as usize]).collect() });
        }
    }
    let target = |r: Ref| match r {
        Ref::Fn(i) => Ref::Fn(f[i as usize]),
        Ref::Desc(i) => Ref::Desc(d[i as usize]),
        Ref::Data(i) => Ref::Data(da[i as usize]),
        Ref::Own => Ref::Own,
    };
    let relocs = |list: &[Reloc]| list.iter().rev().map(|r| Reloc { target: r.target.map(target), ..*r }).collect::<Vec<_>>();
    let rows = |list: &[u32]| list.iter().map(|&i| f[i as usize]).collect::<Vec<_>>();
    Model {
        arch: m.arch,
        domain: m.domain,
        strings: strings.iter().map(|&i| m.strings[i].clone()).collect(),
        nodes,
        stamps: stamps.iter().map(|&i| m.stamps[i]).collect(),
        functions: functions.iter().map(|&i| {
            let x = &m.functions[i];
            let body = match &x.body {
                Body::Absent => Body::Absent,
                Body::Alias(t) => Body::Alias(f[*t as usize]),
                Body::Code(c) => Body::Code(Code { stamp: st[c.stamp as usize], relocs: relocs(&c.relocs), ..c.clone() }),
            };
            let edges = x.edges.iter().rev().map(|e| Edge { subject: match e.subject {
                Subject::Fn(i) => Subject::Fn(f[i as usize]),
                Subject::Node(i) => Subject::Node(n[i as usize]),
                Subject::Data(i) => Subject::Data(da[i as usize]),
                Subject::Own => Subject::Own,
            }, context: e.context.map(|c| n[c as usize]), ..*e }).collect();
            let lines = Lines {
                sites: x.lines.sites.iter().map(|t| Site { function: s[t.function as usize], file: s[t.file as usize], ..*t }).collect(),
                rows: x.lines.rows.iter().map(|r| LineRow { file: s[r.file as usize], ..*r }).collect(),
            };
            Function { key: x.key, node: n[x.node as usize], name: s[x.name as usize], body, edges, lines }
        }).collect(),
        descs: descs.iter().map(|&i| Desc { target: m.descs[i].target.map(target), node: m.descs[i].node.map(|x| n[x as usize]), ..m.descs[i].clone() }).collect(),
        data: data.iter().map(|&i| Data { relocs: relocs(&m.data[i].relocs), node: m.data[i].node.map(|x| n[x as usize]), ..m.data[i].clone() }).collect(),
        apps: m.apps.iter().rev().map(|a| App { label: s[a.label as usize], entry: f[a.entry as usize], main: f[a.main as usize],
            lang_item: a.lang_item.map(|i| f[i as usize]), ctors: rows(&a.ctors), callbacks: rows(&a.callbacks), startup: rows(&a.startup),
            data: a.data.iter().map(|&i| da[i as usize]).collect(),
            boot: a.boot.iter().map(|b| BootItem { refs: b.refs.iter().map(|&r| target(r)).collect(), ..b.clone() }).collect(),
            slots: rows(&a.slots).into_iter().rev().collect(), ..a.clone() }).collect(),
    }
}

fn empty() -> Model {
    Model { arch: TargetArch::Aarch64, domain: Digest32([9; 32]), strings: vec![], nodes: vec![], stamps: vec![], functions: vec![], descs: vec![],
        data: vec![], apps: vec![] }
}

type Quick = fn(&[u8]) -> Digest32;

fn open(bytes: &[u8]) -> Result<Archive<&[u8], Quick>, WireError> { Archive::open(bytes, None, quick) }

/// The row of model function `i`, which the writer may have moved: its symbol's row of equal name and body kind.
fn head(a: &Archive<&[u8], Quick>, m: &Model, i: usize) -> u32 { a.find_fn(&m.functions[i].key).unwrap().start }

#[test]
fn archives_round_trip_and_have_one_encoding() {
    for (seed, syms, arch) in [(1, 40, TargetArch::Aarch64), (2, 40, TargetArch::X86_64), (3, 9, TargetArch::Aarch64), (4, 300, TargetArch::X86_64)] {
        let m = sample(seed, syms, arch);
        let bytes = m.encode(&quick, GREEDY).unwrap();
        let a = open(&bytes).unwrap();
        let read = a.check().unwrap();
        assert_eq!((read.arch, read.domain), (m.arch, m.domain));
        assert!(read.functions.is_sorted_by_key(|f| f.key));
        assert_eq!(read.encode(&quick, GREEDY).unwrap(), bytes, "seed {seed}: read and written again");
        let mut rng = Rng(seed + 77);
        for _ in 0..3 { assert_eq!(shuffled(&m, &mut rng).encode(&quick, GREEDY).unwrap(), bytes, "seed {seed}: any order"); }
        // Another encoder changes the size alone.
        let stored = m.encode(&quick, STORE).unwrap();
        assert!(stored.len() > bytes.len());
        assert_eq!(open(&stored).unwrap().check().unwrap(), read);
    }
    let bytes = empty().encode(&quick, GREEDY).unwrap();
    assert_eq!(bytes.len(), HEAD_LEN + Digest32::LEN);
    assert_eq!(open(&bytes).unwrap().check().unwrap(), empty());
}

#[test]
fn names_and_identities_a_startup_reads_come_first() {
    let mut startups = 0;
    for seed in 0..20 {
        let m = sample(seed, 60, TargetArch::Aarch64);
        let bytes = m.encode(&quick, GREEDY).unwrap();
        let archive = open(&bytes).unwrap();
        let a = archive.model().unwrap();
        let (mut names, mut nodes) = (alloc::vec![false; a.strings.len()], alloc::vec![false; a.nodes.len()]);
        for app in &a.apps {
            for &f in &app.startup {
                startups += 1;
                names[a.functions[f as usize].name as usize] = true;
                nodes[a.functions[f as usize].node as usize] = true;
            }
            for r in app.boot.iter().flat_map(|b| &b.refs) {
                let node = match *r { Ref::Desc(i) => a.descs[i as usize].node, Ref::Data(i) => a.data[i as usize].node, _ => None };
                if let Some(n) = node { nodes[n as usize] = true; }
            }
        }
        for n in (0..nodes.len()).rev().filter(|&n| nodes[n]).collect::<Vec<_>>() {
            let mut below = a.nodes[n].children.clone();
            while let Some(c) = below.pop() {
                nodes[c as usize] = true;
                below.extend(&a.nodes[c as usize].children);
            }
        }
        for first in [names, nodes] { assert!(first.is_sorted_by(|a, b| a >= b), "seed {seed}"); }
    }
    assert!(startups > 0);
}

#[test]
fn every_part_of_a_function_survives() {
    let m = sample(11, 60, TargetArch::Aarch64);
    let bytes = m.encode(&quick, GREEDY).unwrap();
    let a = open(&bytes).unwrap();
    let mut cur = Cursor::default();
    let mut tiers = 0u32;
    for f in &m.functions {
        let Body::Code(c) = &f.body else { continue };
        // The variant with this body, among the symbol's rows.
        let found = a.find_fn(&f.key).unwrap().any(|row| {
            let row = a.row(row, &mut cur).unwrap();
            let FnPlace::Code { verdict, align, frame_size, entry, .. } = row.place else { return false };
            let name = a.string(row.name, &mut cur).unwrap() == m.strings[f.name as usize];
            let edges = a.edges(&row, &mut cur).unwrap();
            let b = a.body(&row.place, &mut cur).unwrap();
            let part = c.part.as_ref().map(|p| (p.offset, &p.unwind[..]));
            tiers |= 1 << verdict.tier as u8 | u32::from(edges.iter().any(|e| e.fact == EdgeFact::AddressTaken(true))) << 8;
            name && (verdict, align, frame_size, entry) == (c.verdict, c.align, c.frame_size, c.entry)
                && (b.text_len, b.code, b.unwind, b.part, b.relocs.len()) == (c.text_len, &c.code[..], &c.unwind[..], part, c.relocs.len())
        });
        assert!(found);
    }
    assert_eq!(tiers, 1 << 8 | ((1 << Tier::ALL.len()) - 1), "every tier, and an address edge's fact");
}

/// A function's own slot, which a recursive call or a pointer to it goes through, is not its own code.
#[test]
fn a_functions_own_slot_and_own_code_stay_apart() {
    let mut m = shared();
    let Body::Code(c) = &mut m.functions[1].body else { unreachable!() };
    c.code[..8].fill(0);
    let word = |target| Reloc { off: 0, field: RelocField::Note, role: RelocRole::Sym, target: Some(target), addend: 0 };
    c.relocs = vec![word(Ref::Fn(1)), word(Ref::Own)];
    let edge = |subject| Edge { kind: Edge::ADDRESS_TAKEN, subject, context: None, fact: EdgeFact::AddressTaken(true) };
    m.functions[1].edges = vec![edge(Subject::Fn(1)), edge(Subject::Own)];
    let bytes = m.encode(&quick, GREEDY).unwrap();
    let a = open(&bytes).unwrap();
    a.check().unwrap();
    let mut cur = Cursor::default();
    let own = head(&a, &m, 1);
    let row = a.row(own, &mut cur).unwrap();
    let mut targets = a.body(&row.place, &mut cur).unwrap().relocs.iter().map(|r| r.target.unwrap()).collect::<Vec<_>>();
    targets.sort_unstable();
    assert_eq!(targets, [Ref::Fn(own), Ref::Own]);
    let mut subjects = a.edges(&row, &mut cur).unwrap().iter().map(|e| e.subject).collect::<Vec<_>>();
    subjects.sort_unstable();
    assert_eq!(subjects, [Subject::Fn(own), Subject::Own]);
}

/// Two functions with one body, inlined code in both, and a second body of the first symbol.
fn shared() -> Model {
    let mut m = empty();
    m.strings = ["a.rs", "b.rs", "core.rs", "alpha", "beta", "push", "grow"].map(String::from).to_vec();
    m.nodes = (0..2).map(|i| Node { bytes: vec![i], children: vec![] }).collect();
    m.stamps = vec![Stamp { abi_flags: 0, features: BodyFeatureStamp { ir_feature_mask: 1, feature_epoch: Digest32([1; 32]), core_abi: 1 } }];
    let code = Code { verdict: Verdict { tier: Tier::O3, mode: LoweringMode::Normal, verified: true, provisional: false, counting: false, capped: false, profile_gen: 0 },
        stamp: 0, align: 16, frame_size: 32, entry: 0, text_len: 32, code: vec![0xd5; 32], unwind: vec![1, 2], part: None, relocs: vec![] };
    let function = |i: u32, file: u32, line: u32| Function { key: Key([i as u8 + 1; 16]), node: i, name: 3 + i, body: Body::Code(code.clone()), edges: vec![],
        lines: Lines {
            // `grow` inlined into `push`, `push` into the function, each called on its own line.
            sites: vec![Site { parent: 0, function: 5, file, line, column: 4 }, Site { parent: 1, function: 6, file: 2, line: 90, column: 8 }],
            rows: vec![LineRow { pc: 4, site: 0, file, line: line - 1, column: 0 }, LineRow { pc: 8, site: 2, file: 2, line: 12, column: 1 },
                LineRow { pc: 20, site: 1, file: 2, line: 91, column: 2 }],
        } };
    m.functions = vec![function(0, 0, 11), function(1, 1, 22)];
    let mut other = m.functions[0].clone();
    if let Body::Code(c) = &mut other.body { (c.verdict.tier, c.code[0]) = (Tier::CompactOz, 1); }
    m.functions.push(other);
    let app = |id: u8, slots: Vec<u32>| App { id: Digest32([id; 32]), seal: Digest32([id; 32]), label: 3, entry: slots[0], main: slots[0], lang_item: None, ctors: vec![],
        callbacks: vec![], startup: vec![], data: vec![], boot: vec![], slots };
    m.apps = vec![app(1, vec![0, 1]), app(2, vec![2, 1]), app(3, vec![1])];
    m
}

#[test]
fn a_pc_in_an_inlined_callee_of_a_shared_body_names_each_sharers_own_source() {
    let m = shared();
    let bytes = m.encode(&quick, GREEDY).unwrap();
    let a = open(&bytes).unwrap();
    a.check().unwrap();
    let mut cur = Cursor::default();
    let alpha = a.find_fn(&m.functions[0].key).unwrap().find(|&row| matches!(a.row(row, &mut cur).unwrap().place, FnPlace::Code { verdict: Verdict { tier: Tier::O3, .. }, .. })).unwrap();
    let beta = head(&a, &m, 1);
    assert_ne!(alpha, beta);
    assert_eq!(a.row(alpha, &mut cur).unwrap().place, a.row(beta, &mut cur).unwrap().place, "one stored body");
    assert_ne!(a.row(alpha, &mut cur).unwrap().line_off, a.row(beta, &mut cur).unwrap().line_off);
    // The other body of `alpha` has the same table: it is stored once.
    let variants = a.find_fn(&m.functions[0].key).unwrap().map(|row| a.row(row, &mut cur).unwrap()).collect::<Vec<_>>();
    assert_eq!(variants.len(), 2);
    assert!(variants[0].place != variants[1].place && variants[0].line_len != 0 && variants[0].line_off == variants[1].line_off);
    let frame = |function: &str, file: &str, line, column| SourceFrame { function: function.into(), file: file.into(), line, column };
    for (row, name, file, line) in [(alpha, "alpha", "a.rs", 11), (beta, "beta", "b.rs", 22)] {
        for pc in [8, 12, 19] {
            assert_eq!(a.resolve(row, pc, &mut cur).unwrap(), [frame("grow", "core.rs", 12, 1), frame("push", "core.rs", 90, 8), frame(name, file, line, 4)]);
        }
        assert_eq!(a.resolve(row, 31, &mut cur).unwrap(), [frame("push", "core.rs", 91, 2), frame(name, file, line, 4)]);
        assert_eq!(a.resolve(row, 4, &mut cur).unwrap(), [frame(name, file, line - 1, 0)]);
        assert!(a.resolve(row, 0, &mut cur).unwrap().is_empty() && a.resolve(row, 32, &mut cur).unwrap().is_empty());
    }
}

#[test]
fn an_apps_slots_pick_its_variant() {
    let m = shared();
    let bytes = m.encode(&quick, GREEDY).unwrap();
    let a = open(&bytes).unwrap();
    let mut cur = Cursor::default();
    let rows = a.find_fn(&m.functions[0].key).unwrap();
    assert_eq!(rows.len(), 2);
    let mut tier = |app: u32| {
        let app = a.app(app, &mut cur).unwrap();
        a.pick(&app, rows.start).unwrap().map(|row| match a.row(row, &mut cur).unwrap().place {
            FnPlace::Code { verdict, .. } => verdict.tier,
            _ => unreachable!(),
        })
    };
    assert_eq!([tier(0), tier(1), tier(2)], [Some(Tier::O3), Some(Tier::CompactOz), None]);
    // Both variants in one app is no choice.
    let mut both = m.clone();
    both.apps[0].slots.push(2);
    assert!(both.encode(&quick, GREEDY).is_err());
}

#[test]
fn cursors_allocate_blocks_only_on_decode_and_reuse_private_blocks() {
    use alloc::sync::Arc;
    struct Saved(Arc<Block>);
    impl Blocks for Saved {
        fn get(&self, section: Section, block: u64) -> Option<Arc<Block>> {
            assert_eq!((section, block), (Section::Apps, 1));
            Some(self.0.clone())
        }
        fn put(&self, _: Section, _: u64, _: &Arc<Block>) { panic!("a cache hit decoded again"); }
    }

    let bytes = shared().encode(&quick, STORE).unwrap();
    let a = open(&bytes).unwrap();
    let mut cur = Cursor::default();
    assert!(Section::ALL.iter().all(|&s| cur.held(s).is_none()));
    let first = a.app(0, &mut cur).unwrap();
    let block = Arc::as_ptr(cur.held(Section::Apps).unwrap());
    let second = a.app(1, &mut cur).unwrap();
    assert_ne!(first.id, second.id);
    assert_eq!(Arc::as_ptr(cur.held(Section::Apps).unwrap()), block);

    let saved = cur.held(Section::Apps).unwrap().clone();
    let mut other = Cursor::sharing(Arc::new(Saved(saved.clone())));
    assert!(Section::ALL.iter().all(|&s| other.held(s).is_none()));
    assert_eq!(a.app(1, &mut other).unwrap(), second);
    assert!(Arc::ptr_eq(other.held(Section::Apps).unwrap(), &saved));
    assert_eq!(a.app(0, &mut cur).unwrap(), first);
    assert!(!Arc::ptr_eq(cur.held(Section::Apps).unwrap(), &saved));
    assert_eq!(a.app(1, &mut other).unwrap(), second);
}

#[test]
fn image_blocks_go_straight_to_the_placed_object() {
    let mut m = sample_archive();
    let data = &mut m.data[0];
    data.init.extend((0..2 * BLOCK + 37).map(|i| (i % 251) as u8));
    data.init.resize(data.init.len().next_multiple_of(data.align as usize), 0xee);
    data.size = data.init.len() as u64;
    let bytes = m.encode(&quick, STORE).unwrap();
    let a = open(&bytes).unwrap();
    let data = &m.data[0];
    let row = a.find_data(&data.key).unwrap().unwrap();
    let mut cur = Cursor::default();
    let at = a.data_item(row, &mut cur).unwrap().image.unwrap();
    let block = BLOCK as usize;
    for (offset, len) in [(0, 0), (1, 13), (0, block), (block - 2, 5), (0, data.init.len())] {
        let mut dst = vec![0xa5; len + 2];
        a.copy_image(at + offset as u64, &mut dst[1..=len], &mut cur).unwrap();
        assert_eq!(&dst[1..=len], &data.init[offset..offset + len]);
        assert_eq!((dst[0], dst[len + 1]), (0xa5, 0xa5));
        assert_eq!(cur.span_capacity(), 0);
    }
    let end = a.header().row(Section::DataImage).count;
    let mut short = [0xa5; 2];
    a.copy_image(end, &mut [], &mut cur).unwrap();
    assert_eq!(a.copy_image(end - 1, &mut short, &mut cur), Err(WireError::OutOfBounds { field: "stream span" }));
    assert_eq!(a.copy_image(u64::MAX, &mut short, &mut cur), Err(WireError::Overflow { field: "stream span" }));
    assert_eq!(short, [0xa5; 2]);

    // The last full block is outside the first stored hash span.
    let mut bad = bytes.clone();
    let last = a.header().range(Section::DataImage).end as usize - 1;
    bad[last] ^= 1;
    let damaged = open(&bad).unwrap();
    let mut dst = vec![0; end as usize];
    assert_eq!(damaged.copy_image(0, &mut dst, &mut Cursor::default()), Err(WireError::CorruptBlock));
}

#[test]
fn a_failed_decode_clears_the_previous_cursor_block() {
    let mut bytes = shared().encode(&quick, STORE).unwrap();
    let a = open(&bytes).unwrap();
    let at = a.header().range(Section::Apps).start as usize;
    let first_len = WireReader::new(&bytes[at..]).u64().unwrap() as usize;
    let second = at + a.app_count() as usize * 8 + first_len;
    // The second block's item claims more than the block holds.
    bytes[second + 4] = 0xff;
    let bytes = reseal(&bytes).unwrap();
    let a = open(&bytes).unwrap();
    let mut cur = Cursor::default();
    let first = a.app(0, &mut cur).unwrap();
    assert_eq!(a.app(1, &mut cur), Err(WireError::OutOfBounds { field: "item span" }));
    assert!(cur.held(Section::Apps).is_none());
    assert_eq!(a.app(0, &mut cur).unwrap(), first);
}

#[test]
fn links_never_read_the_line_tables() {
    let m = sample(21, 3500, TargetArch::Aarch64);
    let mut bytes = m.encode(&quick, STORE).unwrap();
    let mut bare = m.clone();
    for f in &mut bare.functions { f.lines = Lines::default(); }
    let bare = bare.encode(&quick, STORE).unwrap();
    let (root, lines) = { let a = open(&bytes).unwrap(); (a.header().root, a.header().range(Section::Lines)) };
    // Damage a block that holds nothing but line tables.
    let at = lines.end.div_ceil(BLOCK.into()) * u64::from(BLOCK) - u64::from(BLOCK) - 1;
    assert!(at > lines.start + u64::from(BLOCK), "the sample's lines fill whole blocks");
    bytes[at as usize] ^= 1;
    let (a, b) = (Archive::open(&bytes[..], Some(&root), quick as Quick).unwrap(), open(&bare).unwrap());
    let (mut x, mut y, mut damaged) = (Cursor::default(), Cursor::default(), false);
    for i in 0..a.header().count(Section::Fns) {
        let (r, s) = (a.row(i, &mut x).unwrap(), b.row(i, &mut y).unwrap());
        assert_eq!((r.node, r.name), (s.node, s.name));
        if let (FnPlace::Code { .. }, FnPlace::Code { .. }) = (r.place, s.place) {
            assert_eq!(a.body(&r.place, &mut x).unwrap(), b.body(&s.place, &mut y).unwrap());
            assert_eq!(a.edges(&r, &mut x).unwrap(), b.edges(&s, &mut y).unwrap());
            damaged |= a.resolve(i, 4, &mut x) == Err(WireError::CorruptBlock);
            assert!(b.resolve(i, 4, &mut y).unwrap().is_empty());
        }
    }
    assert!(damaged);
    assert_eq!(a.verify(), Err(WireError::CorruptBlock));
    b.check().unwrap();
}

#[test]
fn keys_find_rows_in_archives_of_many_blocks() {
    let m = sample(31, 2600, TargetArch::X86_64);
    let bytes = m.encode(&quick, GREEDY).unwrap();
    let a = open(&bytes).unwrap();
    assert!(Section::Frames.blocks(a.header().row(Section::Frames).count) > 1 && Section::Fns.blocks(a.header().count(Section::Fns).into()) > 2);
    let read = a.check().unwrap();
    let mut rng = Rng(5);
    for f in &m.functions {
        let rows = a.find_fn(&f.key).unwrap();
        assert!(rows.clone().all(|r| read.functions[r as usize].key == f.key));
        assert_eq!(rows.len(), read.functions[rows.start as usize..].iter().take_while(|g| g.key == f.key).count());
        assert!(a.find_fn(&key(&mut rng)).unwrap().is_empty());
    }
    for d in &m.descs { assert_eq!(read.descs[a.find_desc(&d.key).unwrap().unwrap() as usize].payload, d.payload); }
    for d in &m.data { assert_eq!(read.data[a.find_data(&d.key).unwrap().unwrap() as usize].init, d.init); }
    for k in [Key([0; 16]), Key([255; 16])] { assert_eq!((a.find_fn(&k).unwrap().len(), a.find_desc(&k).unwrap()), (0, None)); }
    // Keys that crowd one end defeat the first guess, not the search.
    let mut skew = m;
    for (i, f) in skew.functions.iter_mut().take(2600).enumerate() { f.key = Key((i as u128 * 3).to_be_bytes()); }
    skew.functions.truncate(2600);
    skew.apps.clear();
    let bytes = skew.encode(&quick, GREEDY).unwrap();
    let a = open(&bytes).unwrap();
    for i in 0..2600u32 {
        assert_eq!(a.find_fn(&Key((u128::from(i) * 3).to_be_bytes())).unwrap(), i..i + 1);
        assert!(a.find_fn(&Key((u128::from(i) * 3 + 1).to_be_bytes())).unwrap().is_empty());
    }
}

#[test]
fn every_truncation_and_every_flipped_byte_is_refused() {
    let bytes = sample(41, 14, TargetArch::Aarch64).encode(&SoftSha, GREEDY).unwrap();
    let whole = Archive::open(&bytes[..], None, SoftSha).unwrap();
    whole.check().unwrap();
    assert!(whole.header().rows.iter().all(|r| r.count > 0), "every section holds something");
    let root = whole.header().root;
    for len in 0..bytes.len() { assert!(Archive::open(&bytes[..len], None, SoftSha).is_err(), "{len} bytes"); }
    let mut bad = bytes.clone();
    bad.push(0);
    assert!(Archive::open(&bad[..], None, SoftSha).is_err());
    bad.pop();
    let hashes = whole.header().hashes_at().unwrap() as usize;
    for at in 0..bytes.len() {
        bad[at] ^= 1 << (at % 8);
        match Archive::open(&bad[..], None, SoftSha) {
            Err(_) => assert!(!(HEAD_LEN..hashes).contains(&at), "byte {at}: the header and the hashes alone are read on opening"),
            Ok(a) => {
                assert!((HEAD_LEN..hashes).contains(&at), "byte {at} opened");
                assert_eq!(a.verify(), Err(WireError::CorruptBlock), "byte {at}");
                assert!(a.model().is_err(), "byte {at}");
            }
        }
        bad[at] = bytes[at];
    }
    // A file sealed again by someone else has another root.
    let mut other = sample(41, 14, TargetArch::Aarch64);
    other.strings[0].push('x');
    let other = other.encode(&SoftSha, GREEDY).unwrap();
    assert!(Archive::open(&other[..], None, SoftSha).is_ok());
    assert_eq!(Archive::open(&other[..], Some(&root), SoftSha).err(), Some(WireError::CorruptBlock));
}

fn receive(bytes: &[u8], piece: usize, trusted: Option<Digest32>, sha: &impl crate::frame::Sha256) -> Result<Received, WireError> {
    let mut intake = Intake::new(trusted);
    for part in bytes.chunks(piece) { intake.feed(part, sha)?; }
    intake.finish(sha)
}

#[test]
fn an_archive_is_checked_while_it_arrives() {
    let m = sample(61, 900, TargetArch::Aarch64);
    let bytes = m.encode(&quick, GREEDY).unwrap();
    let a = open(&bytes).unwrap();
    assert!(a.header().block_count().unwrap() > 3);
    let mut stamps = (0..a.header().count(Section::Stamps)).map(|i| a.stamp(i).unwrap());
    for piece in [1, 31, 4096, 32 << 10, 100_000, bytes.len()] {
        let got = receive(&bytes, piece, Some(a.header().root), &quick).unwrap();
        assert_eq!((got.header, &got.apps), (*a.header(), &a.model().unwrap().apps));
        if piece == 1 { assert!(got.stamps.into_iter().eq(&mut stamps)); }
    }
    assert_eq!(receive(&bytes, 777, Some(Digest32([1; 32])), &quick), Err(WireError::CorruptBlock), "another root");
    let nothing = empty().encode(&quick, GREEDY).unwrap();
    assert!(receive(&nothing, 7, None, &quick).unwrap().apps.is_empty());

    // Real hashes, every byte.
    let bytes = sample(41, 14, TargetArch::Aarch64).encode(&SoftSha, GREEDY).unwrap();
    for len in 0..bytes.len() { assert!(receive(&bytes[..len], 1000, None, &SoftSha).is_err(), "{len} bytes"); }
    let mut bad = bytes.clone();
    bad.push(0);
    assert!(receive(&bad, 1000, None, &SoftSha).is_err());
    bad.pop();
    for at in 0..bytes.len() {
        bad[at] ^= 1 << (at % 8);
        assert!(receive(&bad, 1000, None, &SoftSha).is_err(), "byte {at}");
        bad[at] = bytes[at];
    }
}

/// Recomputes the hashes of a damaged file, as far as its directory still places them.
fn reseal(bytes: &[u8]) -> Option<Vec<u8>> {
    let header = Header::decode(bytes).ok()?;
    let end = header.hashes_at().ok()? as usize;
    write::seal(header, bytes.get(HEAD_LEN..end)?, &quick).ok()
}

/// Reads everything an archive offers, whether or not its parts agree.
fn exercise(bytes: &[u8]) {
    let received = receive(bytes, 1 << 20, None, &quick);
    let Ok(a) = open(bytes) else { return assert!(received.is_err()) };
    if let Ok(got) = received {
        let mut cur = Cursor::default();
        for (i, app) in got.apps.iter().enumerate() { assert_eq!(a.app(i as u32, &mut cur).as_ref(), Ok(app)); }
    }
    let mut cur = Cursor::default();
    // Decoding is bounded by the file: nothing below may allocate for a count it only claims.
    for i in 0..a.header().count(Section::Fns).min(64) {
        let _ = (a.resolve(i, 8, &mut cur), a.fn_key(i).and_then(|k| a.find_fn(&k)));
        if let Ok(row) = a.row(i, &mut cur) { let _ = (a.body(&row.place, &mut cur).is_ok(), a.edges(&row, &mut cur)); }
    }
    for i in 0..a.app_count().min(8) {
        if let Ok(app) = a.app(i, &mut cur) { let _ = a.pick(&app, i); }
    }
    let _ = crate::census::v3::census(&a);
    if let Ok(model) = a.check() {
        let again = model.encode(&quick, GREEDY).unwrap();
        assert_eq!(open(&again).unwrap().check().unwrap(), model);
    }
}

#[test]
fn damaged_files_with_valid_hashes_never_panic() {
    let m = sample(51, 12, TargetArch::X86_64);
    let bases = [m.encode(&quick, STORE).unwrap(), m.encode(&quick, GREEDY).unwrap()];
    let mut rng = Rng(0x5eed);
    let mut sealed = 0;
    for round in 0..1600 {
        let mut bad = bases[(round % 4 == 3) as usize].clone();
        let end = open(&bad).unwrap().header().hashes_at().unwrap() as usize;
        for _ in 0..1 + rng.below(3) {
            // One round in eight aims at the directory.
            let at = if round % 8 == 0 { 56 + rng.below(SECTIONS * 16) } else { HEAD_LEN + rng.below(end - HEAD_LEN) };
            bad[at] = match rng.below(4) { 0 => 0, 1 => 0xff, 2 => bad[at] ^ 1 << rng.below(8), _ => rng.next() as u8 };
        }
        if let Some(bad) = reseal(&bad) {
            sealed += 1;
            exercise(&bad);
        }
    }
    assert!(sealed > 1000, "{sealed} rounds reached the decoders");
    for round in 0..1200 {
        let mut noise: Vec<u8> = (0..rng.below(900)).map(|_| rng.next() as u8).collect();
        exercise(&noise);
        // The same bytes behind a real header start.
        let head = &bases[0][..[8, 12, 56, HEAD_LEN][round % 4]];
        if noise.len() > head.len() { noise[..head.len()].copy_from_slice(head); }
        exercise(&noise);
        if let Some(bad) = reseal(&noise) { exercise(&bad); }
    }
}

#[test]
fn the_writer_refuses_content_no_reader_accepts() {
    let good = shared();
    good.encode(&quick, GREEDY).unwrap();
    let refused = |what: &str, edit: &dyn Fn(&mut Model)| {
        let mut m = good.clone();
        edit(&mut m);
        assert!(m.encode(&quick, GREEDY).is_err(), "{what}");
    };
    fn body(m: &mut Model) -> &mut Code {
        let Body::Code(c) = &mut m.functions[1].body else { unreachable!() };
        c
    }
    let edge = |kind, fact| Edge { kind, subject: Subject::Own, context: None, fact };
    let word = Reloc { off: 0, field: RelocField::Pool64, role: RelocRole::Sym, target: Some(Ref::Own), addend: 0 };
    refused("no build domain", &|m| m.domain = Digest32::ZERO);
    refused("a row past the text", &|m| m.functions[0].lines.rows[2].pc = 32);
    refused("a row inside an instruction", &|m| m.functions[0].lines.rows[2].pc = 21);
    refused("rows out of order", &|m| m.functions[0].lines.rows.swap(0, 1));
    refused("a site before its parent", &|m| m.functions[0].lines.sites[0].parent = 2);
    refused("line zero", &|m| m.functions[0].lines.rows[0].line = 0);
    refused("lines without code", &|m| m.functions[1].body = Body::Absent);
    refused("a profile on O3", &|m| body(m).verdict.profile_gen = 1);
    refused("no profile on O3+PGO", &|m| body(m).verdict.tier = Tier::O3Pgo);
    refused("an entry past the text", &|m| body(m).entry = 32);
    refused("an address under a relocation", &|m| body(m).relocs.push(word));
    refused("another target's field", &|m| body(m).relocs.push(Reloc { field: RelocField::X64Rel32, ..word }));
    refused("a stamp that is not there", &|m| body(m).stamp = 1);
    refused("an alias of itself", &|m| (m.functions[1].body, m.functions[1].lines) = (Body::Alias(1), Lines::default()));
    refused("a fact on a plain edge", &|m| m.functions[0].edges.push(edge(9, EdgeFact::AddressTaken(true))));
    refused("an address edge without its flag", &|m| m.functions[0].edges.push(edge(Edge::ADDRESS_TAKEN, EdgeFact::None)));
    refused("edge kind zero", &|m| m.functions[0].edges.push(edge(0, EdgeFact::None)));
    refused("a node after its parent", &|m| m.nodes[0].children.push(1));
    refused("two symbols of one key", &|m| m.functions[2].node = 1);
    refused("a root outside the slots", &|m| m.apps[2].main = 0);
    refused("a repeated startup row", &|m| m.apps[0].startup = vec![1, 1]);
    refused("a repeated app", &|m| m.apps[1].id = m.apps[0].id);
}

#[test]
fn a_sealed_archive_laid_out_another_way_is_refused() {
    let bytes = shared().encode(&quick, STORE).unwrap();
    let edited = |from: &[u8], to: &[u8]| {
        let at = bytes.windows(from.len()).position(|w| w == from).unwrap();
        let mut bad = bytes.clone();
        bad[at..at + from.len()].copy_from_slice(to);
        reseal(&bad).unwrap()
    };
    // Every part still decodes; the order is not the writer's.
    let strings = edited(b"a.rs", b"z.rs");
    let a = open(&strings).unwrap();
    assert!(a.model().is_ok());
    assert_eq!(a.check().err(), Some(WireError::Invalid { field: "STRINGS" }));
    let keys = edited(&[2; 16], &[0; 16]);
    let a = open(&keys).unwrap();
    assert!(a.model().is_ok() && a.check().is_err());
}

#[test]
fn numbers_have_one_spelling() {
    for v in [0, 1, 127, 128, 16_383, 16_384, u64::from(u32::MAX), u64::MAX - 1, u64::MAX] {
        let mut w = Vec::new();
        put_uint(&mut w, v).unwrap();
        put_int(&mut w, v as i64).unwrap();
        let mut r = WireReader::new(&w);
        assert_eq!((uint(&mut r), int(&mut r), r.remaining()), (Ok(v), Ok(v as i64), 0));
    }
    for bad in [&[0x80, 0][..], &[0xff; 10], &[0xff; 9], &[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 2]] {
        assert!(uint(&mut WireReader::new(bad)).is_err());
    }
}
