//! The binary form of a `CachedScript`: a header (magic, format version,
//! build fingerprint, payload length and checksum) and a payload of LEB128
//! integers and length-prefixed lists. Decoding checks every length against
//! the bytes left, validates the result and returns `None` on any mismatch.

use super::script::{
    CachedAtom, CachedCold, CachedConst, CachedFunc, CachedLazy, CachedPre, CachedRare, CachedRegExp, CachedScript,
    CachedStr, Text,
};
use super::{build_fingerprint, sip13_128, ScriptKey};
use crate::atom::Atom;
use crate::bytecode::{
    BindingKind, DirectEvalSite, DynamicEnv, DynamicVar, EvalBinding, FuncKind, GlobalDecl, UpvalueDesc, VarFallback,
};
use crate::lazy::LazyParse;
use crate::reg_bytecode::{ExceptionHandler, RegCode, RegOp, TableLens};

const MAGIC: [u8; 8] = *b"MPJSCODE";
/// Bump on any change to the payload layout.
pub(crate) const FORMAT_VERSION: u32 = 1;
const HEADER_LEN: usize = 8 + 4 + 8 + 8 + 8;

fn checksum(payload: &[u8]) -> u64 {
    sip13_128([u64::from(FORMAT_VERSION), build_fingerprint()], payload) as u64
}

struct Out(Vec<u8>);

impl Out {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    fn uv(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }

    fn u32(&mut self, v: u32) {
        self.uv(u64::from(v));
    }

    fn u16(&mut self, v: u16) {
        self.uv(u64::from(v));
    }

    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    fn opt(&mut self, v: Option<u32>) {
        self.uv(v.map_or(0, |v| u64::from(v) + 1));
    }

    fn list<T>(&mut self, items: &[T], mut each: impl FnMut(&mut Self, &T)) {
        self.uv(items.len() as u64);
        for item in items {
            each(self, item);
        }
    }

    fn str(&mut self, s: &str) {
        self.uv(s.len() as u64);
        self.0.extend_from_slice(s.as_bytes());
    }

    fn text(&mut self, t: &Text) {
        match t {
            Text::Utf8(s) => {
                self.u8(0);
                self.str(s);
            }
            Text::Utf16(u) => {
                self.u8(1);
                self.list(u, |o, &unit| o.u16(unit));
            }
        }
    }

    fn atom(&mut self, a: Atom) {
        self.u32(a.0);
    }

    fn binding_kind(&mut self, k: BindingKind) {
        self.u8(match k {
            BindingKind::Param => 0,
            BindingKind::Var => 1,
            BindingKind::Let => 2,
            BindingKind::Const => 3,
            BindingKind::Function => 4,
            BindingKind::FuncName => 5,
            BindingKind::Temp => 6,
        });
    }

    fn func_kind(&mut self, k: FuncKind) {
        self.u8(match k {
            FuncKind::Script => 0,
            FuncKind::Module => 1,
            FuncKind::Normal => 2,
            FuncKind::Arrow => 3,
            FuncKind::Method => 4,
            FuncKind::ClassConstructor => 5,
            FuncKind::DerivedConstructor => 6,
        });
    }

    fn upvalue(&mut self, d: UpvalueDesc) {
        self.bool(d.is_local);
        self.u16(d.index);
    }

    fn env(&mut self, e: &DynamicEnv) {
        self.upvalue(e.desc);
        self.bool(e.is_with);
    }

    fn decl(&mut self, d: &GlobalDecl) {
        match *d {
            GlobalDecl::Lexical { name, is_const } => {
                self.u8(0);
                self.atom(name);
                self.bool(is_const);
            }
            GlobalDecl::Var { name, function } => {
                self.u8(1);
                self.atom(name);
                self.bool(function);
            }
            GlobalDecl::EvalVar { name, function } => {
                self.u8(2);
                self.atom(name);
                self.bool(function);
            }
            GlobalDecl::AnnexB { name } => {
                self.u8(3);
                self.atom(name);
            }
        }
    }

