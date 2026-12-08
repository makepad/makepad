//! Linking cached code and installing compiled code into slots; build errors and verdict bookkeeping.

use super::*;

impl Default for CodeRefs {
    fn default() -> Self { Self { ids: Box::default(), ends: [0; 4] } }
}

/// What a batch of image installs reports, read once for the batch (publish_prelinked_at_fast).
#[derive(Clone, Copy)]
pub(crate) struct PublishFlags {
    /// the execution census is on (Unit::exec_event)
    pub census: bool,
    /// the execution profile is on (Unit::exec_note)
    pub profile: bool,
}

impl PublishFlags {
    pub(crate) fn of(u: &Unit) -> Self {
        PublishFlags { census: relax_codegen::exec_census::active(), profile: u.prog.session.runtime.profile }
    }
}

impl Unit {
    /// `pc_to_src` of a pc in slot `id`'s code.
    pub(super) fn src_at(&self, id: u32, pc: u64) -> (u32, String) {
        let f = &self.fns[id as usize];
        let (base, map) = if pc >= f.code && pc < f.code + f.code_len as u64 {
            (f.code, &f.pc_map)
        } else {
            let mut found = (f.code, &f.pc_map);
            for (c, l, m, _) in &f.history().prev {
                if pc >= *c && pc < *c + *l as u64 {
                    found = (*c, m);
                }
            }
            for (c, l, m, _) in &f.history().retired {
                if pc >= *c && pc < *c + *l as u64 {
                    found = (*c, m);
                }
            }
            found
        };
        let off = (pc - base) as u32;
        // no pc-map entry: the fn's file without a line (byte 0 would claim line 1:1)
        let Some(pos) = map.lookup(off) else {
            return (id, self.prog.file_paths.get(f.file as usize).cloned().unwrap_or_else(|| "source position unknown".to_string()));
        };
        (id, self.pos_str(relax_backend::rir::pos_file(pos), pos as u32))
    }

    /// Structured JSON crash report for a panic/fault/hang.
    pub fn report(&self, p: &PanicInfo) -> String {
        self.report_in(p, None)
    }

    /// `report` that waits for no lock: an abort's (os/fault.rs), whose locks may be held by a
    /// thread stuck for good in the heap the abort found corrupt. Each lock is tried once; one
    /// another thread holds leaves its part out, and "skipped" names it, after `skipped`.
    pub fn report_nowait(&self, p: &PanicInfo, skipped: Vec<&'static str>) -> String {
        self.report_in(p, Some(skipped))
    }

