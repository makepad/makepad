//! Symbols and constants: foreign and static addresses, loader symbols, provided and constant tables.

use super::*;

impl Unit {
    /// Resolve a cached location before interning the runtime Site. The file's
    /// live line table supplies both coordinates, including edits inside an item.
    pub(crate) fn link_site_position(&self, file: u32, digest: &crate::cache::FileDigest, id: crate::ast::ItemId, delta: u32, want: u128) -> Option<u32> {
        let pf = self.prog.files.get(file as usize)?;
        if pf.token_input || !pf.line_origins.0.is_empty() { return None; }
        let lo = pf.ast.items.get(id.0 as usize)?.lo;
        let spans = digest.site_bodies(pf);
        let item = &spans[spans.binary_search_by_key(&lo, |s| s.lo).ok()?];
        if item.item != id { return None; }
        let (key, tokens) = item.tokens(pf)?;
        if *key != want { return None; }
        let pos = item.lo.checked_add(tokens.decode(delta)?)?;
        (pos < item.hi).then_some(pos)
    }

    /// The callee-saved registers of the function holding `pc` ([fp - 8k], k = 1..;
    /// rir::unwind_info_words) and that function's start.
    pub(crate) fn saved_regs_at(&self, pc: u64) -> Option<(u64, Vec<u32>)> {
        self.code.read().unwrap_or_else(|e| e.into_inner()).saved_regs_at(pc)
    }

    /// Foreign fns declared in Relax core's `intrinsics*` modules become instructions.
    pub fn is_intrinsic(&self, d: DefId) -> bool {
        let def = self.prog.def(d);
        def.krate == self.core_crate && self.prog.name(def.parent).starts_with("intrinsics")
    }

