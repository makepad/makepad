//! Instruction sequences (function bodies and constant expressions) in linear and folded form.

use super::lexer::{Atom, Sexpr};
use super::num::{self, sleb, uleb};
use super::opcodes::{self, Imm, Op};
use super::wat::{encode_heap, heap_type, is_index, malformed, reference, typeuse, unsupported, valtype, Features, Space, Spaces, Types, R};

/// Encoder state for one instruction sequence.
pub struct Body<'c> {
    pub types: &'c mut Types,
    pub sp: &'c Spaces,
    /// Local names; `None` in constant expressions.
    pub locals_space: Option<&'c Space>,
    pub labels: Vec<Option<String>>,
    pub out: Vec<u8>,
    pub feats: &'c mut Features,
    /// An instruction named a data segment, so the binary needs a data count section.
    pub names_data: bool,
}

/// A block opened by a linear structured instruction.
struct Open { opcode: u8, seen_else: bool }

fn take_label(items: &[Sexpr], i: &mut usize) -> Option<String> {
    let id = items.get(*i).and_then(Sexpr::id).map(str::to_string);
    if id.is_some() { *i += 1; }
    id
}

fn word_at<'s>(items: &'s [Sexpr], i: usize, what: &str) -> R<&'s str> {
    items.get(i).and_then(Sexpr::word).map_or_else(|| malformed(format!("missing {what}")), Ok)
}