    pub(super) fn report_in(&self, p: &PanicInfo, mut nowait: Option<Vec<&'static str>>) -> String {
        use std::sync::TryLockError;
        let mut s = String::from("{");
        // (t_ms: now, on the clock a frame's tiered_ms reads)
        s.push_str(&format!("\"kind\":{:?},\"message\":{:?},\"build\":{:?},\"t_ms\":{}", p.kind, p.message, crate::jit::PROVENANCE, crate::clock::ms_since_start() as u32));
        // (nowait: the locks of every frame, tried once here)
        let mut frames_g = None;
        let mut code_g = None;
        if let Some(sk) = nowait.as_mut() {
            match FRAMES.try_lock() {
                Ok(g) => frames_g = Some(g),
                Err(TryLockError::Poisoned(e)) => frames_g = Some(e.into_inner()),
                Err(TryLockError::WouldBlock) => sk.push("frames: FRAMES lock held, frame sizes left out"),
            }
            match self.code.try_read() {
                Ok(g) => code_g = Some(g),
                Err(TryLockError::Poisoned(e)) => code_g = Some(e.into_inner()),
                Err(TryLockError::WouldBlock) => sk.push("backtrace: code table lock held, frames by address only"),
            }
        }
        let site = if p.site == u64::MAX {
            None
        } else if let Some(sk) = nowait.as_mut() {
            match self.sites.try_lock() {
                Ok(g) => g.get(p.site as usize).map(|st| (st.file, st.pos)),
                Err(TryLockError::Poisoned(e)) => e.into_inner().get(p.site as usize).map(|st| (st.file, st.pos)),
                Err(TryLockError::WouldBlock) => {
                    sk.push("location: sites lock held, left out");
                    None
                }
            }
        } else {
            self.sites.lock().unwrap_or_else(|e| e.into_inner()).get(p.site as usize).map(|st| (st.file, st.pos))
        };
        if let Some((file, pos)) = site {
            s.push_str(&format!(",\"location\":{:?}", self.pos_str(file, pos)));
        } else if !p.location.is_empty() {
            s.push_str(&format!(",\"location\":{:?}", p.location));
        }
        s.push_str(",\"backtrace\":[");
        for (i, f) in p.frames.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            let src = match (&nowait, &code_g) {
                (None, _) => self.pc_to_src(*f),
                (Some(_), Some(t)) => t.slot_at(*f).map(|id| self.src_at(id, *f)),
                (Some(_), None) => None,
            };
            match src {
                Some((id, loc)) => {
                    // the frame size of the code the pc is in (O3 when it is the current code of a
                    // slot that tiered up): a stack overflow's report then shows where the stack went
                    let fe = &self.fns[id as usize];
                    let t1 = !fe.history().retired.is_empty() && *f >= fe.code && *f < fe.code + fe.code_len as u64;
                    let size = |x: &(u32, u32)| if t1 { x.1 } else { x.0 };
                    let fr = match (&nowait, &frames_g) {
                        (None, _) => FRAMES.lock().unwrap_or_else(|e| e.into_inner()).get(id as usize).map_or(0, size),
                        (Some(_), Some(g)) => g.get(id as usize).map_or(0, size),
                        (Some(_), None) => 0,
                    };
                    // the code version the pc is in (tier, origin, start; its number among the
                    // slot's bodies and when it went in): which optimised code ran
                    let entry = |t: &CodeTables| t.entry_at(*f).map(|e| (e.0, t.kind_of(e.0), t.version_of(e.0)));
                    let at = match &code_g {
                        Some(t) => entry(&**t),
                        None => self.code.try_read().ok().and_then(|t| entry(&*t)),
                    };
                    let (start, kind, version) = at.unwrap_or((fe.code, CodeKind::default(), None));
                    let version = version.map_or(String::new(), |(v, of, ms)| format!(",\"v\":{},\"of\":{},\"tiered_ms\":{}", v, of, ms));
                    s.push_str(&format!("{{\"fn\":{:?},\"at\":{:?},\"off\":{},\"patch_gen\":{},\"tier\":{},\"code\":\"{} {} {:#x}\"{},\"frame\":{}}}", fe.name, loc, f.wrapping_sub(start), fe.patch_gen, t1 as u8, kind.tier_name(), kind.origin_name(), start, version, fr))
                }
                None => s.push_str(&format!("{{\"pc\":\"{:#x}\"}}", f)),
            }
        }
        let poisoned = match nowait.as_mut() {
            None => poisoned_note(),
            Some(sk) => match POISONED.try_lock() {
                Ok(g) => g.clone(),
                Err(TryLockError::Poisoned(e)) => e.into_inner().clone(),
                Err(TryLockError::WouldBlock) => {
                    sk.push("poisoned: POISONED lock held, left out");
                    None
                }
            },
        };
        if let Some(n) = poisoned {
            s.push_str(&format!("],\"poisoned\":{:?},\"recent_patches\":[", n));
        } else {
            s.push_str("],\"recent_patches\":[");
        }
        let n = self.patch_log.len();
        let from = n.saturating_sub(5);
        for (i, (slot, gen)) in self.patch_log[from..].iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("{{\"fn\":{:?},\"gen\":{}}}", self.fns[*slot as usize].name, gen));
        }
        s.push(']');
        if let Some(sk) = nowait.filter(|sk| !sk.is_empty()) {
            s.push_str(&format!(",\"skipped\":{:?}", sk));
        }
        s.push('}');
        s
    }

    /// Starts a patch group (one edit); its installs roll back together.
    /// Records slot `id`'s checked body (closures are lowered from it). A body of another file
    /// version (hot reload) moves to old_bodies, as the closures of that version still need it.
    /// Whether slot `id`'s checked body for file version `file` is recorded (u32::MAX: any).
    pub fn has_body(&self, id: u32, file: u32) -> bool {
        self.bodies.get(&id).map_or(false, |b| b.file == file || file == u32::MAX) || self.old_bodies.contains_key(&(id, file))
    }

    /// Slot `id`'s checked body for file version `file` (u32::MAX: the current one).
    pub fn body_of(&self, id: u32, file: u32) -> Option<&std::sync::Arc<Body>> {
        match self.bodies.get(&id) {
            Some(b) if b.file == file || file == u32::MAX => Some(b),
            _ => self.old_bodies.get(&(id, file)),
        }
    }

    #[track_caller]
    pub fn put_body(&mut self, id: u32, body: std::sync::Arc<Body>) {
        if ahead_trace() && self.bodies.get(&id).is_some_and(|old| !std::sync::Arc::ptr_eq(old, &body)) {
            eprintln!("body of #{} replaced at {}", id, std::panic::Location::caller());
        }
        if let Some(old) = self.bodies.remove(&id) {
            if old.file != body.file {
                self.old_bodies.insert((id, old.file), old);
            }
        }
        self.bodies.insert(id, body);
    }

    pub fn begin_patch(&mut self) -> u32 {
        self.patch_gen += 1;
        self.patch_gen
    }

    /// Installs new code for a slot, keeping the previous version for rollback.
    /// `gen` > 0 marks the install as part of patch group `gen`.
    /// Links `code` (emitted with its relocated fields zeroed) where it lands, then installs it.
    #[track_caller]
    pub fn install(&mut self, id: u32, code: &[u8], relocs: &[relax_backend::rir::RelocAt], pc_map: Vec<(u32, u64)>, gen: u32) -> Result<u64, String> {
        note_progress(PROGRESS_JIT);
        // `makepad run --check-first`: a body's first code is installed only once its checker
        // accepts it (a live patch, gen > 0, passed reload's gate instead). Off by default:
        // Gandalf checks lazily in the background and the JIT never waits for it.
        if gen == 0 && CHECK_FIRST.load(Ordering::Relaxed) && !self.fns[id as usize].compiled {
            if let Some(e) = self.refused_by_check(id) {
                return Ok(unsafe { install_error(self, id, &e) });
            }
            // D3: code lowered before the verdict lacks its run-time disjoint-index checks: it runs
            // as unverified code and is built again with them
            if !self.fns[id as usize].d3_lowered.load(Ordering::Relaxed) && self.disjoint_checks(id).is_some() {
                self.fns[id as usize].unverified.store(true, Ordering::Relaxed);
                note_unverified(self, id);
                self.fns[id as usize].rir = None;
                // (no summary of the body without its checks outlives it)
                self.ip_summaries.invalidate(id);
                unsafe { (*tier_rec(&self.slots, id).add(5)).fetch_or(RETIER_FIX, Ordering::Relaxed) };
                tier_push(id, Q_RETIER, 0);
            }
        }
        self.install_unchecked(id, code, relocs, &pc_map, gen)
    }

    /// check-before-run: whether slot `id` (an app fn instance about to get its first code) may
    /// run. Its owner's borrow-check verdict comes from this run, the disk cache or a synchronous
    /// check now (borrowck::lazy::check_before_run): `makepad run` never executes a body its
    /// checker rejects, whatever the background checker reached. Some(error) refuses it: the
    /// errors are printed here and the slot gets the error stub (the call ends the run).
    pub(super) fn refused_by_check(&mut self, id: u32) -> Option<String> {
        let events = self.check_first_events(id);
        let first = events.first()?;
        for ev in &events { eprintln!("{}", ev.error.render()); }
        Some(format!("{} (the borrow checker rejects this body, so Relax does not execute it)", first.error.one_line()))
    }

    /// `--check-first`: slot `id`'s owner checked now (or its verdict from this run / the disk cache); the
    /// errors that refuse it.
    pub(super) fn check_first_events(&mut self, id: u32) -> Vec<crate::borrowck::event::GandalfEvent> {
        let options = &self.prog.session.clone().options;
        if !crate::borrowck::lazy::gandalf_enabled(options) { return Vec::new(); }
        let d = match &self.fns[id as usize].key {
            FnKey::Inst(d, _) if crate::borrowck::event::admit(&self.prog, self.prog.def(*d).krate) => *d,
            _ => return Vec::new(),
        };
        if crate::borrowck::body::CheckedBody::item(&self.prog, d).is_none() { return Vec::new(); }
        let mut c = self.cache.take();
        let key = c.as_mut().and_then(|c| c.borrowck_key(self, id));
        let cached = match (&c, key) {
            (Some(c), Some(k)) => c.borrowck_stored(k),
            _ => None,
        };
        self.cache = c;
        self.publish_owner_verdicts();
        let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
        let src: std::sync::Arc<dyn crate::borrowck::lazy::FrontSource> = std::sync::Arc::new(BorrowckFront(self.front.clone()));
        crate::borrowck::lazy::check_before_run(&self.prog, &self.tcx, &src, d, epoch, key, cached)
    }

    /// `--check-first`: the check runs before the first lowering of slot `id` (a closure: its
    /// parent's), so the lowering already has the verdict: a body the checker cannot certify
    /// (Verdict::Unverifiable) is lowered as unverified code, as a lazy run lowers it once its verdict
    /// is in (and with relaxed Rust's `disjoint-index`, its first code makes the verdict's run-time
    /// disjoint-index checks). The install then takes this verdict.
    pub(crate) fn check_before_lowering(&mut self, id: u32) {
        if !CHECK_FIRST.load(Ordering::Relaxed) || self.fns[id as usize].compiled { return; }
        match self.fns[id as usize].key {
            FnKey::Inst(..) => { let _ = self.check_first_events(id); }
            FnKey::Closure(_, _, parent) => self.check_before_lowering(parent),
            _ => {}
        }
    }

    #[track_caller]
    pub(super) fn install_unchecked(&mut self, id: u32, code: &[u8], relocs: &[relax_backend::rir::RelocAt], pc_map: &[(u32, u64)], gen: u32) -> Result<u64, String> {
        // a forwarder runs its lineage's newest code: a build of the slot's own body is an older
        // version of it and is dropped (a tier-up, a verdict's rebuild, a probe); only the next
        // forwarder or a rollback replaces it
        if self.forward_of(id).is_some() {
            return Ok(self.fns[id as usize].code);
        }
        // the code window is lean (code_lean): a slot that has code keeps it, the new build is
        // dropped as above (a live edit's installs are refused before they are built: reload.rs)
        if gen == 0 && self.fns[id as usize].compiled && self.code_lean() {
            self.lean_refused.fetch_add(1, Ordering::Relaxed);
            return Ok(self.fns[id as usize].code);
        }
        self.install_code(id, code, relocs, pc_map, gen)
    }

    #[track_caller]
    pub(super) fn install_code(&mut self, id: u32, code: &[u8], relocs: &[relax_backend::rir::RelocAt], pc_map: &[(u32, u64)], gen: u32) -> Result<u64, String> {
        let t = if main_compile_log() { wall_ns() } else { 0 };
        let refs = CodeRefs::of_relocs(self, relocs);
        if t != 0 { let e = wall_ns(); main_rec(|r| r.inst[0] += e - t); }
        self.install_code_refs(id, code, relocs, refs, pc_map, gen)
    }

    /// install_code with what the code references (`refs`: its relocations name them, except a
    /// forwarder's jump, which holds its target's address). (Its caller is the install site
    /// realtime_installed names: `#[track_caller]` from Unit::install down.)
    #[track_caller]
    pub(super) fn install_code_refs(&mut self, id: u32, code: &[u8], relocs: &[relax_backend::rir::RelocAt], refs: CodeRefs, pc_map: &[(u32, u64)], gen: u32) -> Result<u64, String> {
        let _cost_install = relax_codegen::fncost::phase(6);
        // (SPCS: an alias that gets code of its own stops running its exemplar's)
        if self.fns[id as usize].alias_of.is_some() {
            self.detach_alias(id);
        }
        // (RELAX_MAIN_COMPILE_LOG: the install's parts)
        let tm = main_compile_log();
        let mut lt = if tm { wall_ns() } else { 0 };
        macro_rules! lap { ($i:expr) => { if tm { let e = wall_ns(); main_rec(|r| r.inst[$i] += e - lt); lt = e; } } }
        note_code_guard_reads(self, relocs);
        // the slots its hot sites call through their body words, past their entry marks, are
        // reached with it (noted before it can run; the O3 install and the links note their own)
        if !self.aux && relocs.iter().any(|r| matches!(r.target, relax_backend::rir::Reloc::Body(_))) {
            crate::harness::reach::note(id, body_calls(relocs));
        }
        // makepad inspect: new code for an instrumented slot (a live patch, a verdict's rebuild,
        // a lazy recompile) replaces its counters and probes, and the first code of a slot whose
        // SPEC-V twin (or base) is instrumented runs the same fn: either way the instruments are
        // put into the new code on the owner afterwards
        let sibling = match self.fns[id as usize].key {
            FnKey::Plain(b) => Some(b),
            FnKey::Inst(..) | FnKey::Closure(..) => self.plain_twin_of(id),
            _ => None,
        };
        crate::inspect::patches::replaced(id, sibling);
        let options = &self.prog.session.clone().options;
        // an interpreted function (its relocatable form) or, in no-codegen mode, a jump (a
        // foreign function's veneer): the slot takes the entry itself, nothing is written
        let interp = relax_codegen::interp::blob::is_blob(code);
        // the unwind trailer is kept beside the code, not in it
        let unwind = if interp { SplitUnwindInfo::no_trailer(code.len()) } else { relax_backend::rir::split_unwind_info(code) };
        let code = &code[..unwind.code_len];
        let twin = matches!(self.fns[id as usize].key, FnKey::Sandbox(_));
        let redirect = if interp || options.no_codegen { Some(self.no_codegen_target(code, relocs, &self.fns[id as usize].name)?) } else { None };
        // (code is append-only: a replaced version stays mapped, twins' too; code that may be
        // invalidated -- a patch generation's, a module's -- has pages of its own: invalid.rs)
        let group = if redirect.is_none() { crate::invalid::group_of(self, id, gen, &[]) } else { None };
        let at = match redirect {
            Some(t) => t,
            None => self.emit_grouped(group, code, relocs)?,
        };
        if gen > 0 { self.detach_all_aliases_of(id); }
        lap!(1);
        if redirect.is_none() && !self.fns[id as usize].compiled {
            self.first_code.fetch_add(code.len() as u64, Ordering::Relaxed);
        }
        self.mark_interpreted(id, at);
        unsafe { realtime_installed(self, id, refs.as_ref(), std::panic::Location::caller()) };
        if redirect.is_none() {
            let kind = code_as_now().unwrap_or_else(|| self.default_code_kind(id));
            // every non-O3 build uses the slot's RIR; linked code's RIR may be another build's
            let rir = self.fns[id as usize].rir.as_ref().filter(|_| code_as_now().is_none_or(|k|
                !matches!(k.origin, origin::CACHE | origin::IMAGE) && !matches!(k.tier, tier::O3 | tier::STUB)));
            let mut inlined = rir.map_or_else(Vec::new, |r| r.inl_slots.clone());
            inlined.sort_unstable();
            inlined.dedup();
            inlined.retain(|&s| s != id);
            let digest = rir.map(|r| (crate::gate::keeping().then(|| crate::gate::of_func(r)), crate::gate::DigestOrigin::Built));
            {
                let mut tables = self.code.write().unwrap_or_else(|e| e.into_inner());
                tables.install_body(at, code.len() as u32, id, unwind.host, unwind.part, kind, twin,
                    (!inlined.is_empty()).then_some(inlined.as_slice()), digest, Some(refs));
            }
            self.notify_code_indexed(id, code.len() as u32, kind);
        } else {
            self.code.write().unwrap_or_else(|e| e.into_inner()).note_refs(at, refs);
        }
        lap!(2);
        if redirect.is_none() {
            code_growth(if twin { GROW_MODULE } else if gen > 0 { GROW_PATCH } else { GROW_FIRST }, code.len());
        }
        let f = &mut self.fns[id as usize];
        if f.compiled {
            let old_map = std::mem::take(&mut f.pc_map);
            crate::zone_alloc::slots_with(|| f.history.get_or_insert_with(Default::default).prev.push((f.code, f.code_len, old_map, f.patch_gen)));
        } else if gen > 0 {
            // a patch group's first code for a slot: rolling it back restores the lazy stub
            // (length 0 marks it), so the slot builds again from the restored source
            crate::zone_alloc::slots_with(|| f.history.get_or_insert_with(Default::default).prev.push((f.code, 0, PcMap::default(), 0)));
        }
        f.code = at;
        f.code_len = code.len() as u32;
        f.pc_map = PcMap::new(pc_map);
        lap!(3);
        if code_as_now().is_none_or(|k| k.tier != tier::STUB) { self.note_first_code(id); }
        crate::inspect::patches::code_installed(self, id);
        lap!(4);
        let f = &mut self.fns[id as usize];
        let first = !f.compiled;
        f.compiled = true;
        f.version += 1;
        if let Some(g) = group {
            crate::invalid::note_install(self, g, id, at, code.len() as u32, self.fns[id as usize].version);
        }
        let f = &mut self.fns[id as usize];
        if gen > 0 {
            f.patch_gen = gen;
            crate::zone_alloc::kept_with(|| self.patch_log.push((id, gen)));
        }
        // borrowck lane: a fn instance's first code, and every live-patched version of it, is checked
        // lazily in the background (D3: a patch is never refused synchronously unless --check-first;
        // its verdict arrives as a Gandalf event, at the front of the queue: RANK_EDIT, ahead of hot
        // code's checks too).
        if (first && gen == 0 || gen > 0) && crate::borrowck::lazy::gandalf_enabled(options) {
            self.note_first_borrowck(id, (gen > 0).then_some(crate::borrowck::lazy::RANK_EDIT));
        }
        lap!(5);
        // (SPEC-V: a slot that ran its twin's code runs its own now)
        if std::mem::take(&mut self.fns[id as usize].borrowed) {
            SPECV_BORROWS_OWN.fetch_add(1, Ordering::Relaxed);
        }
        SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst);
        // SPCS: the exemplar's aliases follow its new code. (A live edit's exemplar has none
        // left: the transaction detached every alias of a slot it rebuilds before its install,
        // reload/transaction/install.rs commit_patch, and builds them their own code.)
        self.propagate_aliases(id, at);
        // SPEC-V: a base borrowing this twin follows it; this code's uncompiled callees whose twins
        // ran borrow their twins' code (its first calls never compile on the calling thread)
        if matches!(self.fns[id as usize].key, FnKey::Plain(_)) {
            self.follow_twin(id);
        }
        if TWINS_RAN.load(Ordering::Relaxed) > 0 && !INSTALLING_MANIFEST.with(|f| f.get())
            && code_as_now().is_none_or(|k| k.tier != tier::STUB && k.origin != origin::CACHE) {
            self.borrow_callees(relocs.iter().filter_map(|r| match r.target { relax_backend::rir::Reloc::Call(c) | relax_backend::rir::Reloc::Body(c) => Some(c), _ => None }));
        }
        self.stats.code_bytes += code.len() as u64;
        self.exec_event(id, "install");
        if self.prog.session.runtime.profile {
            self.exec_note(id, if crate::exec_profile::is_call(self as *const Unit as usize, id) {
                crate::exec_profile::CALL
            } else { crate::exec_profile::AHEAD });
        }
        if tm { main_rec(|r| r.inst[6] += wall_ns() - lt); }
        Ok(at)
    }

    /// borrowck lane: slot `id`'s first code (a fn instance) is checked lazily in the background,
    /// unless the disk cache has a verdict for its body.
    pub(crate) fn note_first_borrowck(&mut self, id: u32, rank: Option<u32>) {
        let options = &self.prog.session.clone().options;
        // only the running app's own crates are checked in the background (event::admit,
        // the app-crate rule of the live-edit gate): framework, dependency and std
        // instances are not queued, and their verdict keys are not computed
        // a closure is checked with its parent (verdict_owner): its first code queues the parent, which
        // may never get code of its own (inlined into its callers; a closure handed to a thread or a
        // stream): its verdict stayed pending for the whole run, and the closure ran unverified code.
        // A constant-evaluation twin is checked with its base the same way: a static whose initializer
        // runs as code (a OnceLock) has only its twin's code, so its check was never queued, and a
        // live patch group holding the twin waited for that verdict for good. So is an unverified-mode
        // twin: a base whose callers ran before their verdicts may have only its twin's code, and a
        // patch that builds the twin again (it folded a changed const, it inlined a changed fn) left
        // its group waiting for the base's verdict for good (an app, 11-17)
        // a live patch's code (its group): its check is wanted until the group is settled
        let group = self.fns[id as usize].patch_gen;
        let Some(id) = self.borrowck_owner_slot(id) else { return };
        if let Some((d, a)) = match &self.fns[id as usize].key {
            FnKey::Inst(d, a) if crate::borrowck::event::admit(&self.prog, self.prog.def(*d).krate) => Some((*d, a.clone())),
            _ => None,
        } {
            // a clean verdict for this body is in the disk cache: checked once ever
            let mut c = self.cache.take();
            let key = c.as_mut().and_then(|c| c.borrowck_key(self, id));
            let cached = match (&c, key) {
                (Some(c), Some(k)) => c.borrowck_stored(k),
                _ => None,
            };
            // a body no earlier run of the program checked clean (the one just edited, after a
            // start or a restart in place) is checked ahead of the startup's other checks: every
            // body misses the verdict cache after a Relax update, and an edited per-frame body's
            // error waited 228 s behind them (W14431, 11-19)
            let edited = c.as_mut().is_some_and(|c| c.edited_body(self, d, key, cached.as_ref()));
            let rank = if edited { Some(rank.map_or(crate::borrowck::lazy::RANK_EDITED, |r| r.min(crate::borrowck::lazy::RANK_EDITED))) } else { rank };
            self.cache = c;
            self.publish_owner_verdicts();
            trace_stored_verdict(&self.prog, d, "instance", cached.as_ref());
            let src: std::sync::Arc<dyn crate::borrowck::lazy::FrontSource> = std::sync::Arc::new(BorrowckFront(self.front.clone()));
            let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
            if borrowck_discovery() {
                crate::borrowck::lazy::note_program(options, &src, epoch);
            }
            if rank == Some(crate::borrowck::lazy::RANK_EDIT) && group > 0 {
                crate::borrowck::lazy::want(&src, d, a.clone(), group);
            }
            crate::borrowck::lazy::note_compiled(options, &src, crate::borrowck::lazy::NoteFn {
                def: d, args: a, cache_key: key, epoch, rank, cached,
            });
        }
    }

    /// The slot whose body the borrow checker checks for slot `id`'s code: a closure's parent, a
    /// twin's base (constant-evaluation or unverified-mode), up the chain. None: a slot out of range.
    pub(crate) fn borrowck_owner_slot(&self, mut id: u32) -> Option<u32> {
        while let FnKey::Closure(_, _, parent) | FnKey::Ctfe(parent) | FnKey::Plain(parent) = self.fns[id as usize].key {
            if parent as usize >= self.fns.len() { return None; }
            id = parent;
        }
        Some(id)
    }

    /// SPEC-V: live patch group `group` waits for slot `id`'s verdict: the watcher's settle asks the
    /// borrow checker for its owner's check (lazy::ask). Some: what the checker had when no check
    /// was under way, by the owner's name.
    pub(crate) fn ask_verdict(&self, id: u32, group: u32) -> Option<String> {
        let id = self.borrowck_owner_slot(id)?;
        let FnKey::Inst(d, a) = &self.fns[id as usize].key else { return None };
        if !crate::borrowck::event::admit(&self.prog, self.prog.def(*d).krate) { return None; }
        let src: std::sync::Arc<dyn crate::borrowck::lazy::FrontSource> = std::sync::Arc::new(BorrowckFront(self.front.clone()));
        let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
        crate::borrowck::lazy::ask(&self.prog.session.options, &src, *d, a.clone(), epoch, group).map(|w| format!("the check of {}: {w}", self.prog.def_path(*d)))
    }

    /// SPEC-V: whether slot `id`'s body may run as verified code: the borrow checker's verdict for its
    /// owner is clean, or the body is outside what the checker covers (framework, dependency and std
    /// code, glue, twins; no checker at all: `--check-first` has already refused what fails, and
    /// without Gandalf nothing will ever report). A closure answers for its parent (checked with it).
    /// Pending, not queued, stale, unchecked and failed verdicts are not clean. Reads the verdict table
    /// only (cheap, any thread that may read the unit).
    pub(crate) fn verdict_clean(&self, id: u32) -> bool {
        matches!(self.verdict_state(id), Verdict::Clean)
    }

    /// SPEC-V: the owner whose recorded verdict decides slot `id`'s (`verdict_state`): a fn
    /// instance's item, a closure's parent's. None: a slot no verdict changes.
    pub(crate) fn verdict_owner(&self, id: u32) -> Option<DefId> {
        match &self.fns[id as usize].key {
            FnKey::Inst(d, _) => Some(*d),
            FnKey::Closure(_, _, parent) | FnKey::Ctfe(parent) => self.verdict_owner(*parent),
            _ => None,
        }
    }

    /// What slot `id`'s pending verdict waits on (`live`'s unverified_why, RELAX_SPECV_TRACE): the
    /// checker's entry for its owner, the epoch, what the checker runs, and the check's (rank,
    /// checks ahead) when it is queued.
    pub(crate) fn pending_why(&self, id: u32) -> String {
        if specv_held() { return "verdicts are held (SPEC-V hold)".into(); }
        // (an unverified-mode twin waits for its base's verdict)
        let id = match self.fns[id as usize].key { FnKey::Plain(b) if (b as usize) < self.fns.len() => b, _ => id };
        let Some(d) = self.verdict_owner(id) else { return "no owner".into() };
        let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
        let src = self.front.checker_id;
        // what the checker runs now (by its start: a new check is a new line of the trace)
        let worker = match crate::borrowck::lazy::running() {
            Some((rank, def, since)) => format!("worker runs {} (rank {rank}) since @{:.3}", if def == crate::program::NO_DEF { "discovery".to_string() } else { self.prog.def_path(def) }, since as f64 / 1e9),
            None => "worker idle".to_string(),
        };
        format!("{} ({:?}) {:?} epoch {} {worker} queued {:?}", self.prog.def_path(d), d, crate::borrowck::lazy::verdict(src, d, &[], epoch), epoch, crate::borrowck::lazy::queue_place(src, d, epoch))
    }

    /// SPEC-V: where slot `id`'s body stands with the borrow checker (see `verdict_clean`).
    pub(crate) fn verdict_state(&self, id: u32) -> Verdict {
        use crate::borrowck::lazy::FnVerdict;
        let options = &self.prog.session.options;
        if !crate::borrowck::lazy::gandalf_enabled(options) { return Verdict::Clean; }
        match &self.fns[id as usize].key {
            FnKey::Inst(d, args) => {
                if !crate::borrowck::event::admit(&self.prog, self.prog.def(*d).krate) || crate::borrowck::body::CheckedBody::item(&self.prog, *d).is_none() { return Verdict::Clean; }
                // (the repro hook: every verdict pending until its release)
                if specv_held() { return Verdict::Pending; }
                let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
                let pending = match crate::borrowck::lazy::verdict(self.front.checker_id, *d, args, epoch) {
                    FnVerdict::Clean => return Verdict::Clean,
                    FnVerdict::Errors(events) => return Verdict::Failed(events),
                    FnVerdict::Pending => Verdict::Pending,
                    FnVerdict::Unchecked(why) if matches!(why.as_str(), "stale" | "not queued" | "changed") => Verdict::Pending,
                    // the checker ended without a verdict: never verified, `--check-first` too (it runs
                    // such a body, as a lazy run does, as unverified code)
                    FnVerdict::Unchecked(why) => return Verdict::Unverifiable(why),
                };
                // `--check-first`: every body is checked before its first lowering and refused when it
                // fails, so one without a verdict yet runs as verified code
                if CHECK_FIRST.load(Ordering::Relaxed) { return Verdict::Clean; }
                // not checked in this run yet: the owner's verdict stored by an earlier run (the one the
                // background checker reuses when it reaches this body; it waits for the start, so a warm
                // launch would otherwise lower every app body it compiles as unverified code)
                match self.stored_owner_verdict(*d, epoch) {
                    Some(crate::borrowck::lazy::StoredVerdict::Clean) => Verdict::Clean,
                    Some(crate::borrowck::lazy::StoredVerdict::Unchecked(why)) => Verdict::Unverifiable(why),
                    // (a crate's verdict: no owner's)
                    Some(crate::borrowck::lazy::StoredVerdict::Failed(_)) | None => pending,
                }
            }
            FnKey::Closure(_, _, parent) | FnKey::Ctfe(parent) => self.verdict_state(*parent),
            // the unverified-mode twin is never promoted: it exists to run under aliasing; its base's
            // rejection is its own (code that inlined the twin is built again without it)
            FnKey::Plain(b) => match self.verdict_state(*b) {
                Verdict::Failed(e) => Verdict::Failed(e),
                _ => Verdict::Unverifiable("unverified-mode twin".into()),
            },
            _ => Verdict::Clean,
        }
    }

    /// Publishes the current collection's verdict source at cache install and before the
    /// front write that advances the epoch releases its readers.
    pub(crate) fn publish_owner_verdicts(&mut self) {
        let Some(c) = self.cache.as_ref() else { return };
        let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
        if !self.front.owner_verdicts.contains_key(&epoch) {
            crate::zone_alloc::kept_with(|| {
                self.front.owner_verdicts.insert_first(epoch, std::sync::Arc::new(c.owner_verdicts(epoch)));
            });
        }
    }

    /// Attaches the disk cache `cache`: every install is recorded in it from here on, and every
    /// first call looks in it (an embedder opens it with `Cache::open_in`).
    pub fn set_cache(&mut self, cache: crate::cache::Cache) {
        self.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        self.publish_owner_verdicts();
    }

    /// SPEC-V: the verdict an earlier run stored for owner `d` under the current sources (cache.rs
    /// OwnerVerdicts: the crate fingerprints and the definition), if any.
    /// Looked up once per owner and epoch (sweep_verdicts asks again for every waiting slot).
    pub(super) fn stored_owner_verdict(&self, d: DefId, epoch: u64) -> Option<crate::borrowck::lazy::StoredVerdict> {
        if let Some(v) = self.front.stored_owner.get(&(epoch, d)) {
            return v;
        }
        #[cfg(test)]
        stored_owner_verdict_hook();
        // Leave the per-owner memo empty until the epoch has a published verdict source.
        let v = self.front.owner_verdicts.get(&epoch)?;
        let found = v.lookup(&self.prog, d, epoch).1;
        crate::zone_alloc::kept_with(|| self.front.stored_owner.insert_first((epoch, d), found))
    }

    /// Relaxed Rust D3: the run-time disjoint-index checks slot `id`'s clean verdict asks its code
    /// to make (the borrow checker accepted index borrows as disjoint without a proof). A closure is
    /// checked with its parent. None: no such checks (or no verdict yet: unverified code has none).
    pub(crate) fn disjoint_checks(&self, id: u32) -> Option<std::sync::Arc<Vec<(relax_types::mir::Span, relax_types::mir::Span)>>> {
        match &self.fns[id as usize].key {
            FnKey::Inst(d, _) => {
                let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
                crate::borrowck::lazy::disjoint_checks(self.front.checker_id, *d, epoch)
            }
            FnKey::Closure(_, _, parent) => self.disjoint_checks(*parent),
            _ => None,
        }
    }

    /// SPEC-V: the unverified-mode twin of slot `id` (created on first use); `id` itself when it has
    /// none (only fn instances and closures are built from a body).
    #[track_caller]
    pub(crate) fn plain_twin(&self, id: u32) -> u32 {
        // a callee a helper's ahead lowering has only a temporary reference to (no slot yet): its
        // twin is a temporary reference keyed by that one, and the take makes the callee's slot
        // before the twin's (lower_ahead_fn_id's discovery order). Before, the lowering needed the
        // unit and nothing made the callee's slot: an unverified twin whose callee the base's own
        // code inlines (Rasterizer::get_or_queue_glyph_outline_sdf) was never made off the owner,
        // and its hot caller's O3 build left it out every time.
        if let Some(key) = lower_ahead_fn_key(id) {
            return match key {
                FnKey::Inst(..) | FnKey::Closure(..) => self.fn_id(FnKey::Plain(id)),
                _ => id,
            };
        }
        match self.fns[id as usize].key {
            FnKey::Inst(..) | FnKey::Closure(..) => self.fn_id(FnKey::Plain(id)),
            _ => id,
        }
    }

    /// SPEC-V: the twin of `id`, if one exists.
    pub(crate) fn plain_twin_of(&self, id: u32) -> Option<u32> {
        self.fn_map.get(&FnKey::Plain(id))
    }

    /// SPEC-V: where linked (cached) code of slot `caller` sends its call / reference to slot `target`.
    /// A twin exists for callers whose aliasing is not known yet; cached code lowered in an earlier run
    /// before its verdict still names twins. When the caller's own body is verified clean now (a warm
    /// launch knows the stored verdict before the first link) without run-time disjoint-index checks
    /// (twin_caller_kept), its calls go to the twin's base: the verified body, sound for a
    /// caller that passes no aliased `&mut` (the image does the same when it is written: build_image).
    /// Without it every warm launch
    /// ran the race's draw path (draw_view .. set_uniform, find_appendable_drawcall) as twins built at
    /// O3 again in the background each launch (x64 live warm draw +10% over --check-first).
    /// RELAX_OPT=-twinlink keeps the twins (A/B).
    /// `stored`: whether the base (no code yet) has a stored code entry: its first call links that
    /// entry, as the twin's would (a base that never ran anywhere would compile on the program
    /// thread instead: the twin it is). The bases of twins that get code (a fresh O3 build, a link
    /// of the twin's stored code: twin_stored) get that entry in the background (twin_base_build),
    /// so the next launch's callers call them.
    pub(crate) fn twin_link_target(&self, caller: u32, target: u32, stored: impl FnOnce(u32) -> bool) -> u32 {
        let n = self.fns.len();
        if target as usize >= n || caller as usize >= n { return target }
        let FnKey::Plain(base) = self.fns[target as usize].key else { return target };
        match self.twin_kept(caller, base, stored) {
            None => {
                TWIN_RETARGETS.fetch_add(1, Ordering::Relaxed);
                base
            }
            Some(why) => {
                note_twin_kept(self, caller, target, why);
                target
            }
        }
    }

    /// SPEC-V: why linked code of `caller` keeps its call to the twin of `base` a twin call: the
    /// first clause of the retarget rule (twin_link_target) that fails, in the rule's order. None:
    /// the call goes to the base.
    pub(crate) fn twin_kept(&self, caller: u32, base: u32, stored: impl FnOnce(u32) -> bool) -> Option<TwinKept> {
        if let Some(why) = self.twin_caller_kept(caller) { return Some(why); }
        if base as usize >= self.fns.len() { return Some(TwinKept::BaseNoCode); }
        if matches!(self.verdict_state(base), Verdict::Failed(_)) || self.fns[base as usize].build_err.is_some() { return Some(TwinKept::BaseFailed); }
        if !self.fns[base as usize].compiled && !stored(base) { return Some(TwinKept::BaseNoCode); }
        if relax_backend::stats::opt_off(&self.prog.session.options, "-twinlink") { return Some(TwinKept::Off); }
        None
    }

    /// SPEC-V: why code of slot `caller` lowered before its verdict (its aliasing-prone calls going
    /// to twins, no run-time disjoint-index checks) may not call the twins' bases instead (None: it
    /// may, `twin_kept`'s caller clauses in their order): the bases are
    /// built with `noalias`, so only when that code passes them no aliased `&mut`. That holds when the
    /// caller's verdict is clean and asks for no run-time disjoint-index checks: index borrows the
    /// checker accepted only with such a check may overlap in code that lacks it. Never a twin: its
    /// callers may pass it aliased arguments, which its calls pass on, so its calls stay twin calls.
    /// (A verdict that asks for the checks is never stored: on a warm launch such a body is not clean
    /// until this run's checker has it, and then its checks are known.)
    /// Used where that code is linked (twin_link_target) and where the image is written (build_image).
    pub(crate) fn twin_caller_kept(&self, caller: u32) -> Option<TwinKept> {
        if matches!(self.fns[caller as usize].key, FnKey::Plain(_)) { return Some(TwinKept::CallerTwin); }
        match self.verdict_state(caller) {
            Verdict::Clean => {}
            Verdict::Pending => return Some(TwinKept::CallerPending),
            Verdict::Unverifiable(_) => return Some(TwinKept::CallerUnverifiable),
            Verdict::Failed(_) => return Some(TwinKept::CallerFailed),
        }
        self.disjoint_checks(caller).is_some().then_some(TwinKept::CallerChecks)
    }

    /// SPEC-V: whether slot `id` may get O3 code. Verified code does; so does unverified code (twins,
    /// bodies whose verdict is pending or will never come), built from its unverified lowering as it
    /// is: `noalias` withheld, its aliasing-prone calls still going to twins, never inlined, never
    /// cached, built again once its verdict is clean (sweep_verdicts). Not while a live patch awaits
    /// its verdict, and never for the code of a patch without a clean verdict: a rejected patch group
    /// is rolled back to the code it replaced, as a whole.
    /// Slot `id` runs another slot's code through a live patch's forwarder (install_forward): the
    /// slot it jumps to and whether `id` is its lineage's cell.
    pub(crate) fn forward_of(&self, id: u32) -> Option<(u32, bool)> {
        if self.forwards.is_empty() {
            return None;
        }
        let f = &self.fns[id as usize];
        if !f.compiled {
            return None;
        }
        self.forwards.get(&f.code).copied()
    }

    /// Whether closure slot `c` is superseded (JP-L T3c state C): a closure on its parent chain was
    /// retired by a patch (kept_old) or forwards to a newer version (rebound). Code is only ever
    /// built from text the program has (I3): a superseded closure keeps its code (a retired one the
    /// last code built while its text was the program's, a rebound one its forwarder), and no build
    /// takes it as input again -- no rebuild, no tier-up, no host inlining its body.
    pub(crate) fn superseded(&self, c: u32) -> bool {
        // (a closure's parent is the slot whose lowering made it: the chain ends at a fn)
        let mut k = c;
        while let FnKey::Closure(_, _, p) = self.fns[k as usize].key {
            if self.kept_old.contains_key(&k) || self.forward_of(k).is_some() {
                return true;
            }
            k = p;
        }
        false
    }

    pub(crate) fn o3_allowed(&self, id: u32) -> bool {
        if matches!(self.fns[id as usize].key, FnKey::Ctfe(_)) { return false; }
        // (a forwarder's own body is an older version: it gets no code of its own; a superseded
        // closure's text is no longer the program's)
        if self.forward_of(id).is_some() || self.superseded(id) { return false; }
        if self.refresh_verified(id) { return true; }
        let body = match self.fns[id as usize].key { FnKey::Plain(b) => b, _ => id };
        // a body the borrow checker rejected never reaches O3 (its first-run code included: the
        // optimiser would trust values that rejected code may have made)
        if matches!(self.verdict_state(body), Verdict::Failed(_)) { return false; }
        crate::reload::observations_verified()
            && (self.fns[id as usize].patch_gen == 0 && self.fns[body as usize].patch_gen == 0 || self.verdict_clean(body))
    }

    /// SPEC-V: whether slot `id`'s code is verified. A flagged slot whose verdict has become clean
    /// is cleared here (the flag is only ever raised by a build that lacked the verdict).
    pub(crate) fn refresh_verified(&self, id: u32) -> bool {
        let f = &self.fns[id as usize];
        if !f.unverified.load(Ordering::Relaxed) { return true; }
        if !self.verdict_clean(id) { return false; }
        // (the swap makes exactly one clearer: a slot cleared here outside sweep_verdicts is handed
        // to its next sweep, which runs what waits for the verdict -- the O3 builds that left it out
        // (UNVERIFIED_LEFT), awaited twin callers, its own unverified O3 code. Before, a clear here
        // (o3_allowed, o2_begin, a RIR upgrade) hid the slot from the sweep, which looks at
        // flagged slots only: those waits never ran. Fractal's escape<Pair<F64x2>> kept 11 SIMD
        // wrappers as calls for the whole run in 1 of ~10 launches: 23-51 s per frame for 0.7)
        if f.unverified.swap(false, Ordering::Relaxed) && !IN_SWEEP.with(|c| c.get()) {
            note_verified(self, id);
        }
        true
    }

    /// Publishes an image body after the batch installed its trailers, refs and digest.
    #[cfg(test)]
    pub(super) fn publish_prelinked_at(&mut self, id: u32, at: u64, len: u32, pc_map: PcMap, now_unix_ns: u64) {
        let flags = PublishFlags::of(self);
        self.publish_prelinked_at_fast(id, at, len, pc_map, now_unix_ns, true, flags);
    }

    /// `publish_prelinked_at` for the startup image's batch: `write_word` false leaves the
    /// slot word to arm_prelinked (its count stub); `flags` are read once for the batch.
    pub(super) fn publish_prelinked_at_fast(&mut self, id: u32, at: u64, len: u32, pc_map: PcMap, now_unix_ns: u64, write_word: bool, flags: PublishFlags) {
        let f = &mut self.fns[id as usize];
        f.code = at;
        f.code_len = len;
        f.pc_map = pc_map.into_slots();
        f.compiled = true;
        f.version += 1;
        self.note_first_code_prelink(id, now_unix_ns);
        crate::inspect::patches::code_installed(self, id);
        if std::mem::take(&mut self.fns[id as usize].borrowed) {
            SPECV_BORROWS_OWN.fetch_add(1, Ordering::Relaxed);
        }
        if write_word {
            SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst);
        }
        if !self.aliased_by.is_empty() { self.propagate_aliases(id, at); }
        if matches!(self.fns[id as usize].key, FnKey::Plain(_)) {
            self.follow_twin(id);
        }
        self.stats.code_bytes += len as u64;
        if flags.census { self.exec_event(id, "install"); }
        if flags.profile { self.exec_note(id, crate::exec_profile::AHEAD); }
    }

    /// makepad inspect: slot `id` gets back the code it ran before its install of generation
    /// `first` (the installs since then are popped off its saved versions).
    pub fn restore_before(&mut self, id: u32, first: u32) {
        let mut changed = false;
        // the code it replaces stays findable by pc (a thread may still be in it)
        {
            let f = &mut self.fns[id as usize];
            if f.patch_gen >= first && f.patch_gen > 0 && f.code_len > 0 {
                let m = crate::zone_alloc::slots_with(|| f.pc_map.clone());
                crate::zone_alloc::slots_with(|| f.history.get_or_insert_with(Default::default).retired.push((f.code, f.code_len, m, f.patch_gen)));
            }
        }
        loop {
            let f = &mut self.fns[id as usize];
            if f.patch_gen < first || f.patch_gen == 0 {
                break;
            }
            let Some(prev) = f.history.as_mut().and_then(|h| h.prev.pop()) else { break };
            f.code = prev.0;
            f.code_len = prev.1;
            f.pc_map = prev.2;
            f.patch_gen = prev.3;
            if prev.1 == 0 {
                f.compiled = false;
            }
            changed = true;
        }
        if changed {
            let f = &mut self.fns[id as usize];
            f.version += 1;
            let at = f.code;
            // (a version a layout patch invalidated never runs again: built anew)
            if crate::stale::lookup(at).is_none() {
                SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst);
                if f.compiled {
                    realtime_seen(id, true);
                    self.propagate_aliases(id, at);
                } else {
                    self.detach_all_aliases_of(id);
                }
            } else {
                self.stub_if_invalidated(id);
            }
            if matches!(self.fns[id as usize].key, FnKey::Plain(_)) {
                self.follow_twin(id);
            }
        }
    }

    /// Rolls back every slot installed by patch group `gen`. Their cached RIR is dropped,
    /// so later inlining recompiles them from source (the agent's next edit).
    pub fn rollback_gen(&mut self, gen: u32) -> Vec<u32> {
        let mut out = Vec::new();
        for id in 0..self.fns.len() {
            if self.fns[id].patch_gen != gen || gen == 0 {
                continue;
            }
            let f = &mut self.fns[id];
            let prev = match f.history.as_mut().and_then(|h| h.prev.pop()) {
                Some(p) => p,
                None => continue,
            };
            f.code = prev.0;
            f.code_len = prev.1;
            f.pc_map = prev.2;
            f.patch_gen = prev.3;
            f.rir = None;
            crate::inspect::patches::replaced(id as u32, None);
            f.o3_baseline.store(false, Ordering::Relaxed);
            // SPEC-V: the previous code is what ran before the group (its own status is rebuilt with it)
            f.unverified.store(false, Ordering::Relaxed);
            f.version += 1;
            if prev.1 == 0 {
                f.compiled = false;
            }
            // (a version a layout patch invalidated never runs again: built anew)
            if crate::stale::lookup(prev.0).is_none() {
                SlotWord::of(&self.slots, id as u32).store(prev.0, Ordering::SeqCst);
                if f.compiled {
                    realtime_seen(id as u32, true);
                    self.propagate_aliases(id as u32, prev.0);
                } else {
                    self.detach_all_aliases_of(id as u32);
                }
            } else {
                self.stub_if_invalidated(id as u32);
            }
            if self.tier1.is_some() {
                let rec = tier_rec(&self.slots, id as u32);
                let prev_st = unsafe {
                    // Invalidate any live token BEFORE updating rec[1] so no racing recount
                    // can pair restored `prev.0` with the rolled-back `new_stub`.
                    let prev_st = (*rec.add(3)).swap(0, Ordering::SeqCst);
                    if prev_st == T_FINAL || is_unfinal_tok(prev_st) {
                        FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
                    }
                    (*rec.add(2)).store(0, Ordering::SeqCst);
                    (*rec.add(1)).store(self.fns[id].code, Ordering::SeqCst);
                    prev_st
                };
                if prev_st != 0 {
                    COUNTING.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.id != id as u32);
                    bail_done(self as *mut Unit, id as u32);
                }
            }
            if matches!(self.fns[id].key, FnKey::Plain(_)) {
                self.follow_twin(id as u32);
            }
            self.frequency_profiles.remove(&(id as u32));
            self.devirt_unverified.remove(&(id as u32));
            out.push(id as u32);
        }
        out
    }

    /// Tier 4 (superopt): verified superoptimised machine code for slot `id`, installed as O3
    /// code linked from a cache (no RIR, no pc map, no unwind trailer: leaf code). The code it
    /// replaces stays the slot's previous version (`superopt_rollback`). Err: the install was
    /// refused (a forwarder, a lean code window) or failed.
    pub(crate) fn install_superopt(&mut self, id: u32, code: &[u8]) -> Result<u64, String> {
        let before = self.fns[id as usize].code;
        let at = {
            let _as = code_as(CodeKind::new(tier::O3, origin::CACHE));
            self.install_unchecked(id, code, &[], &[], 0)?
        };
        if at == before {
            return Err("the slot kept its code (a forwarder or a lean code window)".to_string());
        }
        self.fns[id as usize].o3.store(true, Ordering::Relaxed);
        Ok(at)
    }

    /// Gives slot `id` back the code its last install replaced (superopt's rollback: the O3 code
    /// a Tier-4 body replaced). False: no previous version.
    pub(crate) fn superopt_rollback(&mut self, id: u32) -> bool {
        let f = &mut self.fns[id as usize];
        let Some(prev) = f.history.as_mut().and_then(|h| h.prev.pop()) else { return false };
        if prev.1 == 0 {
            f.history.as_mut().unwrap().prev.push(prev);
            return false;
        }
        f.code = prev.0;
        f.code_len = prev.1;
        f.pc_map = prev.2;
        f.patch_gen = prev.3;
        f.version += 1;
        SlotWord::of(&self.slots, id).store(prev.0, Ordering::SeqCst);
        self.propagate_aliases(id, prev.0);
        true
    }
}