    fn site(&mut self, s: &DirectEvalSite) {
        self.bool(s.class_initializer);
        self.bool(s.allow_super_call);
        self.list(&s.bindings, |o, b| {
            o.atom(b.name);
            o.binding_kind(b.kind);
            o.bool(b.is_local);
            o.u16(b.index);
            o.u16(b.env_depth);
            o.bool(b.is_simple_catch);
        });
        self.list(&s.envs, |o, e| o.env(e));
        self.bool(s.has_own_eval_env);
        self.opt(s.own_eval_env_index.map(u32::from));
        self.bool(s.in_function);
    }

    fn var(&mut self, v: &DynamicVar) {
        self.atom(v.name);
        self.list(&v.envs, |o, e| o.env(e));
        match v.fallback {
            VarFallback::Global => self.u8(0),
            VarFallback::Local { slot, kind } => {
                self.u8(1);
                self.u16(slot);
                self.binding_kind(kind);
            }
            VarFallback::Upvalue { index, kind } => {
                self.u8(2);
                self.u16(index);
                self.binding_kind(kind);
            }
        }
    }

    fn rare(&mut self, r: &CachedRare) {
        self.opt(r.this_slot.map(u32::from));
        self.list(&r.template_sites, |o, (cooked, raw)| {
            o.list(cooked, |o, &c| o.opt(c));
            o.list(raw, |o, &s| o.u32(s));
        });
        self.list(&r.eval_sites, |o, s| o.site(s));
        self.list(&r.eval_pcs, |o, &(pc, site)| {
            o.u32(pc);
            o.u16(site);
        });
        self.list(&r.dynamic_vars, |o, v| o.var(v));
        self.list(&r.mapped_params, |o, &p| o.u16(p));
        self.list(&r.strict_ranges, |o, &(lo, hi)| {
            o.u32(lo);
            o.u32(hi);
        });
        self.u16(r.eval_var_env_upvalue);
    }

    fn cold(&mut self, c: &CachedCold) {
        match c.source {
            Some((text, start, end)) => {
                self.u8(1);
                self.u32(text);
                self.u32(start);
                self.u32(end);
            }
            None => self.u8(0),
        }
        self.list(&c.line_table, |o, &(pc, line)| {
            o.u32(pc);
            o.u32(line);
        });
        self.list(&c.callee_spans, |o, &(pc, start, end)| {
            o.u32(pc);
            o.u32(start);
            o.u32(end);
        });
        self.opt(c.callee_src);
        self.str(&c.callee_pool);
        self.list(&c.handlers, |o, h| {
            o.u32(h.start_pc);
            o.u32(h.end_pc);
            o.u32(h.handler_pc);
            o.u16(h.val_reg);
            o.u16(h.kind_reg);
        });
        self.list(&c.cold_atoms, |o, &a| o.u32(a));
        self.list(&c.regexps, |o, &r| o.u32(r));
        self.list(&c.global_decls, |o, batch| o.list(batch, |o, d| o.decl(d)));
        self.list(&c.discarded_calls, |o, &w| o.uv(w));
        self.uv(c.argument_aliases);
        self.u32(c.dense_loops);
        match &c.rare {
            Some(r) => {
                self.u8(1);
                self.rare(r);
            }
            None => self.u8(0),
        }
        match &c.lazy {
            Some(l) => {
                self.u8(1);
                self.u32(l.pre);
                self.list(&l.seed, |o, &(a, k)| {
                    o.u32(a);
                    o.binding_kind(k);
                });
            }
            None => self.u8(0),
        }
    }

    fn func(&mut self, f: &CachedFunc) {
        self.uv(f.ops.len() as u64);
        for op in f.ops.iter() {
            self.0.extend_from_slice(&op.0.to_le_bytes());
        }
        self.list(&f.ic_atoms, |o, &a| o.u32(a));
        self.list(&f.consts, |o, c| match *c {
            CachedConst::Bits(bits) => {
                o.u8(0);
                o.0.extend_from_slice(&bits.to_le_bytes());
            }
            CachedConst::Str(s) => {
                o.u8(1);
                o.u32(s);
            }
            CachedConst::BigInt(b) => {
                o.u8(2);
                o.u32(b);
            }
        });
        self.list(&f.upvalue_descs, |o, &d| o.upvalue(d));
        self.list(&f.children, |o, &c| o.u32(c));
        self.u32(f.name);
        self.u32(f.name_str);
        self.u16(f.formal_length);
        self.u16(f.param_count);
        self.u16(f.frame_size);
        self.u16(f.const_base);
        self.u8(f.const_regs);
        self.func_kind(f.kind);
        self.u8(f.flags);
        self.u8(f.call);
        match &f.cold {
            Some(c) => {
                self.u8(1);
                self.cold(c);
            }
            None => self.u8(0),
        }
    }