    /// Loads every library the program's extern blocks name with `#[link(name = ..)]`
    /// (frameworks on macOS), once: what the system linker would have linked.
    pub(super) fn load_link_libs(&self) {
        let from = SCANNED.swap(self.prog.files.len(), Ordering::SeqCst);
        for (fi, f) in self.prog.files.iter().enumerate().skip(from) {
            for it in &f.ast.items {
                // active blocks (cfg) are the ones whose items got definitions
                let active = match &it.kind {
                    // an empty block (link-only) counts unless it has a cfg we cannot see here
                    crate::ast::ItemKind::ForeignMod(r) if f.ast.row(*r).items.is_empty() => !f.ast.list(it.attrs).iter().any(|a| a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo).starts_with("cfg")),
                    crate::ast::ItemKind::ForeignMod(r) => f.ast.list(f.ast.row(*r).items).iter().any(|si| self.prog.item_defs.contains_key(&(fi as u32, si.0))),
                    _ => false,
                };
                if !active {
                    continue;
                }
                for a in f.ast.list(it.attrs) {
                    if a.toks.hi <= a.toks.lo || f.tok_text(a.toks.lo) != "link" {
                        continue;
                    }
                    let mut name = String::new();
                    let mut framework = false;
                    let mut k = a.toks.lo;
                    while k + 2 < a.toks.hi {
                        let key = f.tok_text(k);
                        if f.tok_text(k + 1) == "=" {
                            let v = f.tok_text(k + 2).trim_matches('"').to_string();
                            if key == "name" {
                                name = v;
                            } else if key == "kind" && v == "framework" {
                                framework = true;
                            }
                        }
                        k += 1;
                    }
                    if name.is_empty() {
                        continue;
                    }
                    os::proc::load_library(&name, framework);
                }
            }
        }
    }

    /// Symbol name of a foreign item: `#[link_name = ".."]` or its own name.
    pub(crate) fn link_name(&self, d: DefId) -> String {
        crate::global_asm::foreign_link_name(&self.prog, d)
    }

    /// A foreign address already available in this process. Reverse pointer attribution must
    /// not load new libraries or manufacture missing-function stubs just to search for a name.
    pub(crate) fn loaded_foreign_addr(&self, d: DefId) -> Option<u64> {
        if self.cache_target_only { return None; }
        let link = self.link_name(d);
        if let Some(a) = lookup_interposer(&link) {
            return Some(a);
        }
        if let Some(&a) = self.global_asm.get().and_then(|p| p.symbols.get(&link)) {
            return Some(a);
        }
        if let Some(a) = loader_symbol(link.as_bytes()) {
            return Some(a as u64);
        }
        if let Some(s) = self.syms.find_foreign(&link) {
            return Some(self.syms.value(s));
        }
        if let Some(a) = crate::run::native_definition(&link) {
            return Some(a);
        }
        process_symbol(&link)
    }

    /// Inspect a pool import without loading libraries or synthesizing a stub.
    /// The caller checks the receiver's ABI and optional-function policy.
    pub fn pool_import(&self, d: DefId, name: &str) -> Option<(DefKind, Option<u64>)> {
        let kind = self.prog.defs.get(d.0 as usize)?.kind;
        if !matches!(kind, DefKind::ForeignFn | DefKind::ForeignStatic)
            || self.is_section_bound(d) || self.link_name(d) != name {
            return None;
        }
        Some((kind, self.loaded_foreign_addr(d)))
    }

    /// Code that panics with "foreign function `x` is not available on this host", or why a
    /// left-out crate's global_asm! leaves it undefined (one per symbol): loads its site into
    /// the first argument and tail-jumps to the panic trampoline, so the report names the JIT
    /// caller.
    pub(super) fn missing_foreign_stub(&self, d: DefId) -> u64 {
        let name = self.link_name(d);
        let mut m = self.missing_stubs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&a) = m.get(&name) {
            return a;
        }
        let def = self.prog.def(d);
        let (file, pos) = (def.file, self.prog.files[def.file as usize].ast.item(def.item).lo);
        // std's own runtime calls: nothing to cfg out or link, this JIT and std are of different trees
        let why = if name.starts_with("__relax_") {
            format!("this JIT has no `{}`, which the std at {} calls: they come from different trees", name, crate::std_dir())
        } else if let Some(why) = crate::global_asm::missing_reason(self, &name) {
            why.to_string()
        } else {
            format!("foreign function `{}` is not available on this host -- cfg the call out or link its library", name)
        };
        let site = self.site(file, pos, &why);
        // no-codegen: an interpreted stub makes the same call (the precompiled glue has no
        // per-site code)
        let a = if self.prog.session.options.no_codegen {
            relax_codegen::interp::const_call_entry(self.rt.panic_site, site)
        } else {
            let code = x64::jump_with_arg0(site, self.rt.panic_site);
            self.emit_code(&code, "relax::missing_foreign_fn")
        };
        crate::zone_alloc::kept_with(|| m.insert(name.clone(), a));
        a
    }

    pub(crate) fn interpreted_initializers_only(&self) -> bool {
        self.aot_target || self.cache_target_only
    }

    /// const_addr from shared lowering: constant evaluation runs code and changes the unit, so
    /// it is a unit call.
    pub fn const_addr_shared(&self, d: DefId, args: Vec<TyId>) -> Option<u64> {
        // lowering ahead (off the owner): an evaluated constant from the shared table, noted for
        // the take's check; an unevaluated one ends the lowering (the request below: NeedsUnit)
        if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) {
            if let Some(a) = self.front.consts.get(&(d, args.clone())) {
                LOWER_AHEAD_IDS.with(|x| x.borrow_mut().consts.push((d, args, a, true)));
                return Some(a);
            }
            if ahead_trace() {
                eprintln!("ahead-lower: constant {} not evaluated yet", self.prog.def_path(d));
            }
            // a background build's own front (prefront_slot): the owner evaluates it between
            // requests (const_drain) and the build's next take finds it
            if WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false) {
                let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
                want(self, Wanted::Const(d, args.clone()), epoch);
            }
        }
        owner::call(owner::Class::Job, || unsafe { (&mut *self.self_ptr.0).const_addr(d, args) })
    }

    /// An inline const block's value from shared lowering (ctfe::eval_const_block): evaluated once
    /// per instance (FrontShared::body_consts). None: lowered as code; in a background build's
    /// front, one the owner has not evaluated yet (want_body_const).
    pub fn const_block_shared(&self, body: &crate::typeck::Body, bl: crate::ast::BlockId, t: TyId, parent: u32) -> Option<Vec<u8>> {
        let what = BodyConst::Block(bl, t);
        if let Some(v) = self.front.body_consts.get(&what.key(self, parent)) {
            note_body_value(self, v.reads.as_deref());
            return (v.addr != 0).then(|| unsafe { std::slice::from_raw_parts(v.addr as *const u8, v.len as usize) }.to_vec());
        }
        if want_body_const(self, body, parent, what) {
            return None;
        }
        owner::call(owner::Class::Job, || unsafe { (&mut *self.self_ptr.0).const_block(body, bl, t, parent) })
    }

    pub(super) fn const_block(&mut self, body: &Body, bl: crate::ast::BlockId, t: TyId, parent: u32) -> Option<Vec<u8>> {
        let partial0 = partial_layouts();
        let cert = CertGuard::reads();
        let bytes = crate::ctfe::eval_const_block(self, body, bl, t);
        let cert = cert.finish();
        // (not kept when made from a layout so far: const_addr_inner)
        if partial_layouts() != partial0 {
            return bytes;
        }
        // (without a value it is lowered as code, which reads its own consts)
        let reads = bytes.as_ref().and_then(|_| cert_const_reads(self, &cert));
        note_body_value(self, reads.as_deref());
        let _k = crate::zone_alloc::kept();
        let (addr, len) = bytes.as_ref().map_or((0, 0), |b| (Box::leak(b.clone().into_boxed_slice()).as_ptr() as u64, b.len() as u32));
        self.front.body_consts.insert(BodyConst::Block(bl, t).key(self, parent), BodyValue { addr, len, reads });
        bytes
    }

    /// rustc_mir_transform/src/promote_consts.rs: Promoter::promote_temp. Evaluate the
    /// extracted expression once; unsupported CTFE uses a compiled initializer, never runtime stores.
    /// None: a background build's front, whose lowering goes on without the value (want_body_const).
    pub fn promoted_addr_shared(&self, body: &Body, e: crate::ast::ExprId, t: TyId, parent: u32) -> Result<Option<u64>, String> {
        let what = BodyConst::Promoted(e, t);
        if let Some(v) = self.front.body_consts.get(&what.key(self, parent)) {
            note_body_value(self, v.reads.as_deref());
            return Ok(Some(v.addr));
        }
        if want_body_const(self, body, parent, what) {
            return Ok(None);
        }
        owner::call(owner::Class::Job, || unsafe { (&mut *self.self_ptr.0).promoted_addr(body, e, t, parent) }).map(Some)
    }

    pub(super) fn promoted_addr(&mut self, body: &Body, e: crate::ast::ExprId, t: TyId, parent: u32) -> Result<u64, String> {
        let key = BodyConst::Promoted(e, t).key(self, parent);
        if let Some(v) = self.front.body_consts.get(&key) {
            note_body_value(self, v.reads.as_deref());
            return Ok(v.addr);
        }
        let partial0 = partial_layouts();
        let cert = CertGuard::reads();
        let a = self.eval_promoted(body, e, t, parent);
        let cert = cert.finish();
        let a = a?;
        // (not kept when made from a layout so far: const_addr_inner)
        if partial_layouts() != partial0 {
            return Ok(a);
        }
        let reads = cert_const_reads(self, &cert);
        note_body_value(self, reads.as_deref());
        let _k = crate::zone_alloc::kept();
        self.front.body_consts.insert(key, BodyValue { addr: a, len: 0, reads });
        Ok(a)
    }

    /// Evaluate a compile-time constant expression purely via CTFE (for inline `asm!` `const` operands).
    pub(crate) fn ctfe_eval_promoted_shared(&self, body: &Body, e: crate::ast::ExprId, t: TyId) -> Option<Vec<u8>> {
        crate::ctfe::eval_promoted(unsafe { &mut *self.self_ptr.0 }, body, e, t)
    }

    pub(super) fn eval_promoted(&mut self, body: &Body, e: crate::ast::ExprId, t: TyId, parent: u32) -> Result<u64, String> {
        owner::pure_note(owner::PURE_BG_EVAL);
        owner::forbid_in_publish("promoted initializer", parent);
        let l = self.layout_of(t);
        let bytes = match crate::ctfe::eval_promoted_for(self, body, e, t, Some(parent)) {
            Some(v) => v,
            None if self.interpreted_initializers_only() => {
                let why = crate::ctfe::last_failure().unwrap_or_else(|| "unsupported promoted expression".to_string());
                return Err(format!("promoted initializer in {} requires target-only CTFE ({why})", self.prog.def_path(body.def)));
            }
            None => {
                let mut cx = Lcx::new(self, body, format!("promoted {}:{}", body.file, e.0), parent);
                cx.lower_promoted(e, t);
                cx.finish();
                if let Some(err) = cx.errors.first() { return Err(err.clone()); }
                cx.f.verify()?;
                // its own evaluation (rustc: a promoted is a constant): its calls count steps
                crate::ctfe_twin::steps(self, &mut cx.f);
                let code = relax_codegen::native::compile(&self.prog.session.options, &cx.f, &self.env)?;
                let entry = self.emit_or_redirect(&code.code, &code.relocs, "promoted initializer")?;
                let entry = if crate::harness::live::enabled() && !self.aux {
                    // This initializer has no slot of its own: its entry belongs to the parent.
                    self.mark_interpreted(parent, entry);
                    if relax_codegen::interp::is_entry(entry) { entry } else {
                        let body = self.rw_data(8, 8);
                        unsafe { write_bytes(body, &entry.to_le_bytes()) };
                        self.marked_thunk(parent, body)
                    }
                } else { entry };
                let buf = self.rw_data(l.size.max(1) as u64, l.align.max(8) as u64);
                let result = {
                    let _scope = ConstEvalScope::enter(&self.prog, body.def, true);
                    unsafe { call_jit_initializer(self as *mut Unit, entry, buf) }
                };
                if BUSY_PENDING.with(|b| b.replace(false)) {
                    std::panic::resume_unwind(Box::new(crate::preempt::OwnerBusy));
                }
                if let Err(p) = result {
                    if p.message.contains(DEFERRED_RETRY) { DEFERRED_ABORT.with(|a| a.set(true)); }
                    return Err(format!("E0080: promoted initializer: {}", p.message));
                }
                crate::ctfe::zero_undefined(self, t, buf);
                unsafe { std::slice::from_raw_parts(buf as *const u8, l.size as usize) }.to_vec()
            }
        };
        // A value without pointers: one copy per content (rustc interns allocations by bytes +
        // align, so `&0u8` at two sites is one address).
        if crate::syms::value_pointer_offsets(self, t, &bytes).is_some_and(|words| words.is_empty()) {
            return Ok(self.data_dedup(&bytes, l.align.max(1) as u64));
        }
        // Typed data preserves function-entry relocations in cached code, as for const items.
        Ok(self.data(&bytes, l.align.max(1) as u64, crate::syms::DataKind::Typed(t)))
    }

    /// static_addr from shared lowering (a unit call, as const_addr_shared; lowering ahead reads an
    /// initialized static's address from FrontShared::consts, as a constant's).
    pub fn static_addr_shared(&self, d: DefId) -> u64 {
        if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) {
            if let Some(a) = self.front.consts.get(&(d, Vec::new())) {
                LOWER_AHEAD_IDS.with(|x| x.borrow_mut().consts.push((d, Vec::new(), a, true)));
                return a;
            }
            // a background build's front: the owner's drain initializes and publishes it, and the
            // front is made again after it. statics_ready asks for the statics a body names; this
            // asks for one no body names (the allocator shim's #[global_allocator] static, which a
            // warm run's disk-cache code initializes without publishing: core::heap::alloc & co
            // failed their fronts for the whole run, and their hot callers' O3 builds left them out)
            if WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false) {
                want(self, Wanted::Static(d), self.tcx.collect_epoch.load(Ordering::SeqCst));
            }
            lower_ahead_needs_unit();
        }
        owner::call(owner::Class::Job, || unsafe { (&mut *self.self_ptr.0).static_addr(d) })
    }

    pub fn const_addr(&mut self, d: DefId, args: Vec<TyId>) -> Option<u64> {
        let key = (d, args.clone());
        let partial0 = partial_layouts();
        let a = self.const_addr_inner(d, args);
        // (FrontShared::consts: lowering ahead reads it; MemoMap::insert prepends, newest wins;
        // its keys are identity state in the kept heap, as Unit::consts' are: put_const. Not a
        // value made from a layout so far: const_addr_inner)
        if let Some(a) = a.filter(|_| partial_layouts() == partial0) {
            if self.front.consts.get(&key) != Some(a) {
                let _k = crate::zone_alloc::kept();
                self.front.consts.insert((key.0, key.1.as_slice().to_vec()), a);
            }
        }
        a
    }

    /// The item whose initializer makes the value: for a trait's associated const, the impl's.
    pub(super) fn const_item(&self, d: DefId, args: Vec<TyId>) -> (DefId, Vec<TyId>) {
        if self.prog.def(d).kind != DefKind::AssocConst || self.prog.def(self.prog.def(d).parent).kind != DefKind::Trait { return (d, args); }
        let instance = crate::instance::Instance::expect_resolve(&self.tcx, &self.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), d, &args);
        let InstanceKind::Item(def) = instance.def else { panic!("non-item associated const") };
        (def, instance.compact_args(&self.tcx))
    }

    pub(super) fn const_addr_inner(&mut self, d: DefId, mut args: Vec<TyId>) -> Option<u64> {
        args.iter_mut().for_each(|t| *t = self.tcx.tys.erase_regions(*t));
        // (the innermost build is the reader)
        let reader = building_slot(self);
        if let Some(r) = reader {
            note_const_reader(self, d, r);
        }
        // a trait's associated const: the impl's (or the trait's default) for these args
        let (d, mut args) = self.const_item(d, args);
        if let Some(r) = reader {
            note_const_reader(self, d, r);
        }
        args.iter_mut().for_each(|t| *t = self.tcx.tys.erase_regions(*t));
        if let Some(&a) = self.consts.get(&(d, args.clone())) {
            cert_note_value(self, d, &args);
            if let Some(r) = reader { note_const_value(self, d, &args, r); }
            return Some(a);
        }
        if refuses_tainted(self, d) { return None; }
        // a constant that failed to evaluate is not re-run by every use (u64::MAX marks it)
        if self.const_failed.contains(&(d, args.clone())) {
            if crate::ctfe::trace_on() {
                eprintln!("ctfe: {}: failed before", self.prog.def_path(d));
            }
            return None;
        }
        if let Some(a) = unsafe { crate::cache::const_value(self.self_ptr.0, d, &args) } {
            // the cached image is the shared read-only one: per domain where it reaches a static
            let a = crate::domain::rehome_const(self, a);
            warm_inputs(self, d, &args);
            if let Some(r) = reader { note_const_value(self, d, &args, r); }
            self.put_const(d, args, a);
            return Some(a);
        }
        // a constant whose initializer needs its own value (directly or through other constants):
        // rustc's E0391 (the query cycle of const evaluation), not unbounded recursion
        let depth = crate::owner::depth();
        if let Some(start_depth) = CONST_STACK.try_with(|s| s.borrow().iter().find(|(sd, sa, _)| *sd == d && *sa == args).map(|(_, _, depth)| *depth)).ok().flatten() {
            // a nested request needs an earlier request's constant to finish; this is not a cycle
            if start_depth < depth {
                std::panic::resume_unwind(Box::new(crate::preempt::OwnerBusy));
            }
            let def = self.prog.def(d);
            let at = self.pos_str(def.file, self.prog.files[def.file as usize].ast.item(def.item).lo);
            self.note_error(format!("{}: E0391: cycle detected when evaluating the initializer of `{}`", at, self.prog.def_path(d)));
            self.const_failed.insert((d, args));
            return None;
        }
        // rustc's query depth limit (#![recursion_limit], 128 by default): a constant whose
        // evaluation needs the same item at ever deeper arguments
        let limit = self.prog.crates[self.prog.def(d).krate as usize].recursion_limit as usize;
        if CONST_STACK.try_with(|s| s.borrow().iter().filter(|(_, _, sd)| *sd == depth).count()).unwrap_or(0) > limit {
            let def = self.prog.def(d);
            let at = self.pos_str(def.file, self.prog.files[def.file as usize].ast.item(def.item).lo);
            self.note_error(format!("{}: queries overflow the depth limit! [in {}]", at, self.prog.def_path(d)));
            self.const_failed.insert((d, args));
            return None;
        }
        // (popped also when the evaluation unwinds: a cancelled request is retried)
        struct Pop;
        impl Drop for Pop { fn drop(&mut self) { let _ = CONST_STACK.try_with(|s| { s.borrow_mut().pop(); }); } }
        let _ = CONST_STACK.try_with(|s| s.borrow_mut().push((d, args.clone(), depth)));
        let cert = CertGuard::begin(FnKey::Inst(d, args.clone()));
        let t_init = cpu_ns();
        let refusal = RefusalFrame::enter();
        let stand_ins = relax_types::cycle::stand_ins();
        let partial0 = partial_layouts();
        let evaluated = { let _pop = Pop; self.eval_init(d, args.clone(), false) };
        // a value computed across a cycle read its stand-in (a recovery discriminant, a zero-size
        // layout): rustc reports the E0391 and builds no program, so the constant has no value and
        // each use fails as a failed constant's does
        let evaluated = evaluated.filter(|_| relax_types::cycle::stand_ins() == stand_ins);
        let refused = refusal.refused();
        drop(refusal);
        INIT_NS[3].fetch_add(cpu_ns() - t_init, Ordering::Relaxed);
        let cert = cert.finish();
        match evaluated {
            // evaluated from a layout so far (`size_of` of a future whose frame is being found,
            // coro_frame): the value serves the lowering that asked, which is lowered again; it is
            // neither kept nor recorded, so that lowering evaluates it again
            Some(a) if partial_layouts() != partial0 => Some(crate::domain::rehome_const(self, a)),
            Some(a) => {
                let t_rec = cpu_ns();
                if let Some(mut cache) = self.cache.take() {
                    cache.record_const(self, d, &args, a, &cert);
                    self.cache = Some(cache);
                }
                INIT_NS[4].fetch_add(cpu_ns() - t_rec, Ordering::Relaxed);
                crate::zone_alloc::kept_with(|| self.const_certs.insert((d, args.clone()), cert));
                note_const_inputs(self, d, &args);
                if let Some(r) = reader { note_const_value(self, d, &args, r); }
                // the cache keeps the shared read-only image; the unit uses the per-domain one
                // where the value reaches a static (domain.rs rehome_const)
                let a = crate::domain::rehome_const(self, a);
                self.put_const(d, args, a);
                Some(a)
            }
            None => {
                if crate::ctfe::trace_on() {
                    eprintln!("ctfe: {}: no value (deferred: {})", self.prog.def_path(d), DEFERRED_ABORT.with(|a| a.get()));
                }
                // a module the post-boot loader has still to load: evaluated again later. Nor is a
                // failure for a constant it read whose body has type errors kept: each use meets
                // that refusal again, and fails as already reported.
                // nor one that failed from a layout so far (const_addr_inner's evaluation above)
                if !DEFERRED_ABORT.with(|a| a.get()) && !refused && partial_layouts() == partial0 { self.const_failed.insert((d, args)); }
                None
            }
        }
    }

    /// CTFE may use a reserved address for a cyclic static, but must propagate a
    /// deferred initializer. Otherwise a completed parent can hide the unfinished
    /// static from the retry after its missing module loads.
    pub(crate) fn ctfe_static_addr(&mut self, d: DefId) -> Option<u64> {
        let sym = self.static_sym(d);
        let a = self.syms.addr(sym);
        (a != 0 && !DEFERRED_ABORT.with(|f| f.get())).then_some(a)
    }

    /// Memoises a constant's value; the key's types are built in the kept heap (the memo is
    /// identity state: it must outlive the compiler arena).
    pub(crate) fn put_const(&mut self, d: DefId, args: Vec<TyId>, a: u64) {
        let _k = crate::zone_alloc::kept();
        self.consts.insert((d, args.as_slice().to_vec()), a);
    }

    pub fn static_addr(&mut self, d: DefId) -> u64 {
        let a = self.static_addr_inner(d);
        self.publish_ready_static(d, a);
        if let Some(r) = building_slot(self) { note_static_value(self, d, r); }
        a
    }

    /// Publishes an initialized static's address into `FrontShared::consts` for lowering-ahead
    /// readers once it is no longer deferred.
    pub(crate) fn publish_ready_static(&mut self, d: DefId, a: u64) {
        if a != 0 && self.static_ready(d, a) && self.front.consts.get(&(d, Vec::new())) != Some(a) {
            let _k = crate::zone_alloc::kept();
            self.front.consts.insert((d, Vec::new()), a);
        }
    }

    /// Static `d` is initialized at `a` (not waiting for the post-boot loader to run it again
    /// and not still queued in `pending_section_inits`).
    pub(super) fn static_ready(&self, d: DefId, a: u64) -> bool {
        !self.defer_section_inits && self.statics.get(&d) == Some(&a) && !DEFERRED_STATICS.lock().unwrap_or_else(|e| e.into_inner()).contains(&(self.self_ptr.0 as usize, d.0))
    }

    pub(super) fn static_error(&mut self, d: DefId, msg: String) {
        let def = self.prog.def(d);
        let at = self.pos_str(def.file, self.prog.files[def.file as usize].ast.item(def.item).lo);
        self.note_error(format!("{at}: {msg}"));
    }

    pub(super) fn static_addr_inner(&mut self, d: DefId) -> u64 {
        if let Some(&a) = self.statics.get(&d) {
            // its initializer needed a module the post-boot loader has loaded since: run it
            // again into the same storage (its symbol already names that address)
            if DEFERRED_STATICS.lock().unwrap_or_else(|e| e.into_inner()).remove(&(self.self_ptr.0 as usize, d.0)) {
                let (r, cert) = self.run_static(d, a);
                if r.is_none() {
                    if self.cache_target_only { return self.reject_static(d, a); }
                    if DEFERRED_ABORT.with(|f| f.get()) { crate::zone_alloc::kept_with(|| DEFERRED_STATICS.lock().unwrap_or_else(|e| e.into_inner()).insert((self.self_ptr.0 as usize, d.0))); }
                    return a;
                }
                self.note_static_cert(d, cert);
                let sym = self.syms.intern(crate::syms::SymKind::Static(d), a);
                crate::domain::capture_static(self, sym);
                crate::domain::materialize(self, sym);
            }
            if self.prog.def(d).kind == DefKind::ForeignStatic {
                crate::sections::retry_deferred(self, d);
            }
            cert_note_value(self, d, &[]);
            return a;
        }
        // a static of a link section, or a bound of one: the section's block (sections.rs)
        if let Some((group, bound)) = self.section_place(d) {
            return crate::sections::place(self, d, &group, bound);
        }
        // A static has its address before its value (Reference items/static-items: statics may
        // refer to each other's addresses, also cyclically): record the address first, then run
        // the initializer, so `static A: &T = &B; static B: &T = &A;` and `static mut S = &S as ..`
        // see the final addresses instead of recursing.
        let provided = self.provided.iter().any(|(k, _)| *k == self.prog.def(d).krate);
        if !provided {
            let t0 = crate::jit::wall_ns();
            if let Some((initial, size, align)) = unsafe { crate::cache::const_value_preplaced(self.self_ptr.0, d) } {
                let t1 = crate::jit::wall_ns();
                let buf = self.rw_data(size.max(1), align.max(8));
                crate::zone_alloc::kept_with(|| {
                    self.statics.insert(d, buf);
                    self.rt_static_initials.insert(d, initial);
                });
                self.syms.insert_static_span(buf, d, size);
                unsafe { std::ptr::copy_nonoverlapping(initial as *const u8, buf as *mut u8, size as usize) };
                let sym = self.syms.intern(crate::syms::SymKind::Static(d), buf);
                crate::domain::capture_static_sized(self, sym, size as usize);
                crate::domain::materialize(self, sym);
                if let Some(c) = self.cache.as_ref().map(|c| c.get()) {
                    let st = unsafe { &mut (*c).stats.static_value_ns };
                    st[0] += t1 - t0;
                    st[1] += crate::jit::wall_ns() - t1;
                    st[2] += 1;
                }
                return buf;
            }
            if self.defer_section_inits {
                if let Some((data_key, initial, size, align)) = unsafe { crate::cache::const_value_preplacing(self.self_ptr.0, d) } {
                    let t1 = crate::jit::wall_ns();
                    let buf = self.rw_data(size.max(1), align.max(8));
                    crate::zone_alloc::kept_with(|| self.statics.insert(d, buf));
                    self.syms.insert_static_span(buf, d, size);
                    self.pending_preplaced_statics.push((d, data_key, initial, buf, size));
                    if let Some(c) = self.cache.as_ref().map(|c| c.get()) {
                        let st = unsafe { &mut (*c).stats.static_value_ns };
                        st[0] += t1 - t0;
                    }
                    return buf;
                }
            }
        }
        let t = match self.tcx.const_ty(&self.prog, d) {
            Some(t) => t,
            None => {
                crate::zone_alloc::kept_with(|| self.statics.insert(d, 0));
                return 0;
            }
        };
        // Shared statics are reached through Provided symbols, never JIT-owned storage.
        // Report here too: callers such as global_asm and the initializer check can ignore 0.
        let refused = match provided.then(|| crate::provided::static_use(self, d, t)) {
            Some(crate::provided::StaticUse::Shared(_)) => Some(format!("could not evaluate static `{}`: its storage belongs to the loader and must be reached through its provided static symbol", self.prog.def_path(d))),
            Some(crate::provided::StaticUse::Refused(msg)) => Some(msg),
            _ => None,
        };
        if let Some(msg) = refused {
            self.static_error(d, msg);
            return 0;
        }
        let l = self.layout_of(t);
        let buf = self.rw_data(l.size.max(1) as u64, l.align.max(8) as u64);
        crate::zone_alloc::kept_with(|| self.statics.insert(d, buf));
        self.syms.insert_static_span(buf, d, l.size as u64);
        if self.defer_section_inits && !provided {
            self.pending_section_inits.push((d, t, buf, l.size as u64));
            return buf;
        }
        self.init_static(d, t, buf, l.size as u64)
    }

    /// Runs static `d`'s initializer (type `t`, `size` bytes) into its storage `buf`, its address
    /// already recorded; `buf`, or 0 when it has no value.
    pub(crate) fn finish_preplaced_static(&mut self, d: DefId, data_key: u128, initial: u64, buf: u64, size: u64) {
        if crate::cache::preplaced_data_live(self, data_key, initial) {
            let t1 = crate::jit::wall_ns();
            crate::zone_alloc::kept_with(|| self.rt_static_initials.insert(d, initial));
            unsafe { std::ptr::copy_nonoverlapping(initial as *const u8, buf as *mut u8, size as usize); }
            let sym = self.syms.intern(crate::syms::SymKind::Static(d), buf);
            crate::domain::capture_static_sized(self, sym, size as usize);
            crate::domain::materialize(self, sym);
            self.publish_ready_static(d, buf);
            if let Some(c) = self.cache.as_ref().map(|c| c.get()) {
                let st = unsafe { &mut (*c).stats.static_value_ns };
                st[1] += crate::jit::wall_ns() - t1;
                st[2] += 1;
            }
            return;
        }
        if let Some(t) = self.tcx.const_ty(&self.prog, d) {
            let a = self.init_static(d, t, buf, size);
            self.publish_ready_static(d, a);
        } else {
            self.reject_static(d, buf);
        }
    }

    pub(crate) fn init_static(&mut self, d: DefId, t: TyId, buf: u64, size: u64) -> u64 {
        // Restore the initial value into this run's writable storage. The cached
        // object is an immutable snapshot taken immediately after pure CTFE,
        // never the static's later (possibly mutated) contents.
        let t_trace = static_trace().then(cpu_ns);
        let t0 = crate::jit::wall_ns();
        if let Some((initial, stored_size, _)) = unsafe { crate::cache::const_value_preplaced(self.self_ptr.0, d) } {
            if stored_size == size {
                let t1 = crate::jit::wall_ns();
                crate::zone_alloc::kept_with(|| self.rt_static_initials.insert(d, initial));
                unsafe { std::ptr::copy_nonoverlapping(initial as *const u8, buf as *mut u8, size as usize); }
                let sym = self.syms.intern(crate::syms::SymKind::Static(d), buf);
                crate::domain::capture_static_sized(self, sym, size as usize);
                crate::domain::materialize(self, sym);
                if let Some(c) = self.cache.as_ref().map(|c| c.get()) {
                    let st = unsafe { &mut (*c).stats.static_value_ns };
                    st[0] += t1 - t0;
                    st[1] += crate::jit::wall_ns() - t1;
                    st[2] += 1;
                }
                if let Some(t_tr) = t_trace {
                    eprintln!("static-trace: cached {} {} {:.0} us", self.prog.syms.str(self.prog.crates[self.prog.def(d).krate as usize].name), self.prog.def_path(d), (cpu_ns() - t_tr) as f64 / 1e3);
                }
                return buf;
            }
        }
        let cached = unsafe { crate::cache::const_value(self.self_ptr.0, d, &[]) };
        let ctfe_code = self.stats.ctfe_code;
        let ran = cached.is_none().then(|| self.run_static(d, buf));
        if let Some(t0) = t_trace {
            let how = if cached.is_some() { "cached" } else if self.stats.ctfe_code != ctfe_code { "code" } else { "ctfe" };
            eprintln!("static-trace: {} {} {} {:.0} us", how, self.prog.syms.str(self.prog.crates[self.prog.def(d).krate as usize].name), self.prog.def_path(d), (cpu_ns() - t0) as f64 / 1e3);
        }
        if let Some(initial) = cached {
            crate::zone_alloc::kept_with(|| self.rt_static_initials.insert(d, initial));
            unsafe { std::ptr::copy_nonoverlapping(initial as *const u8, buf as *mut u8, size as usize); }
        } else if ran.as_ref().and_then(|r| r.0).is_none() {
            // needs a skipped module: evaluated again (same storage) once the outer compile
            // loaded it; the build using it fails meanwhile (DEFERRED_ABORT)
            if !self.cache_target_only && DEFERRED_ABORT.with(|a| a.get()) {
                crate::zone_alloc::kept_with(|| DEFERRED_STATICS.lock().unwrap_or_else(|e| e.into_inner()).insert((self.self_ptr.0 as usize, d.0)));
                return buf;
            }
            return self.reject_static(d, buf);
        } else {
            let cert = ran.map(|r| r.1).expect("ran");
            self.record_static(d, t, buf, &cert);
            self.note_static_cert(d, cert);
            self.validate_final(d, t, buf);
        }
        let sym = self.syms.intern(crate::syms::SymKind::Static(d), buf);
        crate::domain::capture_static_sized(self, sym, size as usize);
        // every other live domain gets its own copy of the new static (none: nothing to do)
        crate::domain::materialize(self, sym);
        buf
    }

    /// Runs static `d`'s initializer into its storage `buf`, with the certificate of its value.
    fn run_static(&mut self, d: DefId, buf: u64) -> (Option<u64>, ConstCert) {
        let pending = PendingInit::arm(self, d);
        let cert = CertGuard::begin(FnKey::Inst(d, Vec::new()));
        let r = self.run_init(d, Vec::new(), buf);
        pending.disarm();
        (r, cert.finish())
    }

    fn note_static_cert(&mut self, d: DefId, cert: ConstCert) {
        crate::zone_alloc::kept_with(|| self.const_certs.insert((d, Vec::new()), cert));
        note_const_inputs(self, d, &[]);
    }

    fn reject_static(&mut self, d: DefId, buf: u64) -> u64 {
        crate::zone_alloc::kept_with(|| self.statics.insert(d, 0));
        self.syms.remove_static_span(buf, d);
        0
    }

    /// A check validates the final value of a constant or static (rustc: validity of the result).
    pub(super) fn validate_final(&mut self, d: DefId, t: TyId, buf: u64) {
        if !self.prog.session.options.const_fuel { return; }
        if let Some(msg) = crate::ctfe::invalid_scalar(self, t, buf, 0) {
            let def = self.prog.def(d);
            let at = self.pos_str(def.file, self.prog.files[def.file as usize].ast.item(def.item).lo);
            self.note_error(format!("{}: E0080: {} [in {}]", at, msg, self.prog.def_path(d)));
        }
    }

    pub(super) fn eval_init(&mut self, d: DefId, args: Vec<TyId>, mutable: bool) -> Option<u64> {
        let t = self.tcx.type_of(&self.prog, d).ok()?;
        let t = self.tcx.tys.subst_erasing_regions(t, &args);
        let l = self.layout_of(t);
        let buf = if mutable {
            self.rw_data(l.size.max(1) as u64, l.align.max(8) as u64)
        } else {
            let b = self.data(&vec![0u8; l.size.max(1) as usize], l.align.max(8) as u64, crate::syms::DataKind::Typed(t));
            self.syms.set_data_name(b, const_name(self, d, &args));
            b
        };
        let r = self.run_init(d, args.clone(), buf);
        if r.is_some() { self.validate_final(d, t, buf); }
        // a constant's undefined bytes are 0 whichever way its initializer ran
        if r.is_some() && !mutable {
            crate::ctfe::zero_undefined(self, t, buf);
            // Initializer compilation may have inspected the object while it was incomplete.
            self.syms.set_data_kind(buf, crate::syms::DataKind::Typed(t));
            crate::sandbox::capture_initial_data(self, self.data_sym(buf));
        }
        r
    }

    /// ctfe::eval_into, then interpret_into for what it declines.
    /// A constant it reads that waits for the post-boot loader (NeedsLoad, const_eval_to_valtree) means no CTFE value: the initializer's code is built instead,
    /// and that build defers (DEFERRED_RETRY) with the caller's storage kept (static_addr).
    pub(crate) fn ctfe_eval_into(&mut self, d: DefId, args: &[TyId], buf: u64) -> bool {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::ctfe::eval_into(self, d, args, buf) || self.interpret_into(d, args, buf))) {
            Ok(ok) => ok,
            Err(p) if p.is::<crate::preempt::NeedsLoad>() => false,
            Err(p) => std::panic::resume_unwind(p),
        }
    }

    /// Evaluates the initializer with rustc's memory model (relax_types::const_eval::interp): `&mut`
    /// and raw pointers to locals, partly initialized values. Its memory becomes data objects whose
    /// relocations are the pointers the evaluation made, never words that look like addresses.
    /// Only where an initializer's code cannot run: elsewhere that code has the value.
    fn interpret_into(&mut self, d: DefId, args: &[TyId], buf: u64) -> bool {
        if !self.interpreted_initializers_only() || self.prog.session.options.ctfe == crate::options::Ctfe::Off || self.ptr_bytes() != 8 { return false; }
        let placed = relax_types::const_eval::interp::export_item(&self.prog, &self.tcx, &self.lay, d, args)
            .and_then(|value| self.place_exported(d, args, value, buf));
        if let Err(why) = &placed {
            crate::ctfe::add_failure(why);
            if crate::ctfe::trace_on() { eprintln!("ctfe: {}: {why}", self.prog.def_path(d)); }
        }
        placed.is_ok()
    }

    /// Stores the exported `value` of const/static `d` in `buf`, the memory it reaches in data objects.
    fn place_exported(&mut self, d: DefId, args: &[TyId], value: relax_types::const_eval::interp::ExportedValue, buf: u64) -> Result<(), String> {
        use crate::syms::DataKind;
        use relax_types::const_eval::interp::ExportTarget;
        let t = self.tcx.const_ty(&self.prog, d).map(|t| self.tcx.tys.subst_erasing_regions(t, args)).ok_or("no type")?;
        if self.layout_of(t).size as usize != value.allocs[0].bytes.len() { return Err("the value's size is not its type's".into()); }
        // a data image finds what a word points to by its address (aot_kernel::materialize_data): outside
        // its target it would name another object
        for r in value.allocs.iter().flat_map(|a| &a.relocs) {
            let inside = match r.target {
                ExportTarget::Function(_) => r.addend == 0,
                // (an object keeps the address one past its end, Unit::data)
                ExportTarget::Alloc(n) => r.addend <= value.allocs[n as usize].bytes.len() as u64,
                // (a static does not: Syms::static_span_containing)
                ExportTarget::Static(s) => {
                    let size = self.layout_of(self.tcx.const_ty(&self.prog, s).ok_or("no type of a static")?).size as u64;
                    r.addend == 0 || r.addend < size
                }
            };
            if !inside {
                return Err(match r.target {
                    ExportTarget::Function(_) => "a pointer with an offset into a function".into(),
                    ExportTarget::Alloc(_) => "a pointer outside the memory it was made from".into(),
                    ExportTarget::Static(s) => format!("a pointer outside static {}", self.prog.def_path(s)),
                });
            }
        }
        // statics and functions first: one without an address leaves nothing half made
        let mut items = HashMap::new();
        for r in value.allocs.iter().flat_map(|a| &a.relocs) {
            let at = match r.target {
                ExportTarget::Alloc(0) => return Err("a pointer to the value itself".into()),
                ExportTarget::Alloc(_) => continue,
                _ if items.contains_key(&r.target) => continue,
                ExportTarget::Static(s) => {
                    let addr = self.ctfe_static_addr(s).ok_or_else(|| format!("static {} has no address", self.prog.def_path(s)))?;
                    (addr, self.static_sym(s))
                }
                ExportTarget::Function(f) => {
                    let Some(at) = crate::ctfe::fn_address(self, f) else {
                        return Err(format!("function {} has no address", crate::typeck::ty_to_string(false, &self.prog, &self.tcx, f)));
                    };
                    at
                }
            };
            items.insert(r.target, at);
        }
        // every object has its address before any is written: they may point at each other
        let placed: Vec<Option<(u64, relax_backend::rir::Sym)>> = value.allocs.iter().enumerate().map(|(i, a)| {
            if i == 0 || a.bytes.is_empty() { return None; }
            let at = if a.mutable { self.rw_data_obj(a.bytes.len() as u64, a.align, DataKind::Relocs(Vec::new())) }
                else if a.relocs.is_empty() { self.data_dedup(&a.bytes, a.align) }
                else { self.data(&a.bytes, a.align, DataKind::Relocs(Vec::new())) };
            Some((at, self.data_sym(at)))
        }).collect();
        for (i, a) in value.allocs.iter().enumerate() {
            let mut bytes = a.bytes.clone();
            let mut relocs = Vec::with_capacity(a.relocs.len());
            for r in &a.relocs {
                let target = match r.target {
                    ExportTarget::Alloc(n) => placed[n as usize],
                    item => items.get(&item).copied(),
                };
                let addr = match (target, r.target) {
                    (Some((addr, sym)), _) => { relocs.push((r.offset as u32, sym.plus(r.addend as i64))); addr }
                    // zero-sized memory has no storage: its address is its alignment
                    (None, ExportTarget::Alloc(n)) => value.allocs[n as usize].align,
                    (None, _) => unreachable!("placed above"),
                };
                bytes[r.offset as usize..r.offset as usize + 8].copy_from_slice(&addr.wrapping_add(r.addend).to_le_bytes());
            }
            if i == 0 {
                // the item's own storage is read by its type: a pointer its type does not show
                // would stay an address of this process
                let words = crate::syms::value_pointer_offsets(self, t, &bytes).map(|mut w| { w.sort_unstable(); w });
                if !words.is_some_and(|w| relocs.iter().all(|(o, _)| w.binary_search(o).is_ok())) { return Err("a pointer its type does not show".into()); }
                // SAFETY: the initializer's caller allocated buf for this type's layout, whose
                // size the value has.
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, bytes.len()) };
            } else if let (Some((at, _)), false) = (placed[i], a.relocs.is_empty() && !a.mutable) {
                // SAFETY: the object was allocated above with this many bytes.
                unsafe { write_bytes(at, &bytes) };
                self.syms.set_data_kind(at, DataKind::Relocs(relocs));
            }
        }
        for (def, args) in value.bodies { cert_note_body(|| FnKey::Inst(def, args)); }
        Ok(())
    }

    /// relax_types::const_eval::interp for a non-generic constant, static or anonymous constant of a
    /// validated crate: its verdict.
    pub(super) fn check_initializer(&mut self, d: DefId) -> InterpVerdict {
        use relax_types::const_eval::interp::{check_item, Outcome};
        let def = self.prog.def(d);
        if !self.prog.crates[def.krate as usize].validate || !matches!(def.kind, DefKind::Const | DefKind::Static | DefKind::AnonConst) { return InterpVerdict::None; }
        let checked = match self.interp_ahead.remove(&d) { Some(o) => o, None => check_item(&self.prog, &self.tcx, d) };
        #[cfg(test)]
        if matches!(checked.outcome, Outcome::Ok) { INTERP_STEPS.with(|c| c.set(Some((d, checked.steps)))); }
        // its long_running_const_eval lint and progress warnings, in the order the evaluation met them
        for r in &checked.long_running {
            use relax_types::const_eval::interp::{LongRunning, LONG_RUNNING_MESSAGE};
            let lint = &relax_types::lint::LONG_RUNNING_CONST_EVAL;
            match r {
                LongRunning::Lint { span, scope } => relax_types::lint::emit_scoped(&self.prog, *scope, lint, span.file, span.lo, LONG_RUNNING_MESSAGE),
                LongRunning::Progress { span } => relax_types::lint::progress_warning(&self.prog, d, lint, span.file, span.lo, LONG_RUNNING_MESSAGE),
            }
        }
        match checked.outcome {
            // the deny-level lint, reported above: no value, as rustc stops there
            Outcome::LongRunning => InterpVerdict::Rejected,
            Outcome::Error(span, msg) => {
                let e = if msg.starts_with('E') { self.prog.record_error(span.file, span.lo, "typeck", msg) } else { self.prog.record_uncoded_error(span.file, span.lo, "typeck", msg) };
                self.errors.push(e);
                InterpVerdict::Rejected
            }
            Outcome::Unsupported(why) => {
                if interp_trace() { eprintln!("interp: {}: unsupported: {why}", self.prog.def_path(d)); }
                InterpVerdict::None
            }
            Outcome::Ok => InterpVerdict::Accepted,
        }
    }

    /// Runs the initializer of const/static `d` into `buf`.
    pub(super) fn run_init(&mut self, d: DefId, args: Vec<TyId>, buf: u64) -> Option<u64> {
        owner::pure_note(owner::PURE_BG_EVAL);
        owner::forbid_in_publish("initializer", u32::MAX);
        // a sandboxed module's initializer is evaluated (here, or as code: both run the host's
        // way, outside the module's arena) only once the refusal and the const check passed it
        if crate::modules::any_module_crate() || crate::modules::checking_front() {
            if let Some(errs) = crate::modules::initializer_refusal(self, d, &args) {
                for e in errs {
                    if !self.errors.contains(&e) { self.note_error(e); }
                }
                return None;
            }
        }
        // `makepad check`: the check-mode interpreter first (rustc's CTFE undefined-behaviour,
        // mutable-global and final-value checks; diagnostics only). An evaluation it rejects is not
        // run here, as rustc stops at the error; one it accepted runs with no step limit.
        let t_interp = cpu_ns();
        let verdict = if self.prog.session.options.const_fuel && args.is_empty() { self.check_initializer(d) } else { InterpVerdict::None };
        INIT_NS[0].fetch_add(cpu_ns() - t_interp, Ordering::Relaxed);
        if verdict == InterpVerdict::Rejected { return None; }
        let limited = verdict == InterpVerdict::None;
        let _census_context = self.exec_context(false);
        let options = &self.prog.session.clone().options;
        // An initializer outside the CTFE subset has its code cached: its constant-evaluation
        // twin's, recorded when an earlier run fell back to code. Trying CTFE first would
        // type-check the bodies it calls on every warm launch (std's STDOUT under println!).
        // Verification mode still evaluates both implementations.
        if !self.interpreted_initializers_only()
            && !crate::ctfe::check_mode(options)
            && self.cache.as_ref().is_some_and(|c| c.mode != crate::cache::Mode::Verify)
            && crate::reload::edited_crates().is_empty()
        {
            let base = self.fn_id(FnKey::Inst(d, args.clone()));
            let id = crate::ctfe_twin::twin(self, base);
            let mut cache = self.cache.take();
            let cached = cache.as_mut().is_some_and(|c| c.has(self, id));
            self.cache = cache;
            if cached {
                return self.run_init_code(d, args, buf, limited);
            }
        }
        // tables and other plain-data initializers: evaluated to bytes, no code (ctfe.rs)
        let t0 = cpu_ns();
        if !self.interpreted_initializers_only() && crate::ctfe::check_mode(options) {
            let t = self.tcx.const_ty(&self.prog, d).map(|t| self.tcx.tys.subst_erasing_regions(t, &args));
            if let Some(t) = t {
                let l = self.layout_of(t);
                let tmp = self.rw_data(l.size.max(1) as u64, l.align.max(8) as u64);
                let ok = self.ctfe_eval_into(d, &args, tmp);
                self.stats.ctfe_ns += cpu_ns() - t0;
                if ok {
                    self.stats.ctfe_data += 1;
                    let base = self.fn_id(FnKey::Inst(d, args.clone()));
                    let id = crate::ctfe_twin::twin(self, base);
                    let entry = self.entry(id);
                    self.exec_note(id, crate::exec_profile::CALL);
                    self.exec_event(id, "call");
                    let result = { let _scope = ConstEvalScope::enter(&self.prog, d, limited); unsafe { call_jit_initializer(self as *mut Unit, entry, buf) } };
                    match result {
                        Ok(_) if crate::ctfe::same_value(self, t, tmp, buf, 0) => return Some(buf),
                        Ok(_) => self.note_error(format!("CTFE MISMATCH in {}", self.prog.def_path(d))),
                        // Use the normal deferred-initialization retry and error path.
                        Err(_) => return self.run_init_code(d, args, buf, limited),
                    }
                    return None;
                }
                // A failed check-mode evaluation already checked this initializer. Do not
                // repeat the same evaluation before falling back to its executable body.
                return self.run_init_code(d, args, buf, limited);
            }
        }
        let ok = self.ctfe_eval_into(d, &args, buf);
        self.stats.ctfe_ns += cpu_ns() - t0;
        INIT_NS[1].fetch_add(cpu_ns() - t0, Ordering::Relaxed);
        if ok {
            self.stats.ctfe_data += 1;
            return Some(buf);
        }
        if self.interpreted_initializers_only() {
            let why = crate::ctfe::last_failure().unwrap_or_else(|| "unsupported initializer".to_string());
            self.note_error(format!("{}: target-only CTFE failed ({why})", self.prog.def_path(d)));
            return None;
        }
        let t1 = cpu_ns();
        let r = self.run_init_code(d, args, buf, limited);
        INIT_NS[2].fetch_add(cpu_ns() - t1, Ordering::Relaxed);
        r
    }

    /// Records static `d`'s initial value (of type `t`, just evaluated into `buf`, by CTFE or by
    /// running its initializer's code) as the value entry the next run copies into its storage
    /// instead of running the initializer: an immutable snapshot taken before any other code
    /// sees the static, keyed by the static and the fingerprints of the crates it is made of.
    pub(super) fn record_static(&mut self, d: DefId, t: TyId, buf: u64, cert: &ConstCert) {
        let writable = self.cache.as_ref().is_some_and(|c| c.mode != crate::cache::Mode::ReadOnly);
        if !self.cache_target_only && !writable {
            return;
        }
        // Register the destination first, so self/cross-static references
        // serialize as symbols, not addresses of the snapshot copy.
        self.syms.intern(crate::syms::SymKind::Static(d), buf);
        let l = self.layout_of(t);
        let bytes = unsafe { std::slice::from_raw_parts(buf as *const u8, l.size as usize) }.to_vec();
        let initial = self.data(&bytes, l.align.max(8) as u64, crate::syms::DataKind::Typed(t));
        crate::ctfe::zero_undefined(self, t, initial);
        crate::zone_alloc::kept_with(|| self.rt_static_initials.insert(d, initial));
        if !writable { return; }
        // During the startup image's prelink the entry waits for the next flush: its
        // certificate's walk (the dependency graph's load) stays off the start.
        if self.cache.as_ref().is_some_and(|c| c.in_prelink) {
            let c = self.cache.as_ref().map(|c| c.get()).unwrap();
            unsafe { (*c).defer_const_record(self, d, initial, cert.clone()); }
            return;
        }
        if let Some(mut cache) = self.cache.take() {
            cache.record_const(self, d, &[], initial, cert);
            self.cache = Some(cache);
        }
    }

    /// Runs the initializer of const/static `d` as code (its constant-evaluation twin, ctfe_twin.rs)
    /// into `buf`; `limited`: ConstEvalScope's.
    pub(super) fn run_init_code(&mut self, d: DefId, args: Vec<TyId>, buf: u64, limited: bool) -> Option<u64> {
        if self.interpreted_initializers_only() {
            let mode = if self.aot_target { "target AOT" } else { "target cache" };
            self.note_error(format!("{}: host JIT initializer execution is forbidden in {mode} mode", self.prog.def_path(d)));
            return None;
        }
        self.stats.ctfe_code += 1;
        cert_note_code();
        if crate::ctfe::trace_on() {
            eprintln!("ctfe: compiled {}", self.prog.def_path(d));
        }
        let base = self.fn_id(FnKey::Inst(d, args));
        let id = crate::ctfe_twin::twin(self, base);
        let mut r;
        loop {
            let entry = self.entry(id);
            self.exec_note(id, crate::exec_profile::CALL);
            self.exec_event(id, "call");
            compile_watch(Some((&format!("running initializer {}", self.prog.def_path(d)), 0)));
            r = {
                let _scope = ConstEvalScope::enter(&self.prog, d, limited);
                let r = unsafe { call_jit_initializer(self as *mut Unit, entry, buf) };
                #[cfg(test)]
                note_native_steps(&self.prog, d);
                r
            };
            compile_watch(None);
            // a compile the code reached was cancelled (a nested request blocked by an earlier
            // one): no value and no error -- the request is cancelled here, in Rust frames
            if BUSY_PENDING.with(|b| b.replace(false)) {
                std::panic::resume_unwind(Box::new(crate::preempt::OwnerBusy));
            }
            // Evaluated outside any build (statics initialized before main, the prelink): no
            // outer compile above to retry it, so the post-boot loader loads what its build
            // missed right here, and it runs again.
            let deferred = matches!(&r, Err(p) if p.message.contains(DEFERRED_RETRY)) && BUILD_DEPTH.with(|d| d.get()) == 0;
            if !(deferred && unsafe { load_deferred(self as *mut Unit, id) }) { break; }
        }
        match r {
            Ok(_) => Some(buf),
            // in a build, or while linking cached code (the link fails, the slot is built, and
            // that build defers): not an error of the program
            Err(p) if p.message.contains(DEFERRED_RETRY) && (BUILD_DEPTH.with(|d| d.get()) > 0 || crate::cache::linking(self)) => {
                if crate::ctfe::trace_on() {
                    eprintln!("ctfe: {}: deferred: {}", self.prog.def_path(d), p.message);
                }
                DEFERRED_ABORT.with(|a| a.set(true));
                None
            }
            // the initializer did not compile (its type check failed): that error is reported
            // already, and rustc reports no evaluation error for it
            Err(p) if p.message.starts_with("compile error in ") => {
                if crate::ctfe::trace_on() {
                    eprintln!("ctfe: {}: its code did not compile: {}", self.prog.def_path(d), p.message);
                }
                None
            }
            Err(p) => {
                // the deny-by-default lint, not an evaluation error: no code (an error of the
                // program all the same, not one of Relax's)
                let code = if p.kind == LONG_RUNNING_KIND { relax_front::diagnostics::UNCODED_PREFIX } else { "E0080: " };
                let m = format!("{}: {}{} [in {}]", self.ctfe_error_location(d, id, &p), code, if p.kind == LONG_RUNNING_KIND { p.message.clone() } else { ctfe_error_message(&p.message) }, self.prog.def_path(d));
                // rustc rejects a program whose constant or static cannot be evaluated (E0080);
                // `makepad run` ends here instead of running on with a zeroed or null value
                // (`makepad test` / `live` keep it recoverable, as for compile errors)
                if COMPILE_ERRORS_FATAL.load(Ordering::Relaxed) {
                    eprintln!("relax: {} -- the program cannot run past it (rustc rejects it)", m);
                    if !crate::domain::crash_current(&m) {
                        crate::os::proc::exit(101);
                    }
                }
                // queries.rs:58-108: evaluation errors return to the caller;
                // const_eval_resolve turns this into Reported.
                if crate::ctfe::trace_on() {
                    eprintln!("ctfe: {}: its code failed: {}", self.prog.def_path(d), m);
                }
                self.note_error(m);
                None
            }
        }
    }

    /// Where a failed initializer of const/static `d` is reported (rustc E0080's span: the
    /// failing expression in the initializer): the panic's site when it is in `d`'s file, else
    /// the const item itself (the failure was in a const fn or std it called).
    pub(super) fn ctfe_error_location(&self, d: DefId, init: u32, p: &PanicInfo) -> String {
        // the initializer's own frame: where it called the failing const fn (rustc's span; the
        // const fn's frames are its notes)
        let def = self.prog.def(d);
        // (a location in another file is a const fn inlined into the initializer: rustc's span
        // is in the constant itself)
        let own = self.prog.file_paths.get(def.file as usize).map(|f| format!("{}:", f));
        for &pc in &p.frames {
            for at in [pc, pc.wrapping_sub(1)] {
                if self.find_fn(at) == Some(init) {
                    if let Some((_, loc)) = self.pc_to_src(at) {
                        if loc.matches(':').count() >= 2 && own.as_ref().map_or(true, |o| loc.starts_with(o)) { return loc; }
                    }
                }
            }
        }
        let site = self.sites.lock().unwrap_or_else(|e| e.into_inner()).get(p.site as usize).map(|st| (st.file, st.pos));
        match site {
            Some((f, pos)) if f == def.file => self.pos_str(f, pos),
            _ if !p.location.is_empty() && self.prog.file_paths.get(def.file as usize).is_some_and(|f| p.location.starts_with(&format!("{}:", f))) => p.location.clone(),
            _ => self.pos_str(def.file, self.prog.files[def.file as usize].ast.item(def.item).lo),
        }
    }

    /// Source position -> "file:line:col".
    pub fn pos_str(&self, file: u32, pos: u32) -> String {
        match (self.prog.files.get(file as usize), self.prog.file_paths.get(file as usize)) {
            (Some(f), Some(p)) => {
                let (l, c) = f.line_col(pos);
                format!("{}:{}:{}", p, l, c)
            }
            _ => "source position unknown".to_string(),
        }
    }

    /// Lookup PC (an instruction's address, or a return address minus one) -> (fn slot,
    /// source position of the instruction containing it)
    pub fn pc_to_src(&self, pc: u64) -> Option<(u32, String)> {
        let id = self.find_fn(pc)?;
        Some(self.src_at(id, pc, true))
    }
}