/// Monotonic wall clock in ns.

/// Slot `id` gets O3 code from the disk cache (on the owner thread, before its install): no
/// call counter (it is O3 already), and the slots its body inlined know it (a live patch of
/// one rebuilds it). `kept`: the callees the build kept as calls for lack of a body, registered
/// as that build registered them (compile_tier1's install), so this code is built again once
/// they come: one without a verdict at its verdict (UNVERIFIED_LEFT, its check first), one at
/// O3 already now, another once its own O3 build proves it hot (kept_users). Linked as it was,
/// the cold run's incomplete code ran for good: a warm sort_by_key ran 2.3x slower than with
/// the cache off (its quicksort kept the closure its cold build had no verdict for as a call).
pub(super) unsafe fn cached_tier1(up: *mut Unit, id: u32, inlined: &[u32], kept: &[u32]) {
    cached_tier1_with_copy(up, id, inlined, kept, false, note_inlined_copy);
}

/// Check the same per-instance key that note_first_borrowck will read after startup.
fn callee_stored_clean(u: &Unit, c: u32) -> bool {
    if specv_held() {
        return false;
    }
    let Some(owner) = u.borrowck_owner_slot(c) else { return false };
    if u.verdict_owner(c).is_none() {
        return false;
    }
    let Some(cp) = u.cache.as_ref().map(|cell| cell.get()) else { return false };
    // SAFETY: the owner serializes cache access. Linker holds only its raw pointer
    // across this callback, and neither lookup accesses the cache through the unit.
    let cache = unsafe { &mut *cp };
    let Some(key) = cache.borrowck_key(u, owner) else { return false };
    matches!(cache.borrowck_stored(key), Some(crate::borrowck::lazy::StoredVerdict::Clean))
}

