//! Built-in macros, panics and formatting.

use super::*;

impl<'a> Lcx<'a> {
    // ------------------------------------------------------------ macros

    pub(super) fn lower_mac(&mut self, e: ExprId, m: &MacCall, t: TyId) -> Val {
        let ast = self.ast();
        let name = match ast.segs(m.path.segs).last() {
            Some(s) => self.ident_text(ast.seg_name(*s)),
            None => "",
        };
        if name == "cfg" {
            // evaluated against the crate's cfg at compile time
            let prog = &self.u.prog;
            let krate = prog.file_crate[self.b.file as usize];
            let on = crate::cfg::eval_tokens(prog.src(self.b.file), m.toks.lo as usize, m.toks.hi as usize, &prog.crates[krate as usize].cfg);
            return Val::L(SmallVRegs::single(self.iconst(on as i64)));
        }
        if m.args == NO_MAC_ARGS {
            return self.unit();
        }
        let margs = ast.mac_arg(m.args);
        let mexprs = ast.list(margs.exprs);
        match name {
            // assembled unless `--no-asm` (typeck reports the block then)
            "asm" => self.lower_asm(margs),
            "assert" => {
                let c = mexprs[0];
                let ok = self.f.block();
                let bad = self.f.block();
                self.lower_cond(c, ok, bad);
                self.switch(bad);
                if mexprs.len() > 1 {
                    self.lower_fmt(e, &mexprs[1..]);
                } else {
                    let (lo, hi) = ast.expr_span(c);
                    let msg = format!("assertion failed: {}", self.src_text(lo, hi));
                    self.fmt_lit(&msg);
                }
                self.panic_here("");
                self.switch(ok);
                self.unit()
            }
            "debug_assert" | "debug_assert_eq" | "debug_assert_ne" | "debug_assert_matches" => self.unit(),
            "assert_eq" | "assert_ne" => {
                let a = mexprs[0];
                let b2 = mexprs[1];
                let at = self.body_ty(a);
                let av = self.lower_expr(a);
                let bv = self.lower_expr(b2);
                // compare through references
                let (av2, bv2, ct) = self.deref_for_cmp(av.clone(), bv.clone(), at);
                let c = self.eq_vals(av2.clone(), bv2.clone(), ct);
                let ok = self.f.block();
                let bad = self.f.block();
                if name == "assert_eq" {
                    self.term(Term::Branch(c, ok, bad));
                } else {
                    self.term(Term::Branch(c, bad, ok));
                }
                self.switch(bad);
                let op = if name == "assert_eq" { "==" } else { "!=" };
                self.fmt_lit(&format!("assertion `left {} right` failed", op));
                if mexprs.len() > 2 {
                    self.fmt_lit(": ");
                    self.lower_fmt(e, &mexprs[2..]);
                }
                self.fmt_lit("\n  left: ");
                self.fmt_value(av2, ct, b'?');
                self.fmt_lit("\n right: ");
                self.fmt_value(bv2, ct, b'?');
                self.panic_here("");
                self.switch(ok);
                self.unit()
            }
            "print" | "println" | "eprint" | "eprintln" => {
                self.lower_fmt(e, mexprs);
                if name.ends_with("ln") {
                    self.fmt_lit("\n");
                }
                let stream = if name.starts_with('e') { 2 } else { 1 };
                let s = self.iconst(stream);
                let rt = self.u.rs.fmt_print;
                let call = self.f.ops.call(Callee::Host(rt), [s], []);
                self.emit(call);
                self.unit()
            }
            "panic" | "unreachable" | "todo" | "unimplemented" => {
                let prefix = match name {
                    "unreachable" => "internal error: entered unreachable code",
                    "todo" => "not yet implemented",
                    "unimplemented" => "not implemented",
                    _ => "",
                };
                if !prefix.is_empty() {
                    self.fmt_lit(prefix);
                    if !mexprs.is_empty() {
                        self.fmt_lit(": ");
                    }
                }
                self.lower_fmt(e, mexprs);
                if name == "panic" && mexprs.is_empty() {
                    self.fmt_lit("explicit panic");
                }
                self.panic_here("");
                self.dead();
                self.unit()
            }
            "assert_matches" => {
                // rustc core panicking::assert_matches_failed: the value in Debug and the
                // pattern's source text
                let (place, xt, ok, bad) = self.lower_macro_match(mexprs[0], margs.pat.get(), margs.guard.get());
                self.switch(bad);
                let v = self.read_place(&place, xt);
                // the pattern's tokens: after the first top-level comma up to its `if` / comma
                let u = self.u;
                let src = u.prog.src(self.b.file);
                let mut depth = 0;
                let mut start = None;
                let mut end = m.toks.hi as usize;
                let mut i = m.toks.lo as usize;
                while i < m.toks.hi as usize {
                    match src.tok(i).kind {
                        crate::lexer::T::OpenParen | crate::lexer::T::OpenBracket | crate::lexer::T::OpenBrace => depth += 1,
                        crate::lexer::T::CloseParen | crate::lexer::T::CloseBracket | crate::lexer::T::CloseBrace => depth -= 1,
                        crate::lexer::T::Comma if depth == 0 => {
                            if start.is_none() {
                                start = Some(i + 1);
                            } else {
                                end = i;
                                break;
                            }
                        }
                        crate::lexer::T::KwIf if depth == 0 && start.is_some() => {
                            end = i;
                            break;
                        }
                        _ => {}
                    }
                    i += 1;
                }
                let pat_text = match start {
                    Some(s) if s < end => self.src_text(src.tok(s).lo, src.tok(end - 1).hi).into_owned(),
                    _ => String::new(),
                };
                self.fmt_lit("assertion `left matches right` failed");
                if mexprs.len() > 1 {
                    self.fmt_lit(": ");
                    self.lower_fmt(e, &mexprs[1..]);
                }
                self.fmt_lit("\n  left: ");
                self.fmt_value(v, xt, b'?');
                self.fmt_lit(&format!("\n right: {}", pat_text));
                self.panic_here("");
                self.switch(ok);
                self.unit()
            }
            "matches" => {
                let (_, _, ok, fail) = self.lower_macro_match(mexprs[0], margs.pat.get(), margs.guard.get());
                let res = self.f.vreg(Cls::I);
                let join = self.f.block();
                self.switch(ok);
                self.emit(Inst::Iconst(res, 1));
                self.goto(join);
                self.switch(fail);
                self.emit(Inst::Iconst(res, 0));
                self.goto(join);
                self.switch(join);
                let _ = t;
                Val::L(SmallVRegs::single(res))
            }
            _ => self.unit(),
        }
    }

