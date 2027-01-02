//! Random type declarations: structs and enums with every `repr`, niches, nesting, zero-sized and
//! uninhabited fields, `Drop` impls. A case is a module `c<k>`; what it shows is a list of facts,
//! each one line `out[i] = <expression>;` of the crate's `entry`: sizes, alignments, field
//! offsets, where a variant's payload lies, which variant a value matches, and the order of drops.
//!
//! The language settles many of them, and `Fact::want` holds that answer, worked out here: the
//! layouts of `C`, `transparent`, `packed` and primitive representations, every variant and every
//! drop order. The default representation is the compiler's choice, held to rustc's by the caller;
//! `invariants` checks what must hold of any choice.

use super::choices::Choices;

/// The crate's own items (a test module holds them too, so no inner attributes).
pub const PRELUDE: &str = r#"use std::mem::{align_of, offset_of, size_of};
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU8};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
static LOG: AtomicU64 = AtomicU64::new(0);
pub fn log(x: u64) { LOG.store(LOG.load(Relaxed).wrapping_mul(1_000_003).wrapping_add(x + 1), Relaxed); }
/// The drops `f` makes, in order, as one number.
pub fn drops(f: fn()) -> u64 { LOG.store(0, Relaxed); f(); LOG.load(Relaxed) }
/// A value whose drop shows.
pub struct D(pub u8);
impl Drop for D { fn drop(&mut self) { log(self.0 as u64) } }
/// No value has this type.
pub enum Never {}
pub fn nop() {}
/// How far into `whole` `part` lies.
pub fn at<A, B>(whole: &A, part: &B) -> u64 { (part as *const B as usize - whole as *const A as usize) as u64 }
#[inline(never)]
pub fn same<T>(x: T) -> T { x }
"#;