pub(super) unsafe fn cached_tier1_with_copy(
    up: *mut Unit, id: u32, inlined: &[u32], kept: &[u32], from_image: bool, mut note_copy: impl FnMut(&mut Unit, u32, u32),
) {
    let u = &mut *up;
    u.fns[id as usize].o3.store(true, Ordering::Relaxed);
    let mut wait = Vec::new();
    let mut again = false;
    for &c in kept {
        if c == id || c as usize >= u.fns.len() {
            continue;
        }
        let c_o3 = u.fns[c as usize].o3.load(Ordering::Relaxed);
        match u.verdict_state(c) {
            Verdict::Failed(_) => continue,
            Verdict::Pending if u.verdict_owner(c).is_some() && !callee_stored_clean(u, c) => wait.push(c),
            _ if c_o3 => {
                if !from_image && !u.cache.as_ref().is_some_and(|cache| cache.is_linked(c)) { again = true; }
                continue;
            }
            _ => {}
        }
        // (a callee waiting for its verdict too: one verified before its first build is never
        // swept, its O3 build is)
        crate::zone_alloc::kept_with(|| {
            let v = u.kept_users.entry(c).or_default();
            if !v.contains(&id) { v.push(id); }
        });
    }
    if !wait.is_empty() {
        {
            let mut l = UNVERIFIED_LEFT.lock().unwrap_or_else(|e| e.into_inner());
            crate::zone_alloc::kept_with(|| for &c in &wait { if !l.contains(&(up as usize, c, id)) { l.push((up as usize, c, id)); } });
        }
        prioritize_verdicts(up, &wait);
    }
    let u = &mut *up;
    // A demand link can improve a caller built this run. Relinking two cached O3 bodies
    // gives the caller no new information about the callee.
    if let Some(users) = u.kept_users.remove(&id).filter(|_| !from_image) {
        for t in users {
            if t != id && !u.cache.as_ref().is_some_and(|cache| cache.is_linked(t)) {
                u.retier(t);
            }
        }
    }
    if again {
        u.retier(id);
    }
    // SPEC-V: a twin's stored O3 code may hold callees without a clean verdict (unverified-mode
    // code by kind): registered as a fresh build registers them (UNVERIFIED_IN), so a failed
    // verdict builds it again without them; one failed already: built again now
    if matches!(u.fns[id as usize].key, FnKey::Plain(_)) {
        let pending: Vec<u32> = inlined.iter().copied().filter(|&c| c != id && u.verdict_owner(c).is_some() && !u.verdict_clean(c)).collect();
        if !pending.is_empty() {
            let failed = pending.iter().any(|&c| matches!(u.verdict_state(c), Verdict::Failed(_)));
            {
                let mut a = UNVERIFIED_IN.lock().unwrap_or_else(|e| e.into_inner());
                a.retain(|&(k, _, r)| k != up as usize || r != id);
                crate::zone_alloc::kept_with(|| for &c in &pending { a.push((up as usize, c, id)); });
            }
            if failed {
                u.retier_fix(id);
            }
        }
    }
    if u.tier1.is_some() {
        let rec = tier_rec(&u.slots, id);
        (*rec.add(3)).store(T_QUEUED, Ordering::Release);
    }
    for &c in inlined {
        u.exec_event(c, "inline");
        if c != id {
            note_copy(u, c, id);
        }
    }
    u.stats.tier1_cached += 1;
}

