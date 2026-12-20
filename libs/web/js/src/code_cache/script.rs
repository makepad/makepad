//! `CachedScript`: a compiled function tree with every VM id replaced by an
//! index into the script's own tables, and its hydration into another VM.

use super::ScriptKey;
use crate::atom::{Atom, AtomTable};
use crate::bigint::JsBigInt;
use crate::bytecode::{
    collect_gc_atoms, BindingKind, ColdFuncMeta, DirectEvalSite, DynamicVar, ExecutionMeta, FnSourceRef, FuncKind,
    FunctionBytecode, GlobalDecl, RareFuncMeta, UpvalueDesc, FN_LEAF,
};
use crate::fast_hash::FastHashMap;
use crate::lazy::{LazyBody, LazyParse, PreFunc};
use crate::reg_bytecode::{ExceptionHandler, RegOp};
use crate::regexp::CompiledRegExp;
use crate::value::{FuncId, JsValue, StrId};
use crate::vm::Vm;
use crate::wtf16::JsStr;
use std::collections::HashMap;
use std::rc::Rc;

/// The text of an atom, a string or a pattern: UTF-8, or WTF-16 when it
/// holds a lone surrogate.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Text {
    Utf8(Box<str>),
    Utf16(Box<[u16]>),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TextRef<'a> {
    Utf8(&'a str),
    Utf16(&'a [u16]),
}

impl TextRef<'_> {
    fn owned(self) -> Text {
        match self {
            TextRef::Utf8(s) => Text::Utf8(s.into()),
            TextRef::Utf16(u) => Text::Utf16(u.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CachedAtom {
    /// An inline index or a predefined atom: the same id in every table.
    Fixed(u32),
    Text(Text),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CachedStr {
    /// The script's source, which the caller passes to `hydrate`.
    Source,
    Text(Text),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CachedRegExp {
    pub(super) pattern: Text,
    pub(super) flags: Box<str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CachedConst {
    /// A number or special value: no heap reference.
    Bits(u64),
    Str(u32),
    BigInt(u32),
}

/// A `PreFunc`: atoms index `CachedScript::atoms`, kids `CachedScript::pres`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CachedPre {
    pub(super) parse: LazyParse,
    pub(super) start: u32,
    pub(super) end: u32,
    pub(super) end_line: u32,
    pub(super) name: Option<u32>,
    pub(super) kind: FuncKind,
    pub(super) param_count: u16,
    pub(super) formal_length: u16,
    pub(super) has_rest: bool,
    pub(super) flags: u8,
    pub(super) ctx: u8,
    pub(super) arrow_uses_arguments: bool,
    pub(super) arrow_captures_receiver: bool,
    pub(super) free: Box<[u32]>,
    pub(super) kids: Box<[u32]>,
}

/// A `FunctionBytecode`. Atoms, strings, BigInts, regular expressions and
/// children are indices into the tables of the `CachedScript`; the source
/// name is the hydrating caller's. `gc_atoms`, the leaf form and the
/// interpreter plans are derived again from the rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CachedFunc {
    pub(super) ops: Box<[RegOp]>,
    pub(super) ic_atoms: Box<[u32]>,
    pub(super) consts: Box<[CachedConst]>,
    pub(super) upvalue_descs: Box<[UpvalueDesc]>,
    pub(super) children: Box<[u32]>,
    pub(super) name: u32,
    pub(super) name_str: u32,
    pub(super) formal_length: u16,
    pub(super) param_count: u16,
    pub(super) frame_size: u16,
    pub(super) const_base: u16,
    pub(super) const_regs: u8,
    pub(super) kind: FuncKind,
    pub(super) flags: u8,
    pub(super) call: u8,
    pub(super) cold: Option<Box<CachedCold>>,
}

/// A `ColdFuncMeta`. The atoms of `global_decls` index `CachedScript::atoms`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CachedCold {
    /// `(string, start, end)`.
    pub(super) source: Option<(u32, u32, u32)>,
    pub(super) line_table: Box<[(u32, u32)]>,
    pub(super) callee_spans: Box<[(u32, u32, u32)]>,
    pub(super) callee_src: Option<u32>,
    pub(super) callee_pool: Box<str>,
    pub(super) handlers: Box<[ExceptionHandler]>,
    pub(super) cold_atoms: Box<[u32]>,
    pub(super) regexps: Box<[u32]>,
    pub(super) global_decls: Box<[Box<[GlobalDecl]>]>,
    pub(super) discarded_calls: Box<[u64]>,
    /// What `FunctionBytecode::note_entry` and `ExecutionMeta::for_body`
    /// derive again: kept to check that they do.
    pub(super) argument_aliases: u64,
    pub(super) dense_loops: u32,
    pub(super) rare: Option<Box<CachedRare>>,
    pub(super) lazy: Option<CachedLazy>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CachedLazy {
    pub(super) pre: u32,
    pub(super) seed: Box<[(u32, BindingKind)]>,
}

/// A `RareFuncMeta`. The atoms of `eval_sites` and `dynamic_vars` index
/// `CachedScript::atoms`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CachedRare {
    pub(super) this_slot: Option<u16>,
    pub(super) template_sites: Box<[(Box<[Option<u32>]>, Box<[u32]>)]>,
    pub(super) eval_sites: Box<[DirectEvalSite]>,
    pub(super) eval_pcs: Box<[(u32, u16)]>,
    pub(super) dynamic_vars: Box<[DynamicVar]>,
    pub(super) mapped_params: Box<[u16]>,
    pub(super) strict_ranges: Box<[(u32, u32)]>,
    pub(super) eval_var_env_upvalue: u16,
}

/// A compiled script that any VM of the build can take in place of
/// parsing and compiling the same source (`code_cache.rs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedScript {
    pub(super) key: ScriptKey,
    pub(super) atoms: Box<[CachedAtom]>,
    pub(super) strings: Box<[CachedStr]>,
    /// `(negative, magnitude)`, least significant limb first.
    pub(super) bigints: Box<[(bool, Box<[u32]>)]>,
    pub(super) regexps: Box<[CachedRegExp]>,
    /// Kids before their parents.
    pub(super) pres: Box<[CachedPre]>,
    /// Children before their parents; the script's code last.
    pub(super) funcs: Box<[CachedFunc]>,
}

const _: fn() = || {
    fn shared<T: Send + Sync>() {}
    shared::<CachedScript>();
};

fn map_decl(decl: GlobalDecl, mut atom: impl FnMut(Atom) -> Option<Atom>) -> Option<GlobalDecl> {
    let name = atom(decl.name())?;
    Some(match decl {
        GlobalDecl::Lexical { is_const, .. } => GlobalDecl::Lexical { name, is_const },
        GlobalDecl::Var { function, .. } => GlobalDecl::Var { name, function },
        GlobalDecl::EvalVar { function, .. } => GlobalDecl::EvalVar { name, function },
        GlobalDecl::AnnexB { .. } => GlobalDecl::AnnexB { name },
    })
}

/// Script code has no module: a site naming one is not cached.
fn map_site(site: &DirectEvalSite, mut atom: impl FnMut(Atom) -> Option<Atom>) -> Option<DirectEvalSite> {
    if site.module_id.is_some() {
        return None;
    }
    let mut site = site.clone();
    for binding in &mut site.bindings {
        binding.name = atom(binding.name)?;
    }
    Some(site)
}

fn map_var(var: &DynamicVar, mut atom: impl FnMut(Atom) -> Option<Atom>) -> Option<DynamicVar> {
    Some(DynamicVar { name: atom(var.name)?, envs: var.envs.clone(), fallback: var.fallback })
}

// ---- capture ----

struct Capture<'a> {
    vm: &'a Vm,
    source: &'a str,
    atoms: Vec<CachedAtom>,
    atom_index: FastHashMap<u32, u32>,
    strings: Vec<CachedStr>,
    /// Heap strings already seen: every function names the whole source as
    /// its text, so it is compared with `source` once, not per function.
    str_id_index: FastHashMap<u32, u32>,
    string_index: HashMap<TextRef<'a>, u32>,
    source_index: Option<u32>,
    bigints: Vec<(bool, Box<[u32]>)>,
    bigint_index: HashMap<&'a JsBigInt, u32>,
    regexps: Vec<CachedRegExp>,
    regexp_index: HashMap<(TextRef<'a>, &'a str), u32>,
    pres: Vec<CachedPre>,
    pre_index: HashMap<*const PreFunc, u32>,
    funcs: Vec<CachedFunc>,
    func_index: FastHashMap<u32, u32>,
}

impl<'a> Capture<'a> {
    fn atom(&mut self, a: Atom) -> Option<u32> {
        if let Some(&i) = self.atom_index.get(&a.0) {
            return Some(i);
        }
        let entry = if a.as_index().is_some() || AtomTable::is_predefined(a) {
            CachedAtom::Fixed(a.0)
        } else if let Some(s) = self.vm.atoms.as_str(a) {
            CachedAtom::Text(Text::Utf8(s.into()))
        } else if let Some(u) = self.vm.atoms.as_utf16(a) {
            CachedAtom::Text(Text::Utf16(u[..].into()))
        } else {
            // A symbol or private name: never in compiled script code.
            return None;
        };
        let i = self.atoms.len() as u32;
        self.atoms.push(entry);
        self.atom_index.insert(a.0, i);
        Some(i)
    }

    fn atoms(&mut self, atoms: &[Atom]) -> Option<Box<[u32]>> {
        atoms.iter().map(|&a| self.atom(a)).collect()
    }

    /// `Atom(i)` for local atom `i`, in the tables that keep `Atom` fields.
    fn local_atom(&mut self, a: Atom) -> Option<Atom> {
        self.atom(a).map(Atom)
    }

    fn string(&mut self, id: StrId) -> u32 {
        if let Some(&i) = self.str_id_index.get(&id.0) {
            return i;
        }
        let vm = self.vm;
        let text = match vm.heap.js_str(id) {
            JsStr::Utf8(s) => TextRef::Utf8(s),
            JsStr::Utf16(u) => TextRef::Utf16(u),
        };
        let is_source = matches!(text, TextRef::Utf8(s) if s.len() == self.source.len() && s == self.source);
        let known = if is_source { self.source_index } else { self.string_index.get(&text).copied() };
        let i = match known {
            Some(i) => i,
            None => {
                let i = self.strings.len() as u32;
                if is_source {
                    self.strings.push(CachedStr::Source);
                    self.source_index = Some(i);
                } else {
                    self.strings.push(CachedStr::Text(text.owned()));
                    self.string_index.insert(text, i);
                }
                i
            }
        };
        self.str_id_index.insert(id.0, i);
        i
    }

    fn constant(&mut self, v: JsValue) -> Option<CachedConst> {
        if !v.needs_gc_mark() {
            return Some(CachedConst::Bits(v.bits()));
        }
        if let Some(s) = v.as_str_id() {
            return Some(CachedConst::Str(self.string(s)));
        }
        let vm = self.vm;
        let big = vm.heap.bigint(v.as_bigint()?);
        if let Some(&i) = self.bigint_index.get(big) {
            return Some(CachedConst::BigInt(i));
        }
        let i = self.bigints.len() as u32;
        self.bigints.push((big.is_negative(), big.magnitude().into()));
        self.bigint_index.insert(big, i);
        Some(CachedConst::BigInt(i))
    }

    fn regexp(&mut self, re: &'a CompiledRegExp) -> u32 {
        let pattern = match &re.pattern_utf16 {
            Some(units) => TextRef::Utf16(units),
            None => TextRef::Utf8(&re.pattern),
        };
        let key = (pattern, &*re.flags_str);
        if let Some(&i) = self.regexp_index.get(&key) {
            return i;
        }
        let i = self.regexps.len() as u32;
        self.regexps.push(CachedRegExp { pattern: pattern.owned(), flags: re.flags_str.as_ref().into() });
        self.regexp_index.insert(key, i);
        i
    }

    fn pre(&mut self, pre: &'a Rc<PreFunc>) -> Option<u32> {
        let at = Rc::as_ptr(pre);
        if let Some(&i) = self.pre_index.get(&at) {
            return Some(i);
        }
        let kids = pre.kids.iter().map(|kid| self.pre(kid)).collect::<Option<Box<[u32]>>>()?;
        let free = self.atoms(&pre.free)?;
        let name = match pre.name {
            Some(name) => Some(self.atom(name)?),
            None => None,
        };
        let i = self.pres.len() as u32;
        self.pres.push(CachedPre {
            parse: pre.parse,
            start: pre.start,
            end: pre.end,
            end_line: pre.end_line,
            name,
            kind: pre.kind,
            param_count: pre.param_count,
            formal_length: pre.formal_length,
            has_rest: pre.has_rest,
            flags: pre.flags,
            ctx: pre.ctx,
            arrow_uses_arguments: pre.arrow_uses_arguments,
            arrow_captures_receiver: pre.arrow_captures_receiver,
            free,
            kids,
        });
        self.pre_index.insert(at, i);
        Some(i)
    }

    fn rare(&mut self, rare: &'a RareFuncMeta) -> Option<CachedRare> {
        let mut template_sites = Vec::with_capacity(rare.template_sites.len());
        for (cooked, raw) in rare.template_sites.iter() {
            let cooked = cooked.iter().map(|c| c.map(|s| self.string(s))).collect();
            let raw = raw.iter().map(|&s| self.string(s)).collect();
            template_sites.push((cooked, raw));
        }
        let eval_sites = rare.eval_sites.iter().map(|site| map_site(site, |a| self.local_atom(a))).collect::<Option<_>>()?;
        let dynamic_vars = rare.dynamic_vars.iter().map(|var| map_var(var, |a| self.local_atom(a))).collect::<Option<_>>()?;
        Some(CachedRare {
            this_slot: rare.this_slot,
            template_sites: template_sites.into(),
            eval_sites,
            eval_pcs: rare.eval_pcs.clone(),
            dynamic_vars,
            mapped_params: rare.mapped_params.clone(),
            strict_ranges: rare.strict_ranges.clone(),
            eval_var_env_upvalue: rare.eval_var_env_upvalue,
        })
    }

    fn cold(&mut self, code: &'a FunctionBytecode, cold: &'a ColdFuncMeta) -> Option<CachedCold> {
        if cold.module_id.is_some() {
            return None;
        }
        let source = cold.source.map(|s| (self.string(s.text), s.start, s.end));
        let callee_src = cold.callee_src.map(|s| self.string(s));
        let mut global_decls = Vec::with_capacity(cold.global_decls.len());
        for batch in cold.global_decls.iter() {
            global_decls.push(batch.iter().map(|&d| map_decl(d, |a| self.local_atom(a))).collect::<Option<_>>()?);
        }
        let rare = match cold.rare.as_deref() {
            Some(rare) => Some(Box::new(self.rare(rare)?)),
            None => None,
        };
        let lazy = match cold.lazy.as_deref() {
            Some(body) => Some(CachedLazy {
                pre: self.pre(&body.pre)?,
                seed: body.seed.iter().map(|&(a, kind)| Some((self.atom(a)?, kind))).collect::<Option<_>>()?,
            }),
            None => None,
        };
        Some(CachedCold {
            source,
            line_table: cold.line_table.clone(),
            callee_spans: cold.callee_spans.clone(),
            callee_src,
            callee_pool: cold.callee_pool.clone(),
            handlers: cold.handlers.clone(),
            cold_atoms: self.atoms(&cold.cold_atoms)?,
            regexps: cold.regexps.iter().map(|re| self.regexp(re)).collect(),
            global_decls: global_decls.into(),
            discarded_calls: code.discarded_calls().into(),
            argument_aliases: code.deferred_arguments(),
            dense_loops: code.dense_loops().len() as u32,
            rare,
            lazy,
        })
    }

    fn func(&mut self, code: &'a FunctionBytecode, filename: StrId) -> Option<CachedFunc> {
        if code.source_name != filename {
            return None;
        }
        let consts = code.consts.iter().map(|&v| self.constant(v)).collect::<Option<_>>()?;
        let children = code.children.iter().map(|c| self.func_index.get(&c.0).copied()).collect::<Option<_>>()?;
        let cold = match code.cold.as_deref() {
            Some(cold) => Some(Box::new(self.cold(code, cold)?)),
            None => None,
        };
        Some(CachedFunc {
            ops: code.ops.clone(),
            ic_atoms: self.atoms(&code.ic_atoms)?,
            consts,
            upvalue_descs: code.upvalue_descs.clone(),
            children,
            name: self.atom(code.name)?,
            name_str: self.string(code.name_str),
            formal_length: code.formal_length,
            param_count: code.param_count,
            frame_size: code.frame_size,
            const_base: code.const_base,
            const_regs: code.const_regs,
            kind: code.kind,
            flags: code.flags,
            call: code.call,
            cold,
        })
    }
}

impl CachedScript {
    /// The VM-independent copy of the function tree compiled from `source`
    /// at `root`; `None` if it holds what a copy cannot (a module, a symbol).
    pub fn capture(vm: &Vm, root: FuncId, source: &str, filename: StrId, key: ScriptKey) -> Option<Self> {
        let mut c = Capture {
            vm,
            source,
            atoms: Vec::new(),
            atom_index: FastHashMap::default(),
            strings: Vec::new(),
            str_id_index: FastHashMap::default(),
            string_index: HashMap::new(),
            source_index: None,
            bigints: Vec::new(),
            bigint_index: HashMap::new(),
            regexps: Vec::new(),
            regexp_index: HashMap::new(),
            pres: Vec::new(),
            pre_index: HashMap::new(),
            funcs: Vec::new(),
            func_index: FastHashMap::default(),
        };
        // Post-order: children get their indices before their parent.
        let mut stack = vec![(root, 0)];
        while let Some(top) = stack.last_mut() {
            let (id, next) = *top;
            let code: &FunctionBytecode = vm.heap.func(id);
            if let Some(&child) = code.children.get(next) {
                top.1 += 1;
                if !c.func_index.contains_key(&child.0) {
                    stack.push((child, 0));
                }
                continue;
            }
            stack.pop();
            let func = c.func(code, filename)?;
            c.func_index.insert(id.0, c.funcs.len() as u32);
            c.funcs.push(func);
        }
        Some(CachedScript {
            key,
            atoms: c.atoms.into(),
            strings: c.strings.into(),
            bigints: c.bigints.into(),
            regexps: c.regexps.into(),
            pres: c.pres.into(),
            funcs: c.funcs.into(),
        })
    }

    pub fn key(&self) -> ScriptKey {
        self.key
    }

    /// `(functions, stubs)`: every function of the script, and those whose
    /// body compiles on its first call.
    pub fn function_counts(&self) -> (usize, usize) {
        let stubs = self.funcs.iter().filter(|f| f.cold.as_ref().is_some_and(|c| c.lazy.is_some())).count();
        (self.funcs.len(), stubs)
    }

    /// Approximate bytes the script takes in memory (the LRU budget).
    pub fn heap_bytes(&self) -> usize {
        use std::mem::{size_of, size_of_val};
        let text = |t: &Text| match t {
            Text::Utf8(s) => s.len(),
            Text::Utf16(u) => size_of_val(&**u),
        };
        let atoms = self.atoms.iter().map(|a| match a {
            CachedAtom::Fixed(_) => 0,
            CachedAtom::Text(t) => text(t),
        });
        let strings = self.strings.iter().map(|s| match s {
            CachedStr::Source => 0,
            CachedStr::Text(t) => text(t),
        });
        let bigints = self.bigints.iter().map(|(_, mag)| size_of_val(&**mag));
        let regexps = self.regexps.iter().map(|r| text(&r.pattern) + r.flags.len());
        let pres = self.pres.iter().map(|p| size_of_val(&*p.free) + size_of_val(&*p.kids));
        let funcs = self.funcs.iter().map(|f| {
            size_of_val(&*f.ops) + size_of_val(&*f.ic_atoms) + size_of_val(&*f.consts) + size_of_val(&*f.upvalue_descs)
                + size_of_val(&*f.children)
                + f.cold.as_deref().map_or(0, |c| {
                    size_of::<CachedCold>() + size_of_val(&*c.line_table) + size_of_val(&*c.callee_spans)
                        + c.callee_pool.len() + size_of_val(&*c.handlers) + size_of_val(&*c.cold_atoms)
                        + size_of_val(&*c.regexps) + size_of_val(&*c.discarded_calls)
                        + c.global_decls.iter().map(|b| size_of::<Box<[GlobalDecl]>>() + size_of_val(&**b)).sum::<usize>()
                        + c.lazy.as_ref().map_or(0, |l| size_of_val(&*l.seed))
                        + c.rare.as_deref().map_or(0, |r| {
                            size_of::<CachedRare>()
                                + r.template_sites.iter().map(|(c, r)| 32 + size_of_val(&**c) + size_of_val(&**r)).sum::<usize>()
                                + r.eval_sites.iter().map(|s| size_of::<DirectEvalSite>() + size_of_val(&*s.bindings) + size_of_val(&*s.envs)).sum::<usize>()
                                + r.dynamic_vars.iter().map(|v| size_of::<DynamicVar>() + size_of_val(&*v.envs)).sum::<usize>()
                                + size_of_val(&*r.eval_pcs) + size_of_val(&*r.mapped_params) + size_of_val(&*r.strict_ranges)
                        })
                })
        });
        size_of::<Self>()
            + size_of_val(&*self.atoms) + atoms.sum::<usize>()
            + size_of_val(&*self.strings) + strings.sum::<usize>()
            + size_of_val(&*self.bigints) + bigints.sum::<usize>()
            + size_of_val(&*self.regexps) + regexps.sum::<usize>()
            + size_of_val(&*self.pres) + pres.sum::<usize>()
            + size_of_val(&*self.funcs) + funcs.sum::<usize>()
    }
}

// ---- hydration ----

/// The receiving VM's values of a script's tables.
struct Tables<'a> {
    atoms: &'a [Atom],
    strings: &'a [StrId],
    bigints: &'a [JsValue],
    regexps: &'a [Rc<CompiledRegExp>],
    pres: &'a [Rc<PreFunc>],
    funcs: &'a [FuncId],
}

impl Tables<'_> {
    fn atom(&self, i: u32) -> Option<Atom> {
        self.atoms.get(i as usize).copied()
    }

    /// `Atom(i)` of a table that keeps `Atom` fields: the receiving atom.
    fn local_atom(&self, a: Atom) -> Option<Atom> {
        self.atom(a.0)
    }

    fn atoms(&self, list: &[u32]) -> Option<Box<[Atom]>> {
        list.iter().map(|&i| self.atom(i)).collect()
    }

    fn string(&self, i: u32) -> Option<StrId> {
        self.strings.get(i as usize).copied()
    }
}