// Static Linux residents can link functions directly without exporting them
// through dlsym. Keep their names and addresses together for both the ELF
// reader (mkp_jit_symbols) and the running loader, even after symbol stripping.
#[cfg(all(target_os = "linux", target_env = "gnu", not(relax)))]
mod linked_linux {
    use std::ffi::c_void;

    unsafe extern "C" {
        fn getifaddrs(list: *mut *mut c_void) -> i32;
        fn freeifaddrs(list: *mut c_void);
        fn getgid() -> u32;
        fn getpgrp() -> i32;
        fn setrlimit(resource: i32, limit: *const [u64; 2]) -> i32;
        fn tcdrain(fd: i32) -> i32;
        fn tcflush(fd: i32, queue: i32) -> i32;
        fn unshare(flags: i32) -> i32;
        fn wait4(pid: i32, status: *mut i32, options: i32, usage: *mut [i64; 18]) -> i32;
    }

    #[repr(C)]
    struct Symbol { name: &'static str, address: *const () }
    // SAFETY: the table holds only immutable names and process-lifetime function addresses.
    unsafe impl Sync for Symbol {}

    #[used]
    #[link_section = "mkp_jit_symbols"]
    static HOST_SYMBOLS: [Symbol; 9] = [
        Symbol { name: "freeifaddrs", address: freeifaddrs as *const () },
        Symbol { name: "getgid", address: getgid as *const () },
        Symbol { name: "getifaddrs", address: getifaddrs as *const () },
        Symbol { name: "getpgrp", address: getpgrp as *const () },
        Symbol { name: "setrlimit", address: setrlimit as *const () },
        Symbol { name: "tcdrain", address: tcdrain as *const () },
        Symbol { name: "tcflush", address: tcflush as *const () },
        Symbol { name: "unshare", address: unshare as *const () },
        Symbol { name: "wait4", address: wait4 as *const () },
    ];