/// The code run-ahead O3 linked for slot `id`, handed on as a lookup's: the cache says of it
/// what it said at the link (LinkedAhead). None: there is none (or a verifying run, which looks up
/// again).
pub(super) fn take_linked_ahead(u: &mut Unit, id: u32) -> Option<(Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>)> {
    if !u.fns[id as usize].spec.as_ref().is_some_and(|s| s.deferred.is_some()) || !u.cache.as_ref().is_some_and(|c| !matches!(c.mode, crate::cache::Mode::Verify)) {
        return None;
    }
    let SpecCode { code, map, relocs, digest, deferred, .. } = *u.fns[id as usize].spec.take()?;
    let (c, d) = (u.cache.as_mut()?, deferred?);
    let LinkedAhead { callees, tier1, o2, provisional } = *d;
    let (tier1, kept) = match tier1 {
        Some((inlined, kept)) => (Some(inlined), kept),
        None => (None, Vec::new()),
    };
    c.last_callees = callees;
    c.last_tier1 = tier1;
    c.last_kept = kept;
    c.last_digest = digest;
    c.last_o2 = o2;
    c.last_provisional = provisional;
    Some((code, map, relocs))
}

/// The callable body of an installed slot. A damaged alias must re-enter the build
/// path: handing its own lazy stub back to that stub would loop forever.
fn installed_target(u: &mut Unit, id: u32) -> Option<u64> {
    let f = &u.fns[id as usize];
    if !f.compiled { return None; }
    if f.alias_of.is_none() { return Some(f.code); }
    let word = SlotWord::of(&u.slots, id).load(Ordering::SeqCst);
    if word != 0 && word != u.slots.stub(id) { return Some(word); }
    debug_assert!(false, "alias #{id} word is stub/null");
    u.detach_alias(id);
    None
}

/// Code that needs no compile (on the owner thread): already compiled, linked ahead from the disk
/// cache, found in the disk cache, or built ahead by a speculative worker. None: compile it.
pub(super) unsafe fn ready_code_locked(up: *mut Unit, id: u32) -> Option<u64> {
    // a link may run a static's initializer (and, verifying the cache, a front): never in a
    // publish; a background thread links in a take (publish_or_bail), which bails on them
    owner::forbid_in_strict_publish("a warm-cache link", id);
    let u = &mut *up;
    if let Some(target) = installed_target(u, id) {
        main_how(0);
        return Some(target);
    }
    SPEC_UNIT.store(up, Ordering::Release);
    // linked from the disk cache ahead by a speculative worker: install it as it is
    if u.fns[id as usize].spec.as_ref().is_some_and(|s| !s.record && s.deferred.is_none()) && !matches!(u.cache.as_ref().map(|c| c.mode), Some(crate::cache::Mode::Verify)) {
        if let Some(spec) = u.fns[id as usize].spec.take() {
            let SpecCode { code, map, relocs, digest, .. } = *spec;
            u.reload_specs.remove(&id);
            u.fns[id as usize].spec_state = 2;
            main_how(1);
            let a = install_compiled(up, id, &code, map, &relocs, false, None);
            note_linked_digest(up, id, digest);
            return Some(a);
        }
    }
    // the disk cache (cache.rs): linked code from an earlier run, no front end or back end. A cold
    // start's cache opened with no code store: the lookup could only miss, and it computes the
    // slot's cache key on the main thread's path; the key is made when the entry is recorded
    let cached = match take_linked_ahead(u, id) {
        Some(linked) => Some(linked),
        None if CODE_CACHE_EMPTY.load(Ordering::Relaxed) && startup_phase() => None,
        None => cache_lookup(up, id),
    };
    // SPCS: the lookup found the alias an earlier run's instance made (KIND_ALIAS), not code
    let alias = if cached.is_none() { (&mut *up).cache.as_mut().and_then(|c| c.last_alias.take()) } else { None };
    // A relocation may install this slot recursively even if a later relocation
    // fails. Reuse that installation regardless of the outer lookup's result.
    // (SPCS: an alias made by that installation runs its exemplar's code as its word holds it)
    if let Some(target) = installed_target(u, id) { return Some(target); }
    if let Some((logical, p, deps)) = alias.filter(|a| a.0 == id) {
        return cached_alias(up, logical, p, deps);
    }
    if let Some((code, map, crelocs)) = cached {
        main_how(1);
        u.reload_specs.remove(&id);
        u.fns[id as usize].spec = None;
        // RELAX_CACHE=verify: compile it too and compare; the fresh code is the one installed
        if matches!(u.cache.as_ref().map(|c| c.mode), Some(crate::cache::Mode::Verify)) {
            if let Ok((fresh, fmap, relocs)) = compile_fn(up, id) {
                let u = &mut *up;
                let mut c = u.cache.take();
                let same = c.as_mut().map_or(Some(true), |c| c.verify_entry(u, id, &fresh, &relocs));
                u.cache = c;
                if let Some(c) = u.cache.as_mut() {
                    // (None: not compared, counted by verify_entry)
                    match same {
                        Some(true) => c.stats.verify_same += 1,
                        Some(false) => c.stats.verify_diff += 1,
                        None => {}
                    }
                }
                return Some(install_compiled(up, id, &fresh, fmap, &relocs, true, None));
            }
        }
        // linked from the cache: nothing to record; its cached callees get linked ahead
        let callees = (&mut *up).cache.as_mut().map(|c| std::mem::take(&mut c.last_callees)).unwrap_or_default();
        let t1 = (&mut *up).cache.as_mut().and_then(|c| c.last_tier1.take());
        let kept = (&mut *up).cache.as_mut().map(|c| std::mem::take(&mut c.last_kept)).unwrap_or_default();
        let seeding = INSTALLING_MANIFEST.with(|f| f.get());
        if let Some(inl) = &t1 {
            cached_tier1_with_copy(up, id, inl, &kept, seeding, note_inlined_copy);
        }
        twin_stored(up, id, t1.is_some());
        if (&mut *up).cache.as_mut().is_some_and(|c| std::mem::take(&mut c.last_o2)) {
            o2_cached(up, id);
        }
        let digest = (&mut *up).cache.as_mut().and_then(|c| c.last_digest.take());
        let a = install_compiled(up, id, &code, map, &crelocs, false, None);
        {
            let u = &*up;
            let at = u.fns[id as usize].code;
            let mut c = u.code.write().unwrap_or_else(|e| e.into_inner());
            if let Some(inl) = &t1 {
                c.note_inlined(at, inl);
            }
            c.note_digest(at, digest, crate::gate::DigestOrigin::CacheLink);
        }
        // Tier 4: verified superoptimised code replaces O3 code linked from the disk cache too
        if t1.is_some() {
            crate::superopt::jit_link::on_o3_installed(up, id);
        }
        // an entry an earlier run made from an unverified lowering (it calls SPEC-V twins): its
        // verified O1 rebuild becomes the entry (o1v_begin checks the verdict)
        if !seeding {
            let u = &*up;
            if t1.is_none() && callees.iter().any(|&c| (c as usize) < u.fns.len() && matches!(u.fns[c as usize].key, FnKey::Plain(_))) {
                o1v_enqueue(up, id, false);
            }
        }
        // provisional code (an earlier session's build that left slots out) starts nothing: the
        // entry is valid code for its recorded inputs, upgraded when the slot is built again
        linked_provisional(up, id);
        if !seeding {
            spec_enqueue_cached(up, &callees, 0);
        }
        return Some(a);
    }
    // built ahead by a speculative worker: the first call installs it
    if let Some(spec) = u.fns[id as usize].spec.take() {
        let SpecCode { code, map, relocs, record, digest, baseline, held, .. } = *spec;
        u.reload_specs.remove(&id);
        u.fns[id as usize].spec_state = 2;
        main_how(2);
        let relowered = ahead_o3_found_work() && record && baseline && !u.fns[id as usize].rir.as_ref().is_some_and(|r| r.baseline);
        if record && (relowered || held.is_some()) {
            SPEC_RECORDED.set(Some(baseline));
        }
        if let Some(p) = held.and_then(std::sync::Arc::into_inner) {
            u.defer_cache_record(p);
        }
        let a = install_compiled(up, id, &code, map, &relocs, record, None);
        note_linked_digest(up, id, digest);
        return Some(a);
    }
    None
}

/// SPCS: slot `id` runs exemplar `p`'s code, as an earlier run's did (its lookup found the
/// KIND_ALIAS entry: Cache::last_alias), with `p` linked or built first. A warm hit, no shape
/// computed. None: the exemplar lends no code (a miss: the slot builds its own).
pub(super) unsafe fn cached_alias(up: *mut Unit, id: u32, p: u32, deps: Box<[u32]>) -> Option<u64> {
    if ready_code_locked(up, p).is_some() {
        // (linking the exemplar may have built this slot itself: its relocations, a static's
        // initializer -- that code stands)
        if (&*up).fns[id as usize].compiled {
            return ready_code_locked(up, id);
        }
        let p = (&*up).resolve_alias(p);
        if lends(&*up, p, id) {
            let u = &mut *up;
            if !deps.is_empty() {
                u.shape_pool.alias_deps.insert(id, deps);
            }
            u.fns[id as usize].spec = None;
            u.reload_specs.remove(&id);
            u.attach_alias(id, p);
            if let Some(c) = u.cache.as_mut() {
                c.note_alias_hit();
            }
            return Some(SlotWord::of(&u.slots, id).load(Ordering::SeqCst));
        }
    }
    if let Some(c) = (&mut *up).cache.as_mut() {
        c.note_alias_miss(id);
    }
    None
}

/// A module load's twin `id` (reload.rs compile_reachable_in, owner thread): installs the code
/// its first call would find ready (ready_code_locked: the disk cache's), returning the slots
/// that code calls or names for the load to follow. None: the load compiles it.
/// Its calls count again unless an earlier run parked it: a cache link applies the stored
/// verdict (stored_tier_verdict), and an entry without one is final there as code that counted
/// and never turned hot. A load reaches every twin, run or not, and the run that stored it may
/// never have called it; left final, a module's twins stayed at O1 in every later run.
pub(crate) unsafe fn ready_twin(up: *mut Unit, id: u32) -> Option<Vec<u32>> {
    let at = ready_code_locked(up, id)?;
    let u = &mut *up;
    if let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) {
        let rec = tier_rec(&u.slots, id);
        if (*rec.add(3)).load(Ordering::Acquire) == T_FINAL
            && (*rec.add(5)).load(Ordering::Relaxed) & STORED_PARKED == 0
            && u.ensure_count_stub_for_final(id, false) {
            settle_unfinal(u, id, threshold);
        }
    }
    Some(u.code.read().unwrap_or_else(|e| e.into_inner()).refs_at(at).map_or_else(Vec::new, |r| r.slots().to_vec()))
}

/// A lazy compile's result: the code, or (outer and pipelined) the back end still to run off
/// the unit, on the requesting thread.
pub(crate) enum Compiled {
    Code(u64),
    Back(BackWork),
}

/// Slot `id` builds whole on the owner, never split off it (compile_slot_locked): a foreign fn, a
/// sandbox wrapper's, a twin, a constant's evaluation.
pub(super) fn plain_path(u: &Unit, id: u32) -> bool {
    match &u.fns[id as usize].key {
        FnKey::Inst(d, _) => u.prog.def(*d).kind == DefKind::ForeignFn || crate::sandbox::is_wrapper_crate(u, u.prog.def(*d).krate),
        // twins (and wrappers) take the plain path: their code is made from other slots' RIR
        FnKey::Sandbox(_) | FnKey::Ctfe(_) => true,
        _ => false,
    }
}

/// SPCS (lower/shape.rs): slot `id`, a generic instance with no code yet, runs the code of the
/// exemplar of its shape key when that exemplar has code (attach_alias); the first instance of a
/// key compiled becomes its exemplar. A warm run takes the alias its cache recorded. The drop glue
/// of a type a live session watches runs its plan's code (`spcs_glue_alias`, W2.2c). None: it
/// builds its own code. Owner thread.
unsafe fn spcs_alias(up: *mut Unit, id: u32) -> Option<u64> {
    let u = &mut *up;
    if u.aux || u.reload_rir.is_some() || !crate::lower::shape::enabled() {
        return None;
    }
    let f = &u.fns[id as usize];
    if f.compiled || f.patch_gen != 0 || f.build_err.is_some() || f.alias_of.is_some() {
        return None;
    }
    let (def, args) = match &f.key {
        FnKey::Inst(def, args) if !args.is_empty() => (*def, args.clone()),
        FnKey::Glue(GLUE_DROP, t) => return spcs_glue_alias(up, id, *t),
        FnKey::Glue(g, _) if is_drop_plan_glue(*g) => {
            let plan = drop_plan_id(*g);
            let (shape, deps) = shape_guarded(|| {
                let mut deps = Vec::new();
                (crate::lower::shape::plan_equiv_with_deps(u, plan, 0, &mut deps), deps)
            })?;
            return pool_alias(up, id, crate::lower::shape::PoolKey::PlanShape(shape), deps);
        }
        _ => return None,
    };
    // (a warm run's recorded alias was taken by the lookup before this: ready_code_locked. An
    // alias read from callees outside Relax std is stored with their crates' fingerprints:
    // MonoParamSummary::dep_crates)
    let (key, deps) = shape_guarded(|| crate::lower::shape::shape_key_with_deps(u, def, &args))??;
    pool_alias(up, id, crate::lower::shape::PoolKey::Inst(key), deps)
}

/// Runs a shape query (it type-checks bodies) as the compile would: a cancellation of the owner
/// goes on unwinding, any other panic answers None (the slot builds its own code).
unsafe fn shape_guarded<R>(f: impl FnOnce() -> R) -> Option<R> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => Some(r),
        Err(p) => {
            if p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() {
                std::panic::resume_unwind(p);
            }
            None
        }
    }
}

/// Exemplar `p` can lend its code to slot `id` now.
pub(crate) fn lends(u: &Unit, p: u32, id: u32) -> bool {
    let pf = &u.fns[p as usize];
    p != id && pf.compiled && pf.code_len > 0 && pf.alias_of.is_none() && pf.build_err.is_none() && pf.patch_gen == 0
        && crate::stale::lookup(pf.code).is_none()
}