impl CachedAtom {
    fn intern(&self, atoms: &mut AtomTable) -> Option<Atom> {
        match self {
            &CachedAtom::Fixed(raw) => {
                let a = Atom(raw);
                (a.as_index().is_some() || AtomTable::is_predefined(a)).then_some(a)
            }
            CachedAtom::Text(Text::Utf8(s)) => Some(atoms.intern(s)),
            CachedAtom::Text(Text::Utf16(u)) => Some(atoms.intern_utf16(u)),
        }
    }
}

impl CachedRegExp {
    fn compile(&self) -> Option<Rc<CompiledRegExp>> {
        let pattern = match &self.pattern {
            Text::Utf8(s) => JsStr::Utf8(s),
            Text::Utf16(u) => JsStr::Utf16(u),
        };
        crate::regexp::compile_js(pattern, &self.flags).ok()
    }
}

impl CachedPre {
    fn hydrate(&self, t: &Tables<'_>, pres: &[Rc<PreFunc>]) -> Option<PreFunc> {
        let name = match self.name {
            Some(name) => Some(t.atom(name)?),
            None => None,
        };
        Some(PreFunc {
            parse: self.parse,
            start: self.start,
            end: self.end,
            end_line: self.end_line,
            name,
            kind: self.kind,
            param_count: self.param_count,
            formal_length: self.formal_length,
            has_rest: self.has_rest,
            flags: self.flags,
            ctx: self.ctx,
            arrow_uses_arguments: self.arrow_uses_arguments,
            arrow_captures_receiver: self.arrow_captures_receiver,
            free: t.atoms(&self.free)?,
            kids: self.kids.iter().map(|&k| pres.get(k as usize).cloned()).collect::<Option<_>>()?,
        })
    }
}