    fn pre(&mut self, p: &CachedPre) {
        self.u32(p.parse.resume_at);
        self.u32(p.parse.resume_line);
        self.u32(p.parse.line);
        self.u8(p.parse.flags);
        self.u32(p.start);
        self.u32(p.end);
        self.u32(p.end_line);
        self.opt(p.name);
        self.func_kind(p.kind);
        self.u16(p.param_count);
        self.u16(p.formal_length);
        self.bool(p.has_rest);
        self.u8(p.flags);
        self.u8(p.ctx);
        self.bool(p.arrow_uses_arguments);
        self.bool(p.arrow_captures_receiver);
        self.list(&p.free, |o, &a| o.u32(a));
        self.list(&p.kids, |o, &k| o.u32(k));
    }
}

struct In<'a> {
    bytes: &'a [u8],
}

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.bytes.len() {
            return None;
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        let (&b, rest) = self.bytes.split_first()?;
        self.bytes = rest;
        Some(b)
    }

    fn fixed_u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn uv(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            if shift == 63 && b & 0x7e != 0 {
                return None;
            }
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }

    fn u32(&mut self) -> Option<u32> {
        u32::try_from(self.uv()?).ok()
    }

    fn u16(&mut self) -> Option<u16> {
        u16::try_from(self.uv()?).ok()
    }

    fn bool(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    fn opt(&mut self) -> Option<Option<u32>> {
        match self.uv()? {
            0 => Some(None),
            v => u32::try_from(v - 1).ok().map(Some),
        }
    }

    /// A list length: every item takes at least one byte.
    fn count(&mut self) -> Option<usize> {
        let n = usize::try_from(self.uv()?).ok()?;
        (n <= self.bytes.len()).then_some(n)
    }

    fn list<T>(&mut self, mut each: impl FnMut(&mut Self) -> Option<T>) -> Option<Box<[T]>> {
        let n = self.count()?;
        let mut items = Vec::with_capacity(n);
        for _ in 0..n {
            items.push(each(self)?);
        }
        Some(items.into())
    }

    fn str(&mut self) -> Option<Box<str>> {
        let n = self.count()?;
        std::str::from_utf8(self.take(n)?).ok().map(Box::from)
    }

    fn text(&mut self) -> Option<Text> {
        match self.u8()? {
            0 => Some(Text::Utf8(self.str()?)),
            1 => Some(Text::Utf16(self.list(|i| i.u16())?)),
            _ => None,
        }
    }

    fn atom(&mut self) -> Option<Atom> {
        self.u32().map(Atom)
    }

    fn binding_kind(&mut self) -> Option<BindingKind> {
        Some(match self.u8()? {
            0 => BindingKind::Param,
            1 => BindingKind::Var,
            2 => BindingKind::Let,
            3 => BindingKind::Const,
            4 => BindingKind::Function,
            5 => BindingKind::FuncName,
            6 => BindingKind::Temp,
            _ => return None,
        })
    }

    fn func_kind(&mut self) -> Option<FuncKind> {
        Some(match self.u8()? {
            0 => FuncKind::Script,
            1 => FuncKind::Module,
            2 => FuncKind::Normal,
            3 => FuncKind::Arrow,
            4 => FuncKind::Method,
            5 => FuncKind::ClassConstructor,
            6 => FuncKind::DerivedConstructor,
            _ => return None,
        })
    }

    fn upvalue(&mut self) -> Option<UpvalueDesc> {
        Some(UpvalueDesc { is_local: self.bool()?, index: self.u16()? })
    }

    fn env(&mut self) -> Option<DynamicEnv> {
        Some(DynamicEnv { desc: self.upvalue()?, is_with: self.bool()? })
    }

    fn decl(&mut self) -> Option<GlobalDecl> {
        Some(match self.u8()? {
            0 => GlobalDecl::Lexical { name: self.atom()?, is_const: self.bool()? },
            1 => GlobalDecl::Var { name: self.atom()?, function: self.bool()? },
            2 => GlobalDecl::EvalVar { name: self.atom()?, function: self.bool()? },
            3 => GlobalDecl::AnnexB { name: self.atom()? },
            _ => return None,
        })
    }

    fn site(&mut self) -> Option<DirectEvalSite> {
        Some(DirectEvalSite {
            module_id: None,
            class_initializer: self.bool()?,
            allow_super_call: self.bool()?,
            bindings: self.list(|i| {
                Some(EvalBinding {
                    name: i.atom()?,
                    kind: i.binding_kind()?,
                    is_local: i.bool()?,
                    index: i.u16()?,
                    env_depth: i.u16()?,
                    is_simple_catch: i.bool()?,
                })
            })?.into_vec(),
            envs: self.list(|i| i.env())?.into_vec(),
            has_own_eval_env: self.bool()?,
            own_eval_env_index: match self.opt()? {
                Some(v) => Some(u16::try_from(v).ok()?),
                None => None,
            },
            in_function: self.bool()?,
        })
    }

    fn var(&mut self) -> Option<DynamicVar> {
        let name = self.atom()?;
        let envs = self.list(|i| i.env())?.into_vec();
        let fallback = match self.u8()? {
            0 => VarFallback::Global,
            1 => VarFallback::Local { slot: self.u16()?, kind: self.binding_kind()? },
            2 => VarFallback::Upvalue { index: self.u16()?, kind: self.binding_kind()? },
            _ => return None,
        };
        Some(DynamicVar { name, envs, fallback })
    }

    fn rare(&mut self) -> Option<CachedRare> {
        Some(CachedRare {
            this_slot: match self.opt()? {
                Some(v) => Some(u16::try_from(v).ok()?),
                None => None,
            },
            template_sites: self.list(|i| Some((i.list(|i| i.opt())?, i.list(|i| i.u32())?)))?,
            eval_sites: self.list(|i| i.site())?,
            eval_pcs: self.list(|i| Some((i.u32()?, i.u16()?)))?,
            dynamic_vars: self.list(|i| i.var())?,
            mapped_params: self.list(|i| i.u16())?,
            strict_ranges: self.list(|i| Some((i.u32()?, i.u32()?)))?,
            eval_var_env_upvalue: self.u16()?,
        })
    }

    fn cold(&mut self) -> Option<CachedCold> {
        let source = match self.bool()? {
            true => Some((self.u32()?, self.u32()?, self.u32()?)),
            false => None,
        };
        Some(CachedCold {
            source,
            line_table: self.list(|i| Some((i.u32()?, i.u32()?)))?,
            callee_spans: self.list(|i| Some((i.u32()?, i.u32()?, i.u32()?)))?,
            callee_src: self.opt()?,
            callee_pool: self.str()?,
            handlers: self.list(|i| {
                Some(ExceptionHandler {
                    start_pc: i.u32()?,
                    end_pc: i.u32()?,
                    handler_pc: i.u32()?,
                    val_reg: i.u16()?,
                    kind_reg: i.u16()?,
                })
            })?,
            cold_atoms: self.list(|i| i.u32())?,
            regexps: self.list(|i| i.u32())?,
            global_decls: self.list(|i| i.list(|i| i.decl()))?,
            discarded_calls: self.list(|i| i.uv())?,
            argument_aliases: self.uv()?,
            dense_loops: self.u32()?,
            rare: match self.bool()? {
                true => Some(Box::new(self.rare()?)),
                false => None,
            },
            lazy: match self.bool()? {
                true => Some(CachedLazy { pre: self.u32()?, seed: self.list(|i| Some((i.u32()?, i.binding_kind()?)))? }),
                false => None,
            },
        })
    }

    fn func(&mut self) -> Option<CachedFunc> {
        let n = self.count()?;
        let words = self.take(n.checked_mul(4)?)?;
        let ops = words.chunks_exact(4).map(|w| RegOp(u32::from_le_bytes([w[0], w[1], w[2], w[3]]))).collect();
        Some(CachedFunc {
            ops,
            ic_atoms: self.list(|i| i.u32())?,
            consts: self.list(|i| {
                Some(match i.u8()? {
                    0 => CachedConst::Bits(i.fixed_u64()?),
                    1 => CachedConst::Str(i.u32()?),
                    2 => CachedConst::BigInt(i.u32()?),
                    _ => return None,
                })
            })?,
            upvalue_descs: self.list(|i| i.upvalue())?,
            children: self.list(|i| i.u32())?,
            name: self.u32()?,
            name_str: self.u32()?,
            formal_length: self.u16()?,
            param_count: self.u16()?,
            frame_size: self.u16()?,
            const_base: self.u16()?,
            const_regs: self.u8()?,
            kind: self.func_kind()?,
            flags: self.u8()?,
            call: self.u8()?,
            cold: match self.bool()? {
                true => Some(Box::new(self.cold()?)),
                false => None,
            },
        })
    }

    fn pre(&mut self) -> Option<CachedPre> {
        Some(CachedPre {
            parse: LazyParse { resume_at: self.u32()?, resume_line: self.u32()?, line: self.u32()?, flags: self.u8()? },
            start: self.u32()?,
            end: self.u32()?,
            end_line: self.u32()?,
            name: self.opt()?,
            kind: self.func_kind()?,
            param_count: self.u16()?,
            formal_length: self.u16()?,
            has_rest: self.bool()?,
            flags: self.u8()?,
            ctx: self.u8()?,
            arrow_uses_arguments: self.bool()?,
            arrow_captures_receiver: self.bool()?,
            free: self.list(|i| i.u32())?,
            kids: self.list(|i| i.u32())?,
        })
    }
}