/// Slot `id` runs the code of `key`'s exemplar, or becomes it (None). `deps`: the crates other
/// than Relax std's its key was read from beyond its code key (lower/shape.rs
/// `shape_key_with_deps`); the alias goes to the disk cache with them and the exemplar's own.
unsafe fn pool_alias(up: *mut Unit, id: u32, key: crate::lower::shape::PoolKey, mut deps: Vec<u32>) -> Option<u64> {
    deps.sort_unstable();
    deps.dedup();
    let u = &mut *up;
    let p = u.shape_pool.exemplar_or_register(key.clone(), id);
    let become_exemplar = |u: &mut Unit, deps: Vec<u32>| {
        if !deps.is_empty() {
            u.shape_pool.phys_deps.insert(id, deps.into_boxed_slice());
        }
    };
    if p == id {
        become_exemplar(u, deps);
        return None;
    }
    if !lends(u, p, id) {
        // (an exemplar whose build failed lends nothing: this slot takes its place)
        let pf = &u.fns[p as usize];
        if pf.build_err.is_some() || pf.alias_of.is_some() || pf.patch_gen != 0 || crate::stale::lookup(pf.code).is_some() {
            u.shape_pool.replace(key, p, id);
            become_exemplar(u, deps);
        }
        return None;
    }
    if crate::lower::shape::verify_on() {
        let raw_p = match u.shape_pool.verify_raw_rir.get(&p) {
            Some(r) => r.clone(),
            None => {
                let r = std::sync::Arc::new(crate::jit::source_rir(up, p).ok()?);
                (&mut *up).shape_pool.verify_raw_rir.insert(p, r.clone());
                r
            }
        };
        let raw_l = crate::jit::source_rir(up, id).ok()?;
        let u = &*up;
        if let Err(why) = crate::lower::shape::verify_shape_rir_eq(u, p, &raw_p, id, &raw_l) {
            panic!("RELAX_SHAPE_VERIFY: #{id} would run #{p}'s code, but their lowerings differ: {why}");
        }
        // (the verifier's lowerings may have built the slot itself)
        if u.fns[id as usize].compiled || !lends(u, p, id) {
            return None;
        }
    }
    let u = &mut *up;
    if let Some(pd) = u.shape_pool.phys_deps.get(&p) {
        deps.extend_from_slice(pd);
        deps.sort_unstable();
        deps.dedup();
    }
    attach_recorded(u, id, p, deps);
    Some(SlotWord::of(&u.slots, id).load(Ordering::SeqCst))
}

/// SPCS: slot `id` runs exemplar `p`'s code (attach_alias), the alias stored in the disk cache
/// with dependency crates `deps` (sorted, deduplicated: Cache::record_alias).
fn attach_recorded(u: &mut Unit, id: u32, p: u32, deps: Vec<u32>) {
    u.attach_alias(id, p);
    let mut c = u.cache.take();
    if let Some(c) = c.as_mut() {
        c.record_alias(u, id, p, &deps);
    }
    u.cache = c;
    if !deps.is_empty() {
        u.shape_pool.alias_deps.insert(id, deps.into_boxed_slice());
    }
}

/// W2.2c: the drop glue of `ty`, a type that keeps its own glue key because a live session
/// watches it, runs the code of the slot its plan folds to (drop_plan.rs `live_glue_key`: built
/// here first when needed). Plans with equivalent steps share an exemplar, including the
/// field drop in `MutexGuard<'_, T>`. Destructor-only glues such as `Weak<T>` share by
/// destructor shape and unwind behavior. Each watched glue keeps its type key so reload's
/// `ty_holds` finds it when the type changes. These aliases are stored in the disk cache with
/// the crates they were read from (Cache::record_alias). Owner thread.
unsafe fn spcs_glue_alias(up: *mut Unit, id: u32, ty: crate::types::TyId) -> Option<u64> {
    let u = &mut *up;
    // live_glue_key gates on fold safety itself. Destructor-only glues of immutable
    // types can use the same pool as those of watched types.
    if let Some(k) = shape_guarded(|| crate::lower::drop_plan::live_glue_key(u, ty)).flatten() {
        let plan = match &k {
            FnKey::Glue(g, _) if is_drop_plan_glue(*g) => Some(drop_plan_id(*g)),
            _ => None,
        };
        let p0 = u.fn_id(k);
        if p0 == id {
            return None;
        }
        let pf = &u.fns[p0 as usize];
        if !pf.compiled && pf.build_err.is_none() && !pf.building && !pf.inflight.load(Ordering::Acquire) {
            let _ = compile_slot_locked(up, p0, false);
        }
        let u = &*up;
        if u.fns[id as usize].compiled {
            return ready_code_locked(up, id);
        }
        let p = u.resolve_alias(p0);
        if !lends(u, p, id) {
            return None;
        }
        if crate::lower::shape::verify_on() {
            if let Err(why) = crate::lower::drop_plan::verify_live_ty(u, ty) {
                panic!("RELAX_SHAPE_VERIFY: #{id} would run #{p}'s drop code: {why}");
            }
        }
        let u = &mut *up;
        // what the glue's code was read from: `ty` (its plan), and when the plan's slot is
        // itself an alias, what that alias was read from (and its exemplar's own)
        let mut deps = Vec::new();
        crate::lower::shape::ty_dep_crates(u, ty, &mut deps);
        if p != p0 {
            deps.extend(u.shape_pool.alias_deps.get(&p0).into_iter().flatten().copied());
        }
        deps.extend(u.shape_pool.phys_deps.get(&p).into_iter().flatten().copied());
        deps.sort_unstable();
        deps.dedup();
        if let Some(plan) = plan { u.shape_pool.watched_plans.insert(id, plan); }
        attach_recorded(u, id, p, deps);
        return Some(SlotWord::of(&u.slots, id).load(Ordering::SeqCst));
    }
    let (key, unwinds, deps) = shape_guarded(|| crate::lower::shape::dtor_glue_key_with_deps(u, ty)).flatten()?;
    pool_alias(up, id, crate::lower::shape::PoolKey::DtorGlue(key, unwinds), deps)
}

/// Compiles slot `id` (unit call). `outer`: the outermost compile of a program thread's request
/// (it may wait for an in-flight build, load deferred modules and split off its back end); a
/// nested one (a constant's initializer running code) builds everything here.
pub(super) unsafe fn compile_slot_locked(up: *mut Unit, id: u32, outer: bool) -> Compiled {
    // A suspended caller can re-enter a different unit from the one current at fork.
    if !queue::takes_jobs() { end_flight(up, &[id]); }
    cost_name(up, id);
    if let Some(c) = ready_code_locked(up, id) {
        return Compiled::Code(c);
    }
    if let Some(c) = spcs_alias(up, id) {
        return Compiled::Code(c);
    }
    if queue::takes_jobs() && relax_level(&*up, id) == 4 && !(&*up).fns[id as usize].inflight.load(Ordering::Acquire) {
        if let Some(c) = compile_o3_always(up, id) {
            return Compiled::Code(c);
        }
    }
    let u = &mut *up;
    if u.fns[id as usize].inflight.load(Ordering::Acquire) {
        if outer {
            // another thread optimises / generates it off the unit: wait for that build
            // instead of making a second one (its finish is served meanwhile)
            let w = wall_ns();
            { let _cost_wait = relax_codegen::fncost::phase(8); wait_inflight(up, id); }
            let w1 = wall_ns();
            SPLIT_NS[3].fetch_add(w1 - w, Ordering::Relaxed);
            main_how(3);
            main_rec(|r| r.ns[5] += w1 - w);
            return compile_slot_locked(up, id, outer);
        }
        // nested inside a compile (CTFE running code): build it here; the other build's
        // result is dropped when it finds the slot compiled
    }
    let is_foreign = plain_path(u, id);
    main_how(if outer && !is_foreign && pipelined() { 4 } else { 5 });
    if outer && !is_foreign && pipelined() {
        // the unit is needed only for type check + lower: optimisation and code generation
        // run off it (on the requesting thread), so speculative front ends overlap them
        return match split_begin(up, id, false) {
            Begin::Back(w) => Compiled::Back(w),
            Begin::Done(Split::Installed(a)) => Compiled::Code(a),
            Begin::Done(Split::Spec | Split::Restart) => unreachable!(),
            // it looked into a module the selection skipped: load it, build again
            Begin::Done(Split::Failed(e)) if e.starts_with(DEFERRED_RETRY) && load_deferred(up, id) => compile_slot_locked(up, id, outer),
            // the process is ending on another thread: this request is never answered
            Begin::Done(Split::Failed(e)) if e == YIELDED => owner::park_for_exit(),
            Begin::Done(Split::Failed(e)) => Compiled::Code(install_error(up, id, &e)),
        };
    }
    // an internal compiler panic (front end or code generator) becomes this function's
    // compile error: the process never goes down for it (rt_compile is extern "C")
    let partial0 = partial_layouts();
    install_ice_hook();
    crate::lifeline::clear_panic_at();
    let scope = IceScope::enter();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compile_fn(up, id)));
    drop(scope);
    let r = match r {
        Ok(r) => r,
        Err(p) => {
            if p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() {
                std::panic::resume_unwind(p);
            }
            let msg = if let Some(s) = p.downcast_ref::<&str>() {
                s.to_string()
            } else if let Some(s) = p.downcast_ref::<String>() {
                s.clone()
            } else {
                "panic".to_string()
            };
            end_build(up, id);
            let u = &mut *up;
            Err(if let Some(fatal) = p.downcast_ref::<crate::infer::diagnostics::FatalError>() {
                positioned_fatal(u, id, &fatal.0)
            } else {
                build_failure(up, id, format!("internal compiler error in {}: {}{}", u.fns[id as usize].name, msg, ice_location()))
            })
        }
    };
    Compiled::Code(match r {
        // built from a layout so far (a constant's initializer run while a coroutine's frame is
        // found, coro_frame): this call runs it; nothing is installed or recorded, and the slot is
        // built again at its next use
        Ok((code, _, relocs)) if partial_layouts() != partial0 => {
            let u = &mut *up;
            u.emit_or_redirect(&code, &relocs, "code from a layout so far").unwrap_or(0)
        }
        Ok((code, map, relocs)) => install_compiled(up, id, &code, map, &relocs, true, None),
        // it looked into a module the selection skipped: load it, build again
        Err(e) if outer && e.starts_with(DEFERRED_RETRY) && load_deferred(up, id) => return compile_slot_locked(up, id, outer),
        // nested (a constant's initializer run inside another build): nothing is installed;
        // the call fails with DEFERRED_RETRY and the outer compile retries after the load
        Err(e) if !outer && e.starts_with(DEFERRED_RETRY) => {
            let u = &mut *up;
            let (code, relocs) = error_stub(u, DEFERRED_RETRY);
            u.emit_or_redirect(&code, &relocs, "error stub").unwrap_or(0)
        }
        Err(e) => install_error(up, id, &e),
    })
}

impl Unit {
    /// Queues a record for the record batches (records_due), in install order.
    pub(crate) fn defer_cache_record(&mut self, p: crate::cache::PendingRecord) {
        self.pending_cache_records.push(Some(p));
        PENDING_RECORDS.fetch_add(1, Ordering::Relaxed);
        crate::cache::warm_count::add(crate::cache::warm_count::RECORDS_WAITING, 1);
    }

    /// Encodes every deferred cache record (owner thread).
    pub(crate) fn flush_cache_records(&mut self) {
        self.record_cache_batch(u64::MAX, true);
        if let Some(mut cache) = self.cache.take() {
            cache.flush_deferred_consts(self);
            self.cache = Some(cache);
        }
    }

    /// Encodes deferred cache records in install order until the budget expires or a program
    /// request needs the owner. A forced batch encodes at least one before yielding.
    /// An unbounded flush always finishes. True: more are left.
    pub(super) fn record_cache_batch(&mut self, budget: u64, force_one: bool) -> bool {
        if self.pending_cache_records.is_empty() { return false; }
        if !force_one && budget != u64::MAX && (owner::main_waiting() || owner::program_waiting()) { return true; }
        let Some(mut cache) = self.cache.take() else { return false };
        let t0 = wall_ns();
        while self.pending_cache_cursor < self.pending_cache_records.len() {
            let record = self.pending_cache_records[self.pending_cache_cursor].take().unwrap();
            self.pending_cache_cursor += 1;
            cache.record_pending(self, &record);
            if budget != u64::MAX && (wall_ns() - t0 >= budget || owner::main_waiting() || owner::program_waiting()) {
                break;
            }
        }
        self.cache = Some(cache);
        PENDING_RECORDS.store(self.pending_cache_records.len() - self.pending_cache_cursor, Ordering::Relaxed);
        crate::cache::warm_count::N[crate::cache::warm_count::RECORDS_WAITING].store((self.pending_cache_records.len() - self.pending_cache_cursor) as u64, Ordering::Relaxed);
        if self.pending_cache_cursor == self.pending_cache_records.len() {
            self.pending_cache_records = Vec::new();
            self.pending_cache_cursor = 0;
            false
        } else {
            true
        }
    }
}

/// After the first present or in a one-shot test, a full batch of deferred cache records waits. The run monitor then
/// drains them (`drain_records_bounded`); an install never posts a drain itself: a drain posted at
/// a lazy compile's install ran just before that thread's next request and delayed it (a large app's
/// cold start: the UI queued behind 736 of 1279 drains)
pub(crate) fn records_due() -> bool {
    (FIRST_PRESENT.load(Ordering::Acquire) || test_harness_mode()) && PENDING_RECORDS.load(Ordering::Relaxed) >= RECORD_DUE
}