impl Body<'_> {
    fn op(&mut self, name: &str) -> R<Op> {
        match opcodes::lookup(name) {
            Some(op) => {
                if let Some(f) = op.feature { self.feats.add(f); }
                Ok(op)
            }
            None => match opcodes::unsupported_proposal(name) {
                Some(p) => unsupported(format!("{p}: {name}")),
                None => malformed(format!("unknown operator {name}")),
            },
        }
    }

    /// Encodes a sequence of linear and folded instructions.
    pub fn seq(&mut self, items: &[Sexpr]) -> R<()> {
        let mut open: Vec<Open> = vec![];
        let mut i = 0;
        while i < items.len() {
            match &items[i] {
                Sexpr::List(list, _) => { self.folded(list)?; i += 1; }
                Sexpr::Atom(Atom::Word(w), _) => {
                    i += 1;
                    let op = self.op(w)?;
                    match op.imm {
                        Imm::Block => {
                            self.open_block(op, items, &mut i)?;
                            open.push(Open { opcode: op.code as u8, seen_else: false });
                        }
                        Imm::Else => {
                            match open.last_mut() {
                                Some(o) if o.opcode == 0x04 && !o.seen_else => o.seen_else = true,
                                _ => return malformed("unexpected token else"),
                            }
                            self.end_label(items, &mut i)?;
                            self.out.push(0x05);
                        }
                        Imm::End => {
                            if open.is_empty() { return malformed("unexpected token end"); }
                            self.end_label(items, &mut i)?;
                            open.pop();
                            self.labels.pop();
                            self.out.push(0x0b);
                        }
                        _ => {
                            let bytes = self.plain(op, items, &mut i)?;
                            self.out.extend(bytes);
                        }
                    }
                }
                other => return malformed(format!("unexpected token {}", other.describe())),
            }
        }
        if !open.is_empty() { return malformed("unclosed block: missing end"); }
        Ok(())
    }

    /// An optional `$label` after `end`/`else` must name the innermost block.
    fn end_label(&mut self, items: &[Sexpr], i: &mut usize) -> R<()> {
        if let Some(id) = items.get(*i).and_then(Sexpr::id) {
            if self.labels.last().and_then(Option::as_deref) != Some(id) { return malformed("mismatching label"); }
            *i += 1;
        }
        Ok(())
    }

    fn folded(&mut self, list: &[Sexpr]) -> R<()> {
        let Some(name) = list.first().and_then(Sexpr::word) else {
            return malformed(format!("unexpected token {}", list.first().map_or("()".into(), Sexpr::describe)));
        };
        let op = self.op(name)?;
        let mut i = 1;
        match op.imm {
            Imm::Block if op.code == 0x04 => {
                let label = take_label(list, &mut i);
                let bt = self.block_type(list, &mut i)?;
                while i < list.len() && !list[i].is("then") {
                    let Some(cond) = list[i].list() else { return malformed("unexpected token in if condition") };
                    self.folded(cond)?;
                    i += 1;
                }
                let Some(then) = list.get(i).and_then(Sexpr::list) else { return malformed("missing then") };
                i += 1;
                op.encode(&mut self.out);
                self.out.extend(bt);
                self.labels.push(label);
                self.seq(&then[1..])?;
                if let Some(other) = list.get(i).filter(|s| s.is("else")).and_then(Sexpr::list) {
                    self.out.push(0x05);
                    self.seq(&other[1..])?;
                    i += 1;
                }
                if i != list.len() { return malformed("unexpected token after else"); }
                self.labels.pop();
                self.out.push(0x0b);
            }
            Imm::Block => {
                self.open_block(op, list, &mut i)?;
                self.seq(&list[i..])?;
                self.labels.pop();
                self.out.push(0x0b);
            }
            Imm::Else | Imm::End => return malformed(format!("unexpected token {name}")),
            _ => {
                let bytes = self.plain(op, list, &mut i)?;
                for operand in &list[i..] {
                    let Some(inner) = operand.list() else {
                        return malformed(format!("unexpected token {}", operand.describe()));
                    };
                    self.folded(inner)?;
                }
                self.out.extend(bytes);
            }
        }
        Ok(())
    }

    fn open_block(&mut self, op: Op, items: &[Sexpr], i: &mut usize) -> R<()> {
        let label = take_label(items, i);
        let bt = self.block_type(items, i)?;
        op.encode(&mut self.out);
        self.out.extend(bt);
        // Catch labels refer to enclosing blocks, before the try_table label is in scope.
        if op.code == 0x1f {
            let start = *i;
            while matches!(items.get(*i).and_then(Sexpr::head), Some("catch" | "catch_all" | "catch_ref" | "catch_all_ref")) {
                *i += 1;
            }
            uleb(&mut self.out, (*i - start) as u64);
            for clause in &items[start..*i] {
                let list = clause.list().unwrap();
                let target = match clause.head() {
                    Some("catch" | "catch_ref") if list.len() == 3 => {
                        self.out.push(u8::from(clause.is("catch_ref")));
                        uleb(&mut self.out, u64::from(self.sp.tags.resolve(list.get(1))?));
                        &list[2]
                    }
                    Some("catch_all" | "catch_all_ref") if list.len() == 2 => {
                        self.out.push(2 + u8::from(clause.is("catch_all_ref")));
                        &list[1]
                    }
                    _ => return malformed("unexpected token in catch clause"),
                };
                let depth = self.label(Some(target))?;
                uleb(&mut self.out, u64::from(depth));
            }
        }
        self.labels.push(label);
        Ok(())
    }

    fn block_type(&mut self, items: &[Sexpr], i: &mut usize) -> R<Vec<u8>> {
        let tu = typeuse(items, i, &self.types.space, false, self.feats)?;
        let mut out = vec![];
        if tu.idx.is_none() && tu.sig.params.is_empty() && tu.sig.results.len() <= 1 {
            match tu.sig.results.first() { Some(t) => t.encode(&mut out), None => out.push(0x40) }
            return Ok(out);
        }
        let (idx, ..) = tu.resolve(self.types)?;
        sleb(&mut out, i64::from(idx));
        Ok(out)
    }

    fn label(&self, s: Option<&Sexpr>) -> R<u32> {
        match s {
            Some(Sexpr::Atom(Atom::Id(name), _)) => {
                match self.labels.iter().rev().position(|l| l.as_deref() == Some(name)) {
                    Some(depth) => Ok(depth as u32),
                    None => malformed(format!("unknown label ${name}")),
                }
            }
            Some(Sexpr::Atom(Atom::Word(w), _)) => num::parse_u32(w).map_or_else(|| malformed(format!("unknown operator {w}")), Ok),
            _ => malformed("missing label"),
        }
    }

    fn locals(&self) -> &Space {
        static EMPTY: std::sync::OnceLock<Space> = std::sync::OnceLock::new();
        self.locals_space.unwrap_or_else(|| EMPTY.get_or_init(|| Space::new("local")))
    }

    /// An optional index (default 0) resolved in `space`.
    fn opt_index(items: &[Sexpr], i: &mut usize, space: &Space) -> R<u32> {
        if !is_index(items.get(*i)) { return Ok(0); }
        *i += 1;
        space.resolve(items.get(*i - 1))
    }

    fn memarg(&mut self, items: &[Sexpr], i: &mut usize, natural: u32, mem: u32, b: &mut Vec<u8>) -> R<()> {
        let mut offset = 0u64;
        let mut align = natural;
        if let Some(v) = items.get(*i).and_then(Sexpr::word).and_then(|w| w.strip_prefix("offset=")) {
            offset = num::parse_u64(v).map_or_else(|| malformed(format!("constant out of range offset={v}")), Ok)?;
            *i += 1;
        }
        if let Some(v) = items.get(*i).and_then(Sexpr::word).and_then(|w| w.strip_prefix("align=")) {
            let a = num::parse_u64(v).filter(|&a| a > 0 && a.is_power_of_two())
                .map_or_else(|| malformed(format!("alignment must be a power of two: {v}")), Ok)?;
            align = a.trailing_zeros();
            *i += 1;
        }
        if offset > u64::from(u32::MAX) { self.feats.add("memory64"); }
        if mem != 0 {
            self.feats.add("multi-memory");
            uleb(b, u64::from(align | 0x40));
            uleb(b, u64::from(mem));
        } else {
            uleb(b, u64::from(align));
        }
        uleb(b, offset);
        Ok(())
    }

    fn lane(items: &[Sexpr], i: &mut usize) -> R<u8> {
        let w = word_at(items, *i, "lane index")?;
        let lane = num::parse_nat(w).and_then(|n| u8::try_from(n).ok())
            .map_or_else(|| malformed(format!("malformed lane index {w}")), Ok)?;
        *i += 1;
        Ok(lane)
    }

    /// Encodes one non-structured instruction and its immediates.
    fn plain(&mut self, op: Op, items: &[Sexpr], i: &mut usize) -> R<Vec<u8>> {
        let mut b = vec![];
        if op.imm != Imm::Cast { op.encode(&mut b); }
        let sp = self.sp;
        match op.imm {
            Imm::None => {}
            Imm::Block | Imm::Else | Imm::End => return malformed("unexpected structured instruction"),
            Imm::Label => { let d = self.label(items.get(*i))?; *i += 1; uleb(&mut b, u64::from(d)); }
            Imm::BrTable => {
                let mut labels = vec![];
                while is_index(items.get(*i)) { labels.push(self.label(items.get(*i))?); *i += 1; }
                let Some(default) = labels.pop() else { return malformed("br_table needs a label") };
                uleb(&mut b, labels.len() as u64);
                for l in labels { uleb(&mut b, u64::from(l)); }
                uleb(&mut b, u64::from(default));
            }
            Imm::Func => { let f = sp.funcs.resolve(items.get(*i))?; *i += 1; uleb(&mut b, u64::from(f)); }
            Imm::Tag => { let t = sp.tags.resolve(items.get(*i))?; *i += 1; uleb(&mut b, u64::from(t)); }
            Imm::CallIndirect => {
                let table = Self::opt_index(items, i, &sp.tables)?;
                let tu = typeuse(items, i, &self.types.space, false, self.feats)?;
                let (ty, ..) = tu.resolve(self.types)?;
                uleb(&mut b, u64::from(ty));
                uleb(&mut b, u64::from(table));
            }
            Imm::Local => { let l = self.locals().resolve(items.get(*i))?; *i += 1; uleb(&mut b, u64::from(l)); }
            Imm::Global => { let g = sp.globals.resolve(items.get(*i))?; *i += 1; uleb(&mut b, u64::from(g)); }
            Imm::Table => uleb(&mut b, u64::from(Self::opt_index(items, i, &sp.tables)?)),
            Imm::Mem => {
                let m = Self::opt_index(items, i, &sp.mems)?;
                if m != 0 { self.feats.add("multi-memory"); }
                uleb(&mut b, u64::from(m));
            }
            Imm::TableCopy | Imm::MemCopy => {
                let space = if op.imm == Imm::TableCopy { &sp.tables } else { &sp.mems };
                let (dst, src) = if is_index(items.get(*i)) {
                    let d = space.resolve(items.get(*i))?;
                    let s = space.resolve(items.get(*i + 1))?;
                    *i += 2;
                    (d, s)
                } else { (0, 0) };
                if op.imm == Imm::MemCopy && (dst | src) != 0 { self.feats.add("multi-memory"); }
                uleb(&mut b, u64::from(dst));
                uleb(&mut b, u64::from(src));
            }
            Imm::TableInit | Imm::MemInit => {
                let (target, segs) = if op.imm == Imm::TableInit { (&sp.tables, &sp.elems) } else { (&sp.mems, &sp.datas) };
                let (t, s) = if is_index(items.get(*i + 1)) {
                    let t = target.resolve(items.get(*i))?;
                    let s = segs.resolve(items.get(*i + 1))?;
                    *i += 2;
                    (t, s)
                } else {
                    let s = segs.resolve(items.get(*i))?;
                    *i += 1;
                    (0, s)
                };
                if op.imm == Imm::MemInit && t != 0 { self.feats.add("multi-memory"); }
                self.names_data |= op.imm == Imm::MemInit;
                uleb(&mut b, u64::from(s));
                uleb(&mut b, u64::from(t));
            }
            Imm::Elem => { let e = sp.elems.resolve(items.get(*i))?; *i += 1; uleb(&mut b, u64::from(e)); }
            Imm::Data => {
                let d = sp.datas.resolve(items.get(*i))?;
                *i += 1; uleb(&mut b, u64::from(d)); self.names_data = true;
            }
            Imm::MemArg(natural) => {
                let mem = Self::opt_index(items, i, &sp.mems)?;
                self.memarg(items, i, natural, mem, &mut b)?;
            }
            Imm::MemArgLane(natural) => {
                // `memidx? memarg lane`: a leading index is a memory only if more follows.
                let next_is_arg = |j: usize| is_index(items.get(j))
                    || items.get(j).and_then(Sexpr::word).is_some_and(|w| w.starts_with("offset=") || w.starts_with("align="));
                let mem = if is_index(items.get(*i)) && next_is_arg(*i + 1) { Self::opt_index(items, i, &sp.mems)? } else { 0 };
                self.memarg(items, i, natural, mem, &mut b)?;
                b.push(Self::lane(items, i)?);
            }
            Imm::I32 => {
                let w = word_at(items, *i, "i32 constant")?;
                let v = num::parse_int(w, 32).map_or_else(|| malformed(format!("constant out of range {w}")), Ok)?;
                *i += 1;
                sleb(&mut b, i64::from(v as u32 as i32));
            }
            Imm::I64 => {
                let w = word_at(items, *i, "i64 constant")?;
                let v = num::parse_int(w, 64).map_or_else(|| malformed(format!("constant out of range {w}")), Ok)?;
                *i += 1;
                sleb(&mut b, v as i64);
            }
            Imm::F32 => {
                let w = word_at(items, *i, "f32 constant")?;
                let v = num::parse_f32(w).map_or_else(|| malformed(format!("constant out of range {w}")), Ok)?;
                *i += 1;
                b.extend(v.to_le_bytes());
            }
            Imm::F64 => {
                let w = word_at(items, *i, "f64 constant")?;
                let v = num::parse_f64(w).map_or_else(|| malformed(format!("constant out of range {w}")), Ok)?;
                *i += 1;
                b.extend(v.to_le_bytes());
            }
            Imm::V128 => {
                let shape = word_at(items, *i, "v128 shape")?;
                let (width, count, float) = num::shape(shape).map_or_else(|| malformed(format!("unexpected token {shape}")), Ok)?;
                *i += 1;
                let mut bytes = [0u8; 16];
                for lane in 0..count {
                    let w = word_at(items, *i, "v128 lane")?;
                    let bits = num::parse_lane(w, width, float).map_or_else(|| malformed(format!("constant out of range {w}")), Ok)?;
                    num::put_lane(&mut bytes, lane, width, bits);
                    *i += 1;
                }
                b.extend(bytes);
            }
            Imm::Shuffle => {
                for _ in 0..16 { b.push(Self::lane(items, i)?); }
            }
            Imm::Lane => b.push(Self::lane(items, i)?),
            Imm::Select => {
                let mut types = vec![];
                let mut typed = false;
                while let Some(list) = items.get(*i).filter(|s| s.is("result")).and_then(Sexpr::list) {
                    typed = true;
                    for t in &list[1..] { types.push(valtype(t, &self.types.space, self.feats)?); }
                    *i += 1;
                }
                if typed {
                    b = vec![0x1c];
                    uleb(&mut b, types.len() as u64);
                    for t in types { t.encode(&mut b); }
                }
            }
            Imm::RefNull => {
                let Some(s) = items.get(*i) else { return malformed("missing heap type") };
                let heap = heap_type(s, &self.types.space)?;
                *i += 1;
                encode_heap(heap, &mut b);
            }
            Imm::Type | Imm::Field | Imm::ArrayFixed | Imm::ArrayData | Imm::ArrayElem | Imm::ArrayCopy => {
                let ty = self.types.space.resolve(items.get(*i))?;
                uleb(&mut b, u64::from(ty));
                *i += 1;
                let arg = items.get(*i);
                let idx = match op.imm {
                    Imm::Type => return Ok(b),
                    Imm::Field => self.types.field(ty, arg)?,
                    Imm::ArrayFixed => word_at(items, *i, "array length").and_then(|w| {
                        num::parse_u32(w).map_or_else(|| malformed(format!("constant out of range {w}")), Ok)
                    })?,
                    Imm::ArrayData => { self.names_data = true; sp.datas.resolve(arg)? }
                    Imm::ArrayElem => sp.elems.resolve(arg)?,
                    Imm::ArrayCopy => self.types.space.resolve(arg)?,
                    _ => unreachable!(),
                };
                uleb(&mut b, u64::from(idx));
                *i += 1;
            }
            Imm::Cast => {
                let (nullable, heap) = reference(items.get(*i), &self.types.space, self.feats)?;
                *i += 1;
                Op { code: op.code + u32::from(nullable), ..op }.encode(&mut b);
                encode_heap(heap, &mut b);
            }
            Imm::BrCast => {
                let depth = self.label(items.get(*i))?;
                let (src_null, src) = reference(items.get(*i + 1), &self.types.space, self.feats)?;
                let (dst_null, dst) = reference(items.get(*i + 2), &self.types.space, self.feats)?;
                *i += 3;
                b.push(u8::from(src_null) | u8::from(dst_null) << 1);
                uleb(&mut b, u64::from(depth));
                encode_heap(src, &mut b);
                encode_heap(dst, &mut b);
            }
        }
        Ok(b)
    }
}