    pub(super) fn deref_for_cmp(&mut self, a: Val, b: Val, t: TyId) -> (Val, Val, TyId) {
        let mut a = a;
        let mut b = b;
        let mut t = t;
        while let TyKind::Ref(_, inner, _) = self.kind(t) {
            if self.unsized_ty(inner) {
                break;
            }
            let pa = self.to_leaves(a, t);
            let pb = self.to_leaves(b, t);
            a = self.read_place(&Place::Mem(pa[0], 0), inner);
            b = self.read_place(&Place::Mem(pb[0], 0), inner);
            t = inner;
        }
        (a, b, t)
    }

    pub(super) fn panic_here(&mut self, msg: &str) {
        let site = self.u.site_sym(self.b.file, self.pos, msg);
        let s = self.sym_val(site);
        let rt = self.u.rs.panic_site;
        let call = self.f.ops.call(Callee::Host(rt), [s], []);
        self.emit(call);
        self.term(Term::Unreachable);
    }

    pub(super) fn fmt_lit(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        // a literal piece: one copy per content, as every str literal
        let addr = self.u.lit_data(s.as_bytes());
        let addr = self.u.data_sym(addr);
        let p = self.f.vreg(Cls::I);
        self.emit(Inst::Addr(p, addr));
        let l = self.iconst(s.len() as i64);
        let z = self.iconst(0);
        let rt = self.u.rs.fmt_str;
        let call = self.f.ops.call(Callee::Host(rt), [p, l, z], []);
        self.emit(call);
    }