impl CachedRare {
    fn hydrate(&self, t: &Tables<'_>) -> Option<RareFuncMeta> {
        let mut template_sites = Vec::with_capacity(self.template_sites.len());
        for (cooked, raw) in self.template_sites.iter() {
            let cooked = cooked.iter().map(|c| match *c {
                Some(s) => t.string(s).map(Some),
                None => Some(None),
            });
            let raw = raw.iter().map(|&s| t.string(s));
            template_sites.push((cooked.collect::<Option<_>>()?, raw.collect::<Option<_>>()?));
        }
        Some(RareFuncMeta {
            this_slot: self.this_slot,
            template_sites: template_sites.into(),
            eval_sites: self.eval_sites.iter().map(|s| map_site(s, |a| t.local_atom(a))).collect::<Option<_>>()?,
            eval_pcs: self.eval_pcs.clone(),
            dynamic_vars: self.dynamic_vars.iter().map(|v| map_var(v, |a| t.local_atom(a))).collect::<Option<_>>()?,
            mapped_params: self.mapped_params.clone(),
            strict_ranges: self.strict_ranges.clone(),
            eval_var_env_upvalue: self.eval_var_env_upvalue,
        })
    }
}

impl CachedCold {
    /// What `ColdFuncMeta::boxed` makes of this, before `note_entry`.
    fn hydrate(&self, t: &Tables<'_>, ops: &[RegOp]) -> Option<Option<Box<ColdFuncMeta>>> {
        let source = match self.source {
            Some((text, start, end)) => Some(FnSourceRef { text: t.string(text)?, start, end }),
            None => None,
        };
        let callee_src = match self.callee_src {
            Some(s) => Some(t.string(s)?),
            None => None,
        };
        let lazy = match &self.lazy {
            Some(lazy) => Some(Box::new(LazyBody {
                pre: t.pres.get(lazy.pre as usize)?.clone(),
                seed: lazy.seed.iter().map(|&(a, kind)| Some((t.atom(a)?, kind))).collect::<Option<_>>()?,
            })),
            None => None,
        };
        let mut global_decls = Vec::with_capacity(self.global_decls.len());
        for batch in self.global_decls.iter() {
            global_decls.push(batch.iter().map(|&d| map_decl(d, |a| t.local_atom(a))).collect::<Option<_>>()?);
        }
        let rare = match self.rare.as_deref() {
            Some(rare) => rare.hydrate(t)?,
            None => RareFuncMeta::default(),
        };
        let cold = ColdFuncMeta {
            source,
            line_table: self.line_table.clone(),
            callee_spans: self.callee_spans.clone(),
            execution: ExecutionMeta::for_body(ops, self.discarded_calls.to_vec()),
            callee_src,
            callee_pool: self.callee_pool.clone(),
            module_id: None,
            handlers: self.handlers.clone(),
            cold_atoms: t.atoms(&self.cold_atoms)?,
            regexps: self.regexps.iter().map(|&i| t.regexps.get(i as usize).cloned()).collect::<Option<_>>()?,
            global_decls: global_decls.into(),
            rare: None,
            lazy,
            leaf: None,
        };
        Some(cold.boxed(rare))
    }
}

