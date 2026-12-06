//! Raw-pointer writers of a struct (M10): code that may build over an old layout.

use super::*;

/// Live sessions (M10): the structs the code of `d` writes in place through a raw pointer -- a
/// raw or `&mut` borrow of a place reached through the deref of a raw pointer, an assignment to
/// one, a `&mut self` method called on one: `addr_of_mut!((*p).f)`, `&raw mut (*p).f`,
/// `&mut *p`, `(*u.as_mut_ptr()).f = x`, `(*p).f.write(x)`, and the `&raw const (*base).f` of
/// `offset_of!`. Such code reaches the fields at the offsets it was built for, so a value it
/// made may be kept where no type shows it. The places' types are typeck's. Into `conv`: the
/// structs whose bytes it reaches as other data, at offsets nothing checks, and those a pointer
/// handed to inline assembly points at (`converted`).
pub(super) fn raw_written(u: &Unit, d: DefId, out: &mut Vec<DefId>, conv: &mut Vec<DefId>) {
    use crate::ast::{ExprKind, UnOp};
    use crate::types::TyKind;
    let body = u.tcx.typeck(&u.prog, d);
    let pf = &u.prog.files[body.file as usize];
    let ast = &pf.ast;
    for i in 0..body.expr_ty.len() {
        let e = body.expr_at(i);
        converted(u, &body, pf, e, conv);
        let place = match ast.expr(e).kind() {
            ExprKind::AddrOf(raw, mutbl, p) if raw || mutbl => p,
            ExprKind::Assign(l, _) | ExprKind::AssignOp(_, l, _) => l,
            ExprKind::MethodCall(recv, _) if body.methods.get(&e.0).is_some_and(|m| m.autoref == 2 && m.derefs == 0) => recv,
            _ => continue,
        };
        let mut adts: Vec<DefId> = Vec::new();
        let mut p = place;
        loop {
            match ast.expr(p).kind() {
                ExprKind::Paren(x) => p = x,
                ExprKind::Index(x, _) if body.ov_index.get(&p.0).is_none() => p = x,
                ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                    // a field reached through a reference (autoderef) is written where that points
                    if body.field_idx.get(&p.0).is_some_and(|f| f.0 != 0) || !body.has_expr(x) {
                        break;
                    }
                    if let TyKind::Adt(a, _, _) = u.tcx.tys.kind(body.ty(x)) {
                        adts.push(*a);
                    }
                    p = x;
                }
                ExprKind::Unary(UnOp::Deref, y) => {
                    if body.has_expr(y) && matches!(u.tcx.tys.kind(body.ty(y)), TyKind::Ptr(..)) {
                        if let TyKind::Adt(a, _, _) = u.tcx.tys.kind(body.ty(p)) {
                            adts.push(*a);
                        }
                        for a in adts {
                            if !out.contains(&a) {
                                out.push(a);
                            }
                        }
                    }
                    break;
                }
                _ => break,
            }
        }
    }
}

/// The struct pointer type `t` points at (a raw pointer, a reference, NonNull; through arrays and
/// slices of it).
pub(super) fn pointee_adt(u: &Unit, t: TyId) -> Option<DefId> {
    use crate::types::TyKind;
    let mut x = match u.tcx.tys.kind(t) {
        TyKind::Ptr(_, x) | TyKind::Ref(_, x, _) => *x,
        TyKind::Adt(nn, args, _) if u.prog.name(*nn) == "NonNull" => *u.tcx.tys.list(*args).first()?,
        _ => return None,
    };
    loop {
        match u.tcx.tys.kind(x) {
            TyKind::Array(y, _) | TyKind::Slice(y) => x = *y,
            TyKind::Adt(a, _, _) => return Some(*a),
            _ => return None,
        }
    }
}

