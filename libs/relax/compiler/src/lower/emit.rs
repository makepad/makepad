//! Instruction emission, unwinding pads, constants, layout queries and stack slots.

use super::*;

impl<'a> Lcx<'a> {
    /// The overflow checks code that inherits them has (rustc's `#[rustc_inherit_overflow_checks]`,
    /// `intrinsics::overflow_checks`): in a std crate the program's, which std is compiled for
    /// (relax_overflow_checks, lib.rs std_cfg); in another crate its own profile's (KNOWN_GAPS 16:
    /// rustc's are the instantiating crate's).
    pub(super) fn inherited_checks(&self) -> bool {
        self.u.prog.file_crate.get(self.b.file as usize).and_then(|&k| self.u.prog.crates.get(k as usize)).is_some_and(|c| c.cfg.holds("relax_overflow_checks") || c.cfg.holds("overflow_checks"))
    }

    pub(super) fn ast(&self) -> &'a Ast {
        // the program outlives the lowering context; the AST is never mutated during lowering
        let p: *const Ast = &self.u.prog.files[self.b.file as usize].ast;
        unsafe { &*p }
    }

    pub(super) fn src_text(&self, lo: u32, hi: u32) -> std::borrow::Cow<'a, str> {
        String::from_utf8_lossy(self.u.prog.files[self.b.file as usize].bytes(lo, hi))
    }

    // ------------------------------------------------------------ emission

    pub(super) fn web_helper(&self, module: &str, name: &str) -> Callee {
        let def = self.u.core_path(&[module, name]).expect("web std lowering helper");
        Callee::Fn(self.u.fn_id(FnKey::Inst(def, Vec::new())))
    }

    pub(super) fn emit(&mut self, i: Inst) {
        // Web runtime helpers are program code, before capture and native tracing.
        // Keeping this at RIR construction also covers compiler-generated checks.
        let i = if self.u.web_target {
            match i {
                Inst::Call(Callee::Host(s), mut args, rets) => {
                    let name = match self.u.syms.kind(s.id) { Some(crate::syms::SymKind::Rt(n)) => n, _ => "" };
                    match name {
                        "str_eq" | "divrem128" | "wide_f32" | "wide_f64" => Inst::Call(self.web_helper("web_runtime", name), args, rets),
                        "fmod" | "fmodf" => Inst::Call(self.web_helper("libm", name), args, rets),
                        "panic_site" | "panic_bounds" => {
                            let site_reg = args.pop().expect("panic site argument");
                            let site_id = self.f.blocks.iter().flat_map(|b| &b.insts).find_map(|i| match i {
                                Inst::Addr(r, s) if *r == site_reg => match self.u.syms.kind(s.id) { Some(crate::syms::SymKind::Site(n)) => Some(n), _ => None },
                                _ => None,
                            }).expect("web panic site must be a compile-time site");
                            let (file, pos, msg) = {
                                let sites = self.u.sites.lock().unwrap_or_else(|e| e.into_inner());
                                let site = &sites[site_id as usize];
                                (site.file, site.pos, site.msg.clone())
                            };
                            let (line, col) = self.u.prog.files[file as usize].location(pos);
                            if name == "panic_site" {
                                let sym = self.u.lit_sym(msg.as_bytes());
                                args.push(self.sym_val(sym));
                                args.push(self.iconst(msg.len() as i64));
                            }
                            let mut file = self.u.prog.file_paths[file as usize].as_bytes().to_vec();
                            file.push(0);
                            let sym = self.u.lit_sym(&file);
                            args.push(self.sym_val(sym));
                            args.push(self.iconst(file.len() as i64));
                            args.push(self.iconst(line as i64));
                            args.push(self.iconst(col as i64));
                            Inst::Call(self.web_helper("web_runtime", name), args, rets)
                        }
                        _ => Inst::Call(Callee::Host(s), args, rets),
                    }
                }
                i => i,
            }
        } else if self.u.aot_target {
            match i {
                Inst::Call(Callee::Host(s), mut args, rets) => {
                    let name = match self.u.syms.kind(s.id) { Some(crate::syms::SymKind::Rt(n)) => n, _ => "" };
                    match name {
                        "divrem128" | "str_eq" => {
                            let helper = if name == "divrem128" { "__relax_divrem128" } else { "__relax_str_eq" };
                            if let Some(def) = self.u.aot_builtins_fn(helper) {
                                Inst::Call(Callee::Fn(self.u.fn_id(FnKey::Inst(def, Vec::new()))), args, rets)
                            } else {
                                Inst::Call(Callee::Host(s), args, rets)
                            }
                        }
                        "panic_site" | "panic_bounds" => {
                            let site_reg = args.pop().expect("panic site argument");
                            let mut site_id = None;
                            for blk in &mut self.f.blocks {
                                for inst in &mut blk.insts {
                                    if let Inst::Addr(r, sym) = *inst {
                                        if r == site_reg {
                                            if let Some(crate::syms::SymKind::Site(n)) = self.u.syms.kind(sym.id) {
                                                site_id = Some(n);
                                                // Neutralize SymKind::Site so zero host panic-site symbols survive into RIR.
                                                *inst = Inst::Iconst(r, 0);
                                                break;
                                            }
                                        }
                                    }
                                }
                                if site_id.is_some() { break; }
                            }
                            let site_id = site_id.expect("AOT panic site must be a compile-time site");
                            let (file, pos, msg) = {
                                let sites = self.u.sites.lock().unwrap_or_else(|e| e.into_inner());
                                let site = &sites[site_id as usize];
                                (site.file, site.pos, site.msg.clone())
                            };
                            let (line, col) = self.u.prog.files[file as usize].location(pos);
                            let file_path = self.u.prog.file_paths[file as usize].clone();
                            let loc_sym = crate::lower::glue::location_const(self.u, &file_path, line as u32, col as u32);
                            let loc_reg = self.sym_val(loc_sym);
                            if name == "panic_site" {
                                let msg_sym = self.u.lit_sym(msg.as_bytes());
                                args.push(self.sym_val(msg_sym));
                                args.push(self.iconst(msg.len() as i64));
                                args.push(loc_reg);
                                let def = self.u.core_path(&["panicking", "panic_str"]).expect("core::panicking::panic_str");
                                Inst::Call(Callee::Fn(self.u.fn_id(FnKey::Inst(def, Vec::new()))), args, rets)
                            } else {
                                args.push(loc_reg);
                                let def = self.u.core_path(&["panicking", "panic_bounds"]).expect("core::panicking::panic_bounds");
                                Inst::Call(Callee::Fn(self.u.fn_id(FnKey::Inst(def, Vec::new()))), args, rets)
                            }
                        }
                        _ => Inst::Call(Callee::Host(s), args, rets),
                    }
                }
                i => i,
            }
        } else { i };
        // a call that may unwind while something needs dropping: an Invoke whose unwind edge
        // runs the drops (rustc MIR: the call terminator's `unwind: Cleanup(bb)`)
        let pad = match &i {
            Inst::Call(c, _, _) if self.nounwind == 0 && self.dead_blk != Some(self.cur) && self.may_unwind(c) => match self.pad_fixed {
                Some(p) => p,
                None if self.cleanup_needed() => Some(self.cleanup_pad()),
                None => None,
            },
            _ => None,
        };
        let b = &mut self.f.blocks[self.cur as usize];
        self.f.used_features |= i.ir_features();
        b.insts.push(i);
        b.pos.push(((self.b.file as u64) << 32) | self.pos as u64);
        if let Some(pad) = pad {
            let next = self.f.block();
            self.term(Term::Invoke(next, pad));
            self.switch(next);
        }
    }

    /// Calls that can start or pass on unwinding: Relax code and the panic entries.
    pub(super) fn may_unwind(&self, c: &Callee) -> bool {
        match c {
            // every Relax callee may unwind here: whether one was compiled (and found nounwind)
            // before this body is lowered depends on build order; the optimiser demotes the
            // invokes of the build's inline candidates found nounwind (opt::demote_invokes)
            Callee::Part(_) | Callee::Fn(_) => true,
            Callee::Indirect(_) => true,
            Callee::CFn(_, s) | Callee::CIndirect(_, s) => s.unwinds,
            Callee::Host(a) => *a == self.u.rs.panic_site || *a == self.u.rs.panic_bounds || *a == self.u.rs.panic_impl,
            _ => false,
        }
    }

    /// Whether unwinding from here has anything to drop.
    pub(super) fn cleanup_needed(&self) -> bool {
        if !self.unwind_on() {
            return false;
        }
        !self.stmt_temps.is_empty() || !self.scope_locals.is_empty() || !self.scope_temps.is_empty()
    }

    /// The cleanup pad for the current drop state: the drops an early return would run
    /// (exit_actions(0, 0), by the runtime drop flags), then Resume. Pads are chains of one
    /// block per drop that end in the shared Resume block, shared by suffix as rustc's drop
    /// trees are: the call sites of one scope differ only in their innermost drops.
    pub(super) fn cleanup_pad(&mut self) -> u32 {
        let h = self.drop_state_hash();
        if let Some((lh, p)) = self.last_pad {
            if lh == h {
                return p;
            }
        }
        let acts = self.exit_actions(0, 0);
        let p = self.pad_for(&acts);
        self.last_pad = Some((h, p));
        p
    }

    /// A hash of everything exit_actions(0, 0) and the pad's code depend on.
    pub(super) fn drop_state_hash(&self) -> u64 {
        use std::hash::Hasher;
        let mut h = crate::fxhash::FxHasher::default();
        let temp = |h: &mut crate::fxhash::FxHasher, x: &(VReg, TyId, Option<VReg>)| {
            h.write_u32(x.0 .0);
            h.write_u32(x.1 .0);
            h.write_u32(x.2.map_or(u32::MAX, |f| f.0));
            if let Some(es) = x.2.and_then(|f| self.temp_moved.get(&f.0)) {
                h.write_usize(es.len());
            }
        };
        for i in 0..self.scope_marks.len() {
            h.write_usize(0x5c09e);
            h.write_usize(self.scope_marks[i].stmt);
            h.write_usize(self.scope_marks[i].tail.unwrap_or(usize::MAX));
            for &li in &self.scope_locals[self.scope_local_range(i)] {
                h.write_u32(li);
                h.write_u32(self.scratch.drop_flags[li as usize].map_or(u32::MAX, |f| f.0));
                match &self.scratch.locals[li as usize] {
                    Some(LocalSt::Slot(a)) => h.write_u32(a.0),
                    Some(LocalSt::Regs(r)) => {
                        h.write_usize(r.len() | 0x8000_0000);
                        for v in r {
                            h.write_u32(v.0);
                        }
                    }
                    None => h.write_u32(u32::MAX - 1),
                }
                if let Some(es) = self.field_moved.get(&li) {
                    h.write_usize(es.len());
                }
            }
            let range = self.scope_temp_range(i);
            for x in &self.scope_temps[range.clone()] {
                temp(&mut h, x);
            }
            for &p in &self.scope_temp_pos[range] {
                h.write_usize(p);
            }
        }
        h.write_usize(0x7e3b);
        for x in &self.stmt_temps {
            temp(&mut h, x);
        }
        h.finish()
    }

    /// The pad that runs the drops `acts` (in order), then Resume.
    pub(super) fn pad_for(&mut self, acts: &[DropAct]) -> u32 {
        let (cur, dead, pos) = (self.cur, self.dead_blk, self.pos);
        let fixed = self.pad_fixed.take();
        let was_building = std::mem::replace(&mut self.building_pad, true);
        self.dead_blk = None;
        self.nounwind += 1;
        let mut next = match self.pad_cache.get(&Vec::new()) {
            Some(&b) => b,
            None => {
                let b = self.f.block();
                self.switch(b);
                self.term(Term::Resume);
                self.pad_cache.insert(Vec::new(), b);
                b
            }
        };
        for a in acts.iter().rev() {
            let mut key = self.drop_act_key(a);
            key.push(0x7000_0000_0000_0000 | next as u64);
            next = match self.pad_cache.get(&key) {
                Some(&b) => b,
                None => {
                    let b = self.f.block();
                    self.switch(b);
                    self.emit_drop_act(a);
                    self.goto(next);
                    self.pad_cache.insert(key, b);
                    b
                }
            };
        }
        self.nounwind -= 1;
        self.cur = cur;
        self.dead_blk = dead;
        self.pos = pos;
        self.pad_fixed = fixed;
        self.building_pad = was_building;
        next
    }

    /// Runs the drops `seq` on the current path. A drop that panics unwinds into the drops
    /// after it and then the cleanup of everything still live (rustc drop elaboration: a
    /// drop's unwind edge goes to the next drop), never into itself.
    pub(super) fn emit_drop_seq(&mut self, seq: Vec<DropAct>) {
        if self.dead_blk == Some(self.cur) || seq.is_empty() {
            return;
        }
        if !self.unwind_on() || self.nounwind > 0 {
            for a in &seq {
                self.emit_drop_act(a);
            }
            return;
        }
        let outer: Vec<DropAct> = self.exit_actions(0, 0).into_iter().filter(|a| !seq.contains(a)).collect();
        let saved = self.pad_fixed.take();
        for k in 0..seq.len() {
            let mut rest: Vec<DropAct> = seq[k + 1..].to_vec();
            rest.extend(outer.iter().cloned());
            let pad = if rest.is_empty() { None } else { Some(self.pad_for(&rest)) };
            self.pad_fixed = Some(pad);
            self.emit_drop_act(&seq[k]);
        }
        self.pad_fixed = saved;
    }

    pub(super) fn term(&mut self, t: Term) {
        let b = &mut self.f.blocks[self.cur as usize];
        self.f.used_features |= t.ir_features();
        b.term = t;
        b.term_pos = ((self.b.file as u64) << 32) | self.pos as u64;
    }

    pub(super) fn goto(&mut self, target: u32) {
        self.term(Term::Jump(target));
    }

    pub(super) fn switch(&mut self, b: u32) {
        self.cur = b;
    }

    /// After a diverging expression: continue emitting into an unreachable block.
    pub(super) fn dead(&mut self) {
        let b = self.f.block();
        self.switch(b);
        self.dead_blk = Some(b);
    }

    pub(super) fn iconst(&mut self, v: i64) -> VReg {
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::Iconst(d, v));
        d
    }

    /// The pointer stored at `cs + off` in a constant: its symbol, a run-independent small
    /// value (dangling / null), or a load from the constant at run time; None without `cs`.
    pub(super) fn const_ptr_val(&mut self, cs: Option<relax_backend::rir::Sym>, off: u32) -> Option<VReg> {
        let at = cs?.plus(off as i64);
        let pm = self.pmem();
        Some(match crate::syms::read_leaf(self.u, at, pm) {
            relax_backend::passes::RoRead::Ptr(p) => self.sym_val(p),
            relax_backend::passes::RoRead::Bytes(v) if v < 4096 => self.iconst(v as i64),
            _ => {
                let a = self.sym_val(at);
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::Load(pm, d, a, 0));
                d
            }
        })
    }

    /// A symbol's value (an address, a site index) in a vreg (syms.rs).
    pub(super) fn sym_val(&mut self, s: relax_backend::rir::Sym) -> VReg {
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::Addr(d, s));
        d
    }

    /// A leaf of a constant's data as a vreg: an integer / float folds to an immediate, a
    /// pointer to its symbol; None when the bytes cannot be read as either (syms.rs).
    pub(super) fn const_leaf_at(&mut self, at: relax_backend::rir::Sym, lf: crate::layout::Leaf) -> Option<VReg> {
        match crate::syms::read_leaf(self.u, at, lf.mem) {
            relax_backend::passes::RoRead::Bytes(raw) => Some(self.const_leaf(raw, lf)),
            relax_backend::passes::RoRead::Ptr(t) => Some(self.sym_val(t)),
            relax_backend::passes::RoRead::No | relax_backend::passes::RoRead::Range(_) | relax_backend::passes::RoRead::Fn(_) => None,
        }
    }

    pub(super) fn addr_add(&mut self, base: VReg, off: i32) -> VReg {
        if off == 0 {
            return base;
        }
        let k = self.iconst(off as i64);
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(IOp::Add, U64, d, base, k));
        d
    }

    // ------------------------------------------------------------ types

    pub(super) fn refresh_queries(&mut self) {
        let epoch = self.u.tcx.collect_epoch.load(std::sync::atomic::Ordering::Relaxed);
        if epoch != self.query_epoch {
            self.query_epoch = epoch;
            self.layouts.clear();
            self.drop_types.clear();
            self.trait_methods.clear();
        }
    }

    pub(super) fn layout(&mut self, t: TyId) -> &'static Layout {
        self.refresh_queries();
        let u = self.u;
        let (l, too_big) = match self.layouts.get(&t) {
            Some(&l) => (l, false),
            None => {
                let erased = u.tcx.tys.erase_regions(t);
                let (l, served) = u.layout_of_served(erased);
                // A wide parameter or return uses the two-word ABI even in a pure copy.
                if l.size == 16 && self.is_wide(t) || matches!(*u.tcx.tys.kind(t),
                    TyKind::Shape(id) if u.tcx.tys.shape_flags(id) & crate::types::shape::SHAPE_INT128 != 0) {
                    self.f.used_features |= IrFeature::Int128.bit();
                }
                if served.is_empty() { self.partial_tys.remove(&t); } else { self.partial_tys.insert(t, served); }
                self.check_explicit_discriminants(t);
                let too_big = u.lay.is_too_big(erased);
                if !too_big { self.layouts.insert(t, l); }
                (l, too_big)
            }
        };
        if too_big {
            let t = u.tcx.tys.erase_regions(t);
            let ts = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
            // (rustc: a layout of at least obj_size_bound bytes is a SizeOverflow error)
            if u.size_overflows(t) {
                self.err(self.pos, format!("{}values of the type `{}` are too big for the target architecture", relax_front::diagnostics::UNCODED_PREFIX, ts));
            } else {
                self.err(self.pos, format!("type `{}` is 4 GiB or larger, which Relax does not lay out yet", ts));
            }
        }
        l
    }

    // rustc_codegen_ssa/src/mir/mod.rs: FunctionCx::monomorphize. Identity
    // bodies stay shared with typeck/borrowck; codegen normalizes only reads.
    pub(super) fn monomorphize(&self, t: TyId) -> TyId {
        self.u.tcx.normalize_erasing_regions(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), t)
    }

    /// typeck's recorded generic args, monomorphized.
    pub(super) fn mono_list(&self, l: crate::types::TyList) -> Vec<TyId> {
        self.u.tcx.tys.list(l).iter().map(|&t| self.monomorphize(t)).collect()
    }

    pub(super) fn mono_method(&self, m: crate::typeck::MethodRes) -> MonoMethod {
        MonoMethod { def: m.def, derefs: m.derefs as usize, autoref: m.autoref, args: self.mono_list(m.args) }
    }

    pub(super) fn body_ty(&self, e: ExprId) -> TyId { self.monomorphize(self.b.ty(e)) }

    pub(super) fn body_pty(&self, p: PatId) -> TyId { self.monomorphize(self.b.pty(p)) }

    pub(super) fn kind(&self, t: TyId) -> TyKind {
        self.kind_ref(t).clone()
    }

    pub(super) fn kind_ref(&self, t: TyId) -> &'a TyKind {
        self.u.tcx.tys.kind(self.monomorphize(t))
    }

    pub(super) fn needs_drop_glue(&mut self, t: TyId) -> bool {
        // These kinds own no values. Avoid even the
        // shared needs_drop query (and the local map) for scalar and pointer operands.
        if matches!(self.u.tcx.tys.kind(t), TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Never | TyKind::Str | TyKind::Ref(..) | TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::FnDef(..)) {
            return false;
        }
        self.refresh_queries();
        if let Some(&drop) = self.drop_types.get(&t) {
            return drop;
        }
        let drop = self.u.needs_drop_glue(t);
        self.drop_types.insert(t, drop);
        drop
    }

    pub(super) fn resolve_instance(&mut self, d: DefId, args: &[TyId]) -> crate::instance::Instance {
        self.refresh_queries();
        let key = (d, self.u.tcx.tys.mk_list(args));
        if let Some(found) = self.trait_methods.get(&key) { return found.clone(); }
        let found = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog,
            crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d, args);
        self.trait_methods.insert(key, found.clone());
        found
    }

    /// size_of::<usize>() of the target (4 on the wasm32 web target).
    pub(super) fn pb(&self) -> u32 {
        self.u.tcx.tys.ptr_bytes
    }

    /// A pointer-sized word in memory (pointers, usize, vtable entries).
    pub(super) fn pmem(&self) -> Mem {
        Mem::Int(self.u.tcx.tys.ptr_bytes as u8, false)
    }

    pub(super) fn int_ty(&self, t: TyId) -> IntTy {
        match self.u.tcx.tys.kind(t) {
            TyKind::Int(p) => {
                let (b, s) = self.u.tcx.tys.int_info(*p);
                IntTy { bits: (b * 8) as u8, signed: s }
            }
            TyKind::Bool => IntTy { bits: 8, signed: false },
            TyKind::Char => IntTy { bits: 32, signed: false },
            _ => U64,
        }
    }

    /// str, slices and trait objects: places of them are fat pointers (Place::Regs)
    /// Is `t` a trait object or a struct whose unsized tail is one?
    pub(super) fn dyn_tail(&mut self, t: TyId) -> bool {
        let u = self.u;
        matches!(u.lay.unsized_tail(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t), Some((_, tl)) if matches!(u.tcx.tys.kind(tl), TyKind::Dyn(..)))
    }

    /// Alignment of the sized fields of an unsized type (1 for a bare `dyn`).
    pub(super) fn sized_prefix_align(&mut self, t: TyId) -> u32 {
        match self.kind(t) {
            TyKind::Dyn(..) | TyKind::Str | TyKind::Slice(_) => 1,
            TyKind::Adt(d, args, _) => {
                let adt = match self.u.tcx.adts.get(&d) {
                    Some(a) => a,
                    None => return 1,
                };
                let nf = match adt.variants.first() {
                    Some(v) => v.fields.len(),
                    None => return 1,
                };
                let mut a = 1;
                for i in 0..nf {
                    let ft = self.u.tcx.field_ty(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d, 0, i as u32, self.u.tcx.tys.list(args));
                    let fa = if i + 1 == nf && self.unsized_ty(ft) { self.sized_prefix_align(ft) } else { self.layout(ft).align };
                    a = a.max(fa);
                }
                a
            }
            _ => self.layout(t).align,
        }
    }

    pub(super) fn unsized_ty(&mut self, t: TyId) -> bool {
        match self.u.tcx.tys.kind(t) {
            TyKind::Str | TyKind::Slice(_) | TyKind::Dyn(..) => true,
            TyKind::Adt(..) | TyKind::Tuple(_) => {
                let u = self.u;
                u.lay.is_unsized(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t)
            }
            _ => false,
        }
    }

    pub(super) fn is_prim_int(&self, t: TyId) -> bool {
        matches!(self.u.tcx.tys.kind(t), TyKind::Int(_))
    }

    pub(super) fn is_wide(&self, t: TyId) -> bool {
        matches!(self.u.tcx.tys.kind(t), TyKind::Int(Prim::I128) | TyKind::Int(Prim::U128))
    }

    pub(super) fn zero_leaves(&mut self, leaves: &[Leaf]) -> Val {
        let mut v = SmallVRegs::default();
        for lf in leaves {
            let d = self.f.vreg(lf.cls);
            match lf.cls {
                Cls::I => self.emit(Inst::Iconst(d, 0)),
                c => self.emit(Inst::Fconst(d, 0, c == Cls::F64)),
            }
            v.push(d);
        }
        Val::L(v)
    }

    /// A placeholder value of type `t` after an error (keeps lowering going without panics).
    pub(super) fn dummy_val(&mut self, t: TyId) -> Val {
        let l = self.layout(t);
        match &l.leaves {
            Some(leaves) => self.zero_leaves(leaves),
            None => {
                let a = self.new_slot_for(t);
                Val::M(a, 0)
            }
        }
    }

    pub(super) fn is_f64(&self, t: TyId) -> bool {
        matches!(self.u.tcx.tys.kind(t), TyKind::Float(Prim::F64))
    }

    pub(super) fn fresh_leaves(&mut self, leaves: &[Leaf]) -> SmallVRegs {
        let mut v = SmallVRegs::default();
        for l in leaves {
            v.push(self.f.vreg(l.cls));
        }
        v
    }

    /// A slot for a value of type `t` that begins here: its SlotAddr is emitted at this point
    /// and nowhere else (`Slot::born`; a coroutine body's slots are rearranged around its
    /// suspension points afterwards, so they are not).
    pub(super) fn new_slot_for(&mut self, t: TyId) -> VReg {
        self.new_slot_flagged(t, false, false)
    }

    /// A call's by-value argument copy (`Slot::arg`).
    pub(super) fn new_arg_slot_for(&mut self, t: TyId) -> VReg {
        self.new_slot_flagged(t, true, false)
    }

    /// `arg`: a call's by-value argument copy (`Slot::arg`); `ret`: a call's result buffer
    /// (`Slot::ret`).
    pub(super) fn new_slot_flagged(&mut self, t: TyId, arg: bool, ret: bool) -> VReg {
        self.new_slot_flagged_at(t, arg, ret).0
    }

    /// `new_slot_flagged` with the slot's index.
    pub(super) fn new_slot_flagged_at(&mut self, t: TyId, arg: bool, ret: bool) -> (VReg, u32) {
        let l = self.layout(t);
        let s = self.f.slot(l.size, l.align);
        if let Some(d) = self.partial_tys.get(&t) {
            self.partial_slots.insert(s, d.clone());
        }
        let sl = &mut self.f.slots[s as usize];
        sl.born = self.coro.is_none();
        sl.arg = arg;
        sl.ret = ret;
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::SlotAddr(d, s));
        self.track_storage(s, d, t);
        (d, s)
    }

    /// A coroutine body's slot of type `t` made at address `a`: its storage ends are marked when
    /// it holds a coroutine by value (`sd`).
    pub(super) fn track_storage(&mut self, s: u32, a: VReg, t: TyId) {
        if self.coro.is_none() {
            return;
        }
        // a layout so far is a coroutine's (or a type holding one): its slot must be tracked, or
        // the frame would save it where its storage has ended (E0733 where rustc accepts)
        let partial = self.partial_slots.contains_key(&s);
        let holds = self.holds_coro(t, 0);
        debug_assert!(!partial || holds, "a slot of a layout so far whose type holds no coroutine");
        if partial || holds {
            self.sd.push((s, a, None));
        }
    }

    /// Does a value of type `t` hold a coroutine by value (in a field, an element or a capture,
    /// at any depth, not behind a pointer)? A type the walk does not see into answers yes.
    pub(super) fn holds_coro(&mut self, t: TyId, depth: u32) -> bool {
        if let Some(&x) = self.holds_coro_memo.get(&t) {
            return x;
        }
        if depth > 24 {
            return true;
        }
        let u = self.u;
        let r = match u.tcx.tys.kind(t).clone() {
            TyKind::Closure(file, ce, _) if u.tcx.coroutines.contains(&(file, ce)) => true,
            TyKind::Closure(..) => u.closure_storage(t).fields.iter().any(|&x| self.holds_coro(x, depth + 1)),
            TyKind::Adt(d, args, _) => match u.tcx.adts.get(&d) {
                Some(adt) => {
                    let shape: Vec<usize> = adt.variants.iter().map(|v| v.fields.len()).collect();
                    let args = u.tcx.tys.list(args);
                    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
                    shape.iter().enumerate().any(|(vi, &nf)| (0..nf).any(|fi| {
                        let ft = u.tcx.field_ty(&u.prog, env, d, vi as u32, fi as u32, args);
                        self.holds_coro(ft, depth + 1)
                    }))
                }
                None => true,
            },
            TyKind::Tuple(v) => u.tcx.tys.list(v).iter().any(|&x| self.holds_coro(x, depth + 1)),
            TyKind::Array(e, _) | TyKind::Slice(e) => self.holds_coro(e, depth + 1),
            TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::Ref(..) | TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::FnDef(..) | TyKind::Foreign(_) | TyKind::Dyn(..) => false,
            _ => true,
        };
        self.holds_coro_memo.insert(t, r);
        r
    }

    /// The storage of the tracked slot made at address `a` lives to scope depth `depth` (a
    /// local's, a temporary a local takes over whole: `whole` its size), unless it has a depth.
    pub(super) fn storage_lives_to(&mut self, a: VReg, depth: usize, whole: Option<u32>) {
        let slots = &self.f.slots;
        if let Some(e) = self.sd.iter_mut().rev().find(|e| e.1 == a) {
            if e.2.is_none() && whole.map_or(true, |n| slots[e.0 as usize].size == n) {
                e.2 = Some(depth);
            }
        }
    }

    /// The storage of the tracked slots made since `from` (`sd`'s length then) whose depth
    /// `ends` names ends here, after the drops (none in a cleanup pad, which only unwinds).
    pub(super) fn end_storage(&mut self, from: usize, ends: impl Fn(Option<usize>) -> bool) {
        if self.coro.is_none() || self.building_pad || self.dead_blk == Some(self.cur) || from >= self.sd.len() {
            return;
        }
        for j in (from..self.sd.len()).rev() {
            let (s, _, life) = self.sd[j];
            if ends(life) {
                self.emit(Inst::StorageDead(s));
            }
        }
    }

    /// Leaving the scopes from depth `from` on: the storage of the tracked slots made in them
    /// that live no longer ends, and with `exit` (a break, continue or return out of them) that
    /// of their statements' temporaries too. A scope's normal end leaves its temporaries to
    /// their statement's end (a pre-2024 block tail's live to the enclosing statement's).
    pub(super) fn end_scope_storage(&mut self, from: usize, exit: bool) {
        let lo = self.scope_marks.get(from).map_or(self.sd.len(), |m| m.sd);
        self.end_storage(lo, |life| life.map_or(exit, |l| l >= from));
    }

    // ------------------------------------------------------------ values and places

    /// Whether every valid value of `t` holds a non-zero pointer-sized word at `off`: its
    /// layout's niche says so, or the field there is a reference or function pointer, or such a
    /// field of a struct, tuple, closure, array or single-variant enum. Unions and enums with
    /// other variants (`Option<&T>`) promise nothing beyond their own niche.
    pub(super) fn nonnull_at(&mut self, t: TyId, off: u32, depth: usize) -> bool {
        if depth > self.type_depth_limit() {
            return false;
        }
        let ptr = self.pb();
        let l = self.layout(t);
        if l.niche.is_some_and(|n| n.off == off && n.bytes == ptr && n.start >= 1 && n.start <= n.end) {
            return true;
        }
        let u = self.u;
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        let (fts, offs): (Vec<TyId>, Vec<u32>) = match self.kind(t) {
            TyKind::Shape(id) => return u.tcx.tys.shape_abi(id).pointer_at(off).is_some_and(|p| p.nonnull),
            TyKind::Ref(..) | TyKind::FnPtr(..) => return off == 0,
            TyKind::Tuple(v) => (u.tcx.tys.list(v).to_vec(), l.fields.clone()),
            TyKind::Closure(file, ce, _) if !u.tcx.coroutines.contains(&(file, ce)) => (u.closure_storage(t).fields, l.fields.clone()),
            TyKind::Adt(d, args, _) => {
                let Some(a) = u.tcx.adts.get(&d) else { return false };
                if a.is_union() {
                    return false;
                }
                let (vi, offs) = if !a.is_enum() {
                    (0, l.fields.clone())
                } else {
                    let crate::layout::TagEnc::Single(v) = l.enc else { return false };
                    let Some(offs) = l.variant_fields.get(v as usize) else { return false };
                    (v, offs.clone())
                };
                let args = u.tcx.tys.list(args);
                let n = a.variants.get(vi as usize).map_or(0, |v| v.fields.len() as u32);
                ((0..n).map(|fi| u.tcx.field_ty(&u.prog, env, d, vi, fi, args)).collect(), offs)
            }
            TyKind::Array(e, _) => {
                let stride = self.layout(e).size;
                return stride != 0 && off < l.size && self.nonnull_at(e, off % stride, depth + 1);
            }
            _ => return false,
        };
        // fields do not overlap here: the one holding the whole word decides
        for (f, o) in fts.iter().zip(offs) {
            if o <= off && off + ptr <= o + self.layout(*f).size {
                return self.nonnull_at(*f, off - o, depth + 1);
            }
        }
        false
    }
}