    pub(super) fn find(name: &str) -> Option<u64> {
        HOST_SYMBOLS.iter().find(|s| s.name == name).map(|s| s.address as u64)
    }
}

pub(super) fn process_symbol(link: &str) -> Option<u64> {
    let name = std::ffi::CString::new(link).ok()?;
    // SAFETY: the symbol name is live and NUL-terminated for this lookup.
    let p = unsafe { os::proc::find(name.as_ptr().cast()) };
    if !p.is_null() { return Some(p as u64); }
    #[cfg(all(target_os = "linux", target_env = "gnu", not(relax)))]
    if let Some(a) = linked_linux::find(link) { return Some(a); }
    None
}

/// Data exported directly by the loader, including in stripped images.
pub(super) fn loader_static(name: &[u8]) -> Option<usize> {
    match name {
        b"relax_retry_on" => Some(&crate::inspect::events::RELAX_RETRY_ON as *const _ as usize),
        b"__relax_recording" | b"relax_recording" => Some(&crate::inspect::timeline::RELAX_RECORDING as *const _ as usize),
        _ => None,
    }
}

/// The program's `std::process::abort()`: an app beside its host ends alone (domain.rs), any other
/// program's process gets its SIGABRT.
#[cfg(unix)]
extern "C" fn recorded_abort() -> ! {
    crate::domain::abort_current("aborted");
    std::process::abort()
}

/// Symbols the loader provides to the programs it runs (found through dlsym).
pub(crate) fn loader_symbol(name: &[u8]) -> Option<usize> {
    match name {
        #[cfg(unix)]
        b"exit" => Some(recorded_exit as *const () as usize),
        #[cfg(unix)]
        b"abort" => Some(recorded_abort as *const () as usize),
        #[cfg(unix)]
        b"fork" => Some(relax_fork as *const () as usize),
        // the loader keeps these itself (rand 0.8's ReseedingRng registers its fork handler at its
        // first use): libc would call them after the run's end
        #[cfg(unix)]
        b"pthread_atfork" => Some(crate::domain_res::pthread_atfork as *const () as usize),
        // (the C library's atexit is there too; and a handler in its list would run after this
        // thread's locals are gone, where a lazy compile of it cannot run: makepad-remote's cleanup)
        b"atexit" => Some(os::proc::program_atexit as *const () as usize),
        b"__relax_precompile" => Some(relax_precompile as *const () as usize),
        // the image base a PE linker defines in every image (its DOS header, the module's
        // HINSTANCE, which winit's get_instance_handle reads): JIT code is in no image, so the
        // executable's, as in a program linked into it (relax issue 187: not found, and every
        // winit app panicked at its first window)
        #[cfg(windows)]
        b"__ImageBase" => os::proc::exe_image_base(),
        #[cfg(unix)]
        b"__relax_fork_exec" => Some(crate::forkexec::relax_fork_exec as *const () as usize),
        #[cfg(unix)]
        b"__relax_fork_exec_done" => Some(crate::forkexec::relax_fork_exec_done as *const () as usize),
        b"relax_allocator_swap" => Some(relax_allocator_swap as *const () as usize),
        b"relax_set_panic_hook" => Some(relax_set_panic_hook as *const () as usize),
        b"relax_std_default_hook" => Some(relax_std_default_hook as *const () as usize),
        // std::backtrace (std/std/backtrace.rs): the thread's frames, and their names
        b"relax_backtrace_capture" => Some(crate::inspect::backtrace::relax_backtrace_capture as *const () as usize),
        b"relax_backtrace_resolve" => Some(crate::inspect::backtrace::relax_backtrace_resolve as *const () as usize),
        // what observers cost the program and what the runtime's own threads run and wait for: one count for the
        // host's endpoint and every copy of makepad-remote the program runs, whichever crates bind
        b"relax_served_ns" => Some(makepad_remote::served_count() as *const std::sync::atomic::AtomicU64 as usize),
        b"relax_runtime_cpu_ns" => Some(crate::inspect::instrument::relax_runtime_cpu_ns as *const () as usize),
        b"relax_track_handles" => Some(crate::domain_res::relax_track_handles as *const () as usize),
        b"relax_held_handles" => Some(crate::domain_res::relax_held_handles as *const () as usize),
        b"relax_runtime_waited_ns" => Some(crate::inspect::instrument::relax_runtime_waited_ns as *const () as usize),
        b"relax_set_payload_end" => Some(relax_set_payload_end as *const () as usize),
        b"relax_alloc_error" => Some(crate::os::fault::relax_alloc_error as *const () as usize),
        b"relax_app_main" => Some(relax_app_main as *const () as usize),
        b"relax_confine_roots" => Some(crate::run::relax_confine_roots as *const () as usize),
        b"relax_first_present" => Some(relax_first_present as *const () as usize),
        b"relax_report_present" => Some(relax_report_present as *const () as usize),
        b"relax_frame_done" => Some(crate::postframe::relax_frame_done as *const () as usize),
        b"relax_frame_patch" => Some(crate::postframe::relax_frame_patch as *const () as usize),
        b"relax_quit_requested" => Some(crate::run::relax_quit_requested as *const () as usize),
        b"relax_quit_started" => Some(crate::run::relax_quit_started as *const () as usize),
        b"__relax_main_hosted" => Some(crate::run::relax_main_hosted as *const () as usize),
        b"__relax_guard_enter" => Some(__relax_guard_enter as *const () as usize),
        b"__relax_guard_leave" => Some(__relax_guard_leave as *const () as usize),
        // Relax's std reads virtual files (git runs) through these (vfs.rs)
        b"relax_vfs_stat" => Some(crate::vfs::relax_vfs_stat as *const () as usize),
        b"relax_vfs_read" => Some(crate::vfs::relax_vfs_read as *const () as usize),
        b"relax_vfs_list" => Some(crate::vfs::relax_vfs_list as *const () as usize),
        b"relax_vfs_mounts" => Some(crate::vfs::relax_vfs_mounts as *const () as usize),
        b"relax_vfs_release" => Some(crate::vfs::relax_vfs_release as *const () as usize),
        b"relax_vfs_edit" => Some(crate::vfs::relax_vfs_edit as *const () as usize),
        b"relax_vfs_note" => Some(crate::reload::relax_vfs_note as *const () as usize),
        b"relax_store_file" => Some(crate::vfs::relax_store_file as *const () as usize),
        // `"..".parse::<TokenStream>()` in JIT-run proc macros (std proc_macro; pmhost.rs)
        b"relax_pm_parse" => Some(crate::pmhost::relax_pm_parse as *const () as usize),
        b"relax_pm_getenv" => Some(crate::pmhost::relax_pm_getenv as *const () as usize),
        // Relax std: the program's view of the environment, and the host's values for its plumbing
        b"__relax_env_snapshot" => Some(relax_base::progenv::env_snapshot as *const () as usize),
        b"__relax_spawn_env" => Some(relax_base::progenv::spawn_env as *const () as usize),
        b"__relax_prepared_bin" => Some(relax_base::progenv::prepared_bin as *const () as usize),
        // a build script's `$RUSTC` questions, answered in this process (tool.rs)
        b"__relax_tool_spawn" => Some(crate::tool::relax_tool_spawn as *const () as usize),
        b"__relax_tool_wait" => Some(crate::tool::relax_tool_wait as *const () as usize),
        b"__relax_tool_release" => Some(crate::tool::relax_tool_release as *const () as usize),
        #[cfg(unix)]
        b"__relax_host_getenv" => Some(relax_base::progenv::host_getenv as *const () as usize),
        #[cfg(windows)]
        b"__relax_host_getenv_w" => Some(relax_base::progenv::host_get_environment_variable_w as *const () as usize),
        b"__relax_exit" => Some(__relax_exit as *const () as usize),
        #[cfg(unix)]
        b"__relax_anon_fd" => Some(relax_anon_fd as *const () as usize),
        b"__relax_self_spawn" => Some(crate::run::relax_self_spawn as *const () as usize),
        // makepad inspect's timeline: makepad's UI phases (platform thread/ui_hang.rs), Relax std's
        // futex wakes and the recording flag they check
        // makepad inspect's retry boundaries (makepad's event dispatch)
        b"relax_retry_enter" => Some(crate::inspect::events::relax_retry_enter as *const () as usize),
        b"relax_retry_leave" => Some(crate::inspect::events::relax_retry_leave as *const () as usize),
        b"relax_retry_take" => Some(crate::inspect::events::relax_retry_take as *const () as usize),
        // makepad inspect's probes: std::relax::probe (Relax std relax.rs)
        b"__relax_probe_emit" => Some(crate::inspect::probes::relax_probe_emit as *const () as usize),
        b"__relax_probe_result" => Some(crate::inspect::eval::relax_probe_result as *const () as usize),
        b"__relax_probe_count" => Some(crate::inspect::probes::relax_probe_count as *const () as usize),
        b"__relax_probe_hist" => Some(crate::inspect::probes::relax_probe_hist as *const () as usize),
        b"__relax_probe_sample" => Some(crate::inspect::probes::relax_probe_sample as *const () as usize),
        b"__relax_probe_pause" => Some(crate::inspect::probes::relax_probe_pause as *const () as usize),
        b"relax_register_inspect" => Some(crate::inspect::relax_register_inspect as *const () as usize),
        b"relax_inspect_asker" => Some(crate::inspect::relax_inspect_asker as *const () as usize),
        b"relax_register_remote_service" => Some(crate::inspect::relax_register_remote_service as *const () as usize),
        b"relax_register_remote_service_data" => Some(crate::inspect::relax_register_remote_service_data as *const () as usize),
        b"relax_gpu_span" => Some(crate::inspect::timeline::relax_gpu_span as *const () as usize),
        b"relax_flight_mark" => Some(crate::inspect::flightrec::relax_flight_mark as *const () as usize),
        b"relax_flight_input" => Some(crate::inspect::flightrec::relax_flight_input as *const () as usize),
        b"relax_flight_on" => Some(crate::inspect::flightrec::relax_flight_on as *const () as usize),
        b"relax_span_begin" => Some(crate::inspect::timeline::relax_span_begin as *const () as usize),
        b"relax_span_end" => Some(crate::inspect::timeline::relax_span_end as *const () as usize),
        b"__relax_wake" => Some(crate::inspect::timeline::relax_wake as *const () as usize),
        // std::relax::realtime: code a real-time thread runs is compiled ahead
        b"__relax_realtime" => Some(__relax_realtime as *const () as usize),
        b"__relax_realtime_ready" => Some(__relax_realtime_ready as *const () as usize),
        b"__relax_realtime_compiled" => Some(__relax_realtime_compiled as *const () as usize),
        b"__relax_realtime_lazy" => Some(__relax_realtime_lazy as *const () as usize),
        b"__relax_realtime_misses" => Some(__relax_realtime_misses as *const () as usize),
        b"__relax_realtime_holes" => Some(__relax_realtime_holes as *const () as usize),
        b"__relax_realtime_arm" => Some(__relax_realtime_arm as *const () as usize),
        b"__relax_realtime_thread" => Some(__relax_realtime_thread as *const () as usize),
        // makepad inspect's wait registry: program lock / condvar / park waits (Relax's std sync/raw.rs)
        b"__relax_wait_enter" => Some(crate::inspect::relax_wait_enter as *const () as usize),
        b"__relax_wait_leave" => Some(crate::inspect::relax_wait_leave as *const () as usize),
        b"__relax_wait_interrupted" => Some(crate::inspect::relax_wait_interrupted as *const () as usize),
        // the domain a thread runs in (domain.rs): a thread std starts inherits its parent's
        b"__relax_domain_base" => Some(crate::domain::relax_domain_base as *const () as usize),
        b"__relax_domain_id" => Some(crate::domain::relax_domain_id as *const () as usize),
        b"__relax_thread_spawn" => Some(crate::domain_threads::spawn as *const () as usize),
        b"__relax_domain_name" => Some(crate::domain::relax_domain_name as *const () as usize),
        b"__relax_test_inherit" => Some(crate::harness::reach::inherit as *const () as usize),
        b"__relax_test_adopt" => Some(crate::harness::reach::adopt as *const () as usize),
        b"__relax_test_cancel" => Some(crate::harness::reach::cancel as *const () as usize),
        // a pooled test worker between two tests (std::relax::test)
        b"__relax_test_reset_tls" => Some(relax_test_reset_tls as *const () as usize),
        // a runtime under Relax keeps its block pointer in a word of the outermost runtime's block
        b"__relax_tls_cell" => Some(relax_tls_cell as *const () as usize),
        b"__relax_host_jit_code" => Some(relax_host_jit_code as *const () as usize),
        b"__relax_host_switch_return_pc" => Some(relax_host_switch_return_pc as *const () as usize),
        b"__relax_host_code_bounds" => Some(relax_host_code_bounds as *const () as usize),
        // a loader run as the program: the run's parent this runner took (restart_parent.rs)
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        b"__relax_host_restart_parent" => Some(crate::restart_parent::relax_host_restart_parent as *const () as usize),
        b"__relax_sstack" => Some(crate::sstack::relax_sstack as *const () as usize),
        b"__relax_sstack_grow" => Some(crate::sstack::relax_sstack_grow as *const () as usize),
        b"__relax_sstack_trim" => Some(crate::sstack::relax_sstack_trim as *const () as usize),
        b"__relax_key_create" => Some(crate::domain_threads::key_create as *const () as usize),
        b"__relax_key_delete" => Some(crate::domain_threads::key_delete as *const () as usize),
        b"__relax_key_get" => Some(crate::domain_threads::key_get as *const () as usize),
        b"__relax_key_set" => Some(crate::domain_threads::key_set as *const () as usize),
        // the calling thread's stack and heap as the program runs on them (program_os.rs)
        #[cfg(any(target_os = "linux", target_os = "android"))]
        b"pthread_getattr_np" => Some(crate::program_os::pthread_getattr_np as *const () as usize),
        // a thread named as RELAX_RT_THREADS lists: a real-time thread is live (program_os.rs)
        #[cfg(any(target_os = "linux", target_os = "android"))]
        b"pthread_setname_np" => Some(crate::program_os::pthread_setname_np as *const () as usize),
        #[cfg(target_vendor = "apple")]
        b"pthread_get_stackaddr_np" => Some(crate::program_os::pthread_get_stackaddr_np as *const () as usize),
        #[cfg(target_vendor = "apple")]
        b"pthread_get_stacksize_np" => Some(crate::program_os::pthread_get_stacksize_np as *const () as usize),
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        b"mallinfo2" => Some(crate::program_os::mallinfo2 as *const () as usize),
        b"relax_program_owns" | b"relax_program_outside" | b"relax_loader_dealloc" | b"relax_loader_realloc" => crate::zone_alloc::domain::symbol(name),
        // the program's request for its allocator's free pages also trims its domain heap
        b"malloc_trim" | b"malloc_zone_pressure_relief" => crate::zone_alloc::domain::symbol(name),
        // the web target's runtime and its embedder's page side (web.rs), then run-time modules
        // (modules.rs; Relax's std::relax); the C allocator through relax inspect's heap veneers
        // (one indirect jump; tracking patches the word); the host's hardware AES (host_syms.rs)
        _ => loader_static(name).or_else(|| crate::web::symbol(name)).or_else(|| crate::inspect::heap::veneer(name)).or_else(|| crate::modules::symbol(name))
            .or_else(|| crate::host_syms::symbol(name)),
    }
}

/// What the initial value of a constant or static was computed from, for its value entry in the
/// disk cache (cache.rs record_const): the bodies CTFE interpreted -- the initializer's and every
/// `const fn` it ran (`keys`) -- and the certificates of the constants and statics it read
/// (`items`, `idents`: those entries' bodies with their code keys and their crates). The value
/// is a function of these bodies: while each has the code key it had, the evaluation runs the
/// same way (const evaluation is deterministic and reads nothing else). `complete` false: some
/// of it ran as code (run_init_code) or read a value with no certificate: the bodies it ran are
/// not known, and only the coarse check (the fingerprints of the crates the value is named by)
/// holds for it, as before certificates.
#[derive(Clone, Debug, Default)]
pub struct ConstCert {
    pub keys: crate::fxhash::HashSet<FnKey>,
    pub items: crate::fxhash::HashSet<(Vec<u8>, u128)>,
    pub idents: crate::fxhash::HashSet<u128>,
    pub complete: bool,
}

impl ConstCert {
    /// `other` read by the evaluation this certificate is for.
    /// Certificates are merged as sets so shared constant/static DAGs stay linear in unique
    /// dependencies instead of multiplying duplicate entries across diamond paths.
    pub(crate) fn take_in(&mut self, other: &ConstCert) {
        for k in &other.keys {
            if !self.keys.contains(k) {
                self.keys.insert(k.clone());
            }
        }
        self.complete &= other.complete;
        if self.complete {
            for item in &other.items {
                if !self.items.contains(item) {
                    self.items.insert(item.clone());
                }
            }
            self.idents.extend(other.idents.iter().copied());
        } else {
            self.items = Default::default();
            self.idents = Default::default();
        }
    }
}

/// The evaluation of one initializer (`key`: its slot identity) records its certificate from
/// here to `finish`; an evaluation that unwinds leaves the one around it incomplete.
pub(crate) struct CertGuard(pub(super) bool);

impl CertGuard {
    pub(crate) fn begin(key: FnKey) -> CertGuard {
        let mut keys = crate::fxhash::HashSet::default();
        keys.insert(key);
        CertGuard::with(keys)
    }
    /// The evaluation of a value with no identity of its own (BodyConst): what it reads.
    pub(super) fn reads() -> CertGuard { CertGuard::with(Default::default()) }
    fn with(keys: crate::fxhash::HashSet<FnKey>) -> CertGuard {
        crate::zone_alloc::kept_with(|| CONST_CERTS.with(|c| c.borrow_mut().push(ConstCert { keys, items: Default::default(), idents: Default::default(), complete: true })));
        CertGuard(true)
    }
    /// this evaluation's certificate; the evaluation around it (if any) read the value: it takes it in
    pub(crate) fn finish(mut self) -> ConstCert {
        self.0 = false;
        crate::zone_alloc::kept_with(|| CONST_CERTS.with(|c| {
            let mut c = c.borrow_mut();
            let mine = c.pop().expect("a certificate per guard");
            if let Some(outer) = c.last_mut() { outer.take_in(&mine); }
            mine
        }))
    }
}

impl Drop for CertGuard {
    fn drop(&mut self) {
        if self.0 {
            let _ = CONST_CERTS.try_with(|c| {
                let mut c = c.borrow_mut();
                c.pop();
                if let Some(outer) = c.last_mut() {
                    outer.complete = false;
                    outer.items = Default::default();
                    outer.idents = Default::default();
                }
            });
        }
    }
}

/// The certificates this thread records, set aside while it evaluates for another reader (a type's
/// constant, another request): none of them reads what is evaluated meanwhile.
pub(super) struct CertsAside(Vec<ConstCert>);

impl CertsAside {
    pub(super) fn enter() -> CertsAside { CertsAside(CONST_CERTS.with(|c| std::mem::take(&mut *c.borrow_mut()))) }
}

impl Drop for CertsAside {
    fn drop(&mut self) {
        let _ = CONST_CERTS.try_with(|c| *c.borrow_mut() = std::mem::take(&mut self.0));
    }
}

/// CTFE interpreted body `key` (a `const fn` instance) for the evaluations recording
pub(crate) fn cert_note_body(key: impl FnOnce() -> FnKey) {
    let _ = CONST_CERTS.try_with(|c| {
        let mut c = c.borrow_mut();
        if let Some(top) = c.last_mut() {
            let k = key();
            if !top.keys.contains(&k) {
                crate::zone_alloc::kept_with(|| { top.keys.insert(k); });
            }
        }
    });
}

/// Whether a CTFE evaluation is currently recording a `ConstCert` on this thread.
pub(crate) fn cert_recording() -> bool {
    CONST_CERTS.with(|c| !c.borrow().is_empty())
}

/// The evaluations recording read constant/static `d`'s value (`args`): its certificate, if this
/// run has one, else they are incomplete (a static named before it has its value: by its name).
pub(crate) fn cert_note_value(u: &Unit, d: DefId, args: &[TyId]) {
    let _ = CONST_CERTS.try_with(|c| {
        let mut c = c.borrow_mut();
        let Some(top) = c.last_mut() else { return };
        let key = (d, args.to_vec());
        if let Some(cert) = u.const_certs.get(&key) {
            crate::zone_alloc::kept_with(|| top.take_in(cert));
        } else if let Some(cert) = u.const_cert_keys.get(&key).copied().and_then(|ck| crate::cache::decode_const_cert(u, d, args, ck)) {
            crate::zone_alloc::kept_with(|| top.take_in(&cert));
        } else {
            top.complete = false;
            top.items = Default::default();
            top.idents = Default::default();
            if u.prog.def(d).kind == DefKind::Static { crate::zone_alloc::kept_with(|| { top.keys.insert(FnKey::Inst(d, Vec::new())); }); }
        }
    });
}

/// The evaluations recording ran code: incomplete
pub(crate) fn cert_note_code() {
    let _ = CONST_CERTS.try_with(|c| if let Some(top) = c.borrow_mut().last_mut() {
        top.complete = false;
        top.items = Default::default();
        top.idents = Default::default();
    });
}

/// The evaluations recording read a value whose certificate is `cert` (a cache hit)
pub(crate) fn cert_take_in(cert: &ConstCert) {
    let _ = CONST_CERTS.try_with(|c| if let Some(top) = c.borrow_mut().last_mut() { crate::zone_alloc::kept_with(|| top.take_in(cert)) });
}

/// std::relax::guard: enters a guarded call (faults inside it are contained), with a deadline
/// in ms (0: none) after which the hang watchdog unwinds the call. Returns the guard deadline token.
pub extern "C" fn __relax_guard_enter(deadline_ms: u64) -> u64 {
    crate::jit::host_boundary("__relax_guard_enter", move || {
        GUARD_DEPTH.with(|g| g.set(g.get() + 1));
        let m = crate::modules::guard_mark();
        GUARD_MARKS.with(|g| g.borrow_mut().push(m));
        watchdog(deadline_ms)
    })
}

pub extern "C" fn __relax_guard_leave(token: u64) {
    crate::jit::host_boundary("__relax_guard_leave", move || {
        GUARD_DEPTH.with(|g| g.set(g.get().saturating_sub(1)));
        // the sandbox state as it was at the guard's start (a fault or deadline left no wrapper)
        if let Some(m) = GUARD_MARKS.with(|g| g.borrow_mut().pop()) {
            crate::modules::guard_reset(m);
        }
        watchdog_remove(token);
        if WATCHDOG_EXPIRED.with(|t| t.get() != 0) {
            // The nearest recovery point belonged to an inner guard. It has now restored
            // its arena and deadline stack; continue to the guard whose deadline expired.
            // This uses the same contained exit as the watchdog, without skipping guard
            // bookkeeping or falsely returning an inner timeout to its caller.
            PANIC.with(|p| *p.borrow_mut() = Some(PanicInfo {
                kind: "hang".to_string(), message: watchdog_message(),
                site: u64::MAX, frames: Vec::new(), fault_addr: 0, location: String::new(),
            }));
            unsafe {
                let leave: rt_fn_ty!(fn(*mut u64, u64) -> !) = std::mem::transmute((&*cur_unit()).leave as usize);
                leave(ctx_ptr(), 3)
            }
        }
    })
}

/// The unit the program runs in (run-time module loading, modules.rs).
pub fn current_unit() -> *mut Unit {
    cur_unit()
}

/// The program's own symbol lookups (dlsym; Windows: GetProcAddress) go through the loader, which
/// answers its loader symbols first: a program finds the loader's hooks with the platform's usual
/// call, and a rustc build of it finds none.
pub(super) fn lookup_interposer(link: &str) -> Option<u64> {
    match link {
        "dlsym" => Some(relax_dlsym as *const () as usize as u64),
        #[cfg(windows)]
        "GetProcAddress" => Some(relax_get_proc_address as *const () as usize as u64),
        // threads the program starts itself are the run's as well (domain_threads.rs)
        #[cfg(unix)]
        "pthread_create" => Some(crate::domain_threads::pthread_create as *const () as usize as u64),
        #[cfg(windows)]
        "CreateThread" => Some(crate::domain_threads::create_thread as *const () as usize as u64),
        // the program's exception handlers run only on program threads outside a compile
        #[cfg(windows)]
        "AddVectoredExceptionHandler" => Some(os::progexc::add_vectored_exception_handler as *const () as usize as u64),
        #[cfg(windows)]
        "RemoveVectoredExceptionHandler" => Some(os::progexc::remove_vectored_exception_handler as *const () as usize as u64),
        #[cfg(windows)]
        "AddVectoredContinueHandler" => Some(os::progexc::add_vectored_continue_handler as *const () as usize as u64),
        #[cfg(windows)]
        "RemoveVectoredContinueHandler" => Some(os::progexc::remove_vectored_continue_handler as *const () as usize as u64),
        #[cfg(windows)]
        "SetUnhandledExceptionFilter" => Some(os::progexc::set_unhandled_exception_filter as *const () as usize as u64),
        // the program's own environment values, apart from its host's (relax-base progenv.rs)
        #[cfg(unix)]
        "getenv" => Some(relax_base::progenv::program_getenv as *const () as usize as u64),
        #[cfg(unix)]
        "setenv" => Some(relax_base::progenv::program_setenv as *const () as usize as u64),
        #[cfg(unix)]
        "unsetenv" => Some(relax_base::progenv::program_unsetenv as *const () as usize as u64),
        #[cfg(unix)]
        "putenv" => Some(relax_base::progenv::program_putenv as *const () as usize as u64),
        #[cfg(windows)]
        "GetEnvironmentVariableW" => Some(relax_base::progenv::program_get_environment_variable_w as *const () as usize as u64),
        #[cfg(windows)]
        "GetEnvironmentVariableA" => Some(relax_base::progenv::program_get_environment_variable_a as *const () as usize as u64),
        #[cfg(windows)]
        "SetEnvironmentVariableW" => Some(relax_base::progenv::program_set_environment_variable_w as *const () as usize as u64),
        #[cfg(windows)]
        "SetEnvironmentVariableA" => Some(relax_base::progenv::program_set_environment_variable_a as *const () as usize as u64),
        #[cfg(windows)]
        "GetEnvironmentStringsW" => Some(relax_base::progenv::program_get_environment_strings_w as *const () as usize as u64),
        #[cfg(windows)]
        "FreeEnvironmentStringsW" => Some(relax_base::progenv::program_free_environment_strings_w as *const () as usize as u64),
        // the waits a run's end has to reach there
        #[cfg(windows)]
        "WaitOnAddress" => Some(crate::domain_threads::waits::wait_on_address as *const () as usize as u64),
        #[cfg(windows)]
        "WaitForSingleObject" => Some(crate::domain_threads::waits::wait_for_single_object as *const () as usize as u64),
        #[cfg(windows)]
        "WaitForSingleObjectEx" => Some(crate::domain_threads::waits::wait_for_single_object_ex as *const () as usize as u64),
        #[cfg(windows)]
        "WaitForMultipleObjects" => Some(crate::domain_threads::waits::wait_for_multiple_objects as *const () as usize as u64),
        #[cfg(windows)]
        "WaitForMultipleObjectsEx" => Some(crate::domain_threads::waits::wait_for_multiple_objects_ex as *const () as usize as u64),
        #[cfg(windows)]
        "Sleep" => Some(crate::domain_threads::waits::sleep as *const () as usize as u64),
        #[cfg(windows)]
        "SleepEx" => Some(crate::domain_threads::waits::sleep_ex as *const () as usize as u64),
        // what a run opens, so that its end gives it back
        _ => crate::domain_res::interposer(link),
    }
}

#[cfg(windows)]
pub(super) extern "system" fn relax_get_proc_address(module: os::win32::HANDLE, name: *const u8) -> *mut u8 {
    // an ordinal (MAKEINTRESOURCE) is not a name
    if name as usize > 0xffff {
        let n = unsafe { std::ffi::CStr::from_ptr(name as *const std::ffi::c_char) }.to_bytes();
        if let Some(a) = loader_symbol(n) {
            return a as *mut u8;
        }
    }
    unsafe { os::win32::GetProcAddress(module, name) }
}

pub(super) extern "C" fn relax_dlsym(handle: *mut u8, name: *const u8) -> *mut u8 {
    crate::jit::host_boundary("relax_dlsym", move || {
        if !name.is_null() {
            let n = unsafe { std::ffi::CStr::from_ptr(name as *const std::ffi::c_char) }.to_bytes();
            if let Some(a) = std::str::from_utf8(n).ok().and_then(lookup_interposer) {
                return a as *mut u8;
            }
            if let Some(a) = loader_symbol(n) {
                return a as *mut u8;
            }
        }
        unsafe { os::proc::lookup(handle, name) }
    })
}

pub(super) fn want_notes() -> u32 {
    WANT_NOTES.try_with(|n| n.get()).unwrap_or(0)
}

/// A background build's front (WANT_CONSTS, lowering ahead): every free constant the body names
/// that nobody evaluated yet is noted at once. Lowering stops at the first one it meets, so a body
/// naming N of them took N fronts and drains, one per take round (Car::tick_sim_inner's twin named
/// TIRE_RATE_RATIO, TIRE_LOAD_MAX_G, UNSPRUNG_FRACTION, ... and was dropped at O3 for the run).
/// (A free constant has no generic arguments: its key is the one const_addr_shared asks for.)
pub(super) fn want_body_consts(u: &Unit, body: &Body) {
    if !LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) || !WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false) {
        return;
    }
    want_missing_body_consts(u, body);
}