/// Encodes every deferred cache record in publishes of RECORD_BATCH_NS, from a thread that is not
/// the owner (the startup release, the run monitor, the cache writer, the settle): what a program
/// thread waits for is one batch, never the whole backlog (OWNERARCH.DESIGN.md §6.1, step 4).
pub(crate) fn drain_records_bounded() {
    const MAX_DRAIN_STALLS: u32 = 8;
    debug_assert!(!owner::is_owner());
    let mut batches = 0u32;
    let mut stalls = 0u32;
    loop {
        let _job = compile_job();
        let (more, stalled) = owner::publish(|| {
            let up = SPEC_UNIT.load(Ordering::Acquire);
            {
                // (diagnostic: why the last drain stopped)
                use crate::cache::warm_count as wc;
                let why = if SPEC_STOP.load(Ordering::SeqCst) { 1 } else if up.is_null() { 2 } else if unsafe { (&*up).cache.is_none() } { 3 } else if up != TIER_UNIT.load(Ordering::Acquire) { 4 } else { 5 };
                wc::N[wc::DRAIN_WHY].store(why, Ordering::Relaxed);
                if !up.is_null() { wc::N[wc::DRAIN_LEN].store(unsafe { (&*up).pending_cache_records.len() - (&*up).pending_cache_cursor } as u64, Ordering::Relaxed); }
            }
            if up.is_null() || owner::exit_tid() != 0 || SPEC_STOP.load(Ordering::SeqCst) && !DRAIN_ANYWAY.load(Ordering::SeqCst) {
                return (false, false);
            }
            let u = unsafe { &mut *up };
            let cursor = u.pending_cache_cursor;
            let more = u.record_cache_batch(RECORD_BATCH_NS, stalls >= MAX_DRAIN_STALLS);
            (more, more && u.pending_cache_cursor == cursor)
        });
        if !more { break; }
        if stalled {
            stalls = stalls.saturating_add(1);
            job_sleep(std::time::Duration::from_micros(200));
        } else {
            stalls = 0;
            batches += 1;
        }
    }
    if crate::run::VERBOSE.load(Ordering::Relaxed) {
        use crate::cache::warm_count as wc;
        let (why, len) = (wc::N[wc::DRAIN_WHY].load(Ordering::Relaxed), wc::N[wc::DRAIN_LEN].load(Ordering::Relaxed));
        if batches > 0 || len > 0 {
            eprintln!("relax cache: record drain: {batches} batches; stopped {why} (1 spec stop, 2 no unit, 3 cache out, 4 other unit, 5 ran), backlog {len}, waiting {} (t={:.0} ms)", PENDING_RECORDS.load(Ordering::Relaxed), crate::clock::ms_since_start());
        }
    }
}

/// Installs a slot's compiled code (on the owner thread): perf map, O3 counter, and the
/// speculative builds of its callees.
/// Links and installs a slot's code (`relocs` are the code's own; `record`: the disk cache
/// stores it -- false for code that came from the cache).
/// `pc`: the record's pc map section when the back end made it (else the record makes it).
pub(super) unsafe fn install_compiled(up: *mut Unit, id: u32, code: &[u8], map: Vec<(u32, u64)>, relocs: &[relax_backend::rir::RelocAt], record: bool, pc: Option<crate::cache::PcSection>) -> u64 {
    install_compiled_owned(up, id, code.into(), map, relocs.into(), record, pc)
}

pub(super) unsafe fn install_compiled_owned(up: *mut Unit, id: u32, code: std::borrow::Cow<'_, [u8]>,
    map: Vec<(u32, u64)>, relocs: std::borrow::Cow<'_, [relax_backend::rir::RelocAt]>, record: bool,
    pc: Option<crate::cache::PcSection>) -> u64 {
    note_progress(PROGRESS_JIT);
    let _cost_install = relax_codegen::fncost::phase(6);
    // made in this run (recorded or not) vs linked from the disk cache
    let fresh = record;
    // check-before-run (Unit::install), before the code is recorded: a refused body's code
    // never reaches the disk cache or the startup image (a warm start would run it unchecked)
    if CHECK_FIRST.load(Ordering::Relaxed) && (&*up).fns[id as usize].patch_gen == 0 && !(&*up).fns[id as usize].compiled {
        if let Some(e) = (&mut *up).refused_by_check(id) {
            return install_error(up, id, &e);
        }
    }
    // built while an earlier request's slot was open (it was left out): no cache record
    if record && TAINTED.with(|t| t.get()) { crate::cache::trace_lookup(&*up, id, "norecord:tainted"); }
    let ctfe = matches!((&*up).fns[id as usize].key, FnKey::Ctfe(_));
    let record = record && !TAINTED.with(|t| t.get());
    let recorded = SPEC_RECORDED.replace(None);
    // a slot marked O2 (`#[relax(O2)]`, a closure of a hinted fn, a slot found hot) gets its O2
    // build from the O2 worker, whose code replaces its entry (record_o2). Its O1 code is still
    // recorded: that worker runs at the lowest priority and a run can end before it gets there,
    // and a slot with no entry was built again by every warm launch (a layouter closure missed
    // in each warm run, 11-14)
    let marked = marked_hot(&*up, id);
    // baseline code (built this run, or a TIER_BASE entry linked from the cache): it may keep
    // running (note_base)
    let base = if let Some(base) = recorded {
        base
    } else if record || ctfe && fresh {
        (&*up).fns[id as usize].rir.as_ref().is_some_and(|r| r.baseline)
    } else {
        (&mut *up).cache.as_mut().is_some_and(|c| c.base_linked.remove(&id))
    };
    {
        {
            let u = &mut *up;
            // the session's install order (the manifest): everything installed before the first
            // present (the startup image's slots), then every first install of the session, so a
            // warm launch links all of it ahead after its first present, not on a program thread
            // at its first call (a Play's ~30,000 lazy links in the click frame)
            let before_present = !FIRST_PRESENT.load(Ordering::Acquire);
            if !ctfe && u.fns[id as usize].patch_gen == 0 && !u.fns[id as usize].compiled {
                order_install(u, id);
                // RELAX_PRESENT_FILES=1: the source file of every fn installed before the first
                // present (what startup executes, per file)
                if before_present && present_files() {
                    if let FnKey::Inst(d, _) = &u.fns[id as usize].key {
                        eprintln!("pre-present-fn: {:?}", u.prog.file_paths[u.prog.def(*d).file as usize]);
                    }
                }
            }
            let linked_from_cache = !record && !ctfe && !u.fns[id as usize].compiled && !u.fns[id as usize].o3.load(Ordering::Relaxed);
            // fresh code of a marked slot gets its O2 build, and so does O1 code linked for one (an
            // earlier run ended before that build); linked baseline code gets it by running
            // (base_running), and an O2 entry's slot is queued already (o2_cached)
            let o2 = queue::takes_jobs() && marked && (record || linked_from_cache && !base);
            if o2 && record { crate::cache::trace_lookup(u, id, "o2-marked"); }
            // makepad inspect: what this code is (O3-always's first code says so itself)
            let kind = if fresh {
                CodeKind::new(if base { tier::BASELINE } else { tier::O1 }, origin::FRESH)
            } else {
                let t = if u.fns[id as usize].o3.load(Ordering::Relaxed) {
                    tier::O3
                } else if base {
                    tier::BASELINE
                } else if installed_o2(u, id) {
                    tier::O2
                } else {
                    tier::O1
                };
                CodeKind::new(t, origin::CACHE)
            };
            let _as = code_as(kind);
            let code_len = code.len();
            let a = {
                let _ph = rt_ph(5);
                u.install_unchecked(id, &code, &relocs, &map, 0)
            };
            let a = match a {
                Ok(a) => a,
                Err(e) => return install_error(up, id, &format!("link: {}", e)),
            };
            if record && recorded.is_none() {
                let _ph = rt_ph(4);
                if let Some(c) = u.cache.take() {
                    // its entry (slot keys, dependency certificate) is encoded later, in the record
                    // batches (records_due): a publish that runs long holds whatever thread asks the
                    // owner next, and a background install's publish did that as well as one a
                    // program thread waits for (a large body's record encodes for tens of ms: 63
                    // ms at a real-time crossing, 59-100 ms for one body at a cold launch, 11-19)
                    let foreground = RT_KEEP.with(|k| k.get()) || if FIRST_PRESENT.load(Ordering::Acquire) {
                        owner::serving().0 == owner::Class::Program || owner::serving().0 == owner::Class::Publish && !owner::serving_background()
                    } else {
                        startup_phase() && owner::for_main()
                    };
                    if foreground { crate::cache::trace_lookup(u, id, "fg-compile"); }
                    let t = if main_compile_log() { wall_ns() } else { 0 };
                    let deferred = c.defer_record(u, id, code, relocs, map, pc);
                    u.cache = Some(c);
                    if let Some(p) = deferred {
                        u.defer_cache_record(p);
                    }
                    if t != 0 { main_rec(|r| r.fin[3] += wall_ns() - t); }
                }
            }
            let ti = if main_compile_log() { wall_ns() } else { 0 };
            if linked_from_cache {
                crate::boot_stats::fn_installed(id, u.aux, code_len);
            }
            if perf_map_on() {
                // the code's level: cached O3 / baseline / O2 (cached or marked) / O1
                let tier = if u.fns[id as usize].o3.load(Ordering::Relaxed) {
                    " [O3]"
                } else if base {
                    " [B]"
                } else if installed_o2(u, id) {
                    " [O2]"
                } else {
                    " [O1]"
                };
                perf_map(a, code_len, &format!("{}{}", perf_name(u, id), tier));
            }
            if linked_from_cache {
                u.arm_counter_linked(id, a);
                if let Some(v) = u.cache.as_ref().and_then(|c| c.tier_verdict(id)) {
                    stored_tier_verdict(u, id, v, base);
                }
            } else {
                u.arm_counter(id, a);
            }
            if base {
                note_base(up, id);
            }
            if o2 {
                o2_enqueue(up, id);
                // #[relax(O3)]: its O3 build queued now, at the lowest priority (no samples, no
                // call rate); the O3 threads start after the first present
                if relax_level(u, id) >= 3 && u.tier1.is_some() {
                    queue_now(u, id, Q_MARKED, 0);
                }
            }
            note_entered(&*up, id);
            let ts = if ti != 0 { wall_ns() } else { 0 };
            if !INSTALLING_MANIFEST.with(|f| f.get()) {
                let _ph = rt_ph(6);
                spec_enqueue(up, id, 0);
            }
            let td = if ti != 0 { wall_ns() } else { 0 };
            drop_completed_body(&mut *up, id);
            if ti != 0 {
                let e = wall_ns();
                main_rec(|r| {
                    r.inst[7] += e - ti;
                    r.aft[0] += ts - ti;
                    r.aft[1] += td - ts;
                    r.aft[2] += e - td;
                });
            }
            a
        }
    }
}

/// A slot's name in the perf map: impl methods' names lack the self type, so the source line and
/// the type arguments are added.
pub(crate) fn perf_name(u: &Unit, id: u32) -> String {
    let mut name = u.fns[id as usize].name.to_string();
    if let FnKey::Inst(d, args) = &u.fns[id as usize].key {
        let def = u.prog.def(*d);
        let pf = &u.prog.files[def.file as usize];
        let (line, _) = pf.line_col(pf.ast.item(def.item).lo);
        name = format!("{}@{}", name, line);
        if !args.is_empty() {
            let a: Vec<String> = args.iter().map(|t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, *t)).collect();
            name = format!("{}<{}>", name, a.join(", "));
        }
    }
    name
}

/// The slots code with relocations `relocs` calls through their body words (`Reloc::Body`: hot
/// sites of O3 code in a live test session, past the callee's entry mark): reached whenever the
/// code is (harness reach, as an inlined slot is).
pub(crate) fn body_calls(relocs: &[relax_backend::rir::RelocAt]) -> impl Iterator<Item = u32> + '_ {
    relocs.iter().filter_map(|r| match r.target { relax_backend::rir::Reloc::Body(c) => Some(c), _ => None })
}

/// Records that slot `id`'s RIR took in the RIR of `deps` (Unit::body_deps).
pub(crate) fn note_body_deps(u: &mut Unit, id: u32, deps: impl Iterator<Item = u32>) {
    let mut v: Vec<u32> = deps.filter(|&c| c != id).collect();
    if v.is_empty() {
        return;
    }
    if !u.aux { crate::harness::reach::note(id, v.iter().copied()); }
    let _k = crate::zone_alloc::kept();
    let e = u.body_deps.entry(id).or_default();
    v.retain(|c| !e.contains(c));
    e.extend(v);
}

/// Records that slot `id`'s build read the bodies `reads` for a callee's nocapture answer: in
/// `body_deps` (the disk cache's keys) and `fact_deps` (a live edit of one rebuilds `id`).
pub(super) fn note_fact_reads(u: &mut Unit, id: u32, reads: Vec<u32>) {
    u.fact_deps.record_nocapture(id, reads.iter().copied());
    note_body_deps(u, id, reads.into_iter());
}

pub(super) fn note_const_reader(u: &Unit, d: DefId, slot: u32) {
    let mut g = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
    let _k = crate::zone_alloc::kept();
    let v = g.entry(d).or_default();
    if v.last() != Some(&slot) && !v.contains(&slot) {
        v.push(slot);
    }
}

/// Hot reload (reload.rs): installs the first code of a slot as a lazy compile would (cache
/// record, O3 counter, speculation of its callees).
pub(crate) unsafe fn install_first(up: *mut Unit, id: u32, code: &[u8], map: Vec<(u32, u64)>, relocs: &[relax_backend::rir::RelocAt]) -> u64 {
    install_compiled(up, id, code, map, relocs, true, None)
}

/// Hot reload: a slot whose build failed panics when called (as a lazy compile's would).
pub(crate) unsafe fn install_failed(up: *mut Unit, id: u32, e: &str) -> u64 {
    install_error(up, id, e)
}

/// Hot reload: installs a patched slot's code as part of patch group `gen` (kept for rollback),
/// with a fresh O3 counter.
/// Linked code's digests (its cache entry's: gate.rs), noted with the code slot `id` now runs.
/// None leaves the digest and origin the install noted; code no path noted is marked linked.
pub(super) unsafe fn note_linked_digest(up: *mut Unit, id: u32, d: Option<std::sync::Arc<crate::gate::CodeDigest>>) {
    if !crate::gate::keeping() {
        return;
    }
    let u = &*up;
    let at = u.fns[id as usize].code;
    let mut code = u.code.write().unwrap_or_else(|e| e.into_inner());
    // (none: the install's own digest and origin stay; only code no path noted is marked linked)
    if d.is_none() && code.digest_origin_at(at).is_some() {
        return;
    }
    let d = d.or_else(|| code.digest_at(at));
    code.note_digest(at, d, crate::gate::DigestOrigin::Linked);
}

/// A patch's code for slot `id`, installed at `at`: the digest of the RIR it was built from
/// (Unit::built_digests), in place of what the install read from the slot.
pub(super) fn note_built_digest(u: &mut Unit, id: u32, at: u64) {
    let Some(d) = crate::zone_alloc::kept_with(|| u.built_digests.remove(&id)) else { return };
    u.code.write().unwrap_or_else(|e| e.into_inner()).note_digest(at, Some(d), crate::gate::DigestOrigin::PatchBuild);
}

