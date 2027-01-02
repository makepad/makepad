//! Instruction emission, unwinding pads, constants, layout queries and stack slots.

use super::*;

/// Where a panic site's address is defined: (block, instruction, site).
type SiteDef = (usize, usize, u32);

fn site_addr(i: &Inst, reg: VReg, site: impl Fn(relax_backend::rir::Sym) -> Option<u32>) -> Option<u32> {
    match *i {
        Inst::Addr(r, s) if r == reg => site(s),
        _ => None,
    }
}

/// The definition right in front of the panic call, where lowering emits it: the last
/// instruction of the current block.
fn site_in_front(blocks: &relax_backend::rir::InstSlab, cur: usize, reg: VReg, site: impl Fn(relax_backend::rir::Sym) -> Option<u32>) -> Option<SiteDef> {
    let (last, rest) = blocks.insts(cur).split_last()?;
    Some((cur, rest.len(), site_addr(last, reg, site)?))
}

/// The first definition in the body, wherever it is.
fn site_anywhere(blocks: &relax_backend::rir::InstSlab, reg: VReg, site: impl Fn(relax_backend::rir::Sym) -> Option<u32>) -> Option<SiteDef> {
    blocks.iter().enumerate().find_map(|(b, x)| x.insts.iter().enumerate().find_map(|(k, i)| Some((b, k, site_addr(i, reg, &site)?))))
}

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

    /// The panic site whose index `reg` holds: where its address is defined (block, instruction),
    /// then its file, line, column and message.
    fn panic_site(&self, reg: VReg) -> ((usize, usize), u32, usize, usize, String) {
        let site = |s: relax_backend::rir::Sym| match self.u.syms.kind(s.id) {
            Some(crate::syms::SymKind::Site(n)) => Some(n),
            _ => None,
        };
        let front = site_in_front(&self.f.blocks, self.cur as usize, reg, site);
        if front.is_some() && relax_backend::rir::verify_passes_on() {
            assert_eq!(front, site_anywhere(&self.f.blocks, reg, site), "relax: a panic site defined twice in {}", self.f.name());
        }
        let (b, k, id) = front.or_else(|| site_anywhere(&self.f.blocks, reg, site)).expect("a panic site must be a compile-time site");
        let (file, pos, msg) = {
            let sites = self.u.sites.lock().unwrap_or_else(|e| e.into_inner());
            let site = &sites[id as usize];
            (site.file, site.pos, site.msg.clone())
        };
        let (line, col) = self.u.prog.files[file as usize].location(pos);
        ((b, k), file, line, col, msg)
    }

    /// A runtime call's symbol, arguments and results.
    fn host_call(&self, i: &Inst) -> Option<(Sym, Vec<VReg>, Vec<VReg>)> {
        match self.f.ops.as_call(i)? {
            CallRef { callee: Callee::Host(s), args, rets, .. } => Some((s, args.to_vec(), rets.to_vec())),
            _ => None,
        }
    }

    fn lower_host_call(&mut self, i: Inst) -> Inst {
        // Web runtime helpers are program code, before capture and native tracing.
        // Keeping this at RIR construction also covers compiler-generated checks.
        if self.u.web_target {
            match self.host_call(&i) {
                Some((s, mut args, rets)) => {
                    let name = match self.u.syms.kind(s.id) { Some(crate::syms::SymKind::Rt(n)) => n, _ => "" };
                    match name {
                        "str_eq" | "divrem128" | "wide_f32" | "wide_f64" => self.f.ops.call(self.web_helper("web_runtime", name), args, rets),
                        "fmod" | "fmodf" => self.f.ops.call(self.web_helper("libm", name), args, rets),
                        "panic_site" | "panic_bounds" => {
                            let site_reg = args.pop().expect("panic site argument");
                            let (_, file, line, col, msg) = self.panic_site(site_reg);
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
                            self.f.ops.call(self.web_helper("web_runtime", name), args, rets)
                        }
                        _ => i,
                    }
                }
                None => i,
            }
        } else if self.u.aot_target {
            match self.host_call(&i) {
                Some((s, mut args, rets)) => {
                    let name = match self.u.syms.kind(s.id) { Some(crate::syms::SymKind::Rt(n)) => n, _ => "" };
                    match name {
                        "divrem128" | "str_eq" => {
                            let helper = if name == "divrem128" { "__relax_divrem128" } else { "__relax_str_eq" };
                            if let Some(def) = self.u.aot_builtins_fn(helper) {
                                self.f.ops.call(Callee::Fn(self.u.fn_id(FnKey::Inst(def, Vec::new()))), args, rets)
                            } else {
                                i
                            }
                        }
                        "panic_site" | "panic_bounds" => {
                            let site_reg = args.pop().expect("panic site argument");
                            let ((b, k), file, line, col, msg) = self.panic_site(site_reg);
                            // Neutralize SymKind::Site so zero host panic-site symbols survive into RIR.
                            self.f.blocks.at_mut(b).set(k, Inst::Iconst(site_reg, 0));
                            let file_path = self.u.prog.file_paths[file as usize].clone();
                            let loc_sym = crate::lower::glue::location_const(self.u, &file_path, line as u32, col as u32);
                            let loc_reg = self.sym_val(loc_sym);
                            if name == "panic_site" {
                                let msg_sym = self.u.lit_sym(msg.as_bytes());
                                args.push(self.sym_val(msg_sym));
                                args.push(self.iconst(msg.len() as i64));
                                args.push(loc_reg);
                                let def = self.u.core_path(&["panicking", "panic_str"]).expect("core::panicking::panic_str");
                                self.f.ops.call(Callee::Fn(self.u.fn_id(FnKey::Inst(def, Vec::new()))), args, rets)
                            } else {
                                args.push(loc_reg);
                                let def = self.u.core_path(&["panicking", "panic_bounds"]).expect("core::panicking::panic_bounds");
                                self.f.ops.call(Callee::Fn(self.u.fn_id(FnKey::Inst(def, Vec::new()))), args, rets)
                            }
                        }
                        _ => i,
                    }
                }
                None => i,
            }
        } else { i }
    }

    #[inline(always)]
    pub(super) fn emit(&mut self, i: Inst) {
        if i.is_call() {
            self.emit_call_inst(i);
        } else {
            self.push_inst(i);
        }
    }

    #[inline(always)]
    fn push_inst(&mut self, i: Inst) {
        self.f.used_features |= i.ir_features(&self.f.ops);
        self.f.blocks.at_mut(self.cur as usize).push(i, ((self.b.file as u64) << 32) | self.pos as u64);
    }

    fn emit_call_inst(&mut self, i: Inst) {
        let i = if matches!(i, Inst::CallExt(_)) && (self.u.web_target || self.u.aot_target) {
            self.lower_host_call(i)
        } else { i };
        // A call with a cleanup edge terminates its block with Invoke.
        let pad = if self.nounwind == 0 && self.dead_blk != Some(self.cur)
            && self.f.ops.as_call(&i).is_some_and(|call| self.may_unwind(&call.callee)) {
            self.unwind_target()
        } else { None };
        self.push_inst(i);
        // A pad that only resumes is what a plain call does.
        if let Some(pad) = pad.filter(|p| self.scratch.pad_cache.get(&[][..]) != Some(p)) {
            let next = self.f.block();
            self.term(Term::Invoke(next, pad));
            self.switch(next);
        }
    }

    /// Calls that can start or pass on unwinding: Relax code, C-unwind calls and the panic entries.
    pub(super) fn may_unwind(&self, c: &Callee) -> bool {
        match c {
            // every Relax callee may unwind here: whether one was compiled (and found nounwind)
            // before this body is lowered depends on build order; the optimiser demotes the
            // invokes of the build's inline candidates found nounwind (opt::demote_invokes)
            Callee::Part(_) | Callee::Fn(_) => true,
            Callee::Indirect(_) => true,
            Callee::CFn(_, s) | Callee::CIndirect(_, s) | Callee::CHost(_, s) => self.f.ops.csig(*s).unwinds,
            Callee::Host(a) => *a == self.u.rs.panic_site || *a == self.u.rs.panic_bounds || *a == self.u.rs.panic_impl,
            _ => false,
        }
    }

    /// Whether unwinding from here has anything to drop.
    pub(super) fn cleanup_needed(&self) -> bool {
        if !self.unwind_on() {
            return false;
        }
        !self.scratch.stmt_temps.is_empty() || !self.scratch.scope_locals.is_empty() || !self.scratch.scope_temps.is_empty()
    }

    /// Where a call emitted now unwinds to: the pad set for it, else this frame's cleanup.
    pub(super) fn unwind_target(&mut self) -> Option<u32> {
        match self.pad_fixed {
            Some(pad) => pad,
            None if self.cleanup_needed() => Some(self.cleanup_pad()),
            None => None,
        }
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
            if let Some(es) = x.2.and_then(|f| self.rare.as_ref().and_then(|r| r.temp_moved.get(&f.0))) {
                h.write_usize(es.len());
            }
        };
        for i in 0..self.scratch.scope_marks.len() {
            h.write_usize(0x5c09e);
            h.write_usize(self.scratch.scope_marks[i].stmt);
            h.write_usize(self.scratch.scope_marks[i].tail.unwrap_or(usize::MAX));
            for &li in &self.scratch.scope_locals[self.scope_local_range(i)] {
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
                if let Some(es) = self.rare.as_ref().and_then(|r| r.field_moved.get(&li)) {
                    h.write_usize(es.len());
                }
            }
            let range = self.scope_temp_range(i);
            for x in &self.scratch.scope_temps[range.clone()] {
                temp(&mut h, x);
            }
            for &p in &self.scratch.scope_temp_pos[range] {
                h.write_usize(p);
            }
        }
        h.write_usize(0x7e3b);
        for x in &self.scratch.stmt_temps {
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
        let mut next = match self.scratch.pad_cache.get(&Vec::new()) {
            Some(&b) => b,
            None => {
                let b = self.f.block();
                self.switch(b);
                self.term(Term::Resume);
                self.scratch.pad_cache.insert(Vec::new(), b);
                b
            }
        };
        let mut key = Vec::new();
        for a in acts.iter().rev() {
            key.clear();
            self.drop_act_key(a, &mut key);
            key.push(0x7000_0000_0000_0000 | next as u64);
            next = match self.scratch.pad_cache.get(&key) {
                Some(&b) => b,
                None => {
                    let b = self.f.block();
                    self.switch(b);
                    self.emit_drop_act(a);
                    self.goto(next);
                    self.scratch.pad_cache.insert(std::mem::take(&mut key), b);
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
    /// drop's unwind edge goes to the next drop), never into itself. Only a drop that can
    /// unwind gets a pad.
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
        let mut outer: Option<Vec<DropAct>> = None;
        let saved = self.pad_fixed.take();
        for k in 0..seq.len() {
            let mut pad = None;
            if self.drop_act_may_unwind(&seq[k]) {
                if outer.is_none() { outer = Some(self.exit_actions(0, 0).into_iter().filter(|a| !seq.contains(a)).collect()); }
                let mut rest: Vec<DropAct> = seq[k + 1..].to_vec();
                rest.extend(outer.iter().flatten().cloned());
                if !rest.is_empty() { pad = Some(self.pad_for(&rest)); }
            }
            self.pad_fixed = Some(pad);
            self.emit_drop_act(&seq[k]);
        }
        self.pad_fixed = saved;
    }

    #[inline]
    pub(super) fn term(&mut self, t: Term) {
        let mut b = self.f.blocks.at_mut(self.cur as usize);
        self.f.used_features |= t.ir_features(&self.f.ops);
        b.term = t;
        b.set_term_pos(((self.b.file as u64) << 32) | self.pos as u64);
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

    #[inline]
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
    #[inline]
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
            self.scratch.layouts.clear();
            self.scratch.drop_types.clear();
            self.scratch.trait_methods.clear();
        }
    }

    #[inline]
    pub(super) fn layout(&mut self, t: TyId) -> &'static Layout {
        self.refresh_queries();
        if let Some(&l) = self.scratch.layouts.get(&t) {
            return l;
        }
        self.compute_layout(t)
    }

    fn compute_layout(&mut self, t: TyId) -> &'static Layout {
        let u = self.u;
        let erased = u.tcx.tys.erase_regions(t);
        let (l, served) = u.layout_of_served(erased);
        // A wide parameter or return uses the two-word ABI even in a pure copy.
        if l.size == 16 && self.is_wide(t) || matches!(*u.tcx.tys.kind(t),
            TyKind::Shape(id) if u.tcx.tys.shape_flags(id) & crate::types::shape::SHAPE_INT128 != 0) {
            self.f.used_features |= IrFeature::Int128.bit();
        }
        if !served.is_empty() {
            self.rare_mut().partial_tys.insert(t, served);
        } else if let Some(r) = &mut self.rare {
            r.partial_tys.remove(&t);
        }
        self.check_explicit_discriminants(t);
        if !u.lay.is_too_big(erased) {
            self.scratch.layouts.insert(t, l);
        } else {
            let t = erased;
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
    #[inline]
    pub(super) fn monomorphize(&self, t: TyId) -> TyId {
        use crate::types::TypeFlags;
        let tys = &self.u.tcx.tys;
        let flags = tys.flags(t);
        if !flags.intersects(TypeFlags::HAS_ALIAS) {
            return if flags.intersects(TypeFlags::HAS_FREE_REGIONS) { tys.erase_regions(t) } else { t };
        }
        self.u.tcx.normalize_erasing_regions(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), t)
    }

    /// typeck's recorded generic args, monomorphized.
    pub(super) fn mono_list(&self, l: crate::types::TyList) -> Vec<TyId> {
        self.u.tcx.tys.list(l).iter().map(|&t| self.monomorphize(t)).collect()
    }

    pub(super) fn mono_args(&self, args: crate::types::TyList) -> crate::types::TyList {
        let tys = &self.u.tcx.tys;
        if tys.list(args).iter().all(|&t| self.monomorphize(t) == t) { args }
        else { tys.mk_list(&self.mono_list(args)) }
    }

    pub(super) fn mono_method(&self, m: crate::typeck::MethodRes) -> MonoMethod {
        MonoMethod { def: m.def, derefs: m.derefs as usize, autoref: m.autoref, args: self.mono_list(m.args) }
    }

    #[inline]
    pub(super) fn body_ty(&self, e: ExprId) -> TyId { self.monomorphize(self.b.ty(e)) }

    #[inline]
    pub(super) fn body_pty(&self, p: PatId) -> TyId { self.monomorphize(self.b.pty(p)) }

    #[inline]
    pub(super) fn kind(&self, t: TyId) -> TyKind {
        self.kind_ref(t).clone()
    }

    #[inline]
    pub(super) fn kind_ref(&self, t: TyId) -> &'a TyKind {
        self.u.tcx.tys.kind(self.monomorphize(t))
    }

    pub(super) fn needs_drop_glue(&mut self, t: TyId) -> bool {
        // These kinds own no values. Avoid even the
        // shared needs_drop query (and the local map) for scalar and pointer operands.
        if t == self.u.tcx.tys.unit || matches!(self.u.tcx.tys.kind(t), TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Never | TyKind::Str | TyKind::Ref(..) | TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::FnDef(..)) {
            return false;
        }
        self.refresh_queries();
        if let Some(&drop) = self.scratch.drop_types.get(&t) {
            return drop;
        }
        let drop = self.u.needs_drop_glue(t);
        self.scratch.drop_types.insert(t, drop);
        drop
    }

    pub(super) fn resolve_instance(&mut self, d: DefId, args: &[TyId]) -> crate::instance::Instance {
        self.resolve_instance_list(d, self.u.tcx.tys.mk_list(args))
    }

    pub(super) fn resolve_instance_list(&mut self, d: DefId, args: crate::types::TyList) -> crate::instance::Instance {
        self.refresh_queries();
        let key = (d, args);
        if let Some(found) = self.scratch.trait_methods.get(&key) { return *found; }
        let found = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog,
            crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d, self.u.tcx.tys.list(args));
        self.scratch.trait_methods.insert(key, found);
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

    /// What a struct with a `dyn` tail has before the tail: the end and the alignment of its sized
    /// fields (they may be reordered, the tail stays last), its `repr(packed(n))` (0: none) and the
    /// tail field's type. None for a bare `dyn`.
    fn dyn_prefix(&mut self, t: TyId) -> Option<(u32, u32, u32, TyId)> {
        let TyKind::Adt(d, args, _) = self.kind(t) else { return None };
        let adt = self.u.tcx.adts.get(&d)?;
        let last = adt.variants.first()?.fields.len().checked_sub(1)?;
        let (mut end, mut align) = (0, adt.repr_align.max(1));
        let l = self.layout(t);
        let field_ty = |s: &Self, j: usize| s.u.tcx.field_ty(&s.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&s.u.prog), d, 0, j as u32, s.u.tcx.tys.list(args));
        for j in 0..last {
            let ft = field_ty(self, j);
            let f = self.layout(ft);
            end = end.max(l.fields.get(j).copied().unwrap_or(0) + f.size);
            align = align.max(f.align);
        }
        Some((end, align, adt.repr_packed, field_ty(self, last)))
    }

    /// The run-time alignment of a value of type `t`, a `dyn` or a struct whose tail is one, at any
    /// depth, with the vtable `vt` (rustc size_and_align_of_dst).
    pub(super) fn dyn_align(&mut self, t: TyId, vt: VReg) -> VReg {
        match self.dyn_prefix(t) {
            None => {
                let (pm, a) = (self.pmem(), self.f.vreg(Cls::I));
                self.emit(Inst::Load(pm, a, vt, (VT_ALIGN * self.pb()) as i32));
                a
            }
            Some((_, align, packed, tail)) => {
                let a = self.dyn_align(tail, vt);
                self.align_with_prefix(a, align, packed)
            }
        }
    }

    /// A struct's alignment from its tail's `a` and its sized fields'. `packed(n)` caps every
    /// field's alignment, the dynamic one too.
    fn align_with_prefix(&mut self, a: VReg, align: u32, packed: u32) -> VReg {
        let a = self.cap_align(a, packed);
        let align = if packed > 0 { align.min(packed) } else { align };
        if align <= 1 { return a; }
        let k = self.iconst(align as i64);
        let less = self.f.vreg(Cls::I);
        self.emit(Inst::ICmp(Cond::Lt, false, less, a, k));
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Sel(r, less, k, a));
        r
    }

    /// The alignment `a` as a field of a `repr(packed(packed))` struct has it (0: not packed).
    pub(super) fn cap_align(&mut self, a: VReg, packed: u32) -> VReg {
        if packed == 0 { return a; }
        let n = self.iconst(packed as i64);
        let less = self.f.vreg(Cls::I);
        self.emit(Inst::ICmp(Cond::Lt, false, less, a, n));
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Sel(r, less, a, n));
        r
    }

    /// `x` rounded up to the alignment `a`.
    pub(super) fn align_up(&mut self, x: VReg, a: VReg) -> VReg {
        let zero = self.iconst(0);
        let mask = self.ibin(IOp::Sub, false, zero, a);
        let less = self.f.vreg(Cls::I);
        self.emit(Inst::IBinI(IOp::Sub, U64, less, a, 1));
        let sum = self.ibin(IOp::Add, false, x, less);
        self.ibin(IOp::And, false, sum, mask)
    }

    /// The run-time size and alignment of a value of type `t` as in [`Self::dyn_align`].
    pub(super) fn dyn_size_align(&mut self, t: TyId, vt: VReg) -> (VReg, VReg) {
        let Some((end, align, packed, tail)) = self.dyn_prefix(t) else {
            let (pm, s) = (self.pmem(), self.f.vreg(Cls::I));
            self.emit(Inst::Load(pm, s, vt, (VT_SIZE * self.pb()) as i32));
            return (s, self.dyn_align(t, vt));
        };
        let (size, tail_align) = self.dyn_size_align(tail, vt);
        let at = self.cap_align(tail_align, packed);
        let end = self.iconst(end as i64);
        let off = self.align_up(end, at);
        let end = self.ibin(IOp::Add, false, off, size);
        let a = self.align_with_prefix(tail_align, align, packed);
        (self.align_up(end, a), a)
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
        if let Some(r) = &mut self.rare {
            if let Some(d) = r.partial_tys.get(&t) {
                r.partial_slots.insert(s, d.clone());
            }
        }
        let sl = &mut self.f.slots[s as usize];
        sl.set_born(self.coro.is_none());
        sl.set_arg(arg);
        sl.set_ret(ret);
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::SlotAddr(d, s));
        self.track_storage(s, d, t);
        if let Some(c) = self.coro.as_mut() { c.origin.slot_ty(s, t); }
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
        let partial = self.rare.as_ref().is_some_and(|r| r.partial_slots.contains_key(&s));
        let holds = self.holds_coro(t, 0);
        debug_assert!(!partial || holds, "a slot of a layout so far whose type holds no coroutine");
        if partial || holds {
            self.scratch.sd.push((s, a, None));
        }
    }

    /// Does a value of type `t` hold a coroutine by value (in a field, an element or a capture,
    /// at any depth, not behind a pointer)? A type the walk does not see into answers yes.
    pub(super) fn holds_coro(&mut self, t: TyId, depth: u32) -> bool {
        if let Some(&x) = self.rare.as_ref().and_then(|r| r.holds_coro_memo.get(&t)) {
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
        self.rare_mut().holds_coro_memo.insert(t, r);
        r
    }

    /// The storage of the tracked slot made at address `a` lives to scope depth `depth` (a
    /// local's, a temporary a local takes over whole: `whole` its size), unless it has a depth.
    pub(super) fn storage_lives_to(&mut self, a: VReg, depth: usize, whole: Option<u32>) {
        let slots = &self.f.slots;
        if let Some(e) = self.scratch.sd.iter_mut().rev().find(|e| e.1 == a) {
            if e.2.is_none() && whole.map_or(true, |n| slots[e.0 as usize].size == n) {
                e.2 = Some(depth);
            }
        }
    }

    /// The storage of the tracked slots made since `from` (`sd`'s length then) whose depth
    /// `ends` names ends here, after the drops (none in a cleanup pad, which only unwinds).
    pub(super) fn end_storage(&mut self, from: usize, ends: impl Fn(Option<usize>) -> bool) {
        if self.coro.is_none() || self.building_pad || self.dead_blk == Some(self.cur) || from >= self.scratch.sd.len() {
            return;
        }
        for j in (from..self.scratch.sd.len()).rev() {
            let (s, _, life) = self.scratch.sd[j];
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
        let lo = self.scratch.scope_marks.get(from).map_or(self.scratch.sd.len(), |m| m.sd);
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
        let offs = l.fields.iter().copied();
        match self.kind(t) {
            TyKind::Shape(id) => return u.tcx.tys.shape_abi(id).pointer_at(off).is_some_and(|p| p.nonnull),
            TyKind::Ref(..) | TyKind::FnPtr(..) => return off == 0,
            TyKind::Tuple(v) => self.nonnull_in_fields(u.tcx.tys.list(v).iter().copied().zip(offs), off, depth),
            TyKind::Closure(file, ce, _) if !u.tcx.coroutines.contains(&(file, ce)) => {
                self.nonnull_in_fields(u.closure_storage(t).fields.into_iter().zip(offs), off, depth)
            }
            TyKind::Adt(d, args, _) => {
                let Some(a) = u.tcx.adts.get(&d) else { return false };
                if a.is_union() {
                    return false;
                }
                let (vi, offs) = if !a.is_enum() {
                    (0, &l.fields)
                } else {
                    let crate::layout::TagEnc::Single(v) = l.enc else { return false };
                    let Some(offs) = l.variant_fields.get(v as usize) else { return false };
                    (v, offs)
                };
                self.nonnull_in_fields(self.abi_field_types(d, vi, args).zip(offs.iter().copied()), off, depth)
            }
            TyKind::Array(e, _) => {
                let stride = self.layout(e).size;
                return stride != 0 && off < l.size && self.nonnull_at(e, off % stride, depth + 1);
            }
            _ => false,
        }
    }

    fn nonnull_in_fields(&mut self, fields: impl Iterator<Item = (TyId, u32)>, off: u32, depth: usize) -> bool {
        let ptr = self.pb();
        // fields do not overlap here: the one holding the whole word decides
        for (f, o) in fields {
            if o <= off && off + ptr <= o + self.layout(f).size {
                return self.nonnull_at(f, off - o, depth + 1);
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{site_anywhere, site_in_front};
    use relax_backend::rir::{Cls, Func, Inst, Sym, Term, VReg};

    #[test]
    fn panic_sites_are_found_in_front_of_their_calls() {
        const SITES: u32 = 1500;
        // odd symbols are other data, even ones the sites
        let site = |s: Sym| (s.id % 2 == 0).then_some(s.id / 2);
        let mut f = Func::new("sites".into(), 0);
        f.block();
        let mut regs = Vec::new();
        for n in 0..SITES {
            // as a check lowers: the panic block is made after the one lowering goes on in
            let (ok, bad) = (f.block(), f.block());
            let (other, reg) = (f.vreg(Cls::I), f.vreg(Cls::I));
            f.blocks.at_mut(bad as usize).set_insts(vec![Inst::Addr(other, Sym::new(2 * n + 1)), Inst::Addr(reg, Sym::new(2 * n))], 0);
            f.blocks[bad as usize].term = Term::Unreachable;
            assert_eq!(site_in_front(&f.blocks, bad as usize, reg, site), Some((bad as usize, 1, n)));
            assert_eq!(site_in_front(&f.blocks, bad as usize, other, site), None);
            assert_eq!(site_in_front(&f.blocks, ok as usize, reg, site), None, "an empty block");
            regs.push((bad as usize, reg, other));
        }
        // the walk finds the same definitions, in the same order; only it finds one left behind
        for (n, &(bad, reg, other)) in regs.iter().enumerate().step_by(50) {
            assert_eq!(site_anywhere(&f.blocks, reg, site), Some((bad, 1, n as u32)));
            assert_eq!(site_anywhere(&f.blocks, other, site), None);
            f.blocks.at_mut(bad).push(Inst::Iconst(VReg(0), 0), 0);
            assert_eq!(site_in_front(&f.blocks, bad, reg, site), None);
            assert_eq!(site_anywhere(&f.blocks, reg, site), Some((bad, 1, n as u32)));
        }
    }
}
