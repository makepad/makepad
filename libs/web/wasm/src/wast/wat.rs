//! Text-format modules (`(module ...)` fields) encoded to the standard binary format.
//!
//! The encoder is faithful rather than validating: type errors, bad indices and other
//! validation failures are encoded as written so that `compile` (decode + validate) judges
//! them. Only text-level errors (syntax, unknown names, inline type mismatches, misplaced
//! imports, out-of-range literals) are reported here as malformed. Proposals the encoder does
//! not implement (GC type definitions, exceptions, threads) are reported as unsupported.

use super::instr::Body;
use super::lexer::{Atom, Sexpr};
use super::num::{self, uleb};
use super::WatError;
use std::collections::{BTreeSet, HashMap};

pub type R<T> = Result<T, WatError>;
pub fn malformed<T>(message: impl Into<String>) -> R<T> { Err(WatError::Malformed(message.into())) }
pub fn unsupported<T>(message: impl Into<String>) -> R<T> { Err(WatError::Unsupported(message.into())) }

/// A heap type: an abstract one by its binary code, or a type index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Heap { Abs(u8), Idx(u32) }

/// A value type: a number/vector type by its binary code, or a reference (nullable, heap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vt { Num(u8), Ref(bool, Heap) }

impl Vt {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Vt::Num(b) | Vt::Ref(true, Heap::Abs(b)) => out.push(b),
            Vt::Ref(nullable, heap) => { out.push(if nullable { 0x63 } else { 0x64 }); encode_heap(heap, out); }
        }
    }
}