/// Notes all missing constants the body names, free and associated; true means lowering would need
/// the owner. A path's key is the one its lowering asks const_addr_shared for (lower_def_value, a
/// constant pattern): the path's recorded generic arguments, without regions. One whose arguments
/// need normalizing (or name a parameter) is left to the lowering. Associated constants were all
/// left to it, one front and drain each: a body matching on a type's constants (a script VM's
/// dispatch on `Opcode::ADD`, ...) named more than a front's WANT_ROUNDS, never got its front
/// off the owner (needs unit), and its hot caller's O3 build left it out until the owner built it.
pub(super) fn want_missing_body_consts(u: &Unit, body: &Body) -> bool {
    use crate::types::TypeFlags;
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    let mut seen: crate::fxhash::HashSet<(DefId, Vec<TyId>)> = Default::default();
    let mut missing = false;
    let mut note = |d: DefId, args: Vec<TyId>| {
        if u.front.consts.get(&(d, args.clone())).is_none() && seen.insert((d, args.clone())) {
            want(u, Wanted::Const(d, args), epoch);
            missing = true;
        }
    };
    // (a path's recorded arguments as its lowering's key: mono_list, here only where that is erasing
    // regions)
    let key_args = |k: u32| -> Option<Vec<TyId>> {
        let Some(&l) = body.res_args.get(&k) else { return Some(Vec::new()) };
        let tys = u.tcx.tys.list(l);
        if tys.iter().any(|&t| u.tcx.tys.flags(t).intersects(TypeFlags::HAS_PARAM | TypeFlags::HAS_ALIAS | TypeFlags::HAS_INFER)) {
            return None;
        }
        Some(tys.iter().map(|&t| u.tcx.tys.erase_regions(t)).collect())
    };
    let constant = |d: DefId| matches!(u.prog.def(d).kind, DefKind::Const | DefKind::AssocConst);
    let paths = body.res.as_slice().iter().map(|&(k, r)| (k, r)).chain(body.pat_res.as_slice().iter().map(|&(k, r)| (k | crate::typeck::PAT_KEY, r)));
    for (k, r) in paths {
        if let Res::Def(d) = r {
            if constant(d) {
                if let Some(args) = key_args(k) {
                    note(d, args);
                }
            }
        }
    }
    for r in body.fmt_named.values() {
        if let Res::Def(d) = r {
            if u.prog.def(*d).kind == DefKind::Const {
                note(*d, Vec::new());
            }
        }
    }
    missing
}