impl CachedScript {
    /// The binary form, readable by `decode` in a process of the same build.
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out(Vec::with_capacity(self.heap_bytes() / 2 + HEADER_LEN));
        o.0.extend_from_slice(&MAGIC);
        o.0.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        o.0.extend_from_slice(&build_fingerprint().to_le_bytes());
        o.0.resize(HEADER_LEN, 0);
        o.0.extend_from_slice(&self.key.digest.to_le_bytes());
        o.uv(self.key.len);
        o.bool(self.key.lazy);
        o.list(&self.atoms, |o, a| match a {
            CachedAtom::Fixed(raw) => {
                o.u8(0);
                o.u32(*raw);
            }
            CachedAtom::Text(t) => {
                o.u8(1);
                o.text(t);
            }
        });
        o.list(&self.strings, |o, s| match s {
            CachedStr::Source => o.u8(0),
            CachedStr::Text(t) => {
                o.u8(1);
                o.text(t);
            }
        });
        o.list(&self.bigints, |o, (neg, mag)| {
            o.bool(*neg);
            o.list(mag, |o, &limb| o.u32(limb));
        });
        o.list(&self.regexps, |o, r| {
            o.text(&r.pattern);
            o.str(&r.flags);
        });
        o.list(&self.pres, |o, p| o.pre(p));
        o.list(&self.funcs, |o, f| o.func(f));
        let (header, payload) = o.0.split_at_mut(HEADER_LEN);
        header[HEADER_LEN - 16..HEADER_LEN - 8].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        header[HEADER_LEN - 8..].copy_from_slice(&checksum(payload).to_le_bytes());
        o.0
    }

    /// The script `encode` wrote, or `None` for bytes of another format,
    /// version or build, truncated or corrupted bytes, or a script that
    /// does not validate.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut header = In { bytes };
        if header.take(8)? != MAGIC || u32::from_le_bytes(header.take(4)?.try_into().ok()?) != FORMAT_VERSION {
            return None;
        }
        if header.fixed_u64()? != build_fingerprint() {
            return None;
        }
        let len = usize::try_from(header.fixed_u64()?).ok()?;
        let sum = header.fixed_u64()?;
        if header.bytes.len() != len || checksum(header.bytes) != sum {
            return None;
        }
        let mut i = In { bytes: header.bytes };
        let key = ScriptKey {
            digest: u128::from_le_bytes(i.take(16)?.try_into().ok()?),
            len: i.uv()?,
            lazy: i.bool()?,
        };
        let atoms = i.list(|i| match i.u8()? {
            0 => Some(CachedAtom::Fixed(i.u32()?)),
            1 => Some(CachedAtom::Text(i.text()?)),
            _ => None,
        })?;
        let strings = i.list(|i| match i.u8()? {
            0 => Some(CachedStr::Source),
            1 => Some(CachedStr::Text(i.text()?)),
            _ => None,
        })?;
        let bigints = i.list(|i| Some((i.bool()?, i.list(|i| i.u32())?)))?;
        let regexps = i.list(|i| Some(CachedRegExp { pattern: i.text()?, flags: i.str()? }))?;
        let pres = i.list(|i| i.pre())?;
        let funcs = i.list(|i| i.func())?;
        if !i.bytes.is_empty() {
            return None;
        }
        let script = CachedScript { key, atoms, strings, bigints, regexps, pres, funcs };
        script.validate().then_some(script)
    }

    /// What the VM takes on trust from the compiler, checked for bytes
    /// read from outside the process: verified bytecode, constant registers
    /// within the frame, stubs whose spans lie in their source text, and
    /// children before their parents. Table indices are checked by
    /// `hydrate`.
    fn validate(&self) -> bool {
        let text_len = |s: u32| -> Option<usize> {
            Some(match self.strings.get(s as usize)? {
                CachedStr::Source => usize::try_from(self.key.len).ok()?,
                CachedStr::Text(Text::Utf8(t)) => t.len(),
                CachedStr::Text(Text::Utf16(u)) => String::from_utf16_lossy(u).len(),
            })
        };
        let Ok(source_len) = u32::try_from(self.key.len) else { return false };
        // Spans of the source a deferred parse seeks over: each kid lies
        // after the previous one, inside its parent's parameters and body.
        let pres_ok = self.pres.iter().enumerate().all(|(at, p)| {
            let (lo, hi) = (p.parse.resume_at, p.end);
            let mut next = lo;
            p.start <= hi && lo <= hi && hi <= source_len
                && p.kids.iter().all(|&k| {
                    let Some(kid) = self.pres[..at].get(k as usize) else { return false };
                    let fits = next <= kid.parse.resume_at && kid.end <= hi;
                    next = kid.end;
                    fits
                })
        });
        if !pres_ok || self.funcs.is_empty() {
            return false;
        }
        for (at, f) in self.funcs.iter().enumerate() {
            if f.children.iter().any(|&c| c as usize >= at) {
                return false;
            }
            let cold = f.cold.as_deref();
            if let Some((text, start, end)) = cold.and_then(|c| c.source) {
                if !(start <= end && text_len(text).is_some_and(|len| end as usize <= len)) {
                    return false;
                }
            }
            if let Some(lazy) = cold.and_then(|c| c.lazy.as_ref()) {
                let len = cold.and_then(|c| c.source).and_then(|(text, ..)| text_len(text));
                let pre = self.pres.get(lazy.pre as usize);
                if !f.ops.is_empty() || !pre.zip(len).is_some_and(|(pre, len)| pre.end as usize <= len) {
                    return false;
                }
                continue;
            }
            let rare = cold.and_then(|c| c.rare.as_deref());
            let code = RegCode {
                ops: &f.ops,
                handlers: cold.map_or(&[], |c| &c.handlers),
                frame_size: f.frame_size,
                param_count: f.param_count,
                tables: TableLens {
                    consts: f.consts.len(),
                    ic_atoms: f.ic_atoms.len(),
                    cold_atoms: cold.map_or(0, |c| c.cold_atoms.len()),
                    upvalues: f.upvalue_descs.len(),
                    children: f.children.len(),
                    regexps: cold.map_or(0, |c| c.regexps.len()),
                    templates: rare.map_or(0, |r| r.template_sites.len()),
                    dynamic_vars: rare.map_or(0, |r| r.dynamic_vars.len()),
                    global_decls: cold.map_or(0, |c| c.global_decls.len()),
                },
            };
            let const_regs = usize::from(f.const_regs);
            if crate::reg_bytecode::verify_reg_bytecode(&code).is_err()
                || const_regs > f.consts.len()
                || usize::from(f.const_base) + const_regs > usize::from(f.frame_size)
            {
                return false;
            }
        }
        true
    }
}