/// Whether `t` is a raw pointer (or NonNull), a mutable view of bytes (`&mut [u8]`, `&mut [u32; 4]`),
/// or (`ints`) an address.
pub(super) fn pointer_like(u: &Unit, t: TyId, ints: bool) -> bool {
    use crate::types::TyKind;
    let int = |x: TyId| matches!(u.tcx.tys.kind(x), TyKind::Int(_));
    match u.tcx.tys.kind(t) {
        TyKind::Ptr(..) => true,
        TyKind::Adt(nn, ..) => u.prog.name(*nn) == "NonNull",
        TyKind::Ref(true, x, _) => matches!(u.tcx.tys.kind(*x), TyKind::Slice(y) | TyKind::Array(y, _) if int(*y)),
        TyKind::Int(_) => ints,
        _ => false,
    }
}

/// Live sessions (M10), for raw_written: the structs expression `e` of `body` reaches as other
/// bytes -- a pointer to one made a pointer of another type, an address or a byte view, or one
/// made from those: `as *mut u8`, `bytes.as_ptr() as *const T`, `.cast::<U>()`, `.byte_add(n)`,
/// `.addr()`, `transmute`, a method of one returning a pointer to bytes, a call taking a pointer
/// of one type and returning one of another (two references to structs are a field accessor's,
/// not this) -- and the structs an `asm!` operand points at. Code writing there keeps a value
/// where no type shows it; which code writes is not followed (a restart is cheap).
pub(super) fn converted(u: &Unit, body: &relax_types::typeck::Body, pf: &crate::parser::ParsedFile, e: crate::ast::ExprId, out: &mut Vec<DefId>) {
    use crate::ast::ExprKind;
    let ast = &pf.ast;
    let mut mark = |from: Option<DefId>, to: Option<DefId>| if from != to {
        for a in [from, to].into_iter().flatten() {
            if !out.contains(&a) { out.push(a); }
        }
    };
    let adt = |t: TyId| match u.tcx.tys.kind(t) { crate::types::TyKind::Adt(a, _, _) => Some(*a), _ => None };
    let pointerish = |t: TyId| pointer_like(u, t, false) || pointee_adt(u, t).is_some();
    match ast.expr(e).kind() {
        ExprKind::Cast(x, _) if body.has_expr(x) => {
            let (from, to) = (body.ty(x), body.ty(e));
            if pointer_like(u, from, true) && pointer_like(u, to, true) {
                mark(pointee_adt(u, from), pointee_adt(u, to));
            }
        }
        ExprKind::MethodCall(recv, row) if body.has_expr(recv) => {
            let (from, to) = (body.ty(recv), body.ty(e));
            if pointer_like(u, from, false) {
                if pointer_like(u, to, true) {
                    // (a byte offset keeps the type and moves off its fields)
                    let bytewise = matches!(pf.seg_text(ast.row(row).seg), "byte_add" | "byte_sub" | "byte_offset" | "wrapping_byte_add" | "wrapping_byte_sub" | "wrapping_byte_offset");
                    mark(pointee_adt(u, from), if bytewise { None } else { pointee_adt(u, to) });
                }
            } else if pointer_like(u, to, false) && pointee_adt(u, to).is_none() {
                // a value's or a reference's own bytes (a container's element pointer is no conversion)
                mark(pointee_adt(u, from).or_else(|| adt(from)), None);
            }
        }
        ExprKind::Call(f, args) => {
            let transmute = matches!(ast.expr(f).kind(), ExprKind::Path(p) if ast.segs(p.segs).last().is_some_and(|s| matches!(pf.seg_text(*s), "transmute" | "transmute_copy")));
            let to = body.ty(e);
            for &x in ast.list(args) {
                if !body.has_expr(x) {
                    continue;
                }
                let from = body.ty(x);
                if transmute {
                    mark(pointee_adt(u, from).or_else(|| adt(from)), pointee_adt(u, to).or_else(|| adt(to)));
                } else if (pointer_like(u, from, false) && pointerish(to)) || (pointerish(from) && pointer_like(u, to, false)) {
                    mark(pointee_adt(u, from), pointee_adt(u, to));
                }
            }
        }
        ExprKind::Mac(m) => {
            let m = *ast.row(m);
            if m.args == crate::ast::NO_MAC_ARGS {
                return;
            }
            let Some(asm) = ast.mac_arg(m.args).asm.get() else { return };
            for op in ast.list(asm.ops) {
                for x in [op.input.get(), op.output.get()].into_iter().flatten() {
                    if body.has_expr(x) {
                        mark(pointee_adt(u, body.ty(x)), None);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Whether `text` converts a pointer (`as *T`, `as usize`, `.cast()`, `.byte_add()`, `.addr()`,
/// `transmute`) or holds inline assembly: what `converted` reads, by its tokens.
pub(super) fn text_converts(text: &[&[u8]]) -> bool {
    text.windows(2).any(|w| w[0] == b"as" && matches!(w[1], b"*" | b"usize" | b"isize" | b"u64" | b"i64" | b"u128"))
        || text.iter().any(|t| matches!(*t, b"cast" | b"cast_mut" | b"cast_const" | b"byte_add" | b"byte_sub" | b"byte_offset" | b"wrapping_byte_add"
            | b"wrapping_byte_sub" | b"wrapping_byte_offset" | b"addr" | b"expose_provenance" | b"transmute" | b"transmute_copy" | b"asm"))
}

/// Live sessions (M10): whether code can write through a raw pointer, which takes an unsafe
/// context, or convert one (text_converts). Code is read by its text where the text is its code:
/// it says `unsafe` (or converts), or it invokes a macro_rules whose text does (by name, through
/// the macros that one invokes). Code a macro made (a derive's impl), and code invoking a
/// function-like proc macro, itself or through the macro_rules it invokes (an expansion that is
/// not text to read), is read parsed, with every expansion in it (parsed_raw_write).
pub(super) struct RawGate {
    pub(super) procs: Vec<Vec<u8>>,
    /// the macro_rules by name, made at the first lookup
    pub(super) macros: std::cell::OnceCell<std::collections::HashMap<Vec<u8>, Vec<DefId>>>,
    /// by macro name, each Ask's answer once known
    pub(super) memo: std::cell::RefCell<std::collections::HashMap<Vec<u8>, [Option<bool>; 3]>>,
}

/// What RawGate asks of a text: does it say `unsafe`, convert a pointer, invoke a proc macro.
#[derive(Clone, Copy)]
pub(super) enum Ask {
    Unsafe,
    Converts,
    Proc,
}

impl RawGate {
    pub(super) fn new() -> RawGate {
        let procs = crate::macro_reg::REG.with(|r| r.borrow().as_ref().map(|g| g.macros.iter().filter(|(_, e)| e.kind == crate::macro_reg::Kind::Bang).map(|(n, _)| n.as_bytes().to_vec()).collect()).unwrap_or_default());
        RawGate { procs, macros: Default::default(), memo: Default::default() }
    }

    /// The names `text` invokes as macros (`name!`).
    pub(super) fn invoked<'a, 't: 'a>(text: &'a [&'t [u8]]) -> impl Iterator<Item = &'t [u8]> + 'a {
        text.windows(2).filter(|w| w[1] == b"!" && w[0].first().is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')).map(|w| w[0])
    }

    /// Whether code `d`, whose text is `text`, is read parsed: a macro expansion made it, or it
    /// invokes a proc macro, itself or through a macro_rules.
    pub(super) fn read_parsed(&self, prog: &Program, d: DefId, text: &[&[u8]]) -> bool {
        let def = prog.def(d);
        let pf = &prog.files[def.file as usize];
        pf.ast.item(def.item).lo >= pf.src_len || self.text_has(prog, text, Ask::Proc)
    }

    /// Whether code `d`, whose text is `text`, can write through a raw pointer.
    pub(super) fn can_write_raw(&self, prog: &Program, d: DefId, text: &[&[u8]]) -> bool {
        if self.read_parsed(prog, d, text) { parsed_raw_write(prog, d) } else { self.text_has(prog, text, Ask::Unsafe) }
    }

    /// Whether `text` (code read as text, read_parsed) asks `ask`: by its own tokens or the
    /// macro_rules it invokes (a proc macro it invokes can do anything).
    pub(super) fn text_has(&self, prog: &Program, text: &[&[u8]], ask: Ask) -> bool {
        let own = match ask {
            Ask::Unsafe => text.iter().any(|t| *t == b"unsafe"),
            Ask::Converts => text_converts(text),
            Ask::Proc => false,
        };
        own || Self::invoked(text).any(|n| self.procs.iter().any(|p| p.as_slice() == n) || self.macro_has(prog, n, ask))
    }

    pub(super) fn macro_has(&self, prog: &Program, name: &[u8], ask: Ask) -> bool {
        if let Some(known) = self.memo.borrow().get(name).and_then(|m| m[ask as usize]) {
            return known;
        }
        // (a macro invoking itself: no until shown otherwise)
        self.memo.borrow_mut().entry(name.to_vec()).or_default()[ask as usize] = Some(false);
        let macros = self.macros.get_or_init(|| {
            let mut by_name: std::collections::HashMap<Vec<u8>, Vec<DefId>> = Default::default();
            for i in 0..prog.defs.len() {
                let d = DefId(i as u32);
                if prog.def(d).kind == DefKind::MacroRules {
                    by_name.entry(def_name(prog, d).into_bytes()).or_default().push(d);
                }
            }
            by_name
        });
        let found = macros.get(name).is_some_and(|defs| defs.iter().any(|&m| {
            let pf = &prog.files[prog.def(m).file as usize];
            let it = pf.ast.item(prog.def(m).item);
            self.text_has(prog, &toks(pf, it.lo, it.hi, &[]), ask)
        }));
        self.memo.borrow_mut().entry(name.to_vec()).or_default()[ask as usize] = Some(found);
        found
    }
}

/// Live sessions (M10): whether the parsed code of `d`, every macro expansion in it included, can
/// write in place through a raw pointer, as raw_written reads it but by shape alone: in an unsafe
/// context (an `unsafe` block, an `unsafe fn`), a raw or `&mut` borrow of, an assignment to, or a
/// method call on a place reached through a deref; inline assembly; or, with an unsafe context
/// anywhere in it, a pointer conversion (a cast to a pointer or an address, a method or call
/// text_converts names). Code that does not parse counts as one that can.
pub(super) fn parsed_raw_write(prog: &Program, d: DefId) -> bool {
    use crate::ast::{Ast, ExprId, ExprKind, ItemKind, Ty, UnOp};
    use relax_types::ast_visit::{walk_expr, Visitor};
    struct Find<'a> {
        pf: &'a crate::parser::ParsedFile,
        ast: &'a Ast,
        unsafe_depth: u32,
        saw_unsafe: bool,
        converts: bool,
        found: bool,
    }
    impl Find<'_> {
        fn converting(&self, kind: ExprKind) -> bool {
            let named = |n: &str| text_converts(&[n.as_bytes()]);
            match kind {
                ExprKind::Cast(_, t) => match *self.ast.ty(t) {
                    Ty::Ptr(..) => true,
                    Ty::Path(p) => self.ast.segs(p.segs).last().is_some_and(|s| matches!(self.pf.seg_text(*s), "usize" | "isize" | "u64" | "i64" | "u128")),
                    _ => false,
                },
                ExprKind::MethodCall(_, row) => named(self.pf.seg_text(self.ast.row(row).seg)),
                ExprKind::Call(f, _) => matches!(self.ast.expr(f).kind(), ExprKind::Path(p) if self.ast.segs(p.segs).last().is_some_and(|s| named(self.pf.seg_text(*s)))),
                _ => false,
            }
        }

        fn through_deref(&self, mut p: ExprId) -> bool {
            loop {
                match self.ast.expr(p).kind() {
                    ExprKind::Paren(x) | ExprKind::Index(x, _) | ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => p = x,
                    ExprKind::Unary(UnOp::Deref, _) => return true,
                    _ => return false,
                }
            }
        }
    }
    impl<'a> Visitor<'a> for Find<'a> {
        fn ast(&self) -> &'a Ast {
            self.ast
        }
        fn expr(&mut self, e: ExprId) {
            if self.found {
                return;
            }
            let kind = self.ast.expr(e).kind();
            if let ExprKind::Mac(m) = kind {
                let m = *self.ast.row(m);
                if m.args != crate::ast::NO_MAC_ARGS && self.ast.mac_arg(m.args).asm.is_some() {
                    self.found = true;
                    return;
                }
            }
            self.converts = self.converts || self.converting(kind);
            if self.unsafe_depth > 0 {
                self.saw_unsafe = true;
                let place = match kind {
                    ExprKind::AddrOf(raw, mutbl, p) if raw || mutbl => Some(p),
                    ExprKind::Assign(l, _) | ExprKind::AssignOp(_, l, _) => Some(l),
                    ExprKind::MethodCall(recv, _) => Some(recv),
                    _ => None,
                };
                if place.is_some_and(|p| self.through_deref(p)) {
                    self.found = true;
                    return;
                }
            }
            let inner = matches!(kind, ExprKind::Unsafe(_)) as u32;
            self.unsafe_depth += inner;
            walk_expr(self, e);
            self.unsafe_depth -= inner;
        }
    }
    let def = prog.def(d);
    let pf = &prog.files[def.file as usize];
    let ast = &pf.ast;
    let mut f = Find { pf, ast, unsafe_depth: 0, saw_unsafe: false, converts: false, found: false };
    match ast.item(def.item).kind {
        ItemKind::Fn(sig, ..) => {
            f.unsafe_depth = ast.fn_sig(sig).unsafe_ as u32;
            match prog.fn_body(def.file, def.item) {
                Ok(Some(b)) => f.block(b),
                Ok(None) => {}
                Err(_) => return true,
            }
        }
        ItemKind::Const(..) | ItemKind::Static(..) => match prog.const_body(def.file, def.item) {
            Ok(Some(e)) => f.expr(e),
            Ok(None) => {}
            Err(_) => return true,
        },
        _ => return true,
    }
    f.found || (f.saw_unsafe && f.converts)
}

/// Live sessions: of the types `need` (taking their new layout), one whose fields code
/// writes in place through a raw pointer (raw_written), with that code and whether it reaches
/// the struct's bytes as other data (its own, or a holder's: Reach). The program is read, not its
/// compiled code: a builder compiled only after the edit counts. So does `replaced` (the earlier
/// versions of what the edit replaces: code that may still be running). Code that can do it is
/// type-checked: its text names one of the struct's fields (or a macro_rules that can) and can
/// write through a raw pointer, or it converts a pointer (text_converts) in an unsafe context and
/// names a way to one of the structs (Reach), or (code a macro made, code invoking a proc macro)
/// its parsed code has the shape of such a write or conversion (RawGate).
pub(super) fn raw_builder(u: &Unit, need: &[DefId], replaced: &[(DefId, DefId, bool)]) -> Option<(DefId, DefId, bool)> {
    if let Some(&found) = replaced.iter().find(|(s, _, _)| need.contains(s)) {
        return Some(found);
    }
    let prog = &u.prog;
    let gate = RawGate::new();
    // one pass for all of them: the crates seeing any, the names of all their fields
    let visible = prog.crates_seeing_files(need.iter().map(|&s| prog.def(s).file));
    let mut fields: Vec<&[u8]> = Vec::new();
    for &s in need {
        let Some(adt) = u.tcx.adts.get(&s) else { continue };
        fields.extend(adt.variants.iter().flat_map(|v| v.fields.iter().map(|f| prog.syms.str(f.name).as_bytes())));
    }
    let names = through_macros(prog, &visible, &fields);
    let names: Vec<&[u8]> = names.iter().map(|n| n.as_slice()).collect();
    // made once code converting a pointer needs it
    let reach_once = std::cell::OnceCell::new();
    let reach = || reach_once.get_or_init(|| Reach::new(prog, &visible, need));
    // the struct of `need` whose bytes code reaching `conv` as other data reaches
    let reached = |conv: &[DefId]| conv.iter().find_map(|&c| if need.contains(&c) { Some(c) } else { reach().holds(c) });
    for &(s, by, conv) in replaced {
        if let Some(n) = conv.then(|| reached(&[s])).flatten() {
            return Some((n, by, true));
        }
    }
    let mut converting: Vec<(DefId, Vec<&[u8]>)> = Vec::new();
    let check = |d: DefId| -> Option<(DefId, DefId, bool)> {
        let (mut written, mut conv) = (Vec::new(), Vec::new());
        raw_written(u, d, &mut written, &mut conv);
        if let Some(&s) = written.iter().find(|w| need.contains(w)) {
            return Some((s, d, false));
        }
        reached(&conv).map(|s| (s, d, true))
    };
    for i in 0..prog.defs.len() {
        let d = DefId(i as u32);
        let def = prog.def(d);
        if !visible.get(def.krate as usize).copied().unwrap_or(false) || !matches!(def.kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::AssocConst | DefKind::Static) {
            continue;
        }
        let pf = &prog.files[def.file as usize];
        let it = pf.ast.item(def.item);
        let text = toks(pf, it.lo, it.hi, &[]);
        // code a macro made, or code invoking a proc macro, may name the fields where its text does
        // not
        let can = if gate.read_parsed(prog, d, &text) {
            parsed_raw_write(prog, d)
        } else if text.iter().any(|t| names.contains(t)) {
            gate.text_has(prog, &text, Ask::Unsafe)
        } else {
            // code converting a pointer, naming none of the fields: checked after the rest, when it
            // names a way to one of the structs (`unsafe` asked first: the rarer one)
            if gate.text_has(prog, &text, Ask::Unsafe) && gate.text_has(prog, &text, Ask::Converts) {
                converting.push((d, text));
            }
            continue;
        };
        if !can {
            continue;
        }
        if let Some(found) = check(d) {
            return Some(found);
        }
    }
    for (d, text) in converting {
        if reach().named_by(d, &text) {
            if let Some(found) = check(d) {
                return Some(found);
            }
        }
    }
    None
}

/// Live sessions (M10), for raw_builder: how code reaches the structs `need`, read as text (by
/// name, as far as code asks). A type holds one when its text names one or a type holding one
/// (a field's type, through aliases): code viewing a holder's bytes views that one's. Code gets a
/// value of one by a name of such a type, of a field whose type names one, of a fn, static or
/// const whose signature (or type) names one, or of a macro_rules whose text names any of these,
/// or by `self` in an impl of one. Code naming none of them gets such a value only through
/// generic code, whose pointers raw_written does not read anyway.
pub(super) struct Reach<'p> {
    pub(super) prog: &'p Program,
    pub(super) need: &'p [DefId],
    /// the defs of the crates seeing the structs, by name
    pub(super) by_name: std::collections::HashMap<&'p [u8], Vec<DefId>>,
    /// by name: the struct of `need` a type of that name holds, a name gets a value of
    pub(super) types: std::cell::RefCell<std::collections::HashMap<&'p [u8], Option<DefId>>>,
    pub(super) names: std::cell::RefCell<std::collections::HashMap<&'p [u8], Option<DefId>>>,
}

impl<'p> Reach<'p> {
    pub(super) fn new(prog: &'p Program, visible: &[bool], need: &'p [DefId]) -> Reach<'p> {
        let mut by_name: std::collections::HashMap<&'p [u8], Vec<DefId>> = Default::default();
        for i in 0..prog.defs.len() {
            let d = DefId(i as u32);
            let def = prog.def(d);
            if visible.get(def.krate as usize).copied().unwrap_or(false) {
                by_name.entry(prog.syms.str(def.name).as_bytes()).or_default().push(d);
            }
        }
        Reach { prog, need, by_name, types: Default::default(), names: Default::default() }
    }

    pub(super) fn text(&self, d: DefId) -> (&'p crate::parser::ParsedFile, u32, u32) {
        let def = self.prog.def(d);
        let pf = &self.prog.files[def.file as usize];
        let it = pf.ast.item(def.item);
        (pf, it.lo, it.hi)
    }

    /// The struct of `need` a type named `name` holds (or is).
    pub(super) fn ty(&self, name: &'p [u8]) -> Option<DefId> {
        if let Some(&known) = self.types.borrow().get(name) {
            return known;
        }
        // (a type holding itself: no until shown otherwise)
        self.types.borrow_mut().insert(name, None);
        let found = self.need.iter().copied().find(|&s| self.prog.syms.str(self.prog.def(s).name).as_bytes() == name).or_else(|| {
            self.by_name.get(name)?.iter().filter(|&&d| matches!(self.prog.def(d).kind, DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::TypeAlias)).find_map(|&d| {
                let (pf, lo, hi) = self.text(d);
                toks(pf, lo, hi, &[]).into_iter().find_map(|t| self.ty(t))
            })
        });
        self.types.borrow_mut().insert(name, found);
        found
    }

    /// The struct of `need` code naming `name` can get a value of.
    pub(super) fn name(&self, name: &'p [u8]) -> Option<DefId> {
        if let Some(&known) = self.names.borrow().get(name) {
            return known;
        }
        self.names.borrow_mut().insert(name, None);
        let found = self.ty(name).or_else(|| self.by_name.get(name)?.iter().find_map(|&d| {
            let sig = match self.prog.def(d).kind {
                DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn => true,
                DefKind::Field | DefKind::Static | DefKind::Const | DefKind::AssocConst | DefKind::ForeignStatic | DefKind::MacroRules => false,
                _ => return None,
            };
            let (pf, lo, hi) = self.text(d);
            match self.prog.def(d).kind {
                DefKind::Field => match struct_fields(pf, pf.ast.item(self.prog.def(d).item)).into_iter().find(|(f, _)| *f == name) {
                    Some((_, ty)) => ty.into_iter().find_map(|t| self.ty(t)),
                    // (a variant's or a union's: its item's text)
                    None => toks(pf, lo, hi, &[]).into_iter().find_map(|t| self.ty(t)),
                },
                DefKind::MacroRules => toks(pf, lo, hi, &[]).into_iter().find_map(|t| self.name(t)),
                _ => head_toks(pf, lo, hi, sig).into_iter().find_map(|t| self.ty(t)),
            }
        }));
        self.names.borrow_mut().insert(name, found);
        found
    }

    /// The struct of `need` type `d` holds (or is).
    pub(super) fn holds(&self, d: DefId) -> Option<DefId> {
        if self.need.contains(&d) {
            return Some(d);
        }
        let name = self.prog.syms.str(self.prog.def(d).name).as_bytes();
        self.by_name.get(name).is_some_and(|ds| ds.contains(&d)).then(|| self.ty(name)).flatten()
    }

    /// Whether code `d`, whose text is `text`, names a way to one of the structs.
    pub(super) fn named_by(&self, d: DefId, text: &[&'p [u8]]) -> bool {
        if text.iter().any(|t| self.name(*t).is_some()) {
            return true;
        }
        // `self` in an impl of one
        let def = self.prog.def(d);
        def.parent != crate::program::NO_DEF && self.prog.def(def.parent).kind == DefKind::Impl && text.iter().any(|t| *t == b"self" || *t == b"Self") && {
            let (pf, lo, hi) = self.text(def.parent);
            head_toks(pf, lo, hi, true).into_iter().any(|t| self.ty(t).is_some())
        }
    }
}