/// Notes `w`, named by `u`'s lowering, for the owner's drain of `u`'s front (const_drain_front),
/// and for the O3 build that asked (BUILD_WANTS: the program unit's tier-up only).
pub(super) fn want(u: &Unit, w: Wanted, epoch: u64) {
    if !u.aux {
        let _ = BUILD_WANTS.try_with(|b| if let Some(v) = b.borrow_mut().as_mut() { v.push(wanted_key(&w, epoch)) });
    }
    crate::zone_alloc::kept_with(|| u.front.consts_wanted.lock().unwrap_or_else(|e| e.into_inner()).push((w, epoch)));
    let _ = WANT_NOTES.try_with(|n| n.set(n.get().wrapping_add(1)));
}

pub(super) struct WantConsts(pub(super) bool);

impl WantConsts {
    pub(super) fn on() -> WantConsts {
        WantConsts(WANT_CONSTS.with(|w| w.replace(true)))
    }
}

impl Drop for WantConsts {
    fn drop(&mut self) {
        let _ = WANT_CONSTS.try_with(|w| w.set(self.0));
    }
}

/// Item `w` of epoch `epoch` as a left-out build waits on it (LeftOut::items): one of another
/// epoch is another item.
pub(super) fn wanted_key(w: &Wanted, epoch: u64) -> u64 {
    std::hash::BuildHasher::hash_one(&crate::fxhash::FxBuild::default(), (w, epoch))
}

/// What a background build's front found missing (FrontShared::consts_wanted)
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Wanted {
    Const(DefId, Vec<TyId>),
    Tls(DefId),
    Static(DefId),
    /// a slot's callable address (Unit::entry: a vtable's method, a callable hook's first escape),
    /// by key: a lowering ahead names a new slot by a temporary identity only
    Entry(FnKey),
    /// a value of a body (BodyConst): slot, what, the checked body it is evaluated in
    Body(u32, BodyConst, BodyArc),
    /// a trait object's vtable (source type, dyn type)
    Vtable(TyId, TyId),
}

/// A value the lowering of a body evaluates once: a promoted constant, an inline const block.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BodyConst {
    Promoted(crate::ast::ExprId, TyId),
    Block(crate::ast::BlockId, TyId),
}

/// A BodyConst's evaluated value: the address of a promoted constant's data; an inline const
/// block's bytes (0: it is lowered as code).
#[derive(Clone)]
pub(super) struct BodyValue {
    pub(super) addr: u64,
    len: u32,
    /// the consts it was computed from: each slot that uses the value reads them (note_body_value)
    reads: Option<std::sync::Arc<[DefId]>>,
}

impl BodyConst {
    /// FrontShared::body_consts's key for slot `slot`'s body: a slot is one instance, and its
    /// expressions keep their meaning until a source change, which bumps the epoch
    pub(super) fn key(self, u: &Unit, slot: u32) -> (u64, u32, u32, bool) {
        let (at, block) = match self {
            BodyConst::Promoted(e, _) => (e.0, false),
            BodyConst::Block(b, _) => (b.0, true),
        };
        (u.tcx.collect_epoch.load(Ordering::SeqCst), slot, at, block)
    }
}

/// The body of a Wanted::Body: compared by address (one slot's value is noted under its one body)
#[derive(Clone)]
pub(super) struct BodyArc(pub(super) std::sync::Arc<Body>);

impl PartialEq for BodyArc {
    fn eq(&self, o: &BodyArc) -> bool { std::sync::Arc::ptr_eq(&self.0, &o.0) }
}

impl Eq for BodyArc {}

impl std::hash::Hash for BodyArc {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) { std::sync::Arc::as_ptr(&self.0).hash(h) }
}

/// A background build's front (WANT_CONSTS, lowering ahead) reached value `what` of slot `slot`'s
/// body, not evaluated yet: noted for the owner, and the lowering goes on without it so one lowering
/// notes every such value of the body (a fn with ten panics names ten promoted format pieces); it
/// ends at lower_checked_body. False: not such a lowering: the caller asks the owner, which ends a
/// helper's speculative lowering.
pub(super) fn want_body_const(u: &Unit, body: &Body, slot: u32, what: BodyConst) -> bool {
    want_in_front(u, Some(body), |b| Wanted::Body(slot, what, BodyArc(b.unwrap())))
}

/// In a background build's front (WANT_CONSTS, lowering ahead of its checked body; `body`: the
/// body the value belongs to must be that one): notes `w` for the owner and marks the lowering as
/// missing values (thrown away at lower_checked_body, made again after the drain). False: not such
/// a lowering.
pub(super) fn want_in_front(u: &Unit, body: Option<&Body>, w: impl FnOnce(Option<std::sync::Arc<Body>>) -> Wanted) -> bool {
    if !LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) || !WANT_CONSTS.try_with(|w| w.get()).unwrap_or(false) {
        return false;
    }
    let held = LOWER_AHEAD_IDS.with(|a| {
        let mut a = a.borrow_mut();
        let b = a.body.as_ref().filter(|b| body.is_none_or(|x| std::ptr::eq(std::sync::Arc::as_ptr(b), x))).cloned();
        a.wanted |= b.is_some();
        b
    });
    if held.is_none() {
        return false;
    }
    want(u, w(body.and(held)), u.tcx.collect_epoch.load(Ordering::SeqCst));
    true
}

/// Owner, before each request: const_drain_front of the runtime unit's front. An auxiliary unit's
/// front (a recorded child, the macro world) is drained by its own builds (prefront_slot).
pub(crate) fn const_drain() {
    let up = cur_unit();
    if up.is_null() {
        return;
    }
    // SAFETY: the owner's current unit outlives the owner's turn between requests.
    const_drain_front(unsafe { &(*up).front });
}

/// Owner: the constants `front`'s unit noted (FrontShared::consts_wanted), evaluated into
/// FrontShared::consts (Unit::const_addr publishes there), and its thread-local statics, placed
/// into FrontShared::tls, in that unit and no other. One that fails is not asked for again by this
/// drain; a build that needs it bails as before (the owner's lowering reports it). A span of
/// makepad inspect's timeline when it has work.
pub(crate) fn const_drain_front(front: &FrontShared) {
    let want = std::mem::take(&mut *front.consts_wanted.lock().unwrap_or_else(|e| e.into_inner()));
    if want.is_empty() {
        return;
    }
    let up = front.unit.load(Ordering::Acquire);
    // (a front whose unit is gone or retiring: nothing is made for it)
    if up.is_null() || !front.alive.load(Ordering::Acquire) || unsafe { (*up).retired } {
        return;
    }
    let _span = crate::inspect::timeline::span("owner const drain");
    // SAFETY: owner; an alive front's unit is pinned until its drop clears `alive` under the
    // front write lock, and a retiring unit was refused above.
    let u = unsafe { &mut *up };
    // (left-out O3 builds wait on the program unit's items only: an auxiliary unit's are keyed by
    // its own ids)
    let aux = u.aux;
    let drained = |item: u64, ok: bool| if !aux { left_out_drained(item, ok) };
    let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
    // (asked for ahead of a lowering that may never use it: the one that does reads it)
    let _unread = Unread::enter();
    let mut seen: crate::fxhash::HashSet<Wanted> = Default::default();
    for (w, e) in want {
        // (what it makes, or finds made, ends the waits of the left-out builds that asked for it;
        // an item of an earlier epoch is made by no drain)
        let item = wanted_key(&w, e);
        if e != epoch {
            drained(item, false);
            continue;
        }
        if !seen.insert(w.clone()) {
            continue;
        }
        // each item's builds a caught panic left open are closed after it: the next item's
        // evaluation may build the same fn (the hf64! constants all call parse_hex_exact)
        let _close = CloseBuildsAbove(BUILD_STACK.with(|s| s.borrow().len()));
        let (d, ok) = match w {
            Wanted::Entry(key) => {
                let id = u.fn_id(key);
                let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.entry(id))).is_ok();
                drained(item, ok);
                if ahead_trace() {
                    eprintln!("const-drain: entry of {} {}", u.fns[id as usize].name(), if ok { "taken" } else { "failed" });
                }
                continue;
            }
            Wanted::Vtable(src, dy) => {
                let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.vtable(src, dy).is_ok())).unwrap_or(false);
                drained(item, ok);
                if ahead_trace() {
                    eprintln!("const-drain: a vtable {}", if ok { "made" } else { "failed" });
                }
                continue;
            }
            Wanted::Body(slot, what, body) => {
                if u.front.body_consts.get(&what.key(u, slot)).is_some() {
                    drained(item, true);
                    continue;
                }
                // in the slot's build, a deferred retry of this evaluation only. The slot reads the
                // value's constants where its lowering uses the value
                let depth = BUILD_STACK.with(|s| { let mut s = s.borrow_mut(); s.push((up as usize, slot)); s.len() - 1 });
                let _unread = Unread::enter();
                let deferred = DEFERRED_ABORT.with(|a| a.replace(false));
                let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match what {
                    BodyConst::Promoted(e, t) => u.promoted_addr(&body.0, e, t, slot).is_ok(),
                    BodyConst::Block(bl, t) => { u.const_block(&body.0, bl, t, slot); true }
                })).unwrap_or(false);
                DEFERRED_ABORT.with(|a| a.set(deferred));
                unsafe { close_builds_above(depth + 1) };
                BUILD_STACK.with(|s| s.borrow_mut().truncate(depth));
                drained(item, ok);
                if ahead_trace() {
                    eprintln!("const-drain: a value of the body of {} {}", u.fns[slot as usize].name(), if ok { "evaluated" } else { "failed" });
                }
                continue;
            }
            Wanted::Const(d, args) => {
                if u.front.consts.get(&(d, args.clone())).is_some() {
                    drained(item, true);
                    continue;
                }
                (d, matches!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.const_addr(d, args))), Ok(Some(_))))
            }
            Wanted::Tls(d) => {
                if u.front.tls.get(&d).is_some() {
                    drained(item, true);
                    continue;
                }
                (d, matches!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.thread_local_place(d))), Ok(Some(_))))
            }
            // (Unit::static_addr publishes an initialized static into FrontShared::consts)
            Wanted::Static(d) => {
                let Ok(shared) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.static_is_shared(d))) else {
                    drained(item, false);
                    continue;
                };
                if shared || u.front.consts.get(&(d, Vec::new())).is_some() {
                    drained(item, true);
                    continue;
                }
                (d, std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.static_addr(d))).is_ok_and(|a| a != 0))
            }
        };
        drained(item, ok);
        if ahead_trace() {
            eprintln!("const-drain: {} {}", u.prog.def_path(d), if ok { "evaluated" } else { "failed" });
        }
    }
}

/// Indexes newly named vtables between owner requests and schedules outstanding data thunks.
pub(crate) fn realtime_drain() {
    if !RT_NOTES.load(Ordering::Acquire) { return; }
    let Some(up) = realtime_program() else { return };
    let u = unsafe { &*up };
    let pending = RT_PENDING.lock().unwrap_or_else(|e| e.into_inner()).len();
    if pending != 0 {
        // Keep strict readiness false until the matching slots are in the reach.
        let added = realtime_index_vtables(u);
        if added != 0 { unsafe { realtime_reach(up, Vec::new(), "new vtable") }; }
        RT_PENDING.lock().unwrap_or_else(|e| e.into_inner()).drain(..pending);
    }
    if RT_SIGS.load(Ordering::Acquire) && with_rt(|rt| !rt.scheduled && rt.thunks_scanned < u.syms.thunk_count()) {
        unsafe { realtime_reach(up, Vec::new(), "new fn pointers in data") };
    }
}

/// rustc's E0080 message for a failed evaluation (rustc_const_eval errors.rs): the checks the
/// compiler inserts keep their text (overflow, bounds, division); a panic of the program is
/// "evaluation panicked: <message>".
pub(super) fn ctfe_error_message(m: &str) -> String {
    let builtin = ["attempt to ", "index out of bounds", "divide by zero", "remainder by zero", "misaligned pointer", "null pointer"];
    // (core's runtime text says `len`; the evaluator's says `length`)
    if builtin.iter().any(|b| m.starts_with(b)) { m.replacen("the len is", "the length is", 1) } else { format!("evaluation panicked: {}", m) }
}

/// The handle structs and enums of `provided_type_tables` with their rustc layout: (def, size,
/// align, struct field offsets, enum layout table), checked by provided::same_layout_handles.
pub(super) type HandleLayouts = Vec<(DefId, u32, u32, &'static [u64], &'static [u64])>;

/// Per provided crate present in `provided`: its opaque (handle) types with rustc's drop, their
/// layouts, the plain types whose layout must be checked against rustc's, and the handle types
/// whose rustc layout may be Relax's own (provided::same_layout_handles).
pub(super) fn provided_type_tables(prog: &Program, provided: &[(u32, crate::provided::ProvidedCrate)])
    -> (HashMap<DefId, u64>, HashMap<DefId, (u32, u32)>, Vec<(DefId, u32, u32, String, &'static [u64], &'static [u64])>, HandleLayouts, HashMap<DefId, String>)
{
    let mut provided_types = HashMap::new();
    let mut opaque_layouts = HashMap::new();
    let mut check_layouts = Vec::new();
    let mut handles = Vec::new();
    let mut layout_reasons = HashMap::new();
    for (k, pc) in provided {
        for (i, def) in prog.defs.iter().enumerate() {
            if def.krate == *k && matches!(def.kind, DefKind::Struct | DefKind::Enum) {
                let path = crate::provided::norm(&prog.def_path(DefId(i as u32)));
                if let Some((size, align, drop, offs, enum_layout)) = pc.types.get(path.as_str()) {
                    provided_types.insert(DefId(i as u32), drop.map_or(0, |f| f as usize as u64));
                    opaque_layouts.insert(DefId(i as u32), (*size as u32, *align as u32));
                    if !offs.is_empty() || !enum_layout.is_empty() {
                        handles.push((DefId(i as u32), *size as u32, *align as u32, *offs, *enum_layout));
                    } else {
                        let reason = if def.kind == DefKind::Enum { "rustc's export has no enum layout" } else { "rustc's export has no struct field offsets" };
                        layout_reasons.insert(DefId(i as u32), reason.into());
                    }
                } else if let Some((size, align, offs, enum_layout)) = pc.layouts.get(path.as_str()) {
                    check_layouts.push((DefId(i as u32), *size as u32, *align as u32, path, *offs, *enum_layout));
                }
                // (an unmarked type has no reason recorded: provided_layout_remedy says "not exported")
            }
        }
    }
    (provided_types, opaque_layouts, check_layouts, handles, layout_reasons)
}