/// A patch built slot `id`'s code from the RIR it holds now (compile_fn under the lock): that RIR's
/// digest goes with the code to its install (Unit::built_digests).
pub(crate) unsafe fn keep_built_digest(up: *mut Unit, id: u32) {
    if !crate::gate::keeping() {
        return;
    }
    let u = &mut *up;
    if let Some(r) = &u.fns[id as usize].rir {
        let d = crate::gate::of_func(r);
        crate::zone_alloc::kept_with(|| u.built_digests.insert(id, d));
    }
}

pub(crate) unsafe fn install_patched(up: *mut Unit, id: u32, code: &[u8], map: Vec<(u32, u64)>, relocs: &[relax_backend::rir::RelocAt], gen: u32) -> Result<u64, String> {
    let u = &mut *up;
    let t = if u.fns[id as usize].rir.as_ref().is_some_and(|r| r.baseline) { tier::BASELINE } else { tier::O1 };
    let _as = code_as(CodeKind::new(t, origin::PATCH));
    let old = crate::gate::before_install(u, id);
    let a = u.install(id, code, relocs, map, gen)?;
    note_built_digest(u, id, a);
    crate::gate::installed(u, id, old, a);
    if matches!(u.fns[id as usize].key, FnKey::Sandbox(_)) {
        u.rearm_sandbox_counter(id, a);
    } else {
        u.arm_after_patch(id, a);
    }
    Ok(a)
}

/// Hot reload: slot `id`, which an earlier patch made a forwarder (install_forward), gets code of
/// its own again in patch group `gen`: its instance is its own again (the override that took its
/// place went). A rollback brings the forwarder back.
pub(crate) unsafe fn install_unforwarded(up: *mut Unit, id: u32, code: &[u8], map: Vec<(u32, u64)>, relocs: &[relax_backend::rir::RelocAt], gen: u32) -> Result<u64, String> {
    let u = &mut *up;
    let t = if u.fns[id as usize].rir.as_ref().is_some_and(|r| r.baseline) { tier::BASELINE } else { tier::O1 };
    let _as = code_as(CodeKind::new(t, origin::PATCH));
    let old = crate::gate::before_install(u, id);
    let a = u.install_code(id, code, relocs, &map, gen)?;
    note_built_digest(u, id, a);
    crate::gate::installed(u, id, old, a);
    u.arm_after_patch(id, a);
    Ok(a)
}

/// Hot reload (reload.rs: closures and suspended bodies stored by a running version): slot `id`,
/// an older version of a closure or async body, runs `target`'s code from now on. Its code becomes
/// a jump to `target`'s thunk (as a foreign fn's veneer), installed in patch group `gen`: a rollback
/// brings back what it ran. `cell`: `id` is its lineage's cell, jumping to the newest version and
/// replaced by every patch that pairs it; otherwise `target` is that cell and this code stays. No
/// code is copied, a stored value of any version reaches the newest code in at most two jumps,
/// and a patch installs at most two forwarders per lineage however many versions came before.
pub(crate) unsafe fn install_forward(up: *mut Unit, id: u32, target: u32, cell: bool, gen: u32) -> Result<u64, String> {
    let u = &mut *up;
    let code = x64::jump_to(u.slots.thunk(target));
    let _as = code_as(CodeKind::new(tier::FORWARD, origin::PATCH));
    // its own RIR is the old version's (nothing is inlined into a jump), and the old version's
    // verdict does not rebuild it
    let f = &mut u.fns[id as usize];
    f.rir = None;
    f.unverified.store(false, Ordering::Relaxed);
    // (its jump holds the target's address: what it references, real-time code walks as a call)
    let a = u.install_code_refs(id, &code, &[], CodeRefs::new(RefList { slots: vec![target], ..Default::default() }), &[], gen)?;
    crate::zone_alloc::kept_with(|| u.forwards.insert(a, (target, cell)));
    Ok(a)
}

/// A slot whose build failed: the error is reported and the slot panics when called.
pub(super) unsafe fn install_error(up: *mut Unit, id: u32, e: &str) -> u64 {
    // (a build that ended at a constant whose body has type errors: those are the report)
    let follow_on = e.contains(TAINTED_CONST_USE);
    if !follow_on {
        if let Some(v) = CHECK_FAILURES.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            v.push((id, e.to_string()));
        }
    }
    // a program thread's call of it parks (PARK_COMPILE_ERRORS): no stub, the slot stays lazy with
    // its failure kept (a live patch clears it), the error reported once. Not in the proc-macro
    // world: no live patch reaches it, and its failure (a confined macro's call of a C function
    // the sandbox refuses among them) is the macro call's, reported where it is expanded
    if PARK_SLOT.with(|s| s.get()) == id && PARK_COMPILE_ERRORS.load(Ordering::Relaxed) && !(*up).aux {
        let u = &mut *up;
        let f = &mut u.fns[id as usize];
        if f.build_err.as_deref() != Some(e) {
            f.build_err = Some(crate::zone_alloc::slots_with(|| Box::from(e)));
        }
        let name = f.name.to_string();
        u.reload_errors.insert(id);
        let mut noted = PARK_NOTED.lock().unwrap_or_else(|p| p.into_inner());
        if !follow_on && !noted.iter().any(|(s, t)| *s == id && **t == *e) {
            crate::zone_alloc::kept_with(|| noted.push((id, Box::from(e))));
            drop(noted);
            u.note_error(format!("compile error in {}: {}", name, e));
        }
        return PARK_AT_ERROR;
    }
    {
        {
            let u = &mut *up;
            let mut name = u.fns[id as usize].name.to_string();
            // the instance a generic body failed for (its args decide most such errors)
            if let FnKey::Inst(_, args) = &u.fns[id as usize].key {
                if !args.is_empty() && !name.contains('<') {
                    let a: Vec<String> = args.iter().map(|t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, *t)).collect();
                    name = format!("{}<{}>", name, a.join(", "));
                }
            }
            // a startup image slot whose key does not decode is not the program's error: no
            // identity to rebuild, only the stub that reports it if the slot is ever called
            if !follow_on && !matches!(u.fns[id as usize].key, FnKey::Glue(GLUE_UNNAMED, _)) {
                u.note_error(format!("compile error in {}: {}", name, e));
                // printed now, once (a test run printed it at its end, and its report in each
                // test that called it); its end names the body (run.rs failed_bodies_line)
                crate::run::note_failed_body(&name);
                crate::run::print_new_errors(u);
            }
            // a body that failed to compile panics when called, with the error's first line
            let msg = format!("compile error in {}: {}", name, e.lines().next().unwrap_or(""));
            let (code, relocs) = error_stub(u, &msg);
            let _as = code_as(CodeKind::new(tier::STUB, origin::FRESH));
            u.install_unchecked(id, &code, &relocs, &[], 0).expect("error stub links")
        }
    }
}

pub(super) fn error_stub(u: &mut Unit, msg: &str) -> (Vec<u8>, Vec<relax_backend::rir::RelocAt>) {
    let options = &u.prog.session.clone().options;
    let mut f = relax_backend::rir::Func::new("error".to_string(), 0);
    let b = f.block();
    let addr = u.data(msg.as_bytes(), 1, crate::syms::DataKind::Bytes);
    let addr = u.data_sym(addr);
    let p = f.vreg(relax_backend::rir::Cls::I);
    let l = f.vreg(relax_backend::rir::Cls::I);
    let z = f.vreg(relax_backend::rir::Cls::I);
    let s = f.vreg(relax_backend::rir::Cls::I);
    let blk = &mut f.blocks[b as usize];
    blk.insts.push(relax_backend::rir::Inst::Addr(p, addr));
    blk.insts.push(relax_backend::rir::Inst::Iconst(l, msg.len() as i64));
    blk.insts.push(relax_backend::rir::Inst::Iconst(z, 0));
    blk.insts.push(relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Host(u.rs.fmt_str), vec![p, l, z], Vec::new()));
    blk.insts.push(relax_backend::rir::Inst::Iconst(s, u64::MAX as i64));
    blk.insts.push(relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Host(u.rs.panic_site), vec![s], Vec::new()));
    for _ in 0..blk.insts.len() {
        blk.pos.push(0);
    }
    blk.term = relax_backend::rir::Term::Unreachable;
    relax_codegen::native::compile(options, &f, &u.env).map(|c| (c.code, c.relocs)).unwrap_or_default()
}

pub(super) fn why_function(u: &Unit, id: u32, phase: &str) -> Option<crate::why::Scope> {
    if !crate::why::enabled() { return None; }
    let cause = match &u.fns[id as usize].key {
        FnKey::Inst(d, _) => u.prog.why_def(*d, phase),
        _ => crate::why::Cause::new("<generated>", 0, phase, &u.fns[id as usize].name),
    };
    crate::why::event(phase, &cause.file, cause.line, &cause.symbol, None);
    Some(crate::why::enter(cause))
}

pub(super) fn why_compile(u: &Unit, id: u32) -> Option<crate::why::Scope> { why_function(u, id, "compile") }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installing_manifest_skips_borrow_callees_and_o1v_enqueue() {
        isolated_test!(installing_manifest_skips_borrow_callees_and_o1v_enqueue);
        use crate::cache::{tests::open_test_cache, warm_count as wc, CacheCell};
        use relax_backend::rir::{Reloc, RelocAt, RelocKind};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of_opt("manifest_borrow", "#![no_std]
            pub fn base() {} pub fn seeded() {} pub fn demanded() {}",
            &["base", "seeded", "demanded"], false, &["-twinlink"]);
        let [base, seeded, demanded] = ids[..] else { unreachable!() };
        let up: *mut Unit = &mut *u;
        queue::stop_workers(std::time::Duration::from_secs(1));
        let root = std::env::temp_dir().join(format!("relax-manifest-borrow-{}", std::process::id()));
        owner::call(owner::Class::Program, || unsafe {
            let twin = u.plain_twin(base);
            let (code, pc, relocs) = compile_fn(up, twin).unwrap();
            u.install(twin, &code, &relocs, pc, 0).unwrap();
            assert!(u.fns[base as usize].twin_ran.load(Ordering::Relaxed));
            let mut c = open_test_cache(&u, &root);
            let edges = [
                RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Call(base) },
                RelocAt { at: 8, kind: RelocKind::Pool64, target: Reloc::Slot(twin) },
            ];
            for id in [seeded, demanded] { c.record(&u, id, &[0; 16], &edges, &[]); }
            c.flush().unwrap();
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            let _manifest = InstallingManifest::enter();
            assert!(ready_code_locked(up, seeded).is_some());
            assert_eq!(SPECV_BORROWS.load(Ordering::Relaxed), 0);
            assert_eq!(queue::o2_non_verified_pending(), 0);
            assert_eq!(wc::get(wc::O1V_LATE), 0);
        });
        let before = LAZY_FRONTS.load(Ordering::Relaxed);
        let at = unsafe { compile_slot(up, base) };
        owner::call(owner::Class::Program, || unsafe {
            assert!(u.fns[base as usize].borrowed && !u.fns[base as usize].compiled);
            assert_eq!(at, SlotWord::of(&u.slots, base).load(Ordering::Acquire));
            assert_eq!(LAZY_FRONTS.load(Ordering::Relaxed), before);
            assert!(ready_code_locked(up, demanded).is_some());
            assert_eq!(wc::get(wc::O1V_LATE), 1, "the same twin edge on a demand link requests verification");
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prelink_o3_kept_stored_clean_and_image_o3_does_not_retier() {
        isolated_test!(prelink_o3_kept_stored_clean_and_image_o3_does_not_retier);
        use crate::borrowck::lazy::StoredVerdict;
        use crate::cache::{tests::open_test_cache, CacheCell};
        let (mut u, ids) = crate::jit::tests::unit_of("prelink_kept", "#![no_std]
            pub fn caller() {} pub fn early() {} pub fn late() {} pub fn clean(x: u32) -> u32 { x ^ 3 }",
            &["caller", "early", "late", "clean"], false);
        let [caller, early, late, clean] = ids[..] else { unreachable!() };
        let up: *mut Unit = &mut *u;
        queue::stop_workers(std::time::Duration::from_secs(1));
        CHECK_FIRST.store(false, Ordering::Relaxed);
        crate::borrowck::event::set_app_scope(vec![u.prog.crates[0].root_path().to_owned()]);
        let root = std::env::temp_dir().join(format!("relax-prelink-kept-{}", std::process::id()));
        owner::call(owner::Class::Program, || unsafe {
            let mut c = open_test_cache(&u, &root);
            for id in [early, late, clean] {
                let key = c.borrowck_key(&u, id).unwrap();
                c.record_borrowck(key, StoredVerdict::Clean);
            }
            c.flush().unwrap();
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            assert!(matches!(u.verdict_state(clean), Verdict::Pending));
            cached_tier1_with_copy(up, early, &[], &[], true, note_inlined_copy);
            cached_tier1_with_copy(up, caller, &[], &[early, late, clean], true, note_inlined_copy);
            cached_tier1_with_copy(up, late, &[], &[], true, note_inlined_copy);
            assert!(u.retiers.is_empty(), "neither image publication order triggers a rebuild");
            assert!(!UNVERIFIED_LEFT.lock().unwrap().iter().any(|&(unit, _, host)| unit == up as usize && host == caller));
            assert_eq!(u.kept_users.get(&clean).map(Vec::as_slice), Some(&[caller][..]));
            // The checker has caught up. A live O3 install must still notify the caller.
            crate::borrowck::lazy::disable_gandalf();
            let (code, pc, relocs) = compile_fn(up, clean).unwrap();
            u.install(clean, &code, &relocs, pc, 0).unwrap();
        });
        assert!(unsafe { compile_tier1(up, clean) });
        owner::call(owner::Class::Program, || {
            assert_eq!(u.retiers.get(&caller), Some(&1));
            assert!(!u.kept_users.contains_key(&clean));
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn records_due_drains_in_test_harness_mode_without_first_present() {
        isolated_test!(records_due_drains_in_test_harness_mode_without_first_present);
        FIRST_PRESENT.store(false, Ordering::Release);
        PENDING_RECORDS.store(RECORD_DUE, Ordering::Relaxed);
        crate::run::TEST_HARNESS_MODE.store(false, Ordering::Relaxed);
        assert!(!records_due());
        crate::run::TEST_HARNESS_MODE.store(true, Ordering::Relaxed);
        assert!(records_due());
        PENDING_RECORDS.store(RECORD_DUE - 1, Ordering::Relaxed);
        assert!(!records_due(), "the test monitor still waits for a batch");
    }
}