impl CachedFunc {
    fn hydrate(&self, t: &Tables<'_>, filename: StrId) -> Option<FunctionBytecode> {
        let name = t.atom(self.name)?;
        let consts = self.consts.iter().map(|c| match *c {
            CachedConst::Bits(bits) => Some(JsValue::from_jit_bits(bits)).filter(|v| !v.needs_gc_mark()),
            CachedConst::Str(s) => t.string(s).map(JsValue::from_str_id),
            CachedConst::BigInt(b) => t.bigints.get(b as usize).copied(),
        });
        let mut code = FunctionBytecode {
            ops: self.ops.clone(),
            ic_atoms: t.atoms(&self.ic_atoms)?,
            gc_atoms: Box::new([]),
            consts: consts.collect::<Option<_>>()?,
            upvalue_descs: self.upvalue_descs.clone(),
            children: self.children.iter().map(|&c| t.funcs.get(c as usize).copied()).collect::<Option<_>>()?,
            cold: None,
            name,
            name_str: t.string(self.name_str)?,
            source_name: filename,
            formal_length: self.formal_length,
            param_count: self.param_count,
            frame_size: self.frame_size,
            const_base: self.const_base,
            const_regs: self.const_regs,
            kind: self.kind,
            flags: self.flags,
            call: self.call,
        };
        if let Some(cold) = &self.cold {
            code.cold = cold.hydrate(t, &code.ops)?;
        }
        if let Some(body) = code.lazy() {
            code.gc_atoms = crate::lazy::stub_gc_atoms(name, &body.pre);
            return Some(code);
        }
        let decls = code.global_decls().iter().flat_map(|batch| batch.iter());
        code.gc_atoms = collect_gc_atoms(name, code.cold_atoms(), &code.ic_atoms, decls, code.eval_sites(), code.dynamic_vars());
        // `note_entry` recognises the leaf form again; the call bits it
        // sets are already in `call`.
        code.flags &= !FN_LEAF;
        code.note_entry();
        debug_assert_eq!(code.flags, self.flags, "leaf form of a hydrated function");
        debug_assert_eq!(
            (code.deferred_arguments(), code.dense_loops().len() as u32),
            self.cold.as_deref().map_or((0, 0), |c| (c.argument_aliases, c.dense_loops)),
            "interpreter plans of a hydrated function",
        );
        Some(code)
    }
}