impl Unit {
    /// Binds the provided crates among `new` (crate indices a run-time load just added, e.g. the
    /// crates an app domain brings that the booted program did not have): the same tables
    /// `Unit::new` builds for the boot program's provided crates, so their `#[relax_api]` ops are
    /// ops here too, not compiled from source. Only crates whose source matched
    /// (`provided::check_sources`) bind. On the owner thread, with the front-end write lock.
    pub(crate) unsafe fn bind_added_provided(&mut self, new: &[u32]) {
        let added = crate::provided::take_for_crates(&self.prog, new);
        if added.is_empty() { return; }
        for (k, _) in &added {
            self.prog.crates[*k as usize].rustc_laid = true;
        }
        let (types, opaque, check_layouts, handles, layout_reasons) = provided_type_tables(&self.prog, &added);
        crate::zone_alloc::kept_with(|| {
            self.provided.extend(added.iter().cloned());
            self.provided_types.extend(types);
            self.provided_offsets.extend(handles.iter().filter(|(d, ..)| self.prog.def(*d).kind == DefKind::Struct).map(|(d, _, _, offs, _)| (*d, *offs)));
            self.provided_layout_reasons.extend(crate::zone_alloc::kept_clone(&layout_reasons));
        });
        self.provided_static_index.take();
        self.provided_drops.take();
        self.lay.opaque.extend(opaque);
        // rustc's layout must be Relax's for a plain type, else it is used through the crate's fns only
        let probe = crate::layout::Layouts::new();
        for (d, size, align, path, offs, enum_layout) in check_layouts {
            let t = self.tcx.tys.intern(TyKind::Adt(d, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
            let l = probe.of(&crate::layout::LayoutCx::new(&self.prog), &self.tcx, t);
            if let Some(reason) = crate::provided::layout_mismatch(&self.prog, &self.tcx, d, l, size, align, offs, enum_layout) {
                eprintln!("relax: provided type {}: rustc lays it out in {} bytes (align {}, field offsets {:?}), Relax in {} (align {}, {:?}): opaque, used through the crate's fns only", path, size, align, offs, l.size, l.align, l.fields);
                self.lay.opaque.insert(d, (size, align));
                crate::zone_alloc::kept_with(|| {
                    self.provided_types.insert(d, 0);
                    self.provided_layout_reasons.insert(d, crate::zone_alloc::kept_clone(&reason));
                });
            }
        }
        self.rustc_laid_handles(&handles);
        // a set worked out already also covers the added crates; one not yet worked out will
        if let Some(mut set) = self.provided_shared.take() {
            let ks: Vec<u32> = added.iter().map(|(k, _)| *k).collect();
            let shared = self.crossing_of(&ks);
            crate::zone_alloc::kept_with(|| set.extend(shared));
            let _ = self.provided_shared.set(set);
        }
    }
}

#[cfg(test)]
mod target_cache_tests {
    use super::*;
    use crate::cache::tests::snapshot_def;
    use crate::jit::tests::{unit_of, unit_of_session};

    #[test]
    fn target_cache_linux_tls_accounts_for_padding_and_initialization_flags() {
        isolated_test!(target_cache_linux_tls_accounts_for_padding_and_initialization_flags);
        use crate::cache::{Cache, CacheCell, Mode};
        use crate::jit::cache_target::MakepadOsTarget;
        let source = r#"#![no_std] #![feature(thread_local)]
            #[thread_local] pub static START: [u8; 16373] = [0; 16373];
            #[thread_local] pub static VALUE: u64 = 7;
            #[thread_local] pub static ZERO: u64 = 0;
            #[thread_local] pub static LAST: u8 = 0;
        "#;
        let root = std::env::temp_dir().join(format!("relax-target-reserve-{}", std::process::id()));
        for target in [MakepadOsTarget::X86_64, MakepadOsTarget::Arm64Llsc] {
            let mut session = crate::Session::default();
            target.configure(&mut session.options);
            session.options.opt.retain(|o| o != "-statictls");
            let (mut u, _) = unit_of_session("target_reserve", source, &[], session);
            u.cache_target_only = true;
            let cache = Cache::open_in(&u, Mode::ReadOnly, root.join(target.tag())).unwrap();
            u.cache = Some(Box::new(CacheCell::new(cache)));
            owner::call(owner::Class::Program, || {
                let next = u.tls_next;
                // Alignment leaves eight bytes. VALUE needs nine, so ZERO can
                // still take the final word even after VALUE fell back.
                for (name, fixed, init) in [("START", true, None), ("VALUE", false, Some(8)), ("ZERO", true, None), ("LAST", false, None)] {
                    let d = snapshot_def(&u, 0, name);
                    let p = u.thread_local_place(d).unwrap();
                    assert_eq!((p.fixed, p.init, u.syms.value(p.sym)), (fixed, init, 0), "{name}");
                    assert_eq!(u.thread_local_place(d), Some(p));
                    let initial = u.snapshot_static_initial(d).unwrap();
                    assert_ne!(initial, u.static_addr(d));
                    assert!(u.syms.data_at(initial).is_some());
                }
                assert_eq!(u.tls_next, next);
            });
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_tls_leaves_room_for_the_replay_alignment() {
        isolated_test!(native_tls_leaves_room_for_the_replay_alignment);
        let source = r#"#![no_std] #![feature(thread_local)]
            #[thread_local] pub static LARGE: [u64; 2047] = [1; 2047];
            #[thread_local] pub static BYTE: u8 = 0;
        "#;
        let (mut u, _) = unit_of_session("native_reserve", source, &[], crate::Session::default());
        owner::call(owner::Class::Program, || {
            let [large, byte] = ["LARGE", "BYTE"].map(|s| snapshot_def(&u, 0, s));
            let first = u.thread_local_place(large).unwrap();
            assert_eq!(first.fixed, u.static_tls_ok());
            assert_eq!(first.init, Some(16376));
            // The byte fits physically after LARGE but placing it first
            // would require seven bytes of padding before the array.
            assert!(!u.thread_local_place(byte).unwrap().fixed);
        });
    }

    #[test]
    fn target_cache_interpreter_only_transfers_defined_values() {
        isolated_test!(target_cache_interpreter_only_transfers_defined_values);
        let source = r#"#![no_std]
            pub const COUNT: usize = match () { _ if cfg!(target_os = "linux") => 3, _ => 1 };
            pub const NOT_INT: &u64 = &17;
            pub const FAILED: u64 = 10 / 0;
        "#;
        let mut session = crate::Session::default();
        crate::jit::cache_target::MakepadOsTarget::Arm64Llsc.configure(&mut session.options);
        let (mut u, _) = unit_of_session("checked_count", source, &[], session);
        u.cache_target_only = true;
        owner::call(owner::Class::Program, || {
            let [count, ptr, failed] = ["COUNT", "NOT_INT", "FAILED"].map(|s| snapshot_def(&u, 0, s));
            let at = u.const_addr(ptr, Vec::new()).unwrap();
            // SAFETY: a `&'static u64` whose initializer succeeded.
            assert_eq!(unsafe { **(at as *const *const u64) }, 17);
            assert_eq!(u.const_addr(failed, Vec::new()), None);
            let addr = u.const_addr(count, Vec::new()).unwrap();
            // SAFETY: count is a successfully evaluated, target-width usize.
            assert_eq!(unsafe { *(addr as *const u64) }, 3);
            assert_eq!(u.stats.ctfe_code, 0);
            assert!(!u.fns.iter().any(|f| f.is_compiled()));
        });
    }

    /// A data image finds a pointer's target by its address: a pointer that leaves its object, or that its
    /// type hides, has no value. One past the end of the value's own memory stays that object's.
    #[test]
    fn exported_pointers_outside_their_objects_are_refused() {
        isolated_test!(exported_pointers_outside_their_objects_are_refused);
        let source = r#"
            pub static S: [u64; 2] = [1, 2];
            pub fn id(x: u8) -> u8 { x }
            unsafe extern "C" { fn outside(x: u8) -> u8; }
            #[repr(transparent)] pub struct P(*const u8);
            unsafe impl Sync for P {}
            pub union Hidden { to: &'static u64, bits: u64 }
            const fn moved(p: *const u8, by: isize) -> P { let mut p = p; let at = &mut p; *at = (*at).wrapping_offset(by); P(p) }

            pub static LAST: P = moved((&raw const S).cast(), 15);
            pub static END: P = moved((&raw const *&[3u64, 4]).cast(), 16);
            pub static ENTRY: P = moved(id as fn(u8) -> u8 as *const u8, 0);
            pub static FOREIGN: P = moved(outside as unsafe extern "C" fn(u8) -> u8 as *const u8, 0);

            pub static STATIC_END: P = moved((&raw const S).cast(), 16);
            pub static STATIC_TAIL: &[u64] = { let mut n = 0; { let m = &mut n; *m = S.len(); } S.split_at(n).1 };
            pub static WRAPPED: P = moved((&raw const *&[3u64, 4]).cast(), -8);
            pub static PAST: P = moved((&raw const *&[3u64, 4]).cast(), 17);
            pub static IN_FN: P = moved(id as fn(u8) -> u8 as *const u8, 1);
            pub static IN_FOREIGN: P = moved(outside as unsafe extern "C" fn(u8) -> u8 as *const u8, 1);
            pub static ZST: P = moved((&raw const *&()).cast(), 8);
            pub static HIDDEN: Hidden = { let mut h = Hidden { bits: 0 }; let at = &mut h; at.to = &17; h };
            pub static DEAD: P = { let p; { let x = 3u8; p = moved(&raw const x, 0); } p };
        "#;
        let dir = crate::cache::tests::snapshot_dir("exported_pointers", source);
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::On;
        session.options.tyck_ahead = false;
        session.options.tier1 = false;
        let session = std::sync::Arc::new(session);
        let (prog, core, app) = crate::load_with_std(&session, dir.join("app.rs").to_str().unwrap(), "app", false).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        u.aot_target = true;
        // SAFETY: the unit outlives its use below; this isolated process has no other.
        unsafe { crate::jit::UNIT = &mut *u; }
        owner::call(owner::Class::Program, || {
            for (name, _addend) in [("LAST", 15), ("END", 16), ("ENTRY", 0), ("FOREIGN", 0)] {
                let d = snapshot_def(&u, app, name);
                assert_ne!(u.static_addr(d), 0, "{name}: {:?} {:?}", u.errors, crate::ctfe::last_failure());
                #[cfg(feature = "cross-backends")]
                {
                    use crate::aot_kernel::{materialize_data, DataRelocTarget};
                    let id = u.static_sym(d).id;
                    let (image, _, _) = materialize_data(&u, id, &u.syms.kind(id).unwrap()).unwrap();
                    let [r] = &image.relocs[..] else { panic!("{name}") };
                    assert_eq!((r.offset, r.addend), (0, _addend), "{name}");
                    assert!(match (name, &r.target) {
                        ("LAST", DataRelocTarget::Static(d)) => u.prog.name(*d) == "S",
                        ("END", DataRelocTarget::AnonRodata(_)) | ("ENTRY", DataRelocTarget::Fn(_)) => true,
                        ("FOREIGN", DataRelocTarget::Foreign(n)) => n == "outside",
                        _ => false,
                    }, "{name}");
                }
            }
            for (name, why) in [
                ("STATIC_END", "a pointer outside static"), ("STATIC_TAIL", "a pointer outside static"),
                ("WRAPPED", "outside the memory it was made from"), ("PAST", "outside the memory it was made from"), ("ZST", "outside the memory it was made from"),
                ("IN_FN", "an offset into a function"), ("IN_FOREIGN", "an offset into a function"),
                ("HIDDEN", "a pointer its type does not show"), ("DEAD", "dangling pointer"),
            ] {
                let d = snapshot_def(&u, app, name);
                assert_eq!(u.static_addr(d), 0, "{name}");
                let failure = crate::ctfe::last_failure().unwrap_or_default();
                assert!(failure.contains(why), "{name}: {failure}");
            }
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Initializers that borrow a local mutably or by raw pointer have the same values, and the same
    /// pointers, interpreted for a target, interpreted for this process, and run as code.
    #[test]
    fn initializers_that_need_memory_have_one_value_interpreted_or_run() {
        isolated_test!(initializers_that_need_memory_have_one_value_interpreted_or_run);
        let source = concat!("mod sip {", include_str!("../../../base/src/sip.rs"), "}", r#"
            use std::mem::{ManuallyDrop, MaybeUninit, transmute};
            pub struct Sum { total: u64, n: u32 }
            impl Sum { const fn add(&mut self, x: u64) { self.total += x; self.n += 1; } }
            pub static METHOD: u64 = { let mut s = Sum { total: 0, n: 0 }; s.add(40); s.add(2); s.total * 100 + s.n as u64 };
            pub static ZEROED: u64 = 5 + unsafe { MaybeUninit::<[u64; 2]>::zeroed().assume_init() }[1];
            pub static INNER: u64 = ManuallyDrop::into_inner(ManuallyDrop::new(0x1234));
            pub static RADIX: u64 = match u64::from_str_radix("fedcba9876543210", 16) { Ok(n) => n, Err(_) => panic!("not a number") };
            pub static HASH: u64 = { let mut h = sip::Sip128::new(); h.str("relax"); h.finish128() as u64 };
            // the identity of os/relax_host, which any std compiles
            const fn vec_layout() -> [u64; 4] {
                let (s, v, ns, nv) = unsafe {
                    (transmute::<String, [usize; 3]>(String::new()),
                     transmute::<Vec<u64>, [usize; 3]>(Vec::new()),
                     transmute::<ManuallyDrop<Option<String>>, [MaybeUninit<usize>; 3]>(ManuallyDrop::new(None)),
                     transmute::<ManuallyDrop<Option<Vec<u64>>>, [MaybeUninit<usize>; 3]>(ManuallyDrop::new(None)))
                };
                let ptr = if s[1] == 1 { 1 } else { 2 };
                assert!(v[ptr] == 8 && s[ptr] == 1 && s[0] == 0 && v[0] == 0);
                let none = unsafe { ns[0].assume_init() };
                assert!(none == unsafe { nv[0].assume_init() } && none > isize::MAX as usize);
                [ptr as u64, 0, 3 - ptr as u64, none as u64]
            }
            const fn none_word() -> u64 { vec_layout()[3] }
            pub static VEC: [u64; 4] = vec_layout();
            pub static NONE_WORD: u64 = none_word();
            const fn tag<X>() -> [u64; 2] {
                const {
                    let some = ManuallyDrop::new(Some(unsafe { MaybeUninit::<X>::zeroed().assume_init() }));
                    let at = (&some as *const ManuallyDrop<Option<X>>).cast::<u8>();
                    let off = match unsafe { &*at.cast::<Option<X>>() } {
                        Some(x) => unsafe { (x as *const X).cast::<u8>().offset_from(at) as u64 },
                        None => panic!(),
                    };
                    let mut image = MaybeUninit::<Option<X>>::uninit();
                    unsafe { image.as_mut_ptr().cast::<u8>().write_bytes(0xff, size_of::<Option<X>>()) };
                    [off, unsafe { *image.as_ptr().cast::<u8>() } as u64]
                }
            }

            #[repr(C)] pub struct Row { pub words: &'static [u64], pub name: &'static str, pub run: fn(u64) -> u64, pub to: &'static u64, pub next: Option<&'static Row> }
            pub fn id<T>(t: T) -> T { t }
            const fn row(next: Option<&'static Row>) -> Row {
                let mut row = Row { words: { const TAG: [u64; 2] = tag::<u32>(); &TAG }, name: "", run: id::<u64>, to: &METHOD, next: None };
                let at = &mut row;
                at.name = "row";
                at.next = next;
                row
            }
            pub static ROW: Row = row(Some({ const LAST: Row = row(None); &LAST }));
            pub struct Link(pub &'static Link, pub u64);
            const fn link(to: &'static Link) -> Link { let mut l = Link(to, 0); { let n = &mut l.1; *n = 9; } l }
            pub static A: Link = link(&B);
            pub static B: Link = link(&A);

            const NAMES: [&str; 2] = ["one", "two"];
            pub static PROVIDED: [Meta; NAMES.len()] = [Meta { name: NAMES[0], hash: METHOD_HASH }, Meta { name: NAMES[1], hash: 2 }];
            const METHOD_HASH: u64 = match u64::from_str_radix("ff", 16) { Ok(n) => n, Err(_) => panic!() };
            #[repr(C)] pub struct Meta { name: &'static str, hash: u64 }
            #[repr(C)] pub struct Identity { crates: &'static [Meta], sets: &'static [Meta] }
            pub static IDENTITY: Identity = { const SETS: u64 = none_word(); Identity { crates: &PROVIDED, sets: &[Meta { name: "set", hash: SETS }] } };
        "#);
        let dir = crate::cache::tests::snapshot_dir("memory_initializers", source);
        for (mode, target) in [("target", true), ("process", false)] {
            let mut session = crate::Session::default();
            session.options.ctfe = crate::options::Ctfe::On;
            session.options.tyck_ahead = false;
            session.options.tier1 = false;
            let session = std::sync::Arc::new(session);
            let (prog, core, app) = crate::load_with_std(&session, dir.join("app.rs").to_str().unwrap(), "app", false).unwrap();
            let mut tcx = Tcx::new();
            tcx.collect(&prog);
            assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
            let mut u = Unit::new(prog, tcx, core);
            u.cache_target_only = target;
            // SAFETY: the unit outlives its use below; this isolated process has no other.
            unsafe { crate::jit::UNIT = &mut *u; }
            owner::call(owner::Class::Program, || {
                let mut at = |name: &str| {
                    let d = snapshot_def(&u, app, name);
                    let a = u.static_addr(d);
                    assert_ne!(a, 0, "{mode} {name}: {:?} {:?}", u.errors, crate::ctfe::last_failure());
                    a
                };
                // SAFETY: every address read is a static's or one stored by its initializer, of the
                // repr(C) types and word pairs above.
                let words = |a: u64, n: usize| unsafe { std::slice::from_raw_parts(a as *const u64, n) }.to_vec();
                let text = |p: u64, n: u64| String::from_utf8(unsafe { std::slice::from_raw_parts(p as *const u8, n as usize) }.to_vec()).unwrap();
                let hash = { let mut h = relax_base::sip::Sip128::new(); h.str("relax"); h.finish128() as u64 };
                for (name, value) in [("METHOD", 4202), ("ZEROED", 5), ("INNER", 0x1234), ("RADIX", 0xfedc_ba98_7654_3210), ("HASH", hash), ("NONE_WORD", u64::MAX)] {
                    assert_eq!(words(at(name), 1), [value], "{mode} {name}");
                }
                assert_eq!(words(at("VEC"), 4), [1, 0, 2, u64::MAX], "{mode}");
                let method = at("METHOD");
                let row = words(at("ROW"), 7);
                let last = words(row[6], 7);
                for r in [&row, &last] {
                    assert_eq!((words(r[0], 2), r[1]), (vec![4, 255], 2), "{mode}");
                    assert_eq!((text(r[2], r[3]).as_str(), r[5]), ("row", method), "{mode}");
                }
                assert_eq!((row[4], last[6]), (last[4], 0), "{mode}");
                let (a, b) = (at("A"), at("B"));
                assert_eq!((words(a, 2), words(b, 2)), (vec![b, 9], vec![a, 9]), "{mode}");
                let (provided, identity) = (at("PROVIDED"), words(at("IDENTITY"), 4));
                assert_eq!((identity[0], identity[1], identity[3]), (provided, 2, 1), "{mode}");
                let (first, set) = (words(provided, 6), words(identity[2], 3));
                assert_eq!((text(first[3], first[4]).as_str(), first[2], first[5]), ("two", 255, 2), "{mode}");
                assert_eq!((text(set[0], set[1]).as_str(), set[2]), ("set", u64::MAX), "{mode}");
                assert_eq!(u.thunk_slot(row[4]).map(|s| u.prog.name(match *u.fns[s as usize].key() { FnKey::Inst(d, _) => d, ref k => panic!("{k:?}") })), Some("id"), "{mode}");
                assert_eq!(u.stats.ctfe_code > 0, !target, "{mode}");
                assert!(u.errors.is_empty(), "{mode}: {:?}", u.errors);
                // The image of an ahead-of-time build names what each word points to.
                #[cfg(feature = "cross-backends")]
                if target {
                    use crate::aot_kernel::{materialize_data, DataRelocTarget};
                    let id = u.static_sym(snapshot_def(&u, app, "ROW")).id;
                    let (image, _, _) = materialize_data(&u, id, &u.syms.kind(id).unwrap()).unwrap();
                    let mut relocs = image.relocs;
                    relocs.sort_by_key(|r| r.offset);
                    assert_eq!(relocs.iter().map(|r| (r.offset, r.addend)).collect::<Vec<_>>(), [(0, 0), (16, 0), (32, 0), (40, 0), (48, 0)]);
                    assert!(matches!(relocs[2].target, DataRelocTarget::Fn(s) if u.thunk_slot(row[4]) == Some(s)));
                    assert!(matches!(relocs[3].target, DataRelocTarget::Static(d) if u.prog.name(d) == "METHOD"));
                    let DataRelocTarget::AnonRodata(next) = relocs[4].target else { panic!("the promoted row") };
                    let (next, _, _) = materialize_data(&u, next, &u.syms.kind(next).unwrap()).unwrap();
                    assert_eq!(next.relocs.len(), 4);
                    assert!(!next.writable);
                }
            });
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn target_cache_slice_casts_keep_the_coerced_metadata() {
        isolated_test!(target_cache_slice_casts_keep_the_coerced_metadata);
        let source = r#"#![no_std]
            pub static EMPTY: &[u64] = &[] as &[u64];
            pub static TABLE: &[u64] = &[11, 23] as &[u64];
        "#;
        let (mut u, _) = unit_of_session("slice_cast", source, &[], crate::Session::default());
        u.cache_target_only = true;
        owner::call(owner::Class::Program, || {
            for (name, len) in [("EMPTY", 0), ("TABLE", 2)] {
                let d = snapshot_def(&u, 0, name);
                let a = u.static_addr(d);
                assert_ne!(a, 0, "{:?}", u.errors);
                // SAFETY: the initialized slice reference occupies two target words.
                let [ptr, count] = unsafe { *(a as *const [u64; 2]) };
                assert_ne!(ptr, 0);
                assert_eq!(count, len);
            }
            assert_eq!(u.stats.ctfe_code, 0);
            assert!(u.errors.is_empty(), "{:?}", u.errors);
        });
    }

    #[test]
    fn target_cache_check_never_builds_or_runs_initializer_twins() {
        isolated_test!(target_cache_check_never_builds_or_runs_initializer_twins);
        let source = r#"#![no_std]
            pub const GOOD: u64 = 6 * 7;
            pub static DATA: u64 = GOOD + 1;
            extern "C" { fn missing(); fn dlsym(); #[link_name = "dlsym"] fn lookup(); static EXTERNAL: u64; }
            pub const BAD: unsafe extern "C" fn() = missing;
            pub static BAD_STATIC: unsafe extern "C" fn() = missing;
        "#;
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Check;
        let (mut u, slots) = unit_of_session("cache_ctfe", source, &["BAD"], session);
        assert!(!u.cache_target_only);
        u.cache_target_only = true;
        owner::call(owner::Class::Program, || {
            let [good, data, bad, bad_static] = ["GOOD", "DATA", "BAD", "BAD_STATIC"].map(|s| snapshot_def(&u, 0, s));
            let before = (u.fns.len(), u.code_next.load(Ordering::Relaxed));
            let a = u.const_addr(good, Vec::new()).unwrap();
            let b = u.static_addr(data);
            assert_ne!(b, 0);
            // SAFETY: both initializers above succeeded and their u64 storage lives in u.
            assert_eq!(unsafe { (*(a as *const u64), *(b as *const u64)) }, (42, 43));
            assert!(u.errors.is_empty(), "{:?}", u.errors);
            assert_eq!(u.stats.ctfe_data, 2);

            // A reified extern function cannot be interpreted without a target identity.
            assert_eq!(u.const_addr(bad, Vec::new()), None);
            assert_eq!(u.static_addr(bad_static), 0);
            assert!(u.errors.iter().any(|e| e.contains("target-only CTFE failed")), "{:?}", u.errors);
            let e = relax_types::const_eval::const_body(&u.prog, bad).unwrap();
            let body = crate::typeck::codegen_body(&u.prog, &u.tcx, bad, &[]);
            let ty = u.tcx.const_ty(&u.prog, bad).unwrap();
            let err = u.eval_promoted(&body, e, ty, slots[0]).unwrap_err();
            assert!(err.contains("requires target-only CTFE"), "{err}");
            assert_eq!(u.stats.ctfe_code, 0);
            assert_eq!((u.fns.len(), u.code_next.load(Ordering::Relaxed)), before);
            assert!(u.fns.iter().all(|f| !f.is_compiled()));

            let [dlsym_def, lookup_def] = ["dlsym", "lookup"].map(|name| snapshot_def(&u, 0, name));
            let (lookup, dlsym) = (u.foreign_code_sym(lookup_def).unwrap(), u.foreign_code_sym(dlsym_def).unwrap());
            assert_ne!(lookup.id, dlsym.id);
            assert_eq!(u.syms.kind_ref(lookup.id), u.syms.kind_ref(dlsym.id));
            assert_eq!(u.foreign_code_sym(dlsym_def).unwrap().id, dlsym.id);
            assert_eq!(u.foreign_code_sym(lookup_def).unwrap().id, lookup.id);
            for name in ["missing", "dlsym", "lookup", "EXTERNAL"] {
                let d = snapshot_def(&u, 0, name);
                assert!(u.foreign_addr(d).is_none());
                assert!(u.loaded_foreign_addr(d).is_none());
                assert!(u.foreign_sym(d).is_none());
                let sym = u.foreign_code_sym(d).unwrap();
                assert_eq!(u.syms.addr(sym), 0);
                assert_eq!(u.syms.foreign_def(sym.id), Some(d));
                assert!(u.foreign_sym(d).is_none());
            }
            assert!(u.missing_stubs.lock().unwrap().is_empty());
            let sym = u.shared_static_sym(data, b as usize);
            assert_eq!(u.syms.addr(sym), 0);
        });
    }

    #[test]
    fn target_cache_with_ctfe_disabled_declines_even_a_literal() {
        isolated_test!(target_cache_with_ctfe_disabled_declines_even_a_literal);
        let (mut u, _) = unit_of("cache_ctfe_off", "#![no_std] pub static DATA: u64 = 7;", &[], false);
        u.cache_target_only = true;
        owner::call(owner::Class::Program, || {
            let d = snapshot_def(&u, 0, "DATA");
            // A loader retry cannot grant the target a partially initialized object.
            let previous = DEFERRED_ABORT.with(|a| a.replace(true));
            let addr = u.static_addr(d);
            DEFERRED_ABORT.with(|a| a.set(previous));
            assert_eq!(addr, 0);
            assert_eq!(u.static_addr(d), 0);
            let mut out = 91u64;
            assert!(u.run_init_code(d, Vec::new(), &mut out as *mut u64 as u64, false).is_none());
            assert_eq!(out, 91);
            assert_eq!((u.stats.ctfe_code, u.stats.ctfe_data), (0, 0));
            assert_eq!(u.fns.len(), 0);
        });
    }
}

#[cfg(test)]
mod preplaced_tests {
    use crate::cache::{tests::{open_test_cache, snapshot_def, snapshot_dir, std_snapshot_unit}, CacheCell};

    #[test]
    fn static_addr_preplaced_skips_const_ty_and_preserves_cyclic_and_zst() {
        isolated_test!(static_addr_preplaced_skips_const_ty_and_preserves_cyclic_and_zst);
        let dir = snapshot_dir("static_preplaced", r#"
            #[repr(align(64))] struct Aligned(u64);
            static ALIGNED: Aligned = Aligned(37);
            static Z: () = ();
            struct Link(&'static Link);
            static A: Link = Link(&B);
            static B: Link = Link(&A);
        "#);
        let (mut cold, app) = std_snapshot_unit(&dir);
        let defs = ["Z", "ALIGNED", "A", "B"].map(|name| snapshot_def(&cold, app, name));
        cold.cache = Some(Box::new(CacheCell::new(open_test_cache(&cold, &dir.join("cache")))));
        for &d in &defs { assert_ne!(cold.static_addr(d), 0); }
        cold.cache.as_mut().unwrap().flush().unwrap();
        let (mut u, _) = std_snapshot_unit(&dir);
        u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &dir.join("cache")))));
        for (d, size, align) in [(defs[0], 0, 8), (defs[1], 64, 64)] {
            assert!(unsafe { crate::cache::const_value_preplaced(&mut *u, d) }.is_none());
            let initial = unsafe { crate::cache::const_value(&mut *u, d, &[]) }.unwrap();
            assert_eq!(unsafe { crate::cache::const_value_preplaced(&mut *u, d) }, Some((initial, size, align)));
            let at = u.static_addr(d);
            assert_eq!(at % align, 0);
            assert_eq!(u.syms.static_span_containing(at).unwrap().0, at);
            if size > 0 { assert_eq!(unsafe { *(at as *const u64) }, 37); }
        }
        let (a, b) = (u.static_addr(defs[2]), u.static_addr(defs[3]));
        assert_eq!(unsafe { *(a as *const u64) }, b);
        assert_eq!(unsafe { *(b as *const u64) }, a);
        // Even a previously resolved object is unavailable to a target cache walk.
        u.cache_target_only = true;
        assert!(unsafe { crate::cache::const_value_preplaced(&mut *u, defs[1]) }.is_none());
        assert!(unsafe { crate::cache::const_value(&mut *u, defs[1], &[]) }.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn const_cert_deduplicates_diamond_dag_and_drops_items_when_incomplete() {
        use super::{cert_note_body, cert_note_code, CertGuard, ConstCert, DefId, FnKey};

        let mut prev = {
            let guard = CertGuard::begin(FnKey::Inst(DefId(1), Vec::new()));
            for _ in 0..100 {
                cert_note_body(|| FnKey::Inst(DefId(2), Vec::new()));
            }
            guard.finish()
        };
        assert_eq!(prev.keys.len(), 2, "repeated const fn calls stay deduplicated");
        prev.items.insert((b"entry".to_vec(), 42));
        prev.idents.insert(7);

        // 30-level diamond DAG: without set deduplication this would hold 2^30 entries and OOM.
        for level in 0..30u32 {
            let mut next = ConstCert { complete: true, ..Default::default() };
            next.keys.insert(FnKey::Inst(DefId(10 + level), Vec::new()));
            next.take_in(&prev);
            next.take_in(&prev);
            prev = next;
        }
        assert_eq!(prev.keys.len(), 32);
        assert_eq!(prev.items.len(), 1);
        assert_eq!(prev.idents.len(), 1);
        assert!(prev.complete);

        let incomplete = {
            let guard = CertGuard::begin(FnKey::Inst(DefId(99), Vec::new()));
            super::cert_take_in(&prev);
            cert_note_code();
            guard.finish()
        };
        assert!(!incomplete.complete);
        assert_eq!(incomplete.keys.len(), 33, "unique body keys remain for layout checks");
        assert!(incomplete.items.is_empty(), "incomplete certs drop unused cache items");
        assert!(incomplete.idents.is_empty(), "incomplete certs drop unused crate idents");
    }
}

#[test]
fn cached_panic_uses_live_location_after_trivia_edits() {
    isolated_test!(cached_panic_uses_live_location_after_trivia_edits);
    use crate::borrowck::lazy::{self, StoredVerdict};
    use crate::cache::tests::{open_test_cache, slot, snapshot_dir, unit_over};

    // The same ABI that supplies std's PanicHookInfo::location for bounds checks.
    thread_local! {
        static LOCATION: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
    }
    extern "C" fn hook(_: *const u8, _: usize, _: *const u8, _: usize, line: u32, col: u32, _: bool) {
        LOCATION.set((line, col));
    }

    let dir = snapshot_dir("panic_trivia", "");
    let db = dir.join("cache");
    // Dropping a Unit stops further key queries for the process.
    let mut runs = Vec::new();
    let mut first = None;
    for (above, inside, indent) in [(0, "", 4), (50, "", 4), (50, "    /* moved */\n\n", 8)] {
        let src = format!("#![no_std]\n{}pub fn fail(i: usize) -> u64 {{\n{inside}{}[9u64, 8][i]\n}}\n",
            "// spacer\n\n".repeat(above / 2), " ".repeat(indent));
        std::fs::write(dir.join("app.rs"), src).unwrap();
        // SAFETY: this isolated process has no active runs between loads.
        unsafe { relax_session::reset_statics() };
        let (mut u, crates) = unit_over(&dir, &[("app", &[])]);
        let id = slot(&u, crates["app"], "fail");
        crate::borrowck::event::set_app_scope(vec![u.prog.crates[0].root_path().to_owned()]);
        let mut cache = open_test_cache(&u, &db);
        let key = cache.borrowck_key(&u, id).unwrap();
        assert_eq!(cache.borrowck_stored(key), first.map(|_| StoredVerdict::Clean));
        u.set_cache(cache);
        assert!(u.check_first_events(id).is_empty());
        u.panic_hook.store(hook as host_calls::RuntimePanicHook as usize, Ordering::Release);
        let entry = u.entry(id);
        // SAFETY: the live unit owns the entry, whose one argument is a usize.
        let panic = unsafe { call_jit(&mut *u, entry, 5) }.unwrap_err();
        assert!(panic.message.contains("index out of bounds"), "{}", panic.message);
        let (line, col) = LOCATION.take();
        assert_eq!(line, 3 + above as u32 + inside.lines().count() as u32);
        assert!(col > 0);
        u.flush_cache_records();
        let c = u.cache.as_mut().unwrap();
        if let Some((cold_key, cold_col)) = first {
            assert_eq!(key, cold_key);
            assert_eq!(col, cold_col + indent as u32 - 4);
            assert_eq!((u.stats.compiled, c.stats.hits, c.stats.misses, c.stats.link_fail), (0, 1, 0, 0));
            assert!(c.is_linked(id));
        } else {
            assert_eq!(u.stats.compiled, 1);
            first = Some((key, col));
            for (k, v) in lazy::take_verdict_keys() { c.record_borrowck(k, v); }
            assert_eq!(c.borrowck_stored(key), Some(StoredVerdict::Clean));
            assert!(c.flush().unwrap() > 0);
        }
        runs.push(u);
    }
    lazy::stop();
    drop(runs);
    std::fs::remove_dir_all(dir).unwrap();
}