/// `LOG` after these drops.
fn logged(drops: &[u64]) -> u64 {
    drops.iter().fold(0u64, |log, x| log.wrapping_mul(1_000_003).wrapping_add(x + 1))
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Layout {
    size: u64,
    align: u64,
}

fn up(x: u64, align: u64) -> u64 {
    x.next_multiple_of(align)
}

/// Fields one after the other from `from`, each at its alignment capped at `pack`: their offsets, the
/// end, the largest alignment.
fn in_order(fields: &[Layout], from: u64, pack: u64) -> (Vec<u64>, u64, u64) {
    let (mut at, mut align) = (from, 1);
    let offsets = fields.iter().map(|f| {
        let a = f.align.min(pack);
        let offset = up(at, a);
        (at, align) = (offset + f.size, align.max(a));
        offset
    }).collect();
    (offsets, at, align)
}

#[derive(Clone)]
enum Ty {
    /// its name, its layout, a value
    Plain(&'static str, Layout, &'static str),
    D,
    Never,
    Item(usize),
    Tuple(Vec<Ty>),
    Array(Box<Ty>, usize),
    Option(Box<Ty>),
    Box(Box<Ty>),
}

const fn plain(name: &'static str, size: u64, value: &'static str) -> Ty {
    Ty::Plain(name, Layout { size, align: if size == 0 { 1 } else { size } }, value)
}

const PLAIN: [Ty; 18] = [
    plain("u8", 1, "7"),
    plain("u32", 4, "8"),
    plain("bool", 1, "true"),
    plain("u64", 8, "9"),
    plain("u16", 2, "10"),
    plain("char", 4, "'x'"),
    plain("&'static u8", 8, "&5"),
    plain("NonZeroU8", 1, "NonZeroU8::MIN"),
    plain("NonZeroU32", 4, "NonZeroU32::MAX"),
    plain("()", 0, "()"),
    plain("u128", 16, "11"),
    plain("i8", 1, "-1"),
    plain("f64", 8, "1.5"),
    plain("fn()", 8, "nop as fn()"),
    plain("NonZeroU16", 2, "NonZeroU16::MIN"),
    plain("NonZeroU64", 8, "NonZeroU64::MIN"),
    Ty::Plain("&'static str", Layout { size: 16, align: 8 }, "\"s\""),
    plain("i16", 2, "-2"),
];

#[derive(Clone, Copy, PartialEq)]
enum Repr {
    Rust,
    C,
    Transparent,
    /// `packed(N)`, and `C` with it
    Packed(u64, bool),
    /// an enum's tag type, by its size, and `C` with it
    Tag(u64, bool),
}

struct Item {
    is_enum: bool,
    repr: Repr,
    /// `align(N)`, or 1
    align: u64,
    variants: Vec<Vec<Ty>>,
    /// a field-less enum's values
    tags: Option<Vec<i64>>,
    drops: bool,
    /// it or a part of it has `align(N)`: a packed struct cannot hold it
    over_aligned: bool,
    layout: Option<Layout>,
    /// each variant's field offsets, where the language settles them
    offsets: Option<Vec<Vec<u64>>>,
}

/// One number the crate gives.
pub struct Fact {
    pub code: String,
    pub want: Option<u64>,
}

/// The facts of one struct, for `invariants`: indices into the facts.
struct Shape {
    size: usize,
    align: usize,
    /// offset, size, alignment
    fields: Vec<[usize; 3]>,
    pack: u64,
    min_align: u64,
}

pub struct Batch {
    pub source: String,
    pub facts: Vec<Fact>,
    shapes: Vec<Shape>,
}

impl Batch {
    /// `most` cases at most, ending with the input.
    pub fn new(c: &mut Choices, most: usize) -> Batch {
        let mut b = Batch { source: PRELUDE.to_string(), facts: Vec::new(), shapes: Vec::new() };
        for k in 0..most {
            if !c.more() {
                break;
            }
            Gen { c, b: &mut b, k, items: Vec::new(), id: 0, text: String::new() }.case();
        }
        let lines: String = b.facts.iter().enumerate().map(|(i, f)| format!("  out[{i}] = {};\n", f.code)).collect();
        b.source.push_str(&format!("pub const FACTS: usize = {};\npub fn entry(out: &mut [u64; FACTS]) {{\n{lines}}}\n", b.facts.len()));
        b
    }

    /// What any layout must satisfy: aligned fields inside the struct that do not overlap, and an
    /// alignment no larger than its parts ask for. The first violation.
    pub fn invariants(&self, out: &[u64]) -> Option<String> {
        for s in &self.shapes {
            let (size, align) = (out[s.size], out[s.align]);
            let mut fields: Vec<[u64; 3]> = s.fields.iter().map(|f| f.map(|i| out[i])).collect();
            let want = fields.iter().map(|f| f[2].min(s.pack)).fold(s.min_align, u64::max);
            let bad_field = fields.iter().any(|[at, size_of, a]| at % a.min(&s.pack) != 0 || at + size_of > size);
            fields.retain(|f| f[1] > 0);
            fields.sort();
            let overlap = fields.windows(2).any(|w| w[0][0] + w[0][1] > w[1][0]);
            if align != want || size % align != 0 || bad_field || overlap {
                return Some(format!("{}: size {size}, align {align}, fields [offset, size, align] {fields:?}", self.facts[s.size].code));
            }
        }
        None
    }
}

struct Gen<'a, 'b> {
    c: &'a mut Choices<'b>,
    b: &'a mut Batch,
    k: usize,
    items: Vec<Item>,
    /// the last drop number given out
    id: u8,
    text: String,
}

impl Gen<'_, '_> {
    fn line(&mut self, text: &str) {
        self.text.push_str("  ");
        self.text.push_str(text);
        self.text.push('\n');
    }

    fn fact(&mut self, code: String, want: Option<u64>) -> usize {
        self.b.facts.push(Fact { code, want });
        self.b.facts.len() - 1
    }

    fn case(mut self) {
        // (each item of a list says whether one more follows: cutting an item's bytes cuts the item)
        self.item();
        while self.items.len() < 5 && self.c.chance(65) {
            self.item();
        }
        self.b.source.push_str(&format!("pub mod c{} {{\n  use super::*;\n{}}}\n", self.k, self.text));
    }

    // ---- types

    fn ty(&mut self, depth: u32) -> Ty {
        let items = self.items.len();
        match self.c.below(if depth == 0 { 10 } else { 16 }) {
            0..=6 => PLAIN[self.c.below(PLAIN.len())].clone(),
            7 => Ty::D,
            8 | 9 | 10 if items > 0 => Ty::Item(self.c.below(items)),
            8 | 9 => Ty::D,
            10 | 11 => Ty::Tuple((0..2 + self.c.below(3)).map(|_| self.ty(depth - 1)).collect()),
            12 => {
                let t = self.ty(depth - 1);
                Ty::Array(Box::new(t), self.c.below(5))
            }
            13 | 14 => Ty::Option(Box::new(self.ty(depth - 1))),
            _ => Ty::Box(Box::new(self.ty(depth - 1))),
        }
    }

    /// The type as `entry` names it; `inside` its own module without the path.
    fn name(&self, t: &Ty, inside: bool) -> String {
        let of = |t: &Ty| self.name(t, inside);
        match t {
            Ty::Plain(n, ..) => n.to_string(),
            Ty::D => "D".into(),
            Ty::Never => "Never".into(),
            Ty::Item(k) if inside => format!("T{k}"),
            Ty::Item(k) => format!("c{}::T{k}", self.k),
            Ty::Tuple(t) => format!("({})", t.iter().map(of).collect::<Vec<_>>().join(", ")),
            Ty::Array(t, n) => format!("[{}; {n}]", of(t)),
            Ty::Option(t) => format!("Option<{}>", of(t)),
            Ty::Box(t) => format!("Box<{}>", of(t)),
        }
    }

    /// The layout, where the language settles it.
    fn layout(&self, t: &Ty) -> Option<Layout> {
        match t {
            Ty::Plain(_, l, _) => Some(*l),
            Ty::D | Ty::Tuple(_) => None,
            Ty::Never => Some(Layout { size: 0, align: 1 }),
            Ty::Item(k) => self.items[*k].layout,
            Ty::Array(t, n) => self.layout(t).map(|l| Layout { size: l.size * *n as u64, align: l.align }),
            // the null pointer or zero is None
            Ty::Option(t) => match &**t {
                Ty::Plain(n, l, _) if n.starts_with(['&', 'N', 'f']) && *n != "f64" => Some(*l),
                Ty::Box(_) => self.layout(t),
                _ => None,
            },
            Ty::Box(_) => Some(Layout { size: 8, align: 8 }),
        }
    }

    fn over_aligned(&self, t: &Ty) -> bool {
        match t {
            Ty::Item(k) => self.items[*k].over_aligned,
            Ty::Tuple(t) => t.iter().any(|t| self.over_aligned(t)),
            Ty::Array(t, _) | Ty::Option(t) => self.over_aligned(t),
            _ => false,
        }
    }

    // ---- values

    /// A value and the drops it makes, in order; `None` for a type without one.
    fn value(&mut self, t: &Ty) -> Option<(String, Vec<u64>)> {
        Some(match t {
            Ty::Plain(_, _, v) => (v.to_string(), Vec::new()),
            Ty::D => {
                self.id = self.id.wrapping_add(1);
                (format!("D({})", self.id), vec![self.id as u64])
            }
            Ty::Never => return None,
            Ty::Item(k) => {
                let k = *k;
                let first = self.c.below(self.items[k].variants.len());
                let n = self.items[k].variants.len();
                return (0..n).find_map(|v| self.item_value(k, (first + v) % n));
            }
            Ty::Tuple(t) => {
                let (v, d) = self.values(t)?;
                (format!("({})", v.join(", ")), d.concat())
            }
            Ty::Array(t, n) => {
                let (v, d) = self.values(&vec![(**t).clone(); *n])?;
                (format!("[{}]", v.join(", ")), d.concat())
            }
            Ty::Option(t) => match if self.c.chance(75) { self.value(t) } else { None } {
                Some((v, d)) => (format!("Some({v})"), d),
                None => ("None".into(), Vec::new()),
            },
            Ty::Box(t) => {
                let (v, d) = self.value(t)?;
                (format!("Box::new({v})"), d)
            }
        })
    }

    fn values(&mut self, types: &[Ty]) -> Option<(Vec<String>, Vec<Vec<u64>>)> {
        let all: Option<Vec<_>> = types.iter().map(|t| self.value(t)).collect();
        all.map(|v| v.into_iter().unzip())
    }

    fn item_value(&mut self, k: usize, variant: usize) -> Option<(String, Vec<u64>)> {
        let fields = self.items[k].variants[variant].clone();
        let (v, d) = self.values(&fields)?;
        let mut drops = if self.items[k].drops { vec![1000 + k as u64] } else { Vec::new() };
        drops.extend(d.concat());
        Some((self.make(k, variant, &v), drops))
    }

    fn make(&self, k: usize, variant: usize, v: &[String]) -> String {
        if !self.items[k].is_enum {
            let fields: Vec<String> = v.iter().enumerate().map(|(f, v)| format!("f{f}: {v}")).collect();
            format!("T{k} {{ {} }}", fields.join(", "))
        } else if v.is_empty() {
            format!("T{k}::V{variant}")
        } else {
            format!("T{k}::V{variant}({})", v.join(", "))
        }
    }

    // ---- items

    fn item(&mut self) {
        let k = self.items.len();
        let mut item = if self.c.chance(45) { self.enumeration() } else { self.structure() };
        item.over_aligned = item.align > 1 || item.variants.iter().flatten().any(|t| self.over_aligned(t));
        item.drops = self.c.chance(25);
        self.settle(&mut item);
        self.declare(k, &item);
        let layout = item.layout;
        self.items.push(item);
        let name = format!("c{}::T{k}", self.k);
        let size = self.fact(format!("size_of::<{name}>() as u64"), layout.map(|l| l.size));
        let align = self.fact(format!("align_of::<{name}>() as u64"), layout.map(|l| l.align));
        self.fact(format!("size_of::<Option<{name}>>() as u64"), None);
        self.fact(format!("size_of::<Option<Option<{name}>>>() as u64"), None);
        if self.items[k].is_enum {
            self.enum_facts(k);
        } else {
            self.struct_facts(k, &name, size, align);
        }
    }

    fn fields(&mut self, most: usize, depth: u32) -> Vec<Ty> {
        let mut fields = Vec::new();
        while fields.len() < most && self.c.chance(70) {
            fields.push(self.ty(depth));
        }
        fields
    }

    fn structure(&mut self) -> Item {
        let mut fields = self.fields(5, 2);
        let mut align = 1;
        let repr = match self.c.below(12) {
            0..=4 => Repr::Rust,
            5 | 6 => Repr::C,
            7 => {
                self.transparent(&mut fields);
                Repr::Transparent
            }
            8 | 9 => {
                fields.retain(|t| !self.over_aligned(t));
                Repr::Packed(1 << self.c.below(4), self.c.chance(50))
            }
            n => {
                align = 1 << self.c.below(7);
                if n == 10 { Repr::Rust } else { Repr::C }
            }
        };
        Item { is_enum: false, repr, align, variants: vec![fields], tags: None, drops: false, over_aligned: false, layout: None, offsets: None }
    }

    /// The fields of a `transparent` item: one, and units before and after it.
    fn transparent(&mut self, fields: &mut Vec<Ty>) {
        fields.truncate(1);
        if self.c.chance(40) {
            fields.push(PLAIN[9].clone());
        }
        if self.c.chance(40) {
            fields.insert(0, PLAIN[9].clone());
        }
    }

    fn enumeration(&mut self) -> Item {
        let repr = match self.c.below(9) {
            0..=4 => Repr::Rust,
            5 => Repr::C,
            6 | 7 => Repr::Tag(1 << self.c.below(4), self.c.chance(40)),
            _ => {
                let mut fields = self.fields(1, 1);
                self.transparent(&mut fields);
                return Item { is_enum: true, repr: Repr::Transparent, align: 1, variants: vec![fields], tags: None, drops: false, over_aligned: false, layout: None, offsets: None };
            }
        };
        let align = if self.c.chance(15) { 1 << self.c.below(6) } else { 1 };
        let n = 1 + self.c.below(6);
        let mut tags = None;
        let variants = if self.c.chance(30) {
            let mut next = if self.c.chance(50) { -(self.c.below(3) as i64) } else { 0 };
            tags = Some((0..n).map(|_| {
                let tag = next;
                // (every tag type here is signed and holds these)
                next += 1 + self.c.pick(&[0, 0, 1, 20]);
                tag
            }).collect());
            vec![Vec::new(); n]
        } else {
            (0..n).map(|_| {
                let mut fields = self.fields(3, 1);
                if self.c.chance(8) {
                    fields.push(Ty::Never);
                }
                fields
            }).collect()
        };
        // (`C` with a tag type is for enums that carry data)
        let repr = match repr {
            Repr::Tag(n, true) if variants.iter().all(Vec::is_empty) => Repr::Tag(n, false),
            repr => repr,
        };
        Item { is_enum: true, repr, align, variants, tags, drops: false, over_aligned: false, layout: None, offsets: None }
    }

    /// The layout and the field offsets the item's representation settles.
    fn settle(&self, item: &mut Item) {
        let known: Option<Vec<Vec<Layout>>> = item.variants.iter().map(|v| v.iter().map(|t| self.layout(t)).collect()).collect();
        let Some(known) = known else { return };
        let (offsets, end, align) = match item.repr {
            Repr::Rust => return,
            Repr::C if item.is_enum => tagged(&known, 4, true),
            Repr::Tag(tag, c) => tagged(&known, tag, c),
            Repr::Transparent => {
                let (_, end, align) = in_order(&known[0], 0, u64::MAX);
                (vec![vec![0; known[0].len()]], end, align)
            }
            Repr::C => one(in_order(&known[0], 0, u64::MAX)),
            Repr::Packed(n, true) => one(in_order(&known[0], 0, n)),
            // in any order, but with no gaps at 1
            Repr::Packed(1, false) => {
                item.layout = Some(Layout { size: known[0].iter().map(|l| l.size).sum(), align: 1 });
                return;
            }
            Repr::Packed(..) => return,
        };
        // (where a transparent item's units lie is not settled)
        item.offsets = (item.repr != Repr::Transparent).then_some(offsets);
        let align = align.max(item.align);
        item.layout = Some(Layout { size: up(end, align), align });
    }

    fn declare(&mut self, k: usize, item: &Item) {
        let int = |size: u64| format!("i{}", size * 8);
        let mut repr = match item.repr {
            Repr::Rust => Vec::new(),
            Repr::C => vec!["C".to_string()],
            Repr::Transparent => vec!["transparent".into()],
            Repr::Packed(n, c) => [c.then(|| "C".to_string()), Some(format!("packed({n})"))].into_iter().flatten().collect(),
            Repr::Tag(n, c) => [c.then(|| "C".to_string()), Some(int(n))].into_iter().flatten().collect(),
        };
        if item.align > 1 {
            repr.push(format!("align({})", item.align));
        }
        if !repr.is_empty() {
            self.line(&format!("#[repr({})]", repr.join(", ")));
        }
        let types = |v: &[Ty]| v.iter().map(|t| self.name(t, true)).collect::<Vec<_>>();
        let text = if item.is_enum {
            let variants: Vec<String> = item.variants.iter().enumerate().map(|(v, fields)| match &item.tags {
                Some(tags) => format!("V{v} = {}", tags[v]),
                None if fields.is_empty() => format!("V{v}"),
                None => format!("V{v}({})", types(fields).join(", ")),
            }).collect();
            format!("pub enum T{k} {{ {} }}", variants.join(", "))
        } else {
            let fields: Vec<String> = types(&item.variants[0]).iter().enumerate().map(|(f, t)| format!("pub f{f}: {t}")).collect();
            format!("pub struct T{k} {{ {} }}", fields.join(", "))
        };
        self.line(&text);
        if item.drops {
            self.line(&format!("impl Drop for T{k} {{ fn drop(&mut self) {{ log({}) }} }}", 1000 + k));
        }
    }

    fn struct_facts(&mut self, k: usize, name: &str, size: usize, align: usize) {
        let fields = self.items[k].variants[0].clone();
        let shape = fields.iter().enumerate().map(|(f, t)| {
            let (of, l) = (self.name(t, false), self.layout(t));
            let offset = self.items[k].offsets.as_ref().map(|o| o[0][f]);
            [
                self.fact(format!("offset_of!({name}, f{f}) as u64"), offset),
                self.fact(format!("size_of::<{of}>() as u64"), l.map(|l| l.size)),
                self.fact(format!("align_of::<{of}>() as u64"), l.map(|l| l.align)),
            ]
        }).collect();
        let pack = if let Repr::Packed(n, _) = self.items[k].repr { n } else { u64::MAX };
        self.b.shapes.push(Shape { size, align, fields: shape, pack, min_align: self.items[k].align });
        let Some((values, drops)) = self.values(&fields) else { return };
        let own = if self.items[k].drops { vec![1000 + k as u64] } else { Vec::new() };
        let packed = pack != u64::MAX;
        let make = self.make(k, 0, &values);
        let mut order = own.clone();
        let touched = if fields.is_empty() { 0 } else { self.c.below(fields.len()) };
        let action = match self.c.below(4) {
            // a field replaced: the old one drops first
            1 if !fields.is_empty() => {
                let (v, d) = self.value(&fields[touched]).expect("the field had a value");
                order = drops[touched].clone();
                order.extend(own);
                order.extend(drops.iter().enumerate().flat_map(|(f, old)| if f == touched { d.clone() } else { old.clone() }));
                format!("let mut v = v; v.f{touched} = {v}; same(&v);")
            }
            // a field moved out, into a variable that drops before what is left
            2 if !fields.is_empty() && own.is_empty() && !packed => {
                order = drops[touched].clone();
                order.extend(drops.iter().enumerate().filter(|(f, _)| *f != touched).flat_map(|(_, d)| d.clone()));
                format!("let _moved = v.f{touched};")
            }
            3 => {
                order.extend(drops.concat());
                order.push(77);
                "drop(v); log(77);".to_string()
            }
            _ => {
                order.extend(drops.concat());
                String::new()
            }
        };
        let v = if action.is_empty() { "_v" } else { "v" };
        self.line(&format!("pub fn d{k}() {{ let {v} = same({make}); {action} }}"));
        self.fact(format!("drops(c{}::d{k})", self.k), Some(logged(&order)));
    }

    fn enum_facts(&mut self, k: usize) {
        let variants = self.items[k].variants.clone();
        // which variant a value is, and where its fields lie, through the niches of its Option too
        let arms: Vec<String> = variants.iter().enumerate().map(|(v, fields)| {
            let names: Vec<String> = (0..fields.len()).map(|f| format!("a{f}")).collect();
            let sum = names.iter().fold(v.to_string(), |sum, a| format!("({sum}) * 1000 + at(x, {a})"));
            format!("{} => {sum}", self.make(k, v, &names))
        }).collect();
        self.line(&format!("pub fn m{k}(x: &T{k}) -> u64 {{ match x {{ {} }} }}", arms.join(", ")));
        for v in 0..variants.len() {
            let Some((value, drops)) = self.item_value(k, v) else { continue };
            self.line(&format!("pub fn v{k}_{v}() -> u64 {{ let v = same(Some(same({value}))); v.as_ref().map_or(999, m{k}) }}"));
            let want = self.items[k].offsets.as_ref().map(|o| o[v].iter().fold(v as u64, |sum, at| sum * 1000 + at));
            let want = want.or((variants[v].is_empty()).then_some(v as u64));
            self.fact(format!("c{}::v{k}_{v}()", self.k), want);
            self.line(&format!("pub fn d{k}_{v}() {{ let _ = same(Some(same({value}))); }}"));
            self.fact(format!("drops(c{}::d{k}_{v})", self.k), Some(logged(&drops)));
            if let (Some(tags), false) = (&self.items[k].tags, self.items[k].drops) {
                let tag = tags[v];
                self.fact(format!("c{}::T{k}::V{v} as i64 as u64", self.k), Some(tag as u64));
            }
        }
    }
}

fn one((offsets, end, align): (Vec<u64>, u64, u64)) -> (Vec<Vec<u64>>, u64, u64) {
    (vec![offsets], end, align)
}

/// An enum with a tag of its own: with `C` the tag and then a union of the variants' structs,
/// else a union of structs that each begin with the tag.
fn tagged(variants: &[Vec<Layout>], tag: u64, c: bool) -> (Vec<Vec<u64>>, u64, u64) {
    let payload = if c {
        let align = variants.iter().flatten().map(|l| l.align).max().unwrap_or(1);
        up(tag, align)
    } else {
        tag
    };
    let (mut offsets, mut end, mut align) = (Vec::new(), tag, tag);
    for v in variants {
        let (o, e, a) = in_order(v, payload, u64::MAX);
        offsets.push(o);
        (end, align) = (end.max(e), align.max(a));
    }
    (offsets, end, align)
}