pub fn encode_heap(heap: Heap, out: &mut Vec<u8>) {
    match heap { Heap::Abs(b) => out.push(b), Heap::Idx(i) => num::sleb(out, i64::from(i)) }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sig { pub params: Vec<Vt>, pub results: Vec<Vt> }

/// Post-2.0 features a module uses, recorded while encoding.
#[derive(Default, Debug)]
pub struct Features(pub BTreeSet<&'static str>);
impl Features {
    pub fn add(&mut self, name: &'static str) { self.0.insert(name); }
    fn note_vt(&mut self, vt: Vt) {
        match vt {
            Vt::Ref(true, Heap::Abs(0x70 | 0x6f)) | Vt::Num(_) => {}
            Vt::Ref(true, Heap::Abs(0x69 | 0x74)) => self.add("exceptions"),
            Vt::Ref(_, Heap::Abs(0x70 | 0x6f | 0x73 | 0x72)) | Vt::Ref(_, Heap::Idx(_)) => self.add("function-references"),
            Vt::Ref(..) => self.add("gc"),
        }
    }
}

/// One index space with its symbolic names.
pub struct Space { names: HashMap<String, u32>, pub count: u32, kind: &'static str }
impl Space {
    pub fn new(kind: &'static str) -> Self { Self { names: HashMap::new(), count: 0, kind } }
    pub fn add(&mut self, name: Option<&str>) -> R<u32> {
        let idx = self.count;
        if let Some(name) = name {
            if self.names.insert(name.to_string(), idx).is_some() {
                return malformed(format!("duplicate {} ${name}", self.kind));
            }
        }
        self.count += 1;
        Ok(idx)
    }
    pub fn resolve(&self, s: Option<&Sexpr>) -> R<u32> {
        match s {
            Some(Sexpr::Atom(Atom::Id(name), _)) => match self.names.get(name) {
                Some(&i) => Ok(i),
                None => malformed(format!("unknown {} ${name}", self.kind)),
            },
            Some(Sexpr::Atom(Atom::Word(w), _)) => match num::parse_u32(w) {
                Some(i) => Ok(i),
                None => malformed(format!("unknown operator {w}")),
            },
            Some(other) => malformed(format!("unexpected token {}", other.describe())),
            None => malformed(format!("missing {} index", self.kind)),
        }
    }
}

/// True for an atom that can be an index: `$id` or an unsigned number.
pub fn is_index(s: Option<&Sexpr>) -> bool {
    match s {
        Some(Sexpr::Atom(Atom::Id(_), _)) => true,
        Some(Sexpr::Atom(Atom::Word(w), _)) => w.as_bytes()[0].is_ascii_digit(),
        _ => false,
    }
}

pub struct Types { pub sigs: Vec<Option<Sig>>, pub space: Space, pub explicit: usize }
impl Types {
    /// The smallest index of a function type equal to `sig`, appending one if none exists.
    pub fn implicit(&mut self, sig: Sig) -> u32 {
        if let Some(i) = self.sigs.iter().position(|s| s.as_ref() == Some(&sig)) { return i as u32; }
        self.sigs.push(Some(sig));
        self.space.count += 1;
        (self.sigs.len() - 1) as u32
    }
}

pub struct Spaces {
    pub funcs: Space, pub tables: Space, pub mems: Space, pub globals: Space,
    pub elems: Space, pub datas: Space,
}

pub fn valtype(s: &Sexpr, types: &Space, feats: &mut Features) -> R<Vt> {
    let vt = match s {
        Sexpr::Atom(Atom::Word(w), _) => match w.as_str() {
            "i32" => Vt::Num(0x7f), "i64" => Vt::Num(0x7e), "f32" => Vt::Num(0x7d), "f64" => Vt::Num(0x7c),
            "v128" => Vt::Num(0x7b),
            _ => match w.strip_suffix("ref").and_then(abstract_heap) {
                Some(h) => Vt::Ref(true, Heap::Abs(h)),
                None if w == "nullref" => Vt::Ref(true, Heap::Abs(0x71)),
                None if w == "nullfuncref" => Vt::Ref(true, Heap::Abs(0x73)),
                None if w == "nullexternref" => Vt::Ref(true, Heap::Abs(0x72)),
                None if w == "nullexnref" => Vt::Ref(true, Heap::Abs(0x74)),
                None => return malformed(format!("unexpected token {w}")),
            },
        },
        Sexpr::List(items, _) if s.is("ref") => {
            let (nullable, at) = if items.get(1).and_then(Sexpr::word) == Some("null") { (true, 2) } else { (false, 1) };
            if items.len() != at + 1 { return malformed("unexpected token in reference type"); }
            Vt::Ref(nullable, heap_type(&items[at], types)?)
        }
        other => return malformed(format!("unexpected token {}", other.describe())),
    };
    feats.note_vt(vt);
    Ok(vt)
}

fn abstract_heap(name: &str) -> Option<u8> {
    Some(match name {
        "func" => 0x70, "extern" => 0x6f, "any" => 0x6e, "eq" => 0x6d, "i31" => 0x6c, "struct" => 0x6b,
        "array" => 0x6a, "exn" => 0x69, "none" => 0x71, "noextern" => 0x72, "nofunc" => 0x73, "noexn" => 0x74,
        _ => return None,
    })
}

pub fn heap_type(s: &Sexpr, types: &Space) -> R<Heap> {
    if let Some(h) = s.word().and_then(abstract_heap) { return Ok(Heap::Abs(h)); }
    if is_index(Some(s)) { return Ok(Heap::Idx(types.resolve(Some(s))?)); }
    malformed(format!("unexpected token {}", s.describe()))
}

/// A parsed `(type x)? (param ...)* (result ...)*` with the parameter names.
pub struct TypeUse { pub idx: Option<u32>, pub sig: Sig, pub names: Vec<Option<String>>, pub inline: bool }

pub fn typeuse(items: &[Sexpr], i: &mut usize, types: &Space, names_ok: bool, feats: &mut Features) -> R<TypeUse> {
    let mut tu = TypeUse { idx: None, sig: Sig::default(), names: vec![], inline: false };
    if let Some(list) = items.get(*i).filter(|s| s.is("type")).and_then(Sexpr::list) {
        if list.len() != 2 { return malformed("unexpected token in type use"); }
        tu.idx = Some(types.resolve(list.get(1))?);
        *i += 1;
    }
    while let Some(list) = items.get(*i).filter(|s| s.is("param")).and_then(Sexpr::list) {
        tu.inline = true;
        if let Some(name) = list.get(1).and_then(Sexpr::id) {
            if !names_ok { return malformed("unexpected token: named parameter"); }
            if list.len() != 3 { return malformed("unexpected token in named parameter"); }
            tu.sig.params.push(valtype(&list[2], types, feats)?);
            tu.names.push(Some(name.to_string()));
        } else {
            for t in &list[1..] { tu.sig.params.push(valtype(t, types, feats)?); tu.names.push(None); }
        }
        *i += 1;
    }
    while let Some(list) = items.get(*i).filter(|s| s.is("result")).and_then(Sexpr::list) {
        tu.inline = true;
        for t in &list[1..] { tu.sig.results.push(valtype(t, types, feats)?); }
        *i += 1;
    }
    Ok(tu)
}

impl TypeUse {
    /// Resolves to a type index, checking an explicit `(type x)` against inline declarations.
    pub fn resolve(mut self, types: &mut Types) -> R<(u32, Sig, Vec<Option<String>>)> {
        match self.idx {
            Some(idx) => {
                let declared = types.sigs.get(idx as usize).cloned().flatten();
                if self.inline {
                    if idx as usize >= types.explicit { return malformed("unknown type"); }
                    if declared.as_ref().is_some_and(|d| *d != self.sig) { return malformed("inline function type"); }
                } else {
                    self.sig = declared.unwrap_or_default();
                    self.names = vec![None; self.sig.params.len()];
                }
                Ok((idx, self.sig, self.names))
            }
            None => Ok((types.implicit(self.sig.clone()), self.sig, self.names)),
        }
    }
}

pub fn utf8_name(bytes: &[u8]) -> R<Vec<u8>> {
    if std::str::from_utf8(bytes).is_err() { return malformed("malformed UTF-8 encoding"); }
    Ok(bytes.to_vec())
}

fn string_at(items: &[Sexpr], i: usize) -> R<&[u8]> {
    items.get(i).and_then(Sexpr::string).map_or_else(|| malformed("expected string"), Ok)
}

#[derive(Clone, Copy)]
struct Limits { is64: bool, min: u64, max: Option<u64>, shared: bool }
impl Limits {
    fn encode(&self, out: &mut Vec<u8>) {
        out.push(u8::from(self.max.is_some()) | u8::from(self.shared) << 1 | u8::from(self.is64) << 2);
        uleb(out, self.min);
        if let Some(m) = self.max { uleb(out, m); }
    }
}

#[derive(Clone, Copy)]
struct TableTy { limits: Limits, elem: Vt }
#[derive(Clone, Copy)]
struct GlobalTy { vt: Vt, mutable: bool }

enum ImportDesc { Func(usize), Table(TableTy), Mem(Limits), Global(GlobalTy) }
struct Import { module: Vec<u8>, name: Vec<u8>, desc: ImportDesc }

struct Func<'a> { items: &'a [Sexpr], import: bool, ty: u32, names: Vec<Option<String>>, body: usize }

#[derive(Clone, Copy)]
enum Target<'a> { Idx(u32), Ref(&'a Sexpr), Default }
enum Offset<'a> { Expr(&'a [Sexpr]), Zero(bool) }
enum Mode<'a> { Passive, Declare, Active(Target<'a>, Offset<'a>) }
enum Items<'a> { Funcs(Vec<&'a Sexpr>), Exprs(Vec<&'a [Sexpr]>) }
struct Elem<'a> { mode: Mode<'a>, ty: Vt, items: Items<'a> }
struct Data<'a> { mode: Mode<'a>, bytes: Vec<u8> }