impl CachedScript {
    /// Makes the function tree in `vm`, interning its atoms and allocating
    /// its strings and functions there; `source` must be the text the
    /// script was compiled from. Returns the script's code, as
    /// `compiler::compile_script` would, or `None` when the copy does not
    /// fit (then the caller compiles).
    pub fn hydrate(&self, vm: &mut Vm, source: &str, filename: StrId) -> Option<FuncId> {
        if source.len() as u64 != self.key.len {
            return None;
        }
        // The fallible parts run before anything is allocated.
        let regexps = self.regexps.iter().map(CachedRegExp::compile).collect::<Option<Vec<_>>>()?;
        let atoms = self.atoms.iter().map(|a| a.intern(&mut vm.atoms)).collect::<Option<Vec<_>>>()?;
        let heap = &mut vm.heap;
        let strings: Vec<StrId> = self.strings.iter().map(|s| match s {
            CachedStr::Source => heap.alloc_string(Rc::from(source)),
            CachedStr::Text(Text::Utf8(s)) => heap.alloc_str(s),
            CachedStr::Text(Text::Utf16(u)) => heap.alloc_utf16(u),
        }).collect();
        let bigints: Vec<JsValue> = self.bigints.iter().map(|(neg, mag)| {
            JsValue::from_bigint(heap.alloc_bigint(JsBigInt::from_parts(*neg, mag.to_vec())))
        }).collect();
        let mut t = Tables { atoms: &atoms, strings: &strings, bigints: &bigints, regexps: &regexps, pres: &[], funcs: &[] };
        let mut pres: Vec<Rc<PreFunc>> = Vec::with_capacity(self.pres.len());
        for pre in self.pres.iter() {
            let made = pre.hydrate(&t, &pres)?;
            pres.push(Rc::new(made));
        }
        t.pres = &pres;
        let mut funcs: Vec<FuncId> = Vec::with_capacity(self.funcs.len());
        for func in self.funcs.iter() {
            let code = func.hydrate(&Tables { funcs: &funcs, ..t }, filename)?;
            funcs.push(heap.alloc_func(code));
        }
        funcs.last().copied()
    }
}