    /// Appends a formatted value to the runtime's format buffer.
    pub(super) fn fmt_value_spec(&mut self, v: Val, t: TyId, spec: u64) {
        let mut v = v;
        let mut t = t;
        // format through references
        while let TyKind::Ref(_, inner, _) = self.kind(t) {
            if matches!(self.kind_ref(inner), TyKind::Str) {
                break;
            }
            let p = self.to_leaves(v, t);
            v = self.read_place(&Place::Mem(p[0], 0), inner);
            t = inner;
        }
        let sp = self.iconst(spec as i64);
        match self.kind(t) {
            TyKind::Int(_) | TyKind::Bool | TyKind::Char => {
                let it = self.int_ty(t);
                let r = self.to_leaves(v, t);
                let kind = match self.kind(t) {
                    TyKind::Bool => 3,
                    TyKind::Char => 4,
                    _ => {
                        if it.signed {
                            1
                        } else {
                            2
                        }
                    }
                };
                let k = self.iconst(kind | ((it.bits as i64) << 8));
                let rt = self.u.rs.fmt_int;
                let call = self.f.ops.call(Callee::Host(rt), [r[0], k, sp], []);
                self.emit(call);
            }
            TyKind::Float(_) => {
                let f64_ = self.is_f64(t);
                let r = self.to_leaves(v, t);
                let x = if f64_ {
                    r[0]
                } else {
                    let d = self.f.vreg(Cls::F64);
                    self.emit(Inst::Conv(Conv::F32ToF64, d, r[0]));
                    d
                };
                let k = self.iconst(if f64_ { 1 } else { 0 });
                let rt = self.u.rs.fmt_float;
                let call = self.f.ops.call(Callee::Host(rt), [x, k, sp], []);
                self.emit(call);
            }
            TyKind::Ref(_, inner, _) if matches!(self.kind_ref(inner), TyKind::Str) => {
                let r = self.to_leaves(v, t);
                let rt = self.u.rs.fmt_str;
                let call = self.f.ops.call(Callee::Host(rt), [r[0], r[1], sp], []);
                self.emit(call);
            }
            _ => {
                let s = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                self.err(self.pos, format!("cannot format a value of type `{}` yet", s));
            }
        }
    }

    pub(super) fn fmt_value(&mut self, v: Val, t: TyId, ty_char: u8) {
        let spec = FmtSpec { ty: ty_char, ..FmtSpec::default() }.pack();
        self.fmt_value_spec(v, t, spec);
    }

    pub(super) fn lower_fmt(&mut self, e: ExprId, exprs: &[ExprId]) {
        if exprs.is_empty() {
            return;
        }
        let ast = self.ast();
        let fe = ast.expr(exprs[0]);
        let text = self.src_text(fe.lo, ast.expr_hi(exprs[0]));
        if !matches!(fe.kind(), ExprKind::Lit(LitKind::Str) | ExprKind::Lit(LitKind::RawStr)) {
            // panic!(value) with a non-literal (2018 style): format it with Display
            let t = self.body_ty(exprs[0]);
            let v = self.lower_expr(exprs[0]);
            self.fmt_value(v, t, 0);
            return;
        }
        let s = unescape_str(&text);
        let pieces = parse_fmt(&s);
        // evaluate positional args once, in order
        let mut argv = Vec::new();
        for x in &exprs[1..] {
            let t = self.body_ty(*x);
            argv.push((self.lower_expr(*x), t));
        }
        let mut next = 0usize;
        for p in pieces {
            match p {
                FmtPiece::Lit(l) => self.fmt_lit(&l),
                FmtPiece::Arg { index, named, spec } => {
                    let (v, t) = match (index, named) {
                        (_, Some(n)) => {
                            let sy = self.u.prog.syms.get(&n).unwrap_or(u32::MAX);
                            match self.b.fmt_named.get(&(e.0, sy)).copied() {
                                Some(Res::Local(li)) => {
                                    let pl = self.local_place(li);
                                    let lt = self.monomorphize(self.b.locals[li as usize].ty);
                                    (self.read_place(&pl, lt), lt)
                                }
                                Some(Res::Def(d)) => {
                                    let ct = self.u.tcx.const_ty(&self.u.prog, d).unwrap_or(self.u.tcx.tys.error);
                                    (self.const_val(d, Vec::new(), ct), ct)
                                }
                                Some(Res::ConstParam(i)) => match self.const_param_value(i) {
                                    Some(vt) => vt,
                                    None => continue,
                                },
                                _ => continue,
                            }
                        }
                        (Some(i), None) => match argv.get(i) {
                            Some(x) => x.clone(),
                            None => continue,
                        },
                        (None, None) => {
                            let x = argv.get(next).cloned();
                            next += 1;
                            match x {
                                Some(x) => x,
                                None => continue,
                            }
                        }
                    };
                    self.fmt_value_spec(v, t, spec.pack());
                }
            }
        }
    }
}