/// The binary module and the post-2.0 features it uses.
pub struct Encoded { pub bytes: Vec<u8>, pub features: Vec<&'static str> }

struct Module<'a> {
    types: Types,
    sp: Spaces,
    feats: Features,
    imports: Vec<Import>,
    funcs: Vec<Func<'a>>,
    tables: Vec<(TableTy, Option<&'a [Sexpr]>)>,
    mems: Vec<Limits>,
    globals: Vec<(GlobalTy, &'a [Sexpr])>,
    exports: Vec<(Vec<u8>, u8, Target<'a>)>,
    start: Option<&'a Sexpr>,
    elems: Vec<Elem<'a>>,
    datas: Vec<Data<'a>>,
    defined: Option<&'static str>,
    /// A function body named a data segment (`memory.init`, `data.drop`).
    names_data: bool,
}

/// Encodes the fields of a text module (the items after `module` and its optional name).
pub fn encode_module(fields: &[Sexpr]) -> R<Encoded> {
    let mut m = Module {
        types: Types { sigs: vec![], space: Space::new("type"), explicit: 0 },
        sp: Spaces { funcs: Space::new("function"), tables: Space::new("table"), mems: Space::new("memory"),
            globals: Space::new("global"), elems: Space::new("elem segment"), datas: Space::new("data segment") },
        feats: Features::default(), imports: vec![], funcs: vec![], tables: vec![], mems: vec![], globals: vec![],
        exports: vec![], start: None, elems: vec![], datas: vec![], defined: None, names_data: false,
    };
    // Type names first: any field may refer to a type defined later.
    for field in fields {
        let Some(items) = field.list() else { return malformed(format!("unexpected token {}", field.describe())) };
        match field.head() {
            Some("type") => {
                let name = items.get(1).and_then(Sexpr::id);
                m.types.space.add(name)?;
                m.types.sigs.push(None);
            }
            Some("rec") => return unsupported("gc: recursive type groups"),
            _ => {}
        }
    }
    m.types.explicit = m.types.sigs.len();
    let mut type_index = 0;
    for field in fields {
        let items = field.list().unwrap();
        match field.head() {
            Some("type") => { m.type_def(items, type_index)?; type_index += 1; }
            Some(head) => m.field(head, items)?,
            None => return malformed(format!("unexpected token {}", field.describe())),
        }
    }
    // Function type uses: explicit types are all known, so implicit ones may now be appended.
    for f in &mut m.funcs {
        let mut i = 0;
        let tu = typeuse(f.items, &mut i, &m.types.space, true, &mut m.feats)?;
        let (ty, _, names) = tu.resolve(&mut m.types)?;
        f.ty = ty;
        f.names = names;
        f.body = i;
        if f.import && i != f.items.len() { return malformed("unexpected token in imported function"); }
    }
    m.encode()
}

impl<'a> Module<'a> {
    fn type_def(&mut self, items: &'a [Sexpr], index: usize) -> R<()> {
        let at = if items.get(1).and_then(Sexpr::id).is_some() { 2 } else { 1 };
        let Some(def) = items.get(at) else { return malformed("missing type definition") };
        if items.len() != at + 1 { return malformed("unexpected token in type definition"); }
        match def.head() {
            Some("func") => {
                let list = def.list().unwrap();
                let mut i = 1;
                let tu = typeuse(list, &mut i, &self.types.space, true, &mut self.feats)?;
                if tu.idx.is_some() || i != list.len() { return malformed("unexpected token in function type"); }
                self.types.sigs[index] = Some(tu.sig);
                Ok(())
            }
            Some("sub" | "struct" | "array") => unsupported("gc: type definition"),
            _ => malformed("unexpected token in type definition"),
        }
    }

    /// Reads `$id? (export "n")* (import "m" "n")?`; returns the index of the next item.
    fn header(&mut self, items: &'a [Sexpr]) -> R<(Option<&'a str>, Vec<Vec<u8>>, Option<(Vec<u8>, Vec<u8>)>, usize)> {
        let mut i = 1;
        let name = items.get(1).and_then(Sexpr::id);
        if name.is_some() { i += 1; }
        let mut exports = vec![];
        let mut import = None;
        loop {
            let Some(list) = items.get(i).and_then(Sexpr::list) else { break };
            match items[i].head() {
                Some("export") if import.is_none() => {
                    if list.len() != 2 { return malformed("unexpected token in inline export"); }
                    exports.push(utf8_name(string_at(list, 1)?)?);
                }
                Some("import") if import.is_none() => {
                    if list.len() != 3 { return malformed("unexpected token in inline import"); }
                    import = Some((utf8_name(string_at(list, 1)?)?, utf8_name(string_at(list, 2)?)?));
                }
                _ => break,
            }
            i += 1;
        }
        Ok((name, exports, import, i))
    }

    fn import_allowed(&self) -> R<()> {
        match self.defined {
            Some(kind) => malformed(format!("import after {kind}")),
            None => Ok(()),
        }
    }

    fn limits(&mut self, items: &[Sexpr], i: &mut usize, is64: bool) -> R<Limits> {
        let read = |s: &Sexpr| -> R<u64> {
            let w = s.word().unwrap_or("");
            num::parse_u64(w).map_or_else(|| malformed(format!("constant out of range {w}")), Ok)
        };
        let Some(min) = items.get(*i).filter(|s| is_index(Some(s)) && s.id().is_none()) else {
            return malformed("missing limits");
        };
        let min = read(min)?;
        *i += 1;
        let mut max = None;
        if let Some(s) = items.get(*i).filter(|s| is_index(Some(s)) && s.id().is_none()) {
            max = Some(read(s)?);
            *i += 1;
        }
        let shared = items.get(*i).and_then(Sexpr::word) == Some("shared");
        if shared { *i += 1; self.feats.add("threads"); }
        if is64 { self.feats.add("memory64"); }
        Ok(Limits { is64, min, max, shared })
    }

    fn index_type(&mut self, items: &[Sexpr], i: &mut usize) -> bool {
        match items.get(*i).and_then(Sexpr::word) {
            Some("i64") => { *i += 1; true }
            Some("i32") => { *i += 1; false }
            _ => false,
        }
    }

    fn reftype(&mut self, s: Option<&Sexpr>) -> R<Vt> {
        let Some(s) = s else { return malformed("missing reference type") };
        match valtype(s, &self.types.space, &mut self.feats)? {
            vt @ Vt::Ref(..) => Ok(vt),
            _ => malformed(format!("unexpected token {}", s.describe())),
        }
    }

    fn field(&mut self, head: &str, items: &'a [Sexpr]) -> R<()> {
        match head {
            "import" => self.import(items),
            "func" => {
                let (name, exports, import, i) = self.header(items)?;
                let idx = self.sp.funcs.add(name)?;
                for e in exports { self.exports.push((e, 0, Target::Idx(idx))); }
                let is_import = import.is_some();
                if let Some((module, name)) = import {
                    self.import_allowed()?;
                    self.imports.push(Import { module, name, desc: ImportDesc::Func(self.funcs.len()) });
                } else {
                    self.defined = Some("function");
                }
                self.funcs.push(Func { items: &items[i..], import: is_import, ty: 0, names: vec![], body: 0 });
                Ok(())
            }
            "table" => self.table(items),
            "memory" => self.memory(items),
            "global" => {
                let (name, exports, import, mut i) = self.header(items)?;
                let idx = self.sp.globals.add(name)?;
                for e in exports { self.exports.push((e, 3, Target::Idx(idx))); }
                let ty = self.global_type(items.get(i))?;
                i += 1;
                if let Some((module, name)) = import {
                    self.import_allowed()?;
                    if i != items.len() { return malformed("unexpected token in imported global"); }
                    self.imports.push(Import { module, name, desc: ImportDesc::Global(ty) });
                } else {
                    self.defined = Some("global");
                    self.globals.push((ty, &items[i..]));
                }
                Ok(())
            }
            "export" => {
                if items.len() != 3 { return malformed("unexpected token in export"); }
                let name = utf8_name(string_at(items, 1)?)?;
                let kind = match items[2].head() {
                    Some("func") => 0, Some("table") => 1, Some("memory") => 2, Some("global") => 3,
                    Some("tag") => return unsupported("exceptions: tag export"),
                    _ => return malformed("unexpected token in export"),
                };
                let target = items[2].list().unwrap();
                if target.len() != 2 { return malformed("unexpected token in export"); }
                self.exports.push((name, kind, Target::Ref(&target[1])));
                Ok(())
            }
            "start" => {
                if self.start.is_some() { return malformed("multiple start sections"); }
                if items.len() != 2 { return malformed("unexpected token in start"); }
                self.start = Some(&items[1]);
                Ok(())
            }
            "elem" => self.elem(items),
            "data" => self.data(items),
            "tag" => unsupported("exceptions: tag"),
            other => malformed(format!("unexpected token {other}")),
        }
    }

    fn global_type(&mut self, s: Option<&Sexpr>) -> R<GlobalTy> {
        let Some(s) = s else { return malformed("missing global type") };
        if s.is("mut") {
            let list = s.list().unwrap();
            if list.len() != 2 { return malformed("unexpected token in global type"); }
            return Ok(GlobalTy { vt: valtype(&list[1], &self.types.space, &mut self.feats)?, mutable: true });
        }
        Ok(GlobalTy { vt: valtype(s, &self.types.space, &mut self.feats)?, mutable: false })
    }

    fn import(&mut self, items: &'a [Sexpr]) -> R<()> {
        self.import_allowed()?;
        if items.len() != 4 { return malformed("unexpected token in import"); }
        let module = utf8_name(string_at(items, 1)?)?;
        let name = utf8_name(string_at(items, 2)?)?;
        let desc = &items[3];
        let Some(list) = desc.list() else { return malformed("unexpected token in import") };
        let id = list.get(1).and_then(Sexpr::id);
        let mut i = if id.is_some() { 2 } else { 1 };
        let desc = match desc.head() {
            Some("func") => {
                self.sp.funcs.add(id)?;
                self.funcs.push(Func { items: &list[i..], import: true, ty: 0, names: vec![], body: 0 });
                ImportDesc::Func(self.funcs.len() - 1)
            }
            Some("table") => {
                self.sp.tables.add(id)?;
                let is64 = self.index_type(list, &mut i);
                let limits = self.limits(list, &mut i, is64)?;
                let elem = self.reftype(list.get(i))?;
                if i + 1 != list.len() { return malformed("unexpected token in table import"); }
                ImportDesc::Table(TableTy { limits, elem })
            }
            Some("memory") => {
                self.sp.mems.add(id)?;
                let is64 = self.index_type(list, &mut i);
                let limits = self.limits(list, &mut i, is64)?;
                if i != list.len() { return self.memory_tail(list, i); }
                ImportDesc::Mem(limits)
            }
            Some("global") => {
                self.sp.globals.add(id)?;
                let ty = self.global_type(list.get(i))?;
                if i + 1 != list.len() { return malformed("unexpected token in global import"); }
                ImportDesc::Global(ty)
            }
            Some("tag") => return unsupported("exceptions: tag import"),
            _ => return malformed("unexpected token in import"),
        };
        self.imports.push(Import { module, name, desc });
        Ok(())
    }

    fn memory_tail(&self, list: &[Sexpr], i: usize) -> R<()> {
        if list[i].is("pagesize") { return unsupported("custom-page-sizes"); }
        malformed(format!("unexpected token {}", list[i].describe()))
    }

    fn table(&mut self, items: &'a [Sexpr]) -> R<()> {
        let (name, exports, import, mut i) = self.header(items)?;
        let idx = self.sp.tables.add(name)?;
        for e in exports { self.exports.push((e, 1, Target::Idx(idx))); }
        let is64 = self.index_type(items, &mut i);
        if import.is_none() { self.defined = Some("table"); }
        if let Some(elem_list) = items.get(i + 1).filter(|s| s.is("elem")).and_then(Sexpr::list) {
            if import.is_some() { return malformed("unexpected token in table import"); }
            let ty = self.reftype(items.get(i))?;
            if i + 2 != items.len() { return malformed("unexpected token in table"); }
            let elems = self.elem_items(&elem_list[1..], true)?;
            let n = match &elems { Items::Funcs(f) => f.len(), Items::Exprs(e) => e.len() } as u64;
            let limits = Limits { is64, min: n, max: Some(n), shared: false };
            self.tables.push((TableTy { limits, elem: ty }, None));
            self.sp.elems.add(None)?;
            self.elems.push(Elem { mode: Mode::Active(Target::Idx(idx), Offset::Zero(is64)), ty, items: elems });
            return Ok(());
        }
        let limits = self.limits(items, &mut i, is64)?;
        let elem = self.reftype(items.get(i))?;
        i += 1;
        let ty = TableTy { limits, elem };
        if let Some((module, name)) = import {
            self.import_allowed()?;
            if i != items.len() { return malformed("unexpected token in table import"); }
            self.imports.push(Import { module, name, desc: ImportDesc::Table(ty) });
        } else {
            let init = (i < items.len()).then(|| &items[i..]);
            if init.is_some() { self.feats.add("function-references"); }
            self.tables.push((ty, init));
        }
        Ok(())
    }

    fn memory(&mut self, items: &'a [Sexpr]) -> R<()> {
        let (name, exports, import, mut i) = self.header(items)?;
        let idx = self.sp.mems.add(name)?;
        for e in exports { self.exports.push((e, 2, Target::Idx(idx))); }
        let is64 = self.index_type(items, &mut i);
        if let Some(data) = items.get(i).filter(|s| s.is("data")).and_then(Sexpr::list) {
            if import.is_some() || i + 1 != items.len() { return malformed("unexpected token in memory"); }
            self.defined = Some("memory");
            let mut bytes = vec![];
            for s in &data[1..] {
                bytes.extend_from_slice(s.string().map_or_else(|| malformed("expected string"), Ok)?);
            }
            let pages = (bytes.len() as u64).div_ceil(65536);
            if is64 { self.feats.add("memory64"); }
            self.mems.push(Limits { is64, min: pages, max: Some(pages), shared: false });
            self.sp.datas.add(None)?;
            self.datas.push(Data { mode: Mode::Active(Target::Idx(idx), Offset::Zero(is64)), bytes });
            return Ok(());
        }
        let limits = self.limits(items, &mut i, is64)?;
        if i != items.len() { return self.memory_tail(items, i); }
        if let Some((module, name)) = import {
            self.import_allowed()?;
            self.imports.push(Import { module, name, desc: ImportDesc::Mem(limits) });
        } else {
            self.defined = Some("memory");
            self.mems.push(limits);
        }
        Ok(())
    }

    /// Element items: a list of function indices or of expressions (`(item ...)` or one folded instruction).
    fn elem_items(&mut self, items: &'a [Sexpr], allow_exprs: bool) -> R<Items<'a>> {
        if items.iter().all(|s| is_index(Some(s))) { return Ok(Items::Funcs(items.iter().collect())); }
        if !allow_exprs { return malformed("unexpected token in element list"); }
        let mut exprs = vec![];
        for s in items {
            match s.list() {
                Some(list) if s.is("item") => exprs.push(&list[1..]),
                Some(_) => exprs.push(std::slice::from_ref(s)),
                None => return malformed(format!("unexpected token {}", s.describe())),
            }
        }
        Ok(Items::Exprs(exprs))
    }

    fn offset(&self, s: &'a Sexpr) -> Offset<'a> {
        match s.list() {
            Some(list) if s.is("offset") => Offset::Expr(&list[1..]),
            _ => Offset::Expr(std::slice::from_ref(s)),
        }
    }

    fn elem(&mut self, items: &'a [Sexpr]) -> R<()> {
        let mut i = 1;
        let name = items.get(1).and_then(Sexpr::id);
        if name.is_some() { i += 1; }
        self.sp.elems.add(name)?;
        let mut table = Target::Default;
        let mode = match items.get(i) {
            Some(s) if s.word() == Some("declare") => { i += 1; Mode::Declare }
            Some(s) if s.is("table") => {
                let list = s.list().unwrap();
                if list.len() != 2 { return malformed("unexpected token in elem table"); }
                table = Target::Ref(&list[1]);
                let Some(off) = items.get(i + 1).filter(|s| s.list().is_some() && !s.is("ref")) else {
                    return malformed("missing elem offset");
                };
                i += 2;
                Mode::Active(table, self.offset(off))
            }
            Some(s) if s.list().is_some() && !s.is("ref") && !s.is("item") => {
                i += 1;
                Mode::Active(table, self.offset(s))
            }
            _ => Mode::Passive,
        };
        let (ty, list) = match items.get(i) {
            Some(s) if s.word() == Some("func") => {
                (Vt::Ref(true, Heap::Abs(0x70)), self.elem_items(&items[i + 1..], false)?)
            }
            Some(s) if s.word().is_some_and(|w| w.ends_with("ref")) || s.is("ref") => {
                let ty = self.reftype(Some(s))?;
                (ty, self.elem_items(&items[i + 1..], true)?)
            }
            _ if matches!(mode, Mode::Active(Target::Default, _)) => {
                (Vt::Ref(true, Heap::Abs(0x70)), self.elem_items(&items[i..], false)?)
            }
            None => return malformed("unexpected token: missing element list"),
            Some(s) => return malformed(format!("unexpected token {}", s.describe())),
        };
        self.elems.push(Elem { mode, ty, items: list });
        Ok(())
    }

    fn data(&mut self, items: &'a [Sexpr]) -> R<()> {
        let mut i = 1;
        let name = items.get(1).and_then(Sexpr::id);
        if name.is_some() { i += 1; }
        self.sp.datas.add(name)?;
        let mut mem = Target::Default;
        if let Some(list) = items.get(i).filter(|s| s.is("memory")).and_then(Sexpr::list) {
            if list.len() != 2 { return malformed("unexpected token in data memory"); }
            mem = Target::Ref(&list[1]);
            i += 1;
        }
        let mode = match items.get(i) {
            Some(s) if s.list().is_some() => { i += 1; Mode::Active(mem, self.offset(s)) }
            _ if matches!(mem, Target::Ref(_)) => return malformed("missing data offset"),
            _ => Mode::Passive,
        };
        let mut bytes = vec![];
        for s in &items[i..] {
            bytes.extend_from_slice(s.string().map_or_else(|| malformed(format!("unexpected token {}", s.describe())), Ok)?);
        }
        self.datas.push(Data { mode, bytes });
        Ok(())
    }

    fn body<'s>(&'s mut self, locals: &'s Space) -> Body<'s> {
        Body { types: &mut self.types, sp: &self.sp, locals_space: Some(locals), labels: vec![], out: vec![], feats: &mut self.feats,
            names_data: false }
    }

    fn const_expr(&mut self, items: &[Sexpr]) -> R<Vec<u8>> {
        let mut b = Body { types: &mut self.types, sp: &self.sp, locals_space: None, labels: vec![], out: vec![], feats: &mut self.feats,
            names_data: false };
        b.seq(items)?;
        b.out.push(0x0b);
        Ok(b.out)
    }

    fn offset_expr(&mut self, offset: &Offset<'a>) -> R<Vec<u8>> {
        match offset {
            Offset::Expr(items) => self.const_expr(items),
            Offset::Zero(false) => Ok(vec![0x41, 0, 0x0b]),
            Offset::Zero(true) => Ok(vec![0x42, 0, 0x0b]),
        }
    }

    fn target(&self, t: Target<'a>, space: &Space) -> R<u32> {
        match t { Target::Idx(i) => Ok(i), Target::Ref(s) => space.resolve(Some(s)), Target::Default => Ok(0) }
    }

    fn encode(mut self) -> R<Encoded> {
        let mut sections: Vec<(u8, Vec<u8>)> = vec![];
        // Imports.
        let mut imports = vec![];
        uleb(&mut imports, self.imports.len() as u64);
        for imp in &self.imports {
            name(&mut imports, &imp.module);
            name(&mut imports, &imp.name);
            match &imp.desc {
                ImportDesc::Func(f) => { imports.push(0); uleb(&mut imports, u64::from(self.funcs[*f].ty)); }
                ImportDesc::Table(t) => { imports.push(1); t.elem.encode(&mut imports); t.limits.encode(&mut imports); }
                ImportDesc::Mem(l) => { imports.push(2); l.encode(&mut imports); }
                ImportDesc::Global(g) => { imports.push(3); g.vt.encode(&mut imports); imports.push(u8::from(g.mutable)); }
            }
        }
        if !self.imports.is_empty() { sections.push((2, imports)); }
        // Functions.
        let defined: Vec<usize> = (0..self.funcs.len()).filter(|&i| !self.funcs[i].import).collect();
        if !defined.is_empty() {
            let mut s = vec![];
            uleb(&mut s, defined.len() as u64);
            for &f in &defined { uleb(&mut s, u64::from(self.funcs[f].ty)); }
            sections.push((3, s));
        }
        // Tables.
        if !self.tables.is_empty() {
            let tables = std::mem::take(&mut self.tables);
            let mut s = vec![];
            uleb(&mut s, tables.len() as u64);
            for (ty, init) in &tables {
                if let Some(init) = init {
                    s.extend([0x40, 0x00]);
                    ty.elem.encode(&mut s); ty.limits.encode(&mut s);
                    let expr = self.const_expr(init)?;
                    s.extend(expr);
                } else {
                    ty.elem.encode(&mut s); ty.limits.encode(&mut s);
                }
            }
            sections.push((4, s));
        }
        if !self.mems.is_empty() {
            let mut s = vec![];
            uleb(&mut s, self.mems.len() as u64);
            for l in &self.mems { l.encode(&mut s); }
            sections.push((5, s));
        }
        if self.mems.len() + self.imports.iter().filter(|i| matches!(i.desc, ImportDesc::Mem(_))).count() > 1 {
            self.feats.add("multi-memory");
        }
        if !self.globals.is_empty() {
            let globals = std::mem::take(&mut self.globals);
            let mut s = vec![];
            uleb(&mut s, globals.len() as u64);
            for (ty, init) in &globals {
                ty.vt.encode(&mut s); s.push(u8::from(ty.mutable));
                let expr = self.const_expr(init)?;
                s.extend(expr);
            }
            sections.push((6, s));
        }
        if !self.exports.is_empty() {
            let mut s = vec![];
            uleb(&mut s, self.exports.len() as u64);
            for (n, kind, target) in &self.exports {
                name(&mut s, n);
                s.push(*kind);
                let space = match kind { 0 => &self.sp.funcs, 1 => &self.sp.tables, 2 => &self.sp.mems, _ => &self.sp.globals };
                uleb(&mut s, u64::from(self.target(*target, space)?));
            }
            sections.push((7, s));
        }
        if let Some(start) = self.start {
            let mut s = vec![];
            uleb(&mut s, u64::from(self.sp.funcs.resolve(Some(start))?));
            sections.push((8, s));
        }
        if !self.elems.is_empty() {
            let elems = std::mem::take(&mut self.elems);
            let mut s = vec![];
            uleb(&mut s, elems.len() as u64);
            for e in &elems { self.encode_elem(e, &mut s)?; }
            sections.push((9, s));
        }
        // Bodies are encoded before the data count: one that names a data segment requires it.
        let mut code = vec![];
        uleb(&mut code, defined.len() as u64);
        for &f in &defined {
            let body = self.encode_func(f)?;
            uleb(&mut code, body.len() as u64);
            code.extend(body);
        }
        if !self.datas.is_empty() || self.names_data {
            let mut s = vec![];
            uleb(&mut s, self.datas.len() as u64);
            sections.push((12, s));
        }
        if !defined.is_empty() { sections.push((10, code)); }
        if !self.datas.is_empty() {
            let datas = std::mem::take(&mut self.datas);
            let mut s = vec![];
            uleb(&mut s, datas.len() as u64);
            for d in &datas {
                match &d.mode {
                    Mode::Active(mem, offset) => {
                        let idx = self.target(*mem, &self.sp.mems)?;
                        if idx == 0 { s.push(0); } else { s.push(2); uleb(&mut s, u64::from(idx)); }
                        let expr = self.offset_expr(offset)?;
                        s.extend(expr);
                    }
                    _ => s.push(1),
                }
                uleb(&mut s, d.bytes.len() as u64);
                s.extend(&d.bytes);
            }
            sections.push((11, s));
        }
        // The type section goes first but is written last: bodies may append implicit types.
        let mut types = vec![];
        uleb(&mut types, self.types.sigs.len() as u64);
        for sig in &self.types.sigs {
            let sig = sig.clone().unwrap_or_default();
            types.push(0x60);
            uleb(&mut types, sig.params.len() as u64);
            for t in &sig.params { t.encode(&mut types); }
            uleb(&mut types, sig.results.len() as u64);
            for t in &sig.results { t.encode(&mut types); }
        }
        let mut bytes = b"\0asm\x01\0\0\0".to_vec();
        if !self.types.sigs.is_empty() { section(&mut bytes, 1, &types); }
        for (id, body) in &sections { section(&mut bytes, *id, body); }
        Ok(Encoded { bytes, features: self.feats.0.iter().copied().collect() })
    }

    fn encode_elem(&mut self, e: &Elem<'a>, s: &mut Vec<u8>) -> R<()> {
        let exprs = matches!(e.items, Items::Exprs(_));
        let funcref = e.ty == Vt::Ref(true, Heap::Abs(0x70));
        let table = match e.mode { Mode::Active(t, _) => self.target(t, &self.sp.tables)?, _ => 0 };
        let explicit = matches!(e.mode, Mode::Active(Target::Ref(_), _)) || table != 0;
        let mut flags: u32 = match e.mode {
            Mode::Passive => 1,
            Mode::Declare => 3,
            Mode::Active(..) if explicit || !funcref => 2,
            Mode::Active(..) => 0,
        };
        if exprs || !funcref { flags |= 4; }
        uleb(s, u64::from(flags));
        if let Mode::Active(_, offset) = &e.mode {
            if flags & 2 != 0 { uleb(s, u64::from(table)); }
            let expr = self.offset_expr(offset)?;
            s.extend(expr);
        }
        if flags & 3 != 0 {
            if flags & 4 != 0 { e.ty.encode(s); } else { s.push(0x00); }
        }
        match &e.items {
            Items::Funcs(fs) => {
                uleb(s, fs.len() as u64);
                for f in fs {
                    let idx = self.sp.funcs.resolve(Some(f))?;
                    if flags & 4 != 0 { s.push(0xd2); uleb(s, u64::from(idx)); s.push(0x0b); }
                    else { uleb(s, u64::from(idx)); }
                }
            }
            Items::Exprs(es) => {
                uleb(s, es.len() as u64);
                for x in es { let expr = self.const_expr(x)?; s.extend(expr); }
            }
        }
        Ok(())
    }

    fn encode_func(&mut self, f: usize) -> R<Vec<u8>> {
        let func = &self.funcs[f];
        let items = func.items;
        let mut i = func.body;
        let mut locals = Space::new("local");
        for n in func.names.clone() { locals.add(n.as_deref())?; }
        let mut decls: Vec<Vt> = vec![];
        while let Some(list) = items.get(i).filter(|s| s.is("local")).and_then(Sexpr::list) {
            if let Some(id) = list.get(1).and_then(Sexpr::id) {
                if list.len() != 3 { return malformed("unexpected token in named local"); }
                decls.push(valtype(&list[2], &self.types.space, &mut self.feats)?);
                locals.add(Some(id))?;
            } else {
                for t in &list[1..] { decls.push(valtype(t, &self.types.space, &mut self.feats)?); locals.add(None)?; }
            }
            i += 1;
        }
        let mut out = vec![];
        let mut runs: Vec<(u32, Vt)> = vec![];
        for t in decls {
            match runs.last_mut() { Some((n, last)) if *last == t => *n += 1, _ => runs.push((1, t)) }
        }
        uleb(&mut out, runs.len() as u64);
        for (n, t) in runs { uleb(&mut out, u64::from(n)); t.encode(&mut out); }
        let mut body = self.body(&locals);
        body.seq(&items[i..])?;
        let names_data = body.names_data;
        out.extend(body.out);
        self.names_data |= names_data;
        out.push(0x0b);
        Ok(out)
    }
}

fn name(out: &mut Vec<u8>, bytes: &[u8]) { uleb(out, bytes.len() as u64); out.extend_from_slice(bytes); }

fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    uleb(out, body.len() as u64);
    out.extend_from_slice(body);
}
