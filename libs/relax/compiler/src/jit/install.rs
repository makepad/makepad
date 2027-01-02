//! Linking cached code and installing compiled code into slots; build errors and verdict bookkeeping.

use super::*;
use std::borrow::Cow;

impl Unit {
    /// Reserve an unpublished pool namespace, including the permanent entry
    /// wrappers. The linker can do this before attaching a cache or a front.
    /// On failure discard the private Unit. Never convert a live legacy table.
    pub fn new_pool_slots(&mut self, names: &[&str], cancel: &dyn relax_pool_wire::Cancel) -> Result<u32, String> {
        use relax_backend::rir::SlotTable;
        if self.staging || self.prog.ptr_bytes != 8 || self.prog.session.options.no_codegen
            || self.slots.has_callable_hook() || self.cache.is_some() && self.pool_backend() != crate::cache::PoolBackendMode::PoolV2
        {
            return Err("unsupported pool slot configuration".into());
        }
        check_pool_caps(os::mem::code_mem_caps()).map_err(|e| e.to_string())?;
        let first = u32::try_from(self.fns.len()).map_err(|_| "slot overflow")?;
        if names.is_empty() { return Ok(first); }
        if self.fns.len().checked_add(names.len()).is_none_or(|n| u32::try_from(n - 1).is_err()) {
            return Err("slot overflow".into());
        }
        if !self.immutable_dispatch() {
            if first != 0 || self.slots.has_seg(0) { return Err("pool needs a fresh slot table".into()); }
            // Keep the address held by Env::slots.
            *self.slots = SlotTable::new(THUNK_SIZE as u64, STUB_SIZE as u64, POOL_STRIDE, TIER_REC as u64);
        }
        Ok(self.new_pool_slots_with(names.len(), |i| Some(names[i]).filter(|s| !s.is_empty()).map(Into::into), false, cancel)?.0)
    }

    /// `n` pool slots without names (a warm launch's: the names stay in the pool until a
    /// diagnostic asks, `Unit::display_name`): no allocation per slot. Returns the first id.
    pub fn new_pool_slots_unnamed(&self, n: usize, cancel: &dyn relax_pool_wire::Cancel) -> Result<u32, String> {
        Ok(self.new_pool_slots_with(n, |_| None, false, cancel)?.0)
    }

    /// `new_slots_with_names` under immutable dispatch. Err leaves slots without an entry, which
    /// nothing can have reached. `name` None: an unnamed slot. `pending`: each slot's name stays
    /// in the frozen pool page until the slot installs code (`name_pool_slots`).
    pub(crate) fn new_pool_slots_with(&self, n: usize, name: impl Fn(usize) -> Option<std::sync::Arc<str>> + Sync,
        pending: bool, cancel: &dyn relax_pool_wire::Cancel) -> Result<(u32, [u64; 3], bool), String> {
        let create = self.fn_create.lock().unwrap_or_else(|e| e.into_inner());
        let first = self.fns.len() as u32;
        if n == 0 { return Ok((first, [0; 3], false)); }
        let t0 = wall_ns();
        self.ensure_slots(first, n);
        let t1 = wall_ns();
        // A target image reserves the same slot ids, including the first
        // main slot, but no dispatch entry can be called in the writer.
        let stubs = if self.cache_target_only {
            if cancel.cancelled() { return Err(os::mem::CodeMemError::Cancelled.to_string()); }
            None
        } else {
            Some(self.init_pool_slots_batch(first, n, create.end, cancel)?)
        };
        let t2 = wall_ns();
        let _slots = crate::zone_alloc::slots();
        let entry = |id: u32| {
            let (at, len) = stubs.map_or((0, 0), |len| (self.slots.stub(id), len[usize::from(id != 0)]));
            let mut f = FnEntry::new_slot(unit::unnamed_key(), name((id - first) as usize), 0, at, len, false);
            if pending { *f.atomic_flags.get_mut() |= FnEntry::F_NAME_PENDING; }
            f
        };
        let workers = if n >= 4096 { crate::cache::image_workers() } else { 1 };
        if workers > 1 {
            let at = self.fns.extend_par(n, workers, |i| entry(i as u32));
            debug_assert_eq!(at, first as usize);
        } else {
            self.fns.reserve(first as usize + n, |p, len| os::mem::prefault(p as u64, len));
            for id in first..first + n as u32 { self.fns.push(entry(id)); }
        }
        Ok((first, [t1 - t0, t2 - t1, wall_ns() - t2], workers > 1))
    }

    /// Makes the reserved, unpublished slots [first, first + n) callable: every word names the lazy
    /// stub, through a thunk no later install rewrites. The code of the slots below `ready` is
    /// written already. Returns the stub lengths of slot 0 and of every other slot.
    fn init_pool_slots_batch(&self, first: u32, n: usize, ready: usize, cancel: &dyn relax_pool_wire::Cancel) -> Result<[u32; 2], String> {
        let (lo, end) = ((first as usize).max(ready), first as usize + n);
        let len = self.fill_pool_slots(lo as u32, end.saturating_sub(lo), cancel)?;
        self.publish_pool_slots(first, n, cancel)?;
        Ok(len)
    }

    /// The code of unpublished slots: their stubs and thunks, one checked write of each and one
    /// checked sync per slot segment. A creator of single slots fills the rest of their page too.
    pub(super) fn fill_pool_slots(&self, first: u32, n: usize, cancel: &dyn relax_pool_wire::Cancel) -> Result<[u32; 2], String> {
        use relax_backend::rir::{self, SlotTable};
        check_pool_caps(os::mem::code_mem_caps()).map_err(|e| e.to_string())?;
        let templates = x64::SlotTemplates::new(self.lazy_entry);
        // Every ordinary thunk has the same instructions. Only the address
        // of the immutable dispatch slot's body word varies.
        let body_thunk = (!self.marks_entries() && n != 0).then(|| Self::body_thunk(first));
        if let Some((_, relocs)) = &body_thunk {
            if relocs.as_ref().is_empty() || relocs.as_ref().iter().any(|r| r.target != rir::Reloc::Body(first)) {
                return Err("invalid pool thunk relocation".into());
            }
        }
        let mut done = 0;
        while done < n {
            if cancel.cancelled() { return Err(os::mem::CodeMemError::Cancelled.to_string()); }
            let lo = first + done as u32;
            let (seg, ix) = SlotTable::locate(lo);
            let run = (SlotTable::seg_slots(seg) - ix).min(n - done);
            let (stubs, thunks) = ((self.slots.stub(lo), run * STUB_SIZE), (self.slots.thunk(lo), run * THUNK_SIZE));
            #[cfg(target_arch = "aarch64")]
            let receiver = if body_thunk.is_some() {
                self.thunk_receiver(thunks.0, thunks.0 + (thunks.1 - THUNK_SIZE) as u64, cancel)?
            } else {
                None
            };
            let mut linked = Ok(());
            // SAFETY: the run lies in one committed segment and no entry of it has been published.
            unsafe {
                os::mem::try_fill_code(stubs.0, stubs.1, |buf| {
                    for (i, dest) in buf.chunks_exact_mut(STUB_SIZE).enumerate() { templates.write_stub(lo + i as u32, dest); }
                }).map_err(|e| e.to_string())?;
                os::mem::try_fill_code(thunks.0, thunks.1, |buf| {
                    for (i, dest) in buf.chunks_exact_mut(THUNK_SIZE).enumerate() {
                        let id = lo + i as u32;
                        let at = self.slots.thunk(id);
                        if let Some((thunk, relocs)) = &body_thunk {
                            let body = self.slots.body(id);
                            #[cfg(target_arch = "aarch64")]
                            if let Some(receiver) = receiver {
                                if x64::write_receiver_thunk(at, body, receiver, dest) { continue; }
                            }
                            dest.copy_from_slice(thunk);
                            linked = rir::link(dest, at, relocs.as_ref(), &|_| body);
                            if linked.is_err() { return; }
                        } else {
                            // Marked thunks jump to the entry wrapper via the table word.
                            let table = self.slots.table(id);
                            #[cfg(target_arch = "aarch64")]
                            x64::write_immutable_thunk(at, table, dest, x64::ReceiverSync::Isb);
                            #[cfg(not(target_arch = "aarch64"))]
                            x64::write_immutable_thunk(at, table, dest);
                        }
                    }
                }).map_err(|e| e.to_string())?;
                linked?;
                os::mem::try_sync_icache_all(&[thunks, stubs], cancel).map_err(|e| e.to_string())?;
            }
            done += run;
        }
        Ok([templates.stub_len(0) as u32, templates.stub_len(1) as u32])
    }

    /// Whether slot entries carry the live harness's mark (harness_reach.rs).
    fn marks_entries(&self) -> bool { crate::harness::live::enabled() && !self.aux }

    /// A receiver every pool thunk in [lo, hi] reaches (`x64::write_receiver_thunk`): one the
    /// window has, else a new one placed now, written and synced before any thunk names it. None:
    /// no room in reach; those thunks take the ordinary immutable thunk (no head to patch).
    #[cfg(target_arch = "aarch64")]
    fn thunk_receiver(&self, lo: u64, hi: u64, cancel: &dyn relax_pool_wire::Cancel) -> Result<Option<u64>, String> {
        use relax_backend::rir::{branch_reaches, RelocKind::A64Branch26};
        let reaches = |r: u64| branch_reaches(A64Branch26, lo + 12, r) && branch_reaches(A64Branch26, hi + 12, r);
        let mut receivers = self.thunk_receivers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = receivers.iter().find(|r| reaches(r.start)) { return Ok(Some(r.start)); }
        let code = self.receiver_code();
        let Some(at) = self.try_code_bump(WIN_GLUE, code.len() as u64, 16) else { return Ok(None) };
        // SAFETY: fresh glue that no thunk names yet.
        unsafe {
            os::mem::try_fill_code(at, code.len(), |buf| buf.copy_from_slice(&code)).map_err(|e| e.to_string())?;
            os::mem::try_sync_icache_all(&[(at, code.len())], cancel).map_err(|e| e.to_string())?;
        }
        let _kept = crate::zone_alloc::kept();
        receivers.push(at..at + code.len() as u64);
        Ok(reaches(at).then_some(at))
    }

    /// The pool thunks' receiver: on native Apple threads the epoch receiver, which runs an `isb`
    /// only when code was published since the thread's last one (it reads the thread's block
    /// through the key `init_tls` set up); elsewhere one `isb` per call.
    #[cfg(target_arch = "aarch64")]
    fn receiver_code(&self) -> Vec<u8> {
        #[cfg(all(target_os = "macos", not(relax), not(feature = "makepados")))]
        if !crate::web32::on() && self.env.tls_slow != 0 {
            if let Some(r) = x64::AppleEpochReceiver::new(self.env.tls_key, TLS_SYNC_EPOCH, os::mem::code_sync_epoch_addr()) {
                return r.code().to_vec();
            }
        }
        x64::isb_receiver()
    }

    fn body_thunk(id: u32) -> ([u8; THUNK_SIZE], impl AsRef<[relax_backend::rir::RelocAt]>) {
        use relax_backend::rir::Reloc;
        #[cfg(target_arch = "aarch64")]
        { x64::immutable_thunk(Reloc::Body(id), x64::DispatchForm::Pool, x64::ReceiverSync::Isb) }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let (thunk, reloc) = x64::immutable_thunk(Reloc::Body(id), x64::DispatchForm::Pool);
            (thunk, [reloc])
        }
    }

    /// Publishes slots whose stubs and thunks are filled and synced: the table word names the
    /// entry, the body word the lazy stub.
    pub(super) fn publish_pool_slots(&self, first: u32, n: usize, cancel: &dyn relax_pool_wire::Cancel) -> Result<(), String> {
        let mut entries = Vec::new();
        if self.marks_entries() {
            self.slots.set_entry_wrappers();
            let mut spans = Vec::with_capacity(n);
            for id in first..first + n as u32 {
                crate::harness::reach::slot(id);
                #[cfg(target_arch = "aarch64")]
                let (mut bytes, relocs) = x64::immutable_entry_thunk(id, crate::harness::reach::TLS_ENTERED, x64::DispatchForm::Pool, x64::ReceiverSync::Isb);
                #[cfg(not(target_arch = "aarch64"))]
                let (mut bytes, relocs) = x64::immutable_entry_thunk(id, crate::harness::reach::TLS_ENTERED, x64::DispatchForm::Pool);
                relax_backend::rir::link(&mut bytes, 0, &relocs, &|r| self.env.reloc_value(r))?;
                let entry = self.entry_thunk(id, &bytes, true);
                entries.push(entry);
                spans.push((entry, bytes.len()));
            }
            // SAFETY: fresh entry code, named by no word yet.
            unsafe { os::mem::try_sync_icache_all(&spans, cancel) }.map_err(|e| e.to_string())?;
        }
        let publish = |ids: std::ops::Range<usize>, cancel: &dyn relax_pool_wire::Cancel| -> Result<(), String> {
            for i in ids {
                let id = first + i as u32;
                let (table, entry) = (self.slots.table(id), entries.get(i).copied().unwrap_or(self.slots.thunk(id)));
                let slot = SlotWord::of(&self.slots, id);
                if !slot.initialized() {
                    if cancel.cancelled() { return Err(os::mem::CodeMemError::Cancelled.to_string()); }
                    // SAFETY: the slot's stub, thunk and entry are synced and stay for the unit's life.
                    // Nothing names the slot yet, and no two ranges share one.
                    unsafe { slot.init_private_slot(entry); }
                    continue;
                }
                // SAFETY: the slot's stub, thunk and entry are synced and stay for the unit's life; the
                // table word is this fresh slot's own, and no two ranges share a slot.
                unsafe { slot.commit_install(slot.version(), self.slots.stub(id), &[], cancel, || (table as *mut u64).write(entry)) }
                    .map_err(|e| format!("pool entry: {e:?}"))?;
            }
            Ok(())
        };
        let workers = if n >= 4096 { crate::cache::image_workers() } else { 1 };
        if workers <= 1 { return publish(0..n, cancel); }
        // Each worker touches the fresh pages of its own range first. This thread hears `cancel`
        // for all of them.
        let per = n.div_ceil(workers);
        let stop = std::sync::atomic::AtomicBool::new(false);
        crate::pool::scope(|scope| {
            let (publish, stop) = (&publish, &stop);
            let jobs: Vec<_> = (per..n).step_by(per).map(|lo| scope.spawn(move || publish(lo..n.min(lo + per), stop))).collect();
            let mut result = publish(0..per, cancel);
            if result.is_err() { stop.store(true, Ordering::Release); }
            for job in jobs { result = result.and(job.join().map_err(|_| "pool slot worker panicked")?); }
            result
        })
    }
}

/// Tier workers take their dispatch ABI from the captured slot table, even
/// while the owner has lent the cache to a writer.
pub(super) fn compile_for_slots(options: &crate::options::Options, func: &relax_backend::rir::Func,
    env: &x64::Env, freq: Option<&[f32]>) -> Result<x64::Compiled, String> {
    // SAFETY: the compiling job holds the Unit alive, as for Env::reloc_value.
    if env.slots.0.is_null() || unsafe { (*env.slots.0).table_stride() } != POOL_STRIDE {
        return relax_codegen::native::compile_freq(options, func, env, freq);
    }
    relax_codegen::native::install_probe();
    #[cfg(target_arch = "aarch64")]
    let dispatch = x64::Dispatch::Immutable(x64::ReceiverSync::Isb);
    #[cfg(not(target_arch = "aarch64"))]
    let dispatch = x64::Dispatch::Immutable;
    let mut c = x64::compile_dispatch(options, func, env, freq, dispatch)?;
    use relax_backend::rir::{Reloc, RelocAt, RelocKind};
    c.relocs.extend(func.aux().notes.iter().map(|&s| RelocAt { at: 0, kind: RelocKind::Note, target: Reloc::Sym(s) }));
    if !func.aux().inl.is_empty() && !c.pc_map.is_empty() {
        c.pc_map.extend(relax_backend::rir::inline_pc_entries(func));
    }
    Ok(c)
}

impl Default for CodeRefs {
    fn default() -> Self { Self { ids: Box::default(), ends: [0; 4] } }
}

impl CodeRefs {
    /// [`CodeRefs::new`] of a list its owner fills again for the next body.
    pub(super) fn collect(l: &mut RefList) -> Self {
        let parts = [&mut l.slots, &mut l.taken, &mut l.data, &mut l.statics, &mut l.notes];
        let mut ids = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
        let mut ends = [0; 5];
        for (end, part) in ends.iter_mut().zip(parts) {
            part.sort_unstable();
            part.dedup();
            ids.extend_from_slice(part);
            *end = ids.len() as u32;
        }
        let [slots, taken, data, statics, _] = ends;
        Self { ids: ids.into_boxed_slice(), ends: [slots, taken, data, statics] }
    }
}

/// Taken with the actual tier inputs. A dispatch can change and return to the
/// same body without changing FnEntry.version (counter arming and removal).
#[derive(Clone, Copy)]
pub(super) struct TierTake {
    pub(super) epoch: u64,
    pub(super) version: u32,
    dispatch: Option<DispatchVersion>,
    source: Option<relax_pool_wire::SourceFence>,
}

impl HydrateGate {
    /// A sparse run can only publish code for its sealed launch. Never wait for a save.
    fn launch_fence(&self) -> Result<Option<std::sync::RwLockReadGuard<'_, relax_pool_wire::SourceFence>>, &'static str> {
        let Some(b) = self.pool_bridge() else { return Ok(None) };
        let current = b.boot.current.try_read().map_err(|_| "pool source busy")?;
        if *current != b.boot.launch.source || PATCH_OPEN.load(Ordering::SeqCst) || RELOADING.load(Ordering::Acquire) != 0 {
            return Err("pool source changed");
        }
        Ok(Some(current))
    }
}

impl TierTake {
    pub(super) fn capture(u: &Unit, id: u32) -> Option<Self> {
        let f = &u.fns[id as usize];
        let dispatch = u.immutable_dispatch().then(|| SlotWord::of(&u.slots, id).version());
        let source = u.hydrate.launch_fence().ok()?.map(|fence| *fence);
        if source.is_some() && f.patch_gen() != 0 { return None; }
        Some(Self { epoch: PATCH_EPOCH.load(Ordering::SeqCst), version: f.version, dispatch, source })
    }

    /// Keep the launch witness pinned through dispatch and queueing the write.
    pub(super) fn pin<'a>(&self, u: &Unit, id: u32, gate: &'a HydrateGate)
        -> Result<Option<std::sync::RwLockReadGuard<'a, relax_pool_wire::SourceFence>>, &'static str> {
        if self.epoch != PATCH_EPOCH.load(Ordering::SeqCst) || PATCH_OPEN.load(Ordering::SeqCst)
            || u.fns[id as usize].version != self.version
            || self.dispatch != u.immutable_dispatch().then(|| SlotWord::of(&u.slots, id).version()) {
            return Err("stale tier take");
        }
        let current = gate.launch_fence()?;
        if current.as_deref().copied() != self.source || current.is_some() && u.fns[id as usize].patch_gen() != 0 {
            return Err("pool source changed");
        }
        Ok(current)
    }
}

enum Publish<'l, 'a> {
    Body(Option<&'l mut CacheTier<'a>>),
    /// A live edit's direct build: what it copied and was built from.
    Patch { inlined: &'l [u32], digest: &'l std::sync::Arc<crate::gate::CodeDigest> },
    /// A staged build whose cache record was made with its original RIR.
    Spec { baseline: bool, inputs: &'l SpecInputs, digest: Option<&'l std::sync::Arc<crate::gate::CodeDigest>> },
    Pool { take: TierTake, inlined: &'l [u32], digest: &'l std::sync::Arc<crate::gate::CodeDigest>, verdict: relax_pool_wire::TierVerdict, cancel: &'l dyn relax_pool_wire::Cancel },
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
    /// `pc_to_src` of a pc in slot `id`'s code. `pooled`: whether a pooled body's line table may be
    /// read, which can wait for a lock.
    pub(super) fn src_at(&self, id: u32, pc: u64, pooled: bool) -> (u32, String) {
        let f = &self.fns[id as usize];
        let (base, len, map) = if pc >= f.code && pc < f.code + f.code_len as u64 {
            (f.code, f.code_len, &f.meta().pc_map)
        } else {
            let mut found = (f.code, f.code_len, &f.meta().pc_map);
            for (c, l, m, _) in &f.history().prev {
                if pc >= *c && pc < *c + *l as u64 {
                    found = (*c, *l, m);
                }
            }
            for (c, l, m, _) in &f.history().retired {
                if pc >= *c && pc < *c + *l as u64 {
                    found = (*c, *l, m);
                }
            }
            found
        };
        let off = (pc - base) as u32;
        // no pc-map entry: the fn's file without a line (byte 0 would claim line 1:1)
        let Some(pos) = map.lookup(off) else {
            let lines = if pooled { crate::jit::pool_demand::source_lines(self, id, base, len) } else { None };
            if let Some(at) = lines.as_ref().and_then(|l| l.resolve(off).next()) { return (id, crate::jit::pool_demand::line_str(&at)); }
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
                (Some(_), Some(t)) => t.slot_at(*f).map(|id| self.src_at(id, *f, false)),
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
                    let entry = |t: &CodeTables| t.entry_at(*f).map(|e| (e.0, e.1, t.kind_of(e.0), t.version_of(e.0)));
                    let at = match &code_g {
                        Some(t) => entry(&**t),
                        None => self.code.try_read().ok().and_then(|t| entry(&*t)),
                    };
                    let (start, len, kind, version) = at.unwrap_or((fe.code, fe.code_len, CodeKind::default(), None));
                    // the inlined calls the pc is in, as `inspect` lists them
                    let lines = if nowait.is_none() { crate::jit::pool_demand::source_lines(self, id, start, len) } else { None };
                    let chain: Vec<String> = lines.iter().flat_map(|l| l.resolve((*f - start) as u32)).map(|l|
                        format!("{{\"fn\":{:?},\"at\":{:?}}}", l.function.map_or_else(|| fe.name(), Into::into), crate::jit::pool_demand::line_str(&l))).collect();
                    let chain = if chain.len() > 1 { format!(",\"inline_stack\":[{}]", chain.join(",")) } else { String::new() };
                    let version = version.map_or(String::new(), |(v, of, ms)| format!(",\"v\":{},\"of\":{},\"tiered_ms\":{}", v, of, ms));
                    s.push_str(&format!("{{\"fn\":{:?},\"at\":{:?},\"off\":{},\"patch_gen\":{},\"tier\":{},\"code\":\"{} {} {:#x}\"{},\"frame\":{}{}}}", fe.name, loc, f.wrapping_sub(start), fe.patch_gen(), t1 as u8, kind.tier_name(), kind.origin_name(), start, version, fr, chain))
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
            s.push_str(&format!("{{\"fn\":{:?},\"gen\":{}}}", self.fns[*slot as usize].name(), gen));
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
        if let Some(parents) = self.front.desktop_parents.get() {
            parents.insert(id, (self.tcx.collect_epoch.load(Ordering::SeqCst), body.clone()));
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
        if gen == 0 && CHECK_FIRST.load(Ordering::Relaxed) && !self.fns[id as usize].is_compiled() {
            if let Some(e) = self.refused_by_check(id) {
                return Ok(unsafe { install_error(self, id, &e) });
            }
            // D3: code lowered before the verdict lacks its run-time disjoint-index checks: it runs
            // as unverified code and is built again with them
            if !self.fns[id as usize].is_d3_lowered(Ordering::Relaxed) && self.disjoint_checks(id).is_some() {
                self.fns[id as usize].set_unverified(true, Ordering::Relaxed);
                note_unverified(self, id);
                self.fns[id as usize].meta_mut().rir = None;
                // (no summary of the body without its checks outlives it)
                self.ip_summaries.invalidate(id);
                if !self.aux {
                    unsafe { (*tier_rec(&self.slots, id).add(5)).fetch_or(RETIER_FIX, Ordering::Relaxed) };
                    tier_push(id, Q_RETIER);
                }
            }
        }
        let before = self.fns[id as usize].code;
        let at = self.install_unchecked(id, Cow::Borrowed(code), relocs, &pc_map, gen)?;
        if gen == 0 && at != before && self.immutable_dispatch() {
            // the pool's record of a verified rebuild (an O3 one: promote_pool_o3)
            let kind = matches!(code_as_now().map(|k| k.tier), Some(tier::O1 | tier::BASELINE)).then_some(crate::cache::RecKind::O1Up);
            let record = kind.and_then(|kind| self.cache.as_ref()?.defer_record_as(self, id, code, relocs, pc_map, 0, kind, None));
            if let Some(record) = record { self.defer_cache_record(record); }
        }
        Ok(at)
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

    pub(super) fn check_first_item(&self, id: u32) -> Option<(u32, DefId)> {
        if !crate::borrowck::lazy::gandalf_enabled(&self.prog.session.options) { return None; }
        // Cached and fallback twin installs must check the same owner as a fresh build.
        let id = match *self.fns[id as usize].key() {
            FnKey::Plain(_) => self.borrowck_owner_slot(id).unwrap_or(id),
            _ => id,
        };
        let d = match self.fns[id as usize].key() {
            FnKey::Inst(d, _) if crate::borrowck::event::admit(&self.prog, self.prog.def(*d).krate) => *d,
            _ => return None,
        };
        crate::borrowck::body::CheckedBody::item(&self.prog, d)?;
        Some((id, d))
    }

    /// Slot `id`'s owner checked now, unless this collection has its verdict: a precompile lowers a
    /// body once, for good, so its verdict comes first. Only the shared part of the unit is read.
    pub(super) fn certify_owner(&self, id: u32) -> Vec<crate::borrowck::event::GandalfEvent> {
        let Some((_, d)) = self.borrowck_owner_slot(id).and_then(|owner| self.check_first_item(owner)) else { return Vec::new() };
        let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
        let src: std::sync::Arc<dyn crate::borrowck::lazy::FrontSource> = std::sync::Arc::new(BorrowckFront(self.front.clone()));
        crate::borrowck::lazy::check_before_run(&self.prog, &self.tcx, &src, d, epoch, None, None)
    }

    /// Whether slot `id`'s body passed the borrow checker, which checks it now if it has not yet: a
    /// live edit builds a body once, so its verdict comes first. A body that failed still goes in with
    /// its patch, which reports it (`commit_patch`) and is taken back when it settles.
    pub(crate) fn certify(&self, id: u32) -> bool {
        match self.verdict_state(id) {
            Verdict::Clean => true,
            Verdict::Pending if !specv_held() => {
                self.certify_owner(id);
                self.verdict_clean(id)
            }
            _ => false,
        }
    }

    /// `certify`, and the slot's flag follows.
    pub(super) fn certified(&self, id: u32) -> bool {
        self.certify(id) && self.refresh_verified(id)
    }

    /// `--check-first`: slot `id`'s owner checked now (or its verdict from this run / the disk cache); the
    /// errors that refuse it.
    pub(super) fn check_first_events(&mut self, id: u32) -> Vec<crate::borrowck::event::GandalfEvent> {
        let Some((id, d)) = self.check_first_item(id) else { return Vec::new() };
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
        if self.fns[id as usize].is_compiled() { return; }
        // A cold recording cannot publish speculative, unverified bodies.
        if !CHECK_FIRST.load(Ordering::Relaxed) && !(self.immutable_dispatch() && self.hydrate.pool_bridge().is_none()) { return; }
        match *self.fns[id as usize].key() {
            FnKey::Inst(..) => { let _ = self.check_first_events(id); }
            FnKey::Closure(_, _, parent) => self.check_before_lowering(parent),
            _ => {}
        }
    }

    #[track_caller]
    pub(super) fn install_unchecked(&mut self, id: u32, code: Cow<'_, [u8]>, relocs: &[relax_backend::rir::RelocAt], pc_map: &[(u32, u64)], gen: u32) -> Result<u64, String> {
        self.install_candidate(id, code, relocs, pc_map, gen, Publish::Body(None))
    }

    #[cfg(test)]
    pub(super) fn install_pool_o3(&mut self, id: u32, code: &[u8], relocs: &[relax_backend::rir::RelocAt],
        map: &[(u32, u64)], inlined: &[u32], digest: &std::sync::Arc<crate::gate::CodeDigest>, profile_gen: u64) -> Result<u64, String> {
        let take = TierTake::capture(self, id).ok_or("pool source changed")?;
        self.promote_pool_o3(id, take, aot_class::is_full(self, id), code, relocs, map, 0, inlined, &[], digest, profile_gen)
    }

    /// `full`: a build in full, by the function's mark or this run's samples.
    pub(super) fn promote_pool_o3(&mut self, id: u32, take: TierTake, full: bool, code: &[u8], relocs: &[relax_backend::rir::RelocAt],
        map: &[(u32, u64)], used_features: u64, inlined: &[u32], nounwind: &[(u32, bool)],
        digest: &std::sync::Arc<crate::gate::CodeDigest>, profile_gen: u64) -> Result<u64, String> {
        let gate = self.hydrate.clone();
        let _source = take.pin(self, id, &gate)?;
        let origin = if profile_gen == 0 { origin::O3_BASELINE } else { origin::FRESH };
        let verdict = self.pool_candidate(id, CodeKind::new(tier::O3, origin), full, false, false, profile_gen)
            .ok_or("unsupported pool O3")?;
        let f = &self.fns[id as usize];
        let first = !self.aux && !f.is_compiled() && f.patch_gen() == 0 && !matches!(f.key(), FnKey::Ctfe(_));
        let at = self.install_pool_take(id, take, code, relocs, map, inlined, digest, verdict,
            &relax_pool_wire::NeverCancel)?;
        // An O3 first build skips install_compiled_inner. The startup recorder
        // uses first installs to distinguish startup calls from shutdown work.
        if first { order_install(self, id); }
        if used_features & relax_backend::rir::IrFeature::ContractBounds.bit() != 0 { return Ok(at); }
        let installed = SlotWord::of(&self.slots, id).version();
        if self.fns[id as usize].patch_gen() != 0 || self.fns[id as usize].version != take.version + 1
            || self.fns[id as usize].code != at || PATCH_EPOCH.load(Ordering::SeqCst) != take.epoch { return Ok(at); }
        let record = self.cache.as_ref().and_then(|c| {
            if profile_gen == 0 { c.defer_record_o3_baseline(self, id, full, code, relocs, map, used_features, inlined, nounwind, digest.clone()) }
            else { c.defer_record_o3(self, id, code, relocs, map, used_features, inlined, nounwind, digest.clone()) }
        });
        if let Some(record) = record {
            if installed == SlotWord::of(&self.slots, id).version() && take.epoch == PATCH_EPOCH.load(Ordering::SeqCst) {
                self.defer_cache_record(record);
            }
        }
        Ok(at)
    }

    #[cfg(test)]
    pub(crate) fn install_pool_body(&mut self, id: u32, version: u32, code: &[u8], relocs: &[relax_backend::rir::RelocAt],
        map: &[(u32, u64)], inlined: &[u32], digest: &std::sync::Arc<crate::gate::CodeDigest>,
        verdict: relax_pool_wire::TierVerdict, cancel: &dyn relax_pool_wire::Cancel) -> Result<u64, String> {
        let take = TierTake::capture(self, id).ok_or("pool source changed")?;
        if take.version != version { return Err("stale pool version".into()); }
        self.install_pool_take(id, take, code, relocs, map, inlined, digest, verdict, cancel)
    }

    /// Owner-side install of a verified immutable build. The caller has
    /// validated the family, dependencies and profile lineage for this version.
    fn install_pool_take(&mut self, id: u32, take: TierTake, code: &[u8], relocs: &[relax_backend::rir::RelocAt],
        map: &[(u32, u64)], inlined: &[u32], digest: &std::sync::Arc<crate::gate::CodeDigest>,
        verdict: relax_pool_wire::TierVerdict, cancel: &dyn relax_pool_wire::Cancel) -> Result<u64, String> {
        if !self.immutable_dispatch() || id as usize >= self.fns.len() || self.fns[id as usize].version != take.version
            || cancel.cancelled() || inlined.iter().any(|&i| i as usize >= self.fns.len())
        {
            return Err("stale or cancelled pool build".into());
        }
        let origin = if verdict.rank.is_baseline_o3() { origin::O3_BASELINE } else { origin::FRESH };
        let kind = CodeKind::from_pool_tier(verdict, origin).ok_or("invalid pool verdict")?;
        let full = verdict.rank == relax_pool_wire::TierRank::O3Full;
        if self.pool_candidate(id, kind, full, false, verdict.capped, verdict.profile_gen) != Some(verdict) {
            return Err("ineligible or superseded pool build".into());
        }
        let _kind = code_as(kind);
        let at = self.install_candidate(id, Cow::Borrowed(code), relocs, map, 0,
            Publish::Pool { take, inlined, digest, verdict, cancel })?;
        if self.fns[id as usize].version == take.version { return Err("pool build refused".into()); }
        Ok(at)
    }

    #[track_caller]
    fn install_candidate(&mut self, id: u32, code: Cow<'_, [u8]>, relocs: &[relax_backend::rir::RelocAt], pc_map: &[(u32, u64)], gen: u32, publish: Publish<'_, '_>) -> Result<u64, String> {
        // a forwarder runs its lineage's newest code: a build of the slot's own body is an older
        // version of it and is dropped (a tier-up, a verdict's rebuild, a probe); only the next
        // forwarder or a rollback replaces it
        if self.forward_of(id).is_some() {
            return Ok(self.fns[id as usize].code);
        }
        // the code window is lean (code_lean): a slot that has code keeps it, the new build is
        // dropped as above (a live edit's installs are refused before they are built: reload.rs)
        if gen == 0 && self.fns[id as usize].is_compiled() && self.code_lean() {
            self.lean_refused.fetch_add(1, Ordering::Relaxed);
            return Ok(self.fns[id as usize].code);
        }
        self.install_code(id, code, relocs, pc_map, gen, publish)
    }

    #[track_caller]
    fn install_code(&mut self, id: u32, code: Cow<'_, [u8]>, relocs: &[relax_backend::rir::RelocAt], pc_map: &[(u32, u64)], gen: u32, mut publish: Publish<'_, '_>) -> Result<u64, String> {
        let t = if main_compile_log() { wall_ns() } else { 0 };
        let refs = match &mut publish {
            Publish::Body(Some(l)) => l.refs.take(),
            _ => None,
        }.unwrap_or_else(|| CodeRefs::of_relocs(self, relocs));
        if t != 0 { let e = wall_ns(); main_rec(|r| r.inst[0] += e - t); }
        self.install_code_refs(id, code, relocs, refs, pc_map, gen, publish)
    }

    /// install_code with what the code references (`refs`: its relocations name them, except a
    /// forwarder's jump, which holds its target's address). (Its caller is the install site
    /// realtime_installed names: `#[track_caller]` from Unit::install down.)
    #[track_caller]
    fn install_code_refs(&mut self, id: u32, mut bytes: Cow<'_, [u8]>, relocs: &[relax_backend::rir::RelocAt], refs: CodeRefs, pc_map: &[(u32, u64)], gen: u32, publish: Publish<'_, '_>) -> Result<u64, String> {
        let _cost_install = relax_codegen::fncost::phase(6);
        let take = match &publish { Publish::Pool { take, .. } => Some(*take), _ => None };
        let patched = match &publish { Publish::Patch { inlined, digest } => Some((*inlined, *digest)), _ => None };
        let staged = match &publish { Publish::Spec { inputs, digest, .. } => Some((*inputs, *digest)), _ => None };
        let (mut link, optimized, cancel) = match publish {
            Publish::Body(link) => (link, None, &relax_pool_wire::NeverCancel as &dyn relax_pool_wire::Cancel),
            Publish::Spec { .. } | Publish::Patch { .. } => (None, None, &relax_pool_wire::NeverCancel as &dyn relax_pool_wire::Cancel),
            Publish::Pool { inlined, digest, verdict, cancel, .. } => (None, Some((inlined, digest, verdict)), cancel),
        };
        let pool = self.immutable_dispatch();
        if pool { self.name_pool_slots([id])?; }
        let kind = code_as_now().unwrap_or_else(|| self.default_code_kind(id));
        let mut verdict = None;
        let mut promotion = false;
        let expected = if pool {
            if gen != 0 { crate::invalid::check_terminal(self)?; }
            let f = &self.fns[id as usize];
            if gen != 0 && (gen != self.patch_gen || gen <= f.patch_gen()) {
                return Err("stale pool patch generation".into());
            }
            if link.is_some() || crate::coverage::on()
                || relax_codegen::interp::blob::is_blob(&bytes) || f.version == u32::MAX
                || matches!(kind.origin, origin::IMAGE | origin::CACHE)
            {
                return Err(format!("unsupported pool body (origin {}, version {})", kind.origin, f.version as i32));
            }
            if let Some(c) = relocs.iter().find_map(|r| match r.target {
                relax_backend::rir::Reloc::Body(c) |
                relax_backend::rir::Reloc::Thunk(c) | relax_backend::rir::Reloc::Slot(c) | relax_backend::rir::Reloc::Call(c)
                    if c as usize >= self.fns.len() || !SlotWord::of(&self.slots, c).initialized() => Some(c),
                _ => None,
            }) {
                return Err(format!("pool body refers to slot {c}, which has no dispatch entry"));
            }
            let current = if gen == 0 { self.pool_incumbent(id) } else { None };
            if kind.tier == tier::O3 && take.is_none() && patched.is_none() && self.hydrate.pool_bridge().is_some() {
                return Err("missing pool tier snapshot".into());
            }
            // (probes make the body this process's alone, whatever its tier)
            let v = if f.is_instrumented(Ordering::Acquire) { None }
                else if let Some((inputs, _)) = staged {
                    self.pool_candidate_with_unverified(id, kind, aot_class::is_full(self, id), inputs.unverified, inputs.provisional, false, 0)
                } else { optimized.map(|o| o.2).or_else(|| self.pool_candidate(id, kind, aot_class::is_full(self, id), false, false, 0)) };
            if !pool_installs(v, current, kind) { return Err("ineligible or superseded pool tier".into()); }
            promotion = current.zip(v).is_some_and(|(old, new)| old.rank < new.rank);
            verdict = v;
            let slot = SlotWord::of(&self.slots, id);
            if !slot.initialized() { return Err("unlinked pool slot".into()); }
            let dispatch = slot.version();
            if take.is_some_and(|t| t.dispatch != Some(dispatch) || t.epoch != PATCH_EPOCH.load(Ordering::SeqCst)
                || t.version != f.version || f.patch_gen() != 0 || PATCH_OPEN.load(Ordering::SeqCst)) {
                return Err("stale pool promotion".into());
            }
            Some(dispatch)
        } else {
            None
        };
        // (SPCS: an alias that gets code of its own stops running its exemplar's)
        if !pool && self.fns[id as usize].alias_of().is_some() {
            self.detach_alias(id);
        }
        // (RELAX_MAIN_COMPILE_LOG: the install's parts)
        let tm = main_compile_log();
        let mut lt = if tm { wall_ns() } else { 0 };
        macro_rules! lap { ($i:expr) => { if tm { let e = wall_ns(); main_rec(|r| r.inst[$i] += e - lt); lt = e; } } }
        if link.is_none() {
            self.finish_link_walk();
        } else if link.as_ref().is_some_and(|l| l.turn.is_none()) {
            self.fold_linked_copies();
        }
        let timestamp = link.as_ref().and_then(|l| l.turn.as_deref()).map(|t| t.timestamp);
        // the slots its hot sites call through their body words, past their entry marks, are
        // reached with it (noted before it can run; the O3 install and the links note their own)
        if !self.aux && relocs.iter().any(|r| matches!(r.target, relax_backend::rir::Reloc::Body(_))) {
            crate::harness::reach::note(id, body_calls(relocs));
        }
        // makepad inspect: new code for an instrumented slot (a live patch, a verdict's rebuild,
        // a lazy recompile) replaces its counters and probes, and the first code of a slot whose
        // SPEC-V twin (or base) is instrumented runs the same fn: either way the instruments are
        // put into the new code on the owner afterwards
        let sibling = || match *self.fns[id as usize].key() {
            FnKey::Plain(b) => Some(b),
            FnKey::Inst(..) | FnKey::Closure(..) => self.plain_twin_of(id),
            _ => None,
        };
        crate::inspect::patches::replaced(self, id, sibling);
        // an interpreted function (its relocatable form) or, in no-codegen mode, a jump (a
        // foreign function's veneer): the slot takes the entry itself, nothing is written
        let code = bytes.as_ref();
        let interp = relax_codegen::interp::blob::is_blob(code);
        // the unwind trailer is kept beside the code, not in it
        let unwind = link.as_mut().and_then(|l| l.unwind.take()).unwrap_or_else(|| {
            if interp { SplitUnwindInfo::no_trailer(code.len()) } else { relax_backend::rir::split_unwind_info(code) }
        });
        let code = &code[..unwind.code_len];
        let twin = matches!(*self.fns[id as usize].key(), FnKey::Sandbox(_));
        let redirect = if interp || self.prog.session.options.no_codegen { Some(self.no_codegen_target(code, relocs, &self.fns[id as usize].name())?) } else { None };
        // (code is append-only: a replaced version stays mapped, twins' too; code that may be
        // invalidated -- a patch generation's, a module's -- has pages of its own: invalid.rs)
        let group = if redirect.is_none() { crate::invalid::group_of(self, id, gen, optimized.map(|o| o.0).or(patched.map(|p| p.0)).unwrap_or_default()) } else { None };
        let turn = link.as_ref().and_then(|l| l.turn.as_deref());
        // Only a checked worker hit in the warm walk can lend its text.
        // Aliases, twins, live edits and
        // coverage may all replace a target before a turn finishes.
        let f = &self.fns[id as usize];
        let defer = turn.is_some() && self.defer_link_edges && matches!(bytes, Cow::Borrowed(_))
            && link.as_ref().is_some_and(|l| l.tier1.is_some())
            && redirect.is_none() && group.is_none() && gen == 0 && !code.is_empty()
            && !f.is_compiled() && !f.is_borrowed() && !self.aliased_by.contains_key(&id)
            && !matches!(*f.key(), FnKey::Plain(_) | FnKey::Ctfe(_) | FnKey::Sandbox(_))
            && !self.prog.session.options.live && !crate::coverage::on();
        if !defer { flush_link_code(); }
        let mut spans = Vec::new();
        let at = match (redirect, group, turn, &mut bytes) {
            (None, group, _, buf) if pool => {
                let len = unwind.code_len;
                let at = match group {
                    Some(g) => crate::invalid::alloc(self, g, len as u64, code_start_align(),
                        |n, align| self.code_bump(WIN_GROUPS, n, align))?,
                    None => self.code_bump(WIN_CODE, len as u64, code_start_align()),
                };
                let extra = std::cell::RefCell::new(Vec::new());
                let code = &mut buf.to_mut()[..len];
                relax_backend::rir::link_with(code, at, relocs, &|r| self.env.reloc_value(r), &|kind, target, pc| {
                    let v = self.veneer(kind, target, pc)?;
                    extra.borrow_mut().push((v, x64::veneer(target).len()));
                    Some(v)
                })?;
                spans = extra.into_inner();
                // SAFETY: fresh private bump or group allocation, no target published.
                unsafe { os::mem::try_write_code(at, code) }.map_err(|e| e.to_string())?;
                spans.push((at, len));
                at
            }
            (Some(t), ..) => t,
            (None, None, Some(turn), buf) => self.emit_stored(&buf[..unwind.code_len], relocs, turn, defer)?,
            (None, None, None, Cow::Owned(buf)) => self.emit_linked_mut(&mut buf[..unwind.code_len], relocs)?,
            (None, group, _, buf) => self.emit_grouped(group, &buf[..unwind.code_len], relocs)?,
        };
        // All fallible placement is done. Register inlined copies and verdict
        // dependencies before publishing the entry to running threads.
        let linked_pc = if let Some(link) = link.as_mut() {
            if let Some(inl) = &link.tier1 {
                // SAFETY: this is the owner, before the slot's first publication.
                unsafe {
                    cached_tier1_inner(self, id, inl, &link.kept, false, link.turn.as_deref_mut(), note_inlined_copy);
                    twin_stored(self, id, true);
                }
            }
            link.installed = true;
            Some(std::mem::take(&mut link.pc_map))
        } else { None };
        let code = &bytes[..unwind.code_len];
        if !pool && gen > 0 { self.detach_all_aliases_of(id); }
        lap!(1);
        if redirect.is_none() && !self.fns[id as usize].is_compiled() {
            self.first_code.fetch_add(code.len() as u64, Ordering::Relaxed);
        }
        self.mark_interpreted(id, at);
        unsafe { realtime_installed(self, id, refs.as_ref(), std::panic::Location::caller()) };
        let linked_digest = link.as_mut().and_then(|l| l.digest.take());
        let linked_inlined = link.as_ref().and_then(|l| l.tier1.as_deref());
        if redirect.is_none() {
            // Only a direct build can borrow the slot's current lowering.
            let (slots, digest) = if let Some((inputs, digest)) = staged {
                (&*inputs.inlined, Some(digest.cloned()))
            } else if let Some((inlined, digest)) = patched {
                (inlined, Some(Some(digest.clone())))
            } else {
                let rir = self.fns[id as usize].meta().rir.as_ref().filter(|_| code_as_now().is_none_or(|k|
                    !matches!(k.origin, origin::CACHE | origin::IMAGE) && !matches!(k.tier, tier::O3 | tier::STUB)));
                (rir.map_or(&[][..], |r| r.aux().inl_slots.as_slice()), rir.map(|r| crate::gate::keeping().then(|| crate::gate::of_func(r))))
            };
            let mut inlined: Vec<_> = slots.iter().copied().map(Callee::from_slot).collect();
            if let Some((ids, _, _)) = optimized { inlined.extend(ids.iter().copied().map(Callee::from_slot)); }
            inlined.sort_unstable();
            inlined.dedup();
            inlined.retain(|s| s.as_slot() != Some(id));
            let digest = digest.map(|d| (d, crate::gate::DigestOrigin::Built));
            {
                let mut tables = self.code.write().unwrap_or_else(|e| e.into_inner());
                tables.install_body(at, code.len() as u32, id, unwind.host, unwind.part, kind, twin,
                    linked_inlined.or_else(|| (!inlined.is_empty()).then_some(inlined.as_slice())),
                    optimized.map(|o| (Some(o.1.clone()), if kind.tier == tier::O3 { crate::gate::DigestOrigin::O3 } else { crate::gate::DigestOrigin::Built })).or(linked_digest).or(digest), Some(refs), link.as_ref().and_then(|l| l.turn.as_ref())
                        .map_or_else(|| crate::clock::ms_since_start() as u32, |t| t.installed_ms));
            }
            if let Some(turn) = link.as_mut().and_then(|l| l.turn.as_deref_mut()) {
                turn.indexed.push((id, code.len() as u32, kind));
            } else {
                self.notify_code_indexed(id, code.len() as u32, kind);
            }
        } else {
            let mut tables = self.code.write().unwrap_or_else(|e| e.into_inner());
            tables.note_refs(at, refs);
            if let Some(inlined) = linked_inlined { tables.note_inlined(at, inlined); }
            if let Some((digest, origin)) = linked_digest { tables.note_digest(at, digest, origin); }
        }
        if let Some(expected) = expected {
            if let Some(v) = verdict {
                let mut groups = self.code_groups.lock().unwrap_or_else(|e| e.into_inner());
                crate::zone_alloc::kept_with(|| groups.pool_tiers.insert(at, v));
            }
            if let Some(g) = group {
                crate::invalid::note_install(self, g, id, at, code.len() as u32, self.fns[id as usize].version + 1);
            }
            let idle = verdict.is_some_and(|v| self.pool_loop_idle(v));
            let slot = SlotWord::of(&self.slots, id);
            // SAFETY: placed spans and all code tables are resident. The owner
            // holds the semantic version.
            unsafe {
                slot.commit_install(expected, at, &spans, cancel, || {
                    if let Some(v) = verdict {
                        self.set_pool_rank(id, Some(v.rank));
                        self.reset_pool_loop(id, idle);
                    }
                    if let Some(v) = verdict.filter(|v| v.profile_present || v.capped
                        || v.rank.is_baseline_o3() && !self.pool_counts(*v))
                    {
                        // It has no other tier to go to: no queued pick to resume.
                        let rec = tier_rec(&self.slots, id);
                        let next = if v.profile_present || v.capped { T_QUEUED } else { 0 };
                        (*rec.add(3)).store(next, Ordering::SeqCst);
                        (*rec.add(1)).store(at, Ordering::Release);
                    }
                })
            }.map_err(|e| format!("pool install: {e:?}"))?;
            if self.fns[id as usize].alias_of().is_some() { self.detach_alias_keep_word(id); }
            if gen > 0 { self.detach_all_aliases_of(id); }
        }
        lap!(2);
        if redirect.is_none() {
            code_growth(if twin { GROW_MODULE } else if gen > 0 { GROW_PATCH } else { GROW_FIRST }, code.len());
        }
        let f = &mut self.fns[id as usize];
        if f.is_compiled() {
            let old_map = std::mem::take(&mut f.meta_mut().pc_map);
            let row = (f.code, f.code_len, old_map, f.patch_gen());
            crate::zone_alloc::slots_with(|| {
                let history = f.meta_mut().history.get_or_insert_with(Default::default);
                history.prev.push(row);
            });
        } else if gen > 0 {
            // a patch group's first code for a slot: rolling it back restores the lazy stub
            // (length 0 marks it), so the slot builds again from the restored source
            let code = f.code;
            crate::zone_alloc::slots_with(|| f.meta_mut().history.get_or_insert_with(Default::default).prev.push((code, 0, PcMap::default(), 0)));
        }
        f.code = at;
        f.code_len = code.len() as u32;
        f.meta_mut().pc_map = linked_pc.unwrap_or_else(|| PcMap::new(pc_map));
        lap!(3);
        if code_as_now().is_none_or(|k| k.tier != tier::STUB) {
            if let Some(now) = timestamp { self.note_first_code_at(id, now); } else { self.note_first_code(id); }
        }
        crate::inspect::patches::code_installed(self, id);
        lap!(4);
        let f = &mut self.fns[id as usize];
        let first = !f.is_compiled();
        f.set_compiled(true);
        f.version += 1;
        if promotion { jit_obs().inc_tier_promotions(1); }
        if let Some(g) = group.filter(|_| !pool) {
            crate::invalid::note_install(self, g, id, at, code.len() as u32, self.fns[id as usize].version);
        }
        let f = &mut self.fns[id as usize];
        if gen > 0 {
            f.meta_mut().patch_gen = gen;
            crate::zone_alloc::kept_with(|| self.patch_log.push((id, gen)));
        }
        // borrowck lane: a fn instance's first code, and every live-patched version of it, is checked
        // lazily in the background (D3: a patch is never refused synchronously unless --check-first;
        // its verdict arrives as a Gandalf event, at the front of the queue: RANK_EDIT, ahead of hot
        // code's checks too).
        if first || gen > 0 {
            if let Some(turn) = link.as_mut().and_then(|l| l.turn.as_deref_mut()).filter(|_| gen == 0) {
                if let Some(ids) = &mut turn.borrowck {
                    if let Some(owner) = self.admitted_borrowck_owner(id) { ids.push(owner); }
                }
            } else if crate::borrowck::lazy::gandalf_enabled(&self.prog.session.options) {
                self.note_first_borrowck(id, (gen > 0).then_some(crate::borrowck::lazy::RANK_EDIT));
            }
        }
        lap!(5);
        // (SPEC-V: a slot that ran its twin's code runs its own now)
        if self.fns[id as usize].take_borrowed() {
            SPECV_BORROWS_OWN.fetch_add(1, Ordering::Relaxed);
        }
        if !defer || !queue_link_word(self, id, at) {
            if !pool { SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst); }
            // SPCS: the exemplar's aliases follow its new code. A live edit
            // has detached aliases before installing their own code.
            self.propagate_aliases(id, at);
            // SPEC-V: a base borrowing this twin follows it.
            if matches!(*self.fns[id as usize].key(), FnKey::Plain(_)) {
                self.follow_twin(id);
            }
        }
        if TWINS_RAN.load(Ordering::Relaxed) > 0
            && code_as_now().is_none_or(|k| k.tier != tier::STUB && k.origin != origin::CACHE) {
            self.borrow_callees(relocs.iter().filter_map(|r| match r.target { relax_backend::rir::Reloc::Call(c) | relax_backend::rir::Reloc::Body(c) => Some(c), _ => None }));
        }
        self.stats.code_bytes += code.len() as u64;
        if let Some(turn) = link.and_then(|l| l.turn.as_deref_mut()) {
            if let Some(census) = &mut turn.census { census.installed.push(id); }
        } else {
            self.exec_event(id, "install");
        }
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
        use crate::borrowck::lazy;
        let group = self.fns[id as usize].patch_gen();
        let Some(owner) = self.admitted_borrowck_owner(id) else { return };
        let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
        let note = self.borrowck_note(owner, epoch, rank);
        self.publish_owner_verdicts();
        let options = &self.prog.session.options;
        let src: std::sync::Arc<dyn lazy::FrontSource> = std::sync::Arc::new(BorrowckFront(self.front.clone()));
        if borrowck_discovery() { lazy::note_program(options, &src, epoch); }
        // A live patch's check is wanted until its group is settled.
        if note.rank == Some(lazy::RANK_EDIT) && group > 0 && !self.verdict_clean(owner) {
            lazy::want(&src, note.def, note.args.clone(), group);
        }
        lazy::note_compiled(options, &src, note);
    }

    fn note_linked_borrowck(&mut self, owners: &[u32]) {
        use crate::borrowck::lazy;
        if owners.is_empty() { return; }
        let epoch = self.tcx.collect_epoch.load(Ordering::SeqCst);
        let notes = owners.iter().map(|&id| self.borrowck_note(id, epoch, None)).collect();
        self.publish_owner_verdicts();
        let src: std::sync::Arc<dyn lazy::FrontSource> = std::sync::Arc::new(BorrowckFront(self.front.clone()));
        lazy::note_compiled_batch(&self.prog.session.options, &src, borrowck_discovery(), notes);
    }

    fn admitted_borrowck_owner(&self, id: u32) -> Option<u32> {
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
        let owner = self.borrowck_owner_slot(id)?;
        let FnKey::Inst(d, _) = self.fns[owner as usize].key() else { return None };
        crate::borrowck::event::admit(&self.prog, self.prog.def(*d).krate).then_some(owner)
    }

    fn borrowck_note(&mut self, id: u32, epoch: u64, rank: Option<u32>) -> crate::borrowck::lazy::NoteFn {
        let FnKey::Inst(d, a) = self.fns[id as usize].key() else { unreachable!() };
        let (d, args) = (*d, a.clone());
        // a clean verdict for this body is in the disk cache: checked once ever
        let mut c = self.cache.take();
        let key = c.as_mut().and_then(|c| c.borrowck_key(self, id));
        let cached = match (&c, key) {
            (Some(c), Some(k)) => c.borrowck_stored(k),
            _ => None,
        };
        // a body of a crate edited in this session is checked ahead of the startup's other checks
        let edited = crate::reload::edited_crates().contains(&self.prog.def(d).krate);
        let rank = if edited { Some(rank.map_or(crate::borrowck::lazy::RANK_EDITED, |r| r.min(crate::borrowck::lazy::RANK_EDITED))) } else { rank };
        self.cache = c;
        trace_stored_verdict(&self.prog, d, "instance", cached.as_ref());
        crate::borrowck::lazy::NoteFn { def: d, args, cache_key: key, epoch, rank, cached }
    }

    /// The slot whose body the borrow checker checks for slot `id`'s code: a closure's parent, a
    /// twin's base (constant-evaluation or unverified-mode), up the chain. None: a slot out of range.
    pub(crate) fn borrowck_owner_slot(&self, mut id: u32) -> Option<u32> {
        while let FnKey::Closure(_, _, parent) | FnKey::Ctfe(parent) | FnKey::Plain(parent) = *self.fns[id as usize].key() {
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
        let FnKey::Inst(d, a) = self.fns[id as usize].key() else { return None };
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
        match self.fns[id as usize].key() {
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
        let id = match *self.fns[id as usize].key() { FnKey::Plain(b) if (b as usize) < self.fns.len() => b, _ => id };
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
        match self.fns[id as usize].key() {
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
        match self.fns[id as usize].key() {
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
        match *self.fns[id as usize].key() {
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
        if self.front.slot_keys.plain(target) == Some(false) { return target; }
        let FnKey::Plain(base) = *self.fns[target as usize].key() else { return target };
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
        if matches!(self.verdict_state(base), Verdict::Failed(_)) || self.fns[base as usize].meta().build_err.is_some() { return Some(TwinKept::BaseFailed); }
        if !self.fns[base as usize].is_compiled() && !stored(base) { return Some(TwinKept::BaseNoCode); }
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
        if matches!(*self.fns[caller as usize].key(), FnKey::Plain(_)) { return Some(TwinKept::CallerTwin); }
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
        if !f.is_compiled() {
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
        while let FnKey::Closure(_, _, p) = *self.fns[k as usize].key() {
            if self.kept_old.contains_key(&k) || self.forward_of(k).is_some() {
                return true;
            }
            k = p;
        }
        false
    }

    pub(crate) fn o3_allowed(&self, id: u32) -> bool {
        if matches!(*self.fns[id as usize].key(), FnKey::Ctfe(_)) { return false; }
        // (a forwarder's own body is an older version: it gets no code of its own; a superseded
        // closure's text is no longer the program's)
        if self.forward_of(id).is_some() || self.superseded(id) { return false; }
        if self.refresh_verified(id) { return true; }
        let body = match *self.fns[id as usize].key() { FnKey::Plain(b) => b, _ => id };
        // a body the borrow checker rejected never reaches O3 (its first-run code included: the
        // optimiser would trust values that rejected code may have made)
        if matches!(self.verdict_state(body), Verdict::Failed(_)) { return false; }
        crate::reload::observations_verified()
            && (self.fns[id as usize].patch_gen() == 0 && self.fns[body as usize].patch_gen() == 0 || self.verdict_clean(body))
    }

    /// SPEC-V: whether slot `id`'s code is verified. A flagged slot whose verdict has become clean
    /// is cleared here (the flag is only ever raised by a build that lacked the verdict).
    pub(crate) fn refresh_verified(&self, id: u32) -> bool {
        let f = &self.fns[id as usize];
        if !f.is_unverified(Ordering::Relaxed) { return true; }
        if !self.verdict_clean(id) { return false; }
        // (the swap makes exactly one clearer: a slot cleared here outside sweep_verdicts is handed
        // to its next sweep, which runs what waits for the verdict -- the O3 builds that left it out
        // (UNVERIFIED_LEFT), awaited twin callers, its own unverified O3 code. Before, a clear here
        // (o3_allowed, o2_begin, a RIR upgrade) hid the slot from the sweep, which looks at
        // flagged slots only: those waits never ran. Fractal's escape<Pair<F64x2>> kept 11 SIMD
        // wrappers as calls for the whole run in 1 of ~10 launches: 23-51 s per frame for 0.7)
        if f.swap_unverified(false, Ordering::Relaxed) && !IN_SWEEP.with(|c| c.get()) {
            note_verified(self, id);
        }
        true
    }

    /// Publishes an image body after the batch installed its trailers, refs and digest.
    #[cfg(test)]
    pub(super) fn publish_prelinked_at(&mut self, id: u32, at: u64, len: u32, pc_map: PcMap, now_unix_ns: u64) {
        let flags = PublishFlags::of(self);
        self.publish_prelinked_at_fast(id, at, len, pc_map, now_unix_ns, flags);
    }

    /// `publish_prelinked_at` for the startup image's batch: `flags` are read once for it.
    pub(super) fn publish_prelinked_at_fast(&mut self, id: u32, at: u64, len: u32, pc_map: PcMap, now_unix_ns: u64, flags: PublishFlags) {
        assert!(!self.immutable_dispatch(), "legacy prelink cannot publish a pool body");
        let f = &mut self.fns[id as usize];
        f.code = at;
        f.code_len = len;
        f.meta_mut().pc_map = pc_map.into_slots();
        f.set_compiled(true);
        f.version += 1;
        self.note_first_code_prelink(id, now_unix_ns);
        crate::inspect::patches::code_installed(self, id);
        if self.fns[id as usize].take_borrowed() {
            SPECV_BORROWS_OWN.fetch_add(1, Ordering::Relaxed);
        }
        SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst);
        if !self.aliased_by.is_empty() { self.propagate_aliases(id, at); }
        if matches!(*self.fns[id as usize].key(), FnKey::Plain(_)) {
            self.follow_twin(id);
        }
        self.stats.code_bytes += len as u64;
        if flags.census { self.exec_event(id, "install"); }
        if flags.profile { self.exec_note(id, crate::exec_profile::AHEAD); }
    }

    fn set_pool_rank(&self, id: u32, rank: Option<relax_pool_wire::TierRank>) {
        use relax_pool_wire::TierRank;
        let f = &self.fns[id as usize];
        f.set_base_code(rank == Some(TierRank::InternalBase), Ordering::Relaxed);
        f.set_o3(rank == Some(TierRank::O3Pgo), Ordering::Release);
        f.set_o3_baseline(rank.is_some_and(TierRank::is_baseline_o3), Ordering::Release);
    }

    /// The restored body's tier, from its own certificate.
    fn restore_pool_tier(&mut self, id: u32) {
        let verdict = self.pool_verdict(id);
        self.set_pool_rank(id, verdict.map(|v| v.rank));
        if let Some(v) = verdict {
            self.reset_pool_loop(id, self.pool_loop_idle(v));
            self.fns[id as usize].set_unverified(!v.verified, Ordering::Release);
            if v.profile_present || v.capped {
                // SAFETY: reset_retired_counter has installed the restored address in this owner's tier record.
                unsafe { (*tier_rec(&self.slots, id).add(3)).store(T_QUEUED, Ordering::Release); }
            } else if self.pool_counts(v) {
                self.arm_pool_counters([(id, self.fns[id as usize].code)]);
            }
        }
    }

    /// makepad inspect: slot `id` gets back the code it ran before its install of generation
    /// `first` (the installs since then are popped off its saved versions).
    pub fn restore_before(&mut self, id: u32, first: u32) {
        let mut changed = false;
        // the code it replaces stays findable by pc (a thread may still be in it)
        {
            let f = &mut self.fns[id as usize];
            if f.patch_gen() >= first && f.patch_gen() > 0 && f.code_len > 0 {
                let row = (f.code, f.code_len, crate::zone_alloc::slots_with(|| f.meta().pc_map.clone()), f.patch_gen());
                crate::zone_alloc::slots_with(|| f.meta_mut().history.get_or_insert_with(Default::default).retired.push(row));
            }
        }
        loop {
            let f = &mut self.fns[id as usize];
            if f.patch_gen() < first || f.patch_gen() == 0 {
                break;
            }
            let Some(prev) = f.meta_mut().history.as_mut().and_then(|h| h.prev.pop()) else { break };
            f.code = prev.0;
            f.code_len = prev.1;
            f.meta_mut().pc_map = prev.2;
            f.meta_mut().patch_gen = prev.3;
            if prev.1 == 0 {
                f.set_compiled(false);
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
                if f.is_compiled() {
                    realtime_seen(id, true);
                    self.propagate_aliases(id, at);
                } else {
                    self.detach_all_aliases_of(id);
                }
            } else {
                self.stub_if_invalidated(id);
            }
            if self.immutable_dispatch() {
                self.reset_retired_counter(id);
                self.restore_pool_tier(id);
            }
            if matches!(*self.fns[id as usize].key(), FnKey::Plain(_)) {
                self.follow_twin(id);
            }
        }
    }

    /// Slot `id`'s tier record goes back to idle for its code as it is now.
    pub(crate) fn reset_retired_counter(&mut self, id: u32) {
        if self.tier1.is_some() {
            let rec = tier_rec(&self.slots, id);
            // SAFETY: the owner holds the slot and its resident tier record.
            let was = unsafe {
                let was = (*rec.add(3)).swap(0, Ordering::SeqCst);
                (*rec.add(1)).store(self.fns[id as usize].code, Ordering::SeqCst);
                was
            };
            if was != 0 { bail_done(self as *mut Unit, id); }
        }
    }

    /// Slot `id` runs O3 code: its calls are not counted.
    fn retire_counter(&mut self, id: u32) {
        self.reset_retired_counter(id);
        if self.tier1.is_some() {
            // SAFETY: the owner holds the slot and its resident tier record.
            unsafe { (*tier_rec(&self.slots, id).add(3)).store(T_QUEUED, Ordering::SeqCst); }
        }
    }

    /// Rolls back every slot installed by patch group `gen`. Their cached RIR is dropped,
    /// so later inlining recompiles them from source (the agent's next edit).
    pub fn rollback_gen(&mut self, gen: u32) -> Vec<u32> {
        if crate::invalid::check_terminal(self).is_err() { return Vec::new(); }
        let pool = self.immutable_dispatch();
        let mut out = Vec::new();
        for id in 0..self.fns.len() {
            if self.fns[id].patch_gen() != gen || gen == 0 {
                continue;
            }
            let f = &mut self.fns[id];
            if pool {
                // A patched body may have been promoted several times. None
                // of that generation's bodies can be a rollback target.
                if let Some(h) = &mut f.meta_mut().history {
                    while h.prev.last().is_some_and(|p| p.3 == gen) { h.prev.pop(); }
                }
            }
            let prev = match f.meta_mut().history.as_mut().and_then(|h| h.prev.pop()) {
                Some(p) => p,
                None => continue,
            };
            f.code = prev.0;
            f.code_len = prev.1;
            f.meta_mut().pc_map = prev.2;
            f.meta_mut().patch_gen = prev.3;
            f.meta_mut().rir = None;
            f.set_o3_baseline(false, Ordering::Relaxed);
            // (a version a layout patch invalidated never runs again: built anew)
            let live = crate::stale::lookup(prev.0).is_none();
            let o3 = !pool && live && prev.1 > 0 && self.code.read().unwrap_or_else(|e| e.into_inner()).kind_of(prev.0).tier == tier::O3;
            f.set_o3(o3, Ordering::Relaxed);
            // SPEC-V: the previous code is what ran before the group (its own status is rebuilt with it)
            f.set_unverified(false, Ordering::Relaxed);
            f.version += 1;
            if prev.1 == 0 {
                f.set_compiled(false);
            }
            if live {
                SlotWord::of(&self.slots, id as u32).store(prev.0, Ordering::SeqCst);
                if f.is_compiled() {
                    realtime_seen(id as u32, true);
                    self.propagate_aliases(id as u32, prev.0);
                } else {
                    self.detach_all_aliases_of(id as u32);
                }
            } else {
                self.stub_if_invalidated(id as u32);
            }
            if o3 { self.retire_counter(id as u32) } else { self.reset_retired_counter(id as u32) }
            if matches!(*self.fns[id].key(), FnKey::Plain(_)) {
                self.follow_twin(id as u32);
            }
            self.devirt_unverified.remove(&(id as u32));
            if pool { self.restore_pool_tier(id as u32); }
            crate::inspect::patches::replaced(self, id as u32, || None);
            out.push(id as u32);
        }
        if pool && gen != 0 {
            crate::invalid::invalidate(self, |g| g.gen() == gen, gen, "invalidated code", None, "patch rolled back");
        }
        out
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
pub(super) unsafe fn cached_tier1(up: *mut Unit, id: u32, inlined: &[Callee], kept: &[u32]) {
    cached_tier1_inner(up, id, inlined, kept, false, None, note_inlined_copy);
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

impl Unit {
    // A caller of a twin observes its base's verdict. The receiver reconstructs
    // this same dependency for a provisional image and a final PGO entry.
    pub(super) fn record_unverified_inlines(&self, id: u32, inlined: &[u32]) {
        let unit = self as *const Unit as usize;
        let mut a = UNVERIFIED_IN.lock().unwrap_or_else(|e| e.into_inner());
        a.retain(|&(k, _, r)| k != unit || r != id);
        crate::zone_alloc::kept_with(|| for &c in inlined {
            let base = match *self.fns[c as usize].key() { FnKey::Plain(b) => b, _ => c };
            a.push((unit, base, id));
        });
    }

    pub(crate) fn restore_linked_twin_inputs<T: Copy + Into<Callee>>(&mut self, id: u32, inlined: &[T]) {
        if matches!(*self.fns[id as usize].key(), FnKey::Plain(_)) {
            let slots: Vec<_> = inlined.iter().map(|&c| c.into().as_slot().expect("twin verdict input")).collect();
            self.restore_twin_inputs(id, &slots);
        }
    }

    pub(crate) fn restore_twin_inputs(&mut self, id: u32, inlined: &[u32]) {
        let f = &self.fns[id as usize];
        if !matches!(*f.key(), FnKey::Plain(_)) { return; }
        if !f.swap_unverified(true, Ordering::Relaxed) { note_unverified(self, id); }
        let pending: Vec<_> = inlined.iter().copied().filter(|&c| c != id
            && (matches!(*self.fns[c as usize].key(), FnKey::Plain(_)) || self.verdict_owner(c).is_some())
            && !self.verdict_clean(c)).collect();
        // An inlined body may never acquire a standalone entry. Mark that
        // dependency for the verdict sweep even before its first install.
        for &c in &pending {
            let b = match *self.fns[c as usize].key() { FnKey::Plain(b) => b, _ => c };
            let callee = &self.fns[b as usize];
            if !callee.is_compiled() && !self.verdict_clean(b) && !callee.swap_unverified(true, Ordering::Relaxed) {
                note_unverified(self, b);
            }
        }
        self.record_unverified_inlines(id, &pending);
        if pending.iter().any(|&c| matches!(self.verdict_state(c), Verdict::Failed(_))) {
            self.retier_fix(id);
        }
    }
}

pub(super) unsafe fn cached_tier1_with_copy(
    up: *mut Unit, id: u32, inlined: &[u32], kept: &[u32], from_image: bool, note_copy: impl FnMut(&mut Unit, u32, u32),
) {
    cached_tier1_inner(up, id, inlined, kept, from_image, None, note_copy);
}

unsafe fn cached_tier1_inner<T: Copy + Into<Callee>>(
    up: *mut Unit, id: u32, inlined: &[T], kept: &[u32], from_image: bool,
    mut turn: Option<&mut LinkTurn>, mut note_copy: impl FnMut(&mut Unit, u32, u32),
) {
    let u = &mut *up;
    let defer = turn.is_some() && u.defer_link_edges;
    if !defer { u.fold_linked_copies(); }
    u.fns[id as usize].set_o3(true, Ordering::Relaxed);
    let mut wait = Vec::new();
    let mut again = false;
    for &c in kept {
        if c == id || c as usize >= u.fns.len() {
            continue;
        }
        let c_o3 = u.fns[c as usize].is_o3(Ordering::Relaxed);
        match u.verdict_state(c) {
            Verdict::Failed(_) => continue,
            Verdict::Pending if u.verdict_owner(c).is_some() && !callee_stored_clean(u, c) => wait.push(c),
            _ if c_o3 => {
                if !from_image && !u.cache.as_ref().is_some_and(|cache| cache.is_linked(c)) { again = true; }
                continue;
            }
            _ if defer => {
                crate::zone_alloc::kept_with(|| u.linked_kept.push((c, id)));
                continue;
            }
            _ => {}
        }
        // (a callee waiting for its verdict too: one verified before its first build is never
        // swept, its O3 build is)
        crate::zone_alloc::kept_with(|| {
            let v = u.kept_users.entry(c).or_default();
            if let Some(turn) = turn.as_deref_mut() {
                if v.last() != Some(&id) {
                    if !v.is_empty() { turn.kept.push(c); }
                    v.push(id);
                }
            } else if !v.contains(&id) { v.push(id); }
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
    // gives the caller no new information about the callee. During a walk
    // we consume only eager users here. The fold discards deferred users
    // of slots that have linked in the meantime.
    if let Some(mut users) = u.kept_users.remove(&id).filter(|_| !from_image) {
        // A callee can itself link before the end of the turn.
        if turn.is_some() { users.sort_unstable(); users.dedup(); }
        for t in users {
            if t != id && !u.cache.as_ref().is_some_and(|cache| cache.is_linked(t)) {
                u.retier(t);
            }
        }
    }
    if again {
        u.retier(id);
    }
    u.restore_linked_twin_inputs(id, inlined);
    if u.tier1.is_some() {
        let rec = tier_rec(&u.slots, id);
        (*rec.add(3)).store(T_QUEUED, Ordering::Release);
    }
    if let Some(turn) = turn {
        if let Some(census) = &mut turn.census { census.inlined.extend(inlined.iter().map(|&c| c.into())); }
        LinkTurn::note_inlined(Some(turn), u, id, inlined);
    } else {
        let _slots = crate::zone_alloc::slots();
        for &c in inlined {
            let c = u.resolve_callee(c.into());
            if let Some(slot) = c.as_slot() {
                u.exec_event(slot, "inline");
                if slot != id { note_copy(u, slot, id); }
            } else {
                u.defer_copy(c, id);
            }
        }
    }
    u.stats.tier1_cached += 1;
}

/// The callable body of an installed slot. A damaged alias must re-enter the build
/// path: handing its own lazy stub back to that stub would loop forever.
fn installed_target(u: &mut Unit, id: u32) -> Option<u64> {
    let f = &u.fns[id as usize];
    if !f.is_compiled() { return None; }
    if f.alias_of().is_none() { return Some(f.code); }
    let word = SlotWord::of(&u.slots, id).load(Ordering::SeqCst);
    if word != 0 && word != u.slots.stub(id) { return Some(word); }
    debug_assert!(false, "alias #{id} word is stub/null");
    u.detach_alias(id);
    None
}

/// Code that needs no compile (on the owner thread): already compiled, linked ahead from the disk
/// cache, found in the disk cache, or built ahead by a speculative worker. None: compile it.
pub(super) unsafe fn ready_code_locked(up: *mut Unit, id: u32) -> Option<u64> {
    // A row can run an initializer which links a callee in the same walk.
    // Demand may return an already compiled body by address, past its word.
    flush_link_code();
    let mut turn = (*up).defer_link_edges.then(|| LinkTurn::new(up));
    ready_code_checked(up, id, None, turn.as_mut())
}

pub(super) unsafe fn ready_code_checked(up: *mut Unit, id: u32, checked: Option<crate::cache::CheckedLink<'_, '_>>, mut turn: Option<&mut LinkTurn>) -> Option<u64> {
    match ready_slot(up, id, checked, turn.as_deref_mut()) {
        Ready::Code(at) => Some(at),
        Ready::Alias(p, deps) => cached_alias(up, id, p, deps, turn),
        Ready::Miss => None,
    }
}

enum Ready {
    Code(u64),
    Alias(u32, Box<[u32]>),
    Miss,
}

#[derive(Default)]
struct LinkCensus {
    installed: Vec<u32>,
    inlined: Vec<Callee>,
}

// Owner-local so a nested demand or initializer can drain the prefix without
// borrowing the enclosing turn or Unit. Only first installs without aliases
// or twin followers enter this queue. They publish just their own body word.
struct LinkWrites {
    slots: *const relax_backend::rir::SlotTable,
    lo: u64,
    hi: u64,
    targets: Vec<(u32, u64)>,
}

thread_local! {
    static LINK_WRITES: std::cell::RefCell<Option<LinkWrites>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn link_code_flushed() -> bool {
    LINK_WRITES.try_with(|w| w.borrow().is_none()).unwrap_or(true)
}

pub(crate) fn flush_link_code() {
    let Ok(Some(w)) = LINK_WRITES.try_with(|w| {
        if w.borrow().is_none() { None } else { w.take() }
    }) else { return };
    // SAFETY: wrote_body only joins consecutive committed RX regions, with
    // their alignment padding. The owner's LinkTurn keeps the boxed table
    // alive until this drain, including on early return and unwind.
    let slots = unsafe {
        os::mem::flush_code(w.lo, (w.hi - w.lo) as usize);
        &*w.slots
    };
    for (id, at) in w.targets {
        SlotWord::of(slots, id).store(at, Ordering::SeqCst);
    }
}

fn queue_link_word(u: &Unit, id: u32, at: u64) -> bool {
    LINK_WRITES.with(|cell| {
        let mut current = cell.borrow_mut();
        let Some(w) = current.as_mut() else { return false };
        // A reentrant drain while installing metadata already made this
        // body coherent, so it may now publish on the ordinary path.
        if !std::ptr::eq(w.slots, &*u.slots) || !(w.lo..w.hi).contains(&at) { return false; }
        w.targets.push((id, at));
        true
    })
}

/// One owner request. Recursive links and ordinary demand installs keep their own
/// publication path. Settle the reverse edges even if the request unwinds.
pub(crate) struct LinkTurn {
    up: *mut Unit,
    pub(super) far: FarBranches,
    timestamp: u64,
    installed_ms: u32,
    copies: PrelinkCopyBatch,
    kept: Vec<u32>,
    census: Option<LinkCensus>,
    borrowck: Option<Vec<u32>>,
    indexed: Vec<(u32, u32, CodeKind)>,
}

impl LinkTurn {
    /// SAFETY: the owner must drop this turn before releasing the unit,
    /// its slot table or its code reservation.
    pub(crate) unsafe fn new(up: *mut Unit) -> Self {
        let u = &*up;
        Self { up, timestamp: Unit::first_code_timestamp(), installed_ms: crate::clock::ms_since_start() as u32,
            copies: PrelinkCopyBatch::for_turn(),
            far: FarBranches::default(), kept: Vec::new(), indexed: Vec::new(), census: relax_codegen::exec_census::active().then(LinkCensus::default),
            borrowck: crate::borrowck::lazy::gandalf_enabled(&u.prog.session.options).then(Vec::new) }
    }

    /// SAFETY: the body occupies a fresh committed bump interval in this
    /// unit. Its next aligned boundary may skip only the bump's padding.
    pub(super) unsafe fn wrote_body(&self, u: &Unit, at: u64, len: usize, align: u64) {
        assert!(std::ptr::eq(self.up, u));
        LINK_WRITES.with(|cell| {
            if cell.borrow().as_ref().is_some_and(|w|
                !std::ptr::eq(w.slots, &*u.slots) || w.hi.next_multiple_of(align) != at) {
                flush_link_code();
            }
            let mut current = cell.borrow_mut();
            let w = current.get_or_insert_with(|| LinkWrites {
                slots: &*u.slots, lo: at, hi: at, targets: Vec::new(),
            });
            w.hi = at + len as u64;
        });
    }

    // A worker miss or a singleton can link without a CheckedLink. Its
    // non-O3 row still belongs to the walk even without the worker's turn.
    pub(crate) fn note_inlined<T: Copy + Into<Callee>>(mut turn: Option<&mut Self>, u: &mut Unit, host: u32, inlined: &[T]) {
        if inlined.is_empty() { return; }
        let _slots = crate::zone_alloc::slots();
        for &c in inlined {
            let c = c.into();
            if u.defer_link_edges || c.as_ident().is_some() {
                if c.as_slot().is_none_or(|s| (s as usize) < u.fns.len()) { u.defer_copy(c, host); }
                continue;
            }
            let Some(c) = c.as_slot() else { continue };
            if c == host || c as usize >= u.fns.len() { continue; }
            if let Some(t) = turn.as_deref_mut() { t.copies.note_inlined_copy(u, c, host); }
            else { note_inlined_copy(u, c, host); }
        }
    }
}

impl Drop for LinkTurn {
    fn drop(&mut self) {
        flush_link_code();
        // SAFETY: scoped to the owner request by LinkTurn::new.
        let u = unsafe { &mut *self.up };
        crate::zone_alloc::slots_with(|| self.copies.finish(u));
        self.kept.sort_unstable();
        self.kept.dedup();
        for c in &self.kept {
            if let Some(users) = u.kept_users.get_mut(c) {
                users.sort_unstable();
                users.dedup();
            }
        }
        u.notify_linked_code(&self.indexed);
        if let Some(owners) = &self.borrowck { u.note_linked_borrowck(owners); }
        if let Some(census) = &mut self.census {
            census.inlined.sort_unstable();
            census.inlined.dedup();
            for &c in &census.inlined {
                if let Some(id) = u.materialize_callee(c) { u.exec_event(id, "inline"); }
            }
            for &id in &census.installed { u.exec_event(id, "install"); }
        }
    }
}

/// Keep lookup metadata local while the install may still reject this body.
/// A compile-error stub or parked slot also returns an address to the caller.
#[derive(Default)]
struct CacheTier<'a> {
    turn: Option<&'a mut LinkTurn>,
    refs: Option<CodeRefs>,
    unwind: Option<SplitUnwindInfo>,
    pc_map: PcMap,
    tier1: Option<Vec<Callee>>,
    digest: Option<(Option<std::sync::Arc<crate::gate::CodeDigest>>, crate::gate::DigestOrigin)>,
    kept: Vec<u32>,
    o2: bool,
    installed: bool,
}

/// Non-deferred speculative hits already registered their tier at link time.
/// Move their maps into the same placement step as a direct cache hit.
pub(super) unsafe fn install_spec(up: *mut Unit, id: u32, code: Vec<u8>, map: SpecMap,
    relocs: Vec<relax_backend::rir::RelocAt>, digest: Option<std::sync::Arc<crate::gate::CodeDigest>>, recorded: Option<bool>) -> u64 {
    let at = match map {
        SpecMap::Fresh { rows, used_features, inputs } => {
            let publish = recorded.map_or(Publish::Body(None), |baseline| Publish::Spec { baseline, inputs: &inputs, digest: digest.as_ref() });
            return install_compiled_inner(up, id, code.into(), rows, relocs.into(), Some(used_features), None, publish);
        }
        SpecMap::Linked(pc_map) => {
            let mut link = CacheTier { pc_map, ..Default::default() };
            let at = install_compiled_inner(up, id, code.into(), Vec::new(), relocs.into(), None, None, Publish::Body(Some(&mut link)));
            if !link.installed { return at; }
            at
        }
    };
    note_linked_digest(up, id, digest);
    at
}

/// Inspect just this slot. An alias leaves resolving the exemplar to the caller.
unsafe fn ready_slot(up: *mut Unit, id: u32, checked: Option<crate::cache::CheckedLink<'_, '_>>, mut turn: Option<&mut LinkTurn>) -> Ready {
    // a link may run a static's initializer (and, verifying the cache, a front): never in a
    // publish; a background thread links in a take (publish_or_bail), which bails on them
    owner::forbid_in_strict_publish("a warm-cache link", id);
    let u = &mut *up;
    if let Some(target) = installed_target(u, id) {
        main_how(0);
        return Ready::Code(target);
    }
    SPEC_UNIT.store(up, Ordering::Release);
    // linked from the disk cache ahead by a speculative worker: install it as it is
    if u.fns[id as usize].meta().spec.as_ref().is_some_and(|s| !s.record) && !matches!(u.cache.as_ref().map(|c| c.mode), Some(crate::cache::Mode::Verify)) {
        if let Some(spec) = u.fns[id as usize].meta_mut().spec.take() {
            let SpecCode { code, map, relocs, digest, .. } = *spec;
            u.reload_specs.remove(&id);
            u.fns[id as usize].meta_mut().spec_state = 2;
            main_how(1);
            return Ready::Code(install_spec(up, id, code, map, relocs, digest, None));
        }
    }
    // the disk cache (cache.rs): linked code from an earlier run, no front end or back end. A cold
    // start's cache opened with no code store: the lookup could only miss, and it computes the
    // slot's cache key on the main thread's path; the key is made when the entry is recorded
    // (the program's store: a macro world's unit has its own)
    let cached = if CODE_CACHE_EMPTY.load(Ordering::Relaxed) && startup_phase() && !u.aux { None } else {
        let checked = checked.map(|row| match turn.as_deref_mut() {
            Some(t) => row.with_turn(t),
            None => row,
        });
        cache_lookup_checked(up, id, checked)
    };
    // SPCS: the lookup found the alias an earlier run's instance made (KIND_ALIAS), not code
    let alias = if cached.is_none() { (&mut *up).cache.as_mut().and_then(|c| c.last_alias.take()) } else { None };
    // A relocation may install this slot recursively even if a later relocation
    // fails. Reuse that installation regardless of the outer lookup's result.
    // (SPCS: an alias made by that installation runs its exemplar's code as its word holds it)
    if let Some(target) = installed_target(u, id) { return Ready::Code(target); }
    if let Some((_, p, deps)) = alias.filter(|a| a.0 == id) {
        return Ready::Alias(p, deps);
    }
    if let Some((code, map, crelocs)) = cached {
        main_how(1);
        u.reload_specs.remove(&id);
        u.fns[id as usize].meta_mut().spec = None;
        // RELAX_CACHE=verify: compile it too and compare; the fresh code is the one installed
        if matches!(u.cache.as_ref().map(|c| c.mode), Some(crate::cache::Mode::Verify)) {
            if let Ok((fresh, fmap, relocs, used_features)) = compile_fn_with_features(up, id) {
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
                return Ready::Code(install_compiled(up, id, &fresh, fmap, &relocs, Some(used_features), None));
            }
        }
        // linked from the cache: nothing to record
        let mut link = CacheTier {
            turn, pc_map: map, refs: code.refs, unwind: code.unwind,
            digest: Some(((&mut *up).cache.as_mut().and_then(|c| c.last_digest.take()), crate::gate::DigestOrigin::CacheLink)),
            tier1: (&mut *up).cache.as_mut().and_then(|c| c.last_tier1.take()),
            kept: (&mut *up).cache.as_mut().map(|c| std::mem::take(&mut c.last_kept)).unwrap_or_default(),
            o2: (&mut *up).cache.as_mut().is_some_and(|c| std::mem::take(&mut c.last_o2)),
            installed: false,
        };
        let a = install_compiled_inner(up, id, code.bytes, Vec::new(), crelocs.into(), None, None, Publish::Body(Some(&mut link)));
        return Ready::Code(a);
    }
    // built ahead by a speculative worker: the first call installs it
    if let Some(spec) = u.fns[id as usize].meta_mut().spec.take() {
        let SpecCode { code, map, relocs, record, digest, baseline, held, .. } = *spec;
        u.reload_specs.remove(&id);
        u.fns[id as usize].meta_mut().spec_state = 2;
        main_how(2);
        // split_finish captured the pool build with the RIR that produced its inline map.
        // On first use the sweep may have dropped that RIR or a tier-up replaced it.
        let recorded = (record && (u.immutable_dispatch() || held.is_some())).then_some(baseline);
        if let Some(p) = held.and_then(std::sync::Arc::into_inner) {
            u.defer_cache_record(p);
        }
        return Ready::Code(install_spec(up, id, code, map, relocs, digest, recorded));
    }
    Ready::Miss
}

/// SPCS: slot `id` runs exemplar `p`'s code, as an earlier run's did (its lookup found the
/// KIND_ALIAS entry: Cache::last_alias), with `p` linked or built first. A warm hit, no shape
/// computed. None: the exemplar lends no code (a miss: the slot builds its own).
pub(super) unsafe fn cached_alias(up: *mut Unit, id: u32, p: u32, deps: Box<[u32]>, mut turn: Option<&mut LinkTurn>) -> Option<u64> {
    // Different runs can elect different exemplars. Individually valid
    // entries can form a chain, even a cycle with no code at its end.
    // Keep the ordinary single hop allocation-free.
    let mut path = Vec::new();
    let mut seen = crate::fxhash::HashSet::default();
    let mut link = (id, p, deps);
    let mut ready = loop {
        let (from, to, _) = link;
        if from == to || seen.contains(&to) { break false; }
        match ready_slot(up, to, None, turn.as_deref_mut()) {
            Ready::Code(_) => break true,
            Ready::Miss => break false,
            Ready::Alias(next, deps) => {
                seen.insert(from);
                path.push(link);
                link = (to, next, deps);
            }
        }
    };
    loop {
        let (id, p, deps) = link;
        let code = finish_cached_alias(&mut *up, id, p, deps, ready);
        let Some(prev) = path.pop() else { return code };
        link = prev;
        ready = code.is_some();
    }
}

fn finish_cached_alias(u: &mut Unit, id: u32, p: u32, deps: Box<[u32]>, ready: bool) -> Option<u64> {
    if ready {
        // (linking the exemplar may have built this slot itself: its relocations, a static's
        // initializer -- that code stands)
        if let Some(target) = installed_target(u, id) {
            main_how(0);
            return Some(target);
        }
        let p = u.resolve_alias(p);
        if lends(u, p, id) {
            if !deps.is_empty() {
                u.shape_pool.alias_deps.insert(id, deps);
            }
            u.fns[id as usize].meta_mut().spec = None;
            u.reload_specs.remove(&id);
            u.attach_alias(id, p);
            if let Some(c) = u.cache.as_mut() {
                c.note_alias_hit();
            }
            return Some(SlotWord::of(&u.slots, id).load(Ordering::SeqCst));
        }
    }
    if let Some(c) = u.cache.as_mut() {
        c.note_alias_miss(id);
    }
    None
}

/// A module load's slot `id` (reload.rs compile_reachable_in, owner thread): installs the code
/// its first call would find ready (ready_code_locked: the disk cache's), returning the slots
/// that code calls or names for the load to follow. None: the load compiles it.
pub(crate) unsafe fn ready_first(up: *mut Unit, id: u32) -> Option<Vec<u32>> {
    let at = ready_code_locked(up, id)?;
    let u = &mut *up;
    Some(u.code.read().unwrap_or_else(|e| e.into_inner()).refs_at(at).map_or_else(Vec::new, |r| r.slots().to_vec()))
}

/// A lazy compile's result: installed code or work for the requesting thread.
pub(crate) enum Compiled {
    Code(u64),
    Back(BackWork),
    FirstO3,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SlotRequest {
    Nested,
    Outer,
    SplitO3,
    OwnerSnapshot,
    O3Failed,
}

/// Slot `id` builds whole on the owner, never split off it (compile_slot_locked): a foreign fn, a
/// sandbox wrapper's, a twin, a constant's evaluation.
pub(super) fn plain_path(u: &Unit, id: u32) -> bool {
    match u.fns[id as usize].key() {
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
pub(super) unsafe fn spcs_alias(up: *mut Unit, id: u32) -> Option<u64> {
    let u = &mut *up;
    // A pool slot can be named by a caller before the callee has code.
    // Folding it now would replace its already captured structural identity.
    if u.aux || u.immutable_dispatch() || u.reload_rir.is_some() || !crate::lower::shape::enabled() {
        return None;
    }
    let f = &u.fns[id as usize];
    if f.is_compiled() || f.patch_gen() != 0 || f.meta().build_err.is_some() || f.alias_of().is_some() {
        return None;
    }
    let (def, args) = match f.key() {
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
    p != id && pf.is_compiled() && pf.code_len > 0 && pf.alias_of().is_none() && pf.meta().build_err.is_none() && pf.patch_gen() == 0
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
        if pf.meta().build_err.is_some() || pf.alias_of().is_some() || pf.patch_gen() != 0 || crate::stale::lookup(pf.code).is_some() {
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
        if u.fns[id as usize].is_compiled() || !lends(u, p, id) {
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
        if !pf.is_compiled() && pf.meta().build_err.is_none() && !pf.is_building() && !pf.is_inflight(Ordering::Acquire) {
            let _ = compile_slot_locked(up, p0, false);
        }
        let u = &*up;
        if u.fns[id as usize].is_compiled() {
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
    compile_request_locked(up, id, if outer { SlotRequest::Outer } else { SlotRequest::Nested })
}

/// A claimed demand can run its first O3 build off the owner. A failed
/// take comes through the same lookup again with the owner as fallback.
pub(super) unsafe fn compile_request_locked(up: *mut Unit, id: u32, request: SlotRequest) -> Compiled {
    let outer = request != SlotRequest::Nested;
    // A suspended caller can re-enter a different unit from the one current at fork.
    if !queue::takes_jobs() { end_flight(up, &[id]); }
    cost_name(up, id);
    if let Some(c) = ready_code_locked(up, id) {
        return Compiled::Code(c);
    }
    if let Some(c) = spcs_alias(up, id) {
        return Compiled::Code(c);
    }
    if queue::takes_jobs() && (&*up).tier1.is_some() && o3_always(&*up, id) && !(&*up).fns[id as usize].is_inflight(Ordering::Acquire) {
        match request {
            SlotRequest::SplitO3 if !plain_path(&*up, id) => {
                // The first take must see the same verdict as build_rir_mode.
                (&mut *up).check_before_lowering(id);
                return Compiled::FirstO3;
            }
            SlotRequest::OwnerSnapshot => {
                // An initializer can run here. The caller still runs the O3 backend.
                if build_rir_mode(up, id, RirMode::Normal).is_ok() { return Compiled::FirstO3; }
            }
            SlotRequest::O3Failed => {}
            _ => if let Some(c) = compile_o3_always(up, id) { return Compiled::Code(c); }
        }
    }
    let u = &mut *up;
    if u.fns[id as usize].is_inflight(Ordering::Acquire) {
        if outer {
            // another thread optimises / generates it off the unit: wait for that build
            // instead of making a second one (its finish is served meanwhile)
            let w = wall_ns();
            { let _cost_wait = relax_codegen::fncost::phase(8); wait_inflight(up, id); }
            let w1 = wall_ns();
            SPLIT_NS[3].fetch_add(w1 - w, Ordering::Relaxed);
            main_how(3);
            main_rec(|r| r.ns[5] += w1 - w);
            return compile_request_locked(up, id, request);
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
            Begin::Done(Split::Failed(e)) if e.starts_with(DEFERRED_RETRY) && load_deferred(up, id) => compile_request_locked(up, id, request),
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
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compile_fn_with_features(up, id)));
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
                build_failure(up, id, format!("internal compiler error in {}: {}{}", u.fns[id as usize].name(), msg, ice_location()))
            })
        }
    };
    Compiled::Code(match r {
        // built from a layout so far (a constant's initializer run while a coroutine's frame is
        // found, coro_frame): this call runs it; nothing is installed or recorded, and the slot is
        // built again at its next use
        Ok((code, _, relocs, _)) if partial_layouts() != partial0 => {
            let u = &mut *up;
            u.emit_or_redirect(&code, &relocs, "code from a layout so far").unwrap_or(0)
        }
        Ok((code, map, relocs, used_features)) => install_compiled(up, id, &code, map, &relocs, Some(used_features), None),
        // it looked into a module the selection skipped: load it, build again
        Err(e) if outer && e.starts_with(DEFERRED_RETRY) && load_deferred(up, id) => return compile_request_locked(up, id, request),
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
        self.defer_shared_cache_record(std::sync::Arc::new(p));
    }

    pub(crate) fn defer_shared_cache_record(&mut self, p: std::sync::Arc<crate::cache::PendingRecord>) {
        let Ok(_source) = self.hydrate.launch_fence() else { return };
        self.pending_cache_records.push_back(Some(crate::cache::pool_record::Pending::new(p)));
        PENDING_RECORDS.fetch_add(1, Ordering::Relaxed);
        crate::cache::warm_count::add(crate::cache::warm_count::RECORDS_WAITING, 1);
    }

    /// Encodes every deferred cache record (owner thread).
    pub(crate) fn flush_cache_records(&mut self) {
        self.flush_cache_batch(u64::MAX, None);
    }

    /// Finish constants only after their pending code records. True asks the writer to
    /// release the owner and request another turn before taking the live flush.
    pub(super) fn flush_cache_batch(&mut self, budget: u64, batch: Option<&mut crate::cache::pool_record::Batch>) -> bool {
        if self.cache.as_ref().is_some_and(|c| c.capture_pending()) { return false; }
        if self.record_cache_batch(budget, true, batch) { return true; }
        if let Some(mut cache) = self.cache.take() {
            cache.flush_deferred_consts(self);
            // Cold embedded recorders have no live store sink at this point.
            if cache.pool_only() { cache.discard_legacy_pending(); }
            self.cache = Some(cache);
        }
        false
    }

    /// Freeze the tail at the first turn. Another drain can empty and refill
    /// the queue to exactly the same length between turns.
    pub(super) fn queued_record_end(&self, tail: &mut Option<u64>) -> usize {
        let end = tail.get_or_insert(self.pending_cache_base + self.pending_cache_records.len() as u64);
        end.saturating_sub(self.pending_cache_base) as usize
    }

    /// Forced flushes preserve the synchronous interface for cache replacement
    /// and edits. The normal background drain takes its encoder work with it.
    pub(crate) fn record_cache_batch(&mut self, budget: u64, force_one: bool,
        batch: Option<&mut crate::cache::pool_record::Batch>) -> bool {
        self.record_cache_through(usize::MAX, budget, force_one, batch)
    }

    pub(super) fn record_cache_through(&mut self, end: usize, budget: u64, force_one: bool,
        mut batch: Option<&mut crate::cache::pool_record::Batch>) -> bool {
        let mut remaining = end.min(self.pending_cache_records.len());
        if remaining == 0 || self.cache.as_ref().is_some_and(|c| c.capture_pending()) { return false; }
        if !force_one && budget != u64::MAX && (owner::main_waiting() || owner::program_waiting()) { return true; }
        let Some(mut cache) = self.cache.take() else { return false };
        let t0 = wall_ns();
        let mut next = 0;
        while next < remaining {
            if let Some(mut record) = self.pending_cache_records[next].take() {
                // A save can land before preparation or during the worker's encoding.
                if let Ok(_source) = self.hydrate.launch_fence() {
                    if !record.step(&mut cache, self, batch.as_deref_mut()) {
                        self.pending_cache_records[next] = Some(record);
                    }
                }
            }
            // A refused build can leave an empty position after an in-flight
            // one. Pop only the completed prefix, without moving the tail.
            if next == 0 && self.pending_cache_records[0].is_none() {
                self.pending_cache_records.pop_front();
                self.pending_cache_base += 1;
                remaining -= 1;
            } else {
                next += 1;
            }
            if batch.as_ref().is_some_and(|b| b.full(RECORD_DUE)) { break; }
            if budget != u64::MAX && (wall_ns() - t0 >= budget || owner::main_waiting() || owner::program_waiting()) {
                break;
            }
        }
        self.cache = Some(cache);
        let waiting = self.pending_cache_records.len();
        PENDING_RECORDS.store(waiting, Ordering::Relaxed);
        crate::cache::warm_count::N[crate::cache::warm_count::RECORDS_WAITING].store(waiting as u64, Ordering::Relaxed);
        if waiting == 0 { self.pending_cache_records = Default::default(); }
        remaining != 0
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
pub(crate) fn drain_records_bounded() { drain_records(false) }

/// `drain_records_bounded` for the records queued when it starts. A writer flushes the rest
/// on the owner with its snapshot, and a busy run keeps queueing installs: following them,
/// its drain could last until the quit.
pub(crate) fn drain_queued_records() { drain_records(true) }

fn drain_records(queued_only: bool) {
    const MAX_DRAIN_STALLS: u32 = 8;
    debug_assert!(!owner::is_owner());
    let mut batches = 0u32;
    let mut stalls = 0u32;
    let width = crate::unit_cache::worker_cores();
    let trace = crate::run::VERBOSE.load(Ordering::Relaxed);
    let (mut owner_ns, mut longest, mut encoded_ns, mut records) = (0u64, 0u64, 0u64, 0usize);
    let mut tail = None;
    loop {
        let _job = compile_job();
        let mut batch = crate::cache::pool_record::Batch::new(width);
        let (more, stalled) = owner::publish(|| {
            let up = SPEC_UNIT.load(Ordering::Acquire);
            {
                // (diagnostic: why the last drain stopped)
                use crate::cache::warm_count as wc;
                let why = if SPEC_STOP.load(Ordering::SeqCst) { 1 } else if up.is_null() { 2 } else if unsafe { (&*up).cache.is_none() } { 3 } else if up != TIER_UNIT.load(Ordering::Acquire) { 4 } else { 5 };
                wc::N[wc::DRAIN_WHY].store(why, Ordering::Relaxed);
                if !up.is_null() { wc::N[wc::DRAIN_LEN].store(unsafe { (&*up).pending_cache_records.len() } as u64, Ordering::Relaxed); }
            }
            if up.is_null() || owner::exit_tid() != 0 || SPEC_STOP.load(Ordering::SeqCst) && !DRAIN_ANYWAY.load(Ordering::SeqCst) {
                return (false, false);
            }
            let u = unsafe { &mut *up };
            let cursor = u.pending_cache_base;
            let end = if queued_only { u.queued_record_end(&mut tail) } else { usize::MAX };
            let start = trace.then(wall_ns);
            let more = u.record_cache_through(end, RECORD_BATCH_NS, stalls >= MAX_DRAIN_STALLS, Some(&mut batch));
            if let Some(start) = start {
                let elapsed = wall_ns() - start;
                owner_ns += elapsed;
                longest = longest.max(elapsed);
            }
            (more, more && u.pending_cache_base == cursor)
        });
        let start = (trace && batch.len() != 0).then(wall_ns);
        records += batch.len();
        let progress = batch.run();
        if let Some(start) = start { encoded_ns += wall_ns() - start; }
        if !more { break; }
        if stalled && !progress {
            stalls = stalls.saturating_add(1);
            job_sleep(std::time::Duration::from_micros(200));
        } else {
            stalls = 0;
            batches += 1;
        }
    }
    if trace {
        use crate::cache::warm_count as wc;
        let (why, len) = (wc::N[wc::DRAIN_WHY].load(Ordering::Relaxed), wc::N[wc::DRAIN_LEN].load(Ordering::Relaxed));
        if batches > 0 || len > 0 {
            eprintln!("relax cache: record drain: {batches} batches; stopped {why} (1 spec stop, 2 no unit, 3 cache out, 4 other unit, 5 ran), backlog {len}, waiting {} (t={:.0} ms), owner {:.1} ms (longest {:.2} ms), {records} off-owner in {:.1} ms",
                PENDING_RECORDS.load(Ordering::Relaxed), crate::clock::ms_since_start(),
                owner_ns as f64 / 1e6, longest as f64 / 1e6, encoded_ns as f64 / 1e6);
        }
    }
}

/// Installs a slot's compiled code (on the owner thread): perf map, O3 counter, and the
/// speculative builds of its callees.
/// Fresh builds carry their feature mask for recording. Linked bodies have no new record.
/// `pc`: the record's pc map section when the back end made it (else the record makes it).
pub(super) unsafe fn install_compiled(up: *mut Unit, id: u32, code: &[u8], map: Vec<(u32, u64)>, relocs: &[relax_backend::rir::RelocAt], features: Option<u64>, pc: Option<crate::cache::PcSection>) -> u64 {
    install_compiled_owned(up, id, code.into(), map, relocs.into(), features, pc)
}

pub(super) unsafe fn install_compiled_owned(up: *mut Unit, id: u32, code: Cow<'_, [u8]>,
    map: Vec<(u32, u64)>, relocs: Cow<'_, [relax_backend::rir::RelocAt]>, features: Option<u64>,
    pc: Option<crate::cache::PcSection>) -> u64 {
    install_compiled_inner(up, id, code, map, relocs, features, pc, Publish::Body(None))
}

unsafe fn install_compiled_inner(up: *mut Unit, id: u32, mut code: Cow<'_, [u8]>,
    map: Vec<(u32, u64)>, relocs: Cow<'_, [relax_backend::rir::RelocAt]>, features: Option<u64>,
    pc: Option<crate::cache::PcSection>, publish: Publish<'_, '_>) -> u64 {
    note_progress(PROGRESS_JIT);
    let _cost_install = relax_codegen::fncost::phase(6);
    // made in this run (recorded or not) vs linked from the disk cache
    let fresh = features.is_some();
    let recorded = match &publish { Publish::Spec { baseline, .. } => Some(*baseline), _ => None };
    let link = match &publish { Publish::Body(link) => link.as_deref(), _ => None };
    // check-before-run (Unit::install), before the code is recorded: a refused body's code
    // never reaches the disk cache or the startup image (a warm start would run it unchecked)
    if CHECK_FIRST.load(Ordering::Relaxed) && (&*up).fns[id as usize].patch_gen() == 0 && !(&*up).fns[id as usize].is_compiled() {
        if let Some(e) = (&mut *up).refused_by_check(id) {
            return install_error(up, id, &e);
        }
    }
    // built while an earlier request's slot was open (it was left out): no cache record
    if fresh && TAINTED.with(|t| t.get()) { crate::cache::trace_lookup(&*up, id, "norecord:tainted"); }
    let ctfe = matches!(*(&*up).fns[id as usize].key(), FnKey::Ctfe(_));
    let record = fresh && !TAINTED.with(|t| t.get());
    // baseline code (built this run, or a TIER_BASE entry linked from the cache): it may keep
    // running
    let base = if let Some(base) = recorded {
        base
    } else if record || ctfe && fresh {
        (&*up).fns[id as usize].meta().rir.as_ref().is_some_and(|r| r.baseline())
    } else {
        (&mut *up).cache.as_mut().is_some_and(|c| c.take_linked_base(id))
    };
    {
        {
            let u = &mut *up;
            // the session's install order (the manifest): everything installed before the first
            // present (the startup image's slots), then every first install of the session, so a
            // warm launch links all of it ahead after its first present, not on a program thread
            // at its first call (a Play's ~30,000 lazy links in the click frame)
            let before_present = !FIRST_PRESENT.load(Ordering::Acquire);
            if !ctfe && u.fns[id as usize].patch_gen() == 0 && !u.fns[id as usize].is_compiled() {
                order_install(u, id);
                // RELAX_PRESENT_FILES=1: the source file of every fn installed before the first
                // present (what startup executes, per file)
                if before_present && present_files() {
                    if let FnKey::Inst(d, _) = u.fns[id as usize].key() {
                        eprintln!("pre-present-fn: {:?}", u.prog.file_paths[u.prog.def(*d).file as usize]);
                    }
                }
            }
            let f = &u.fns[id as usize];
            let cached_o3 = link.as_ref().is_some_and(|l| l.tier1.is_some());
            let linked_from_cache = !record && !ctfe && !f.is_compiled() && !cached_o3 && !f.is_o3(Ordering::Relaxed) && !o3_first();
            let baseline = linked_from_cache && !fresh && upgrades_enabled() && f.patch_gen() == 0
                && u.cache.as_ref().is_some_and(|c| c.is_standin_o3(id));
            // `#[relax(O3)]`: its O3 build is queued with its first code, built here or linked (an
            // earlier run ended before that build)
            let marked = queue::takes_jobs() && (record || linked_from_cache && !base && !baseline) && relax_level(u, id) >= 3;
            // makepad inspect: what this code is (O3-always's first code says so itself)
            let kind = if fresh {
                CodeKind::new(if base { tier::BASELINE } else { tier::O1 }, origin::FRESH)
            } else {
                let t = if baseline || cached_o3 || u.fns[id as usize].is_o3(Ordering::Relaxed) {
                    tier::O3
                } else if base {
                    tier::BASELINE
                } else if link.as_ref().is_some_and(|l| l.o2) {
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
                // Recording needs the original fields. A cache link can lend
                // the worker's immutable bytes through placement.
                let bytes = if fresh { Cow::Borrowed(code.as_ref()) } else { std::mem::take(&mut code) };
                u.install_candidate(id, bytes, &relocs, &map, 0, publish)
            };
            let a = match a {
                Ok(a) => a,
                Err(e) => return install_error(up, id, &format!("link: {}", e)),
            };
            if let Some(used_features) = features.filter(|_| record && recorded.is_none()) {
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
                    let deferred = c.defer_record(u, id, code, relocs, map, used_features, pc);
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
                let tier = if baseline || o3_first() || u.fns[id as usize].is_o3(Ordering::Relaxed) {
                    " [O3]"
                } else if base {
                    " [B]"
                } else if kind.tier == tier::O2 {
                    " [O2]"
                } else {
                    " [O1]"
                };
                perf_map(a, code_len, &format!("{}{}", perf_name(u, id), tier));
            }
            if linked_from_cache {
                if baseline {
                    let f = &u.fns[id as usize];
                    if u.aux { f.set_o3_baseline(true, Ordering::Release); } else { note_linked(f); }
                }
            }
            u.arm_counter(id, a);
            if base { u.fns[id as usize].set_base_code(true, Ordering::Relaxed); }
            if marked && u.tier1.is_some() { queue_now(u, id, Q_MARKED); }
            note_entered(&*up, id);
            let td = if ti != 0 { wall_ns() } else { 0 };
            drop_completed_body(&mut *up, id);
            if ti != 0 {
                let e = wall_ns();
                main_rec(|r| {
                    r.inst[7] += e - ti;
                    r.aft[0] += td - ti;
                    r.aft[1] += e - td;
                });
            }
            a
        }
    }
}

/// A slot's name in the perf map: impl methods' names lack the self type, so the source line and
/// the type arguments are added.
pub(crate) fn perf_name(u: &Unit, id: u32) -> String {
    let mut name = u.fns[id as usize].name().to_string();
    if let FnKey::Inst(d, args) = u.fns[id as usize].key() {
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
    u.const_readers.lock().unwrap_or_else(|e| e.into_inner()).note(d, slot);
}

/// `slot` read the value of const `d`, so also of each const that value was computed from.
pub(crate) fn note_const_value(u: &Unit, d: DefId, args: &[TyId], slot: u32) {
    u.const_readers.lock().unwrap_or_else(|e| e.into_inner()).note_value(d, args, slot);
}

/// `slot` names static `d`: its code can hold what the initial value was computed from.
pub(super) fn note_static_value(u: &Unit, d: DefId, slot: u32) {
    warm_inputs(u, d, &[]);
    let mut readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
    if static_open(u, d) { readers.wait_for(d, slot); }
    readers.note_inputs(d, &[], slot);
}

/// Static `d` has its storage and not yet its value: it is being evaluated below on this stack, or
/// waits for the post-boot loader.
fn static_open(u: &Unit, d: DefId) -> bool {
    u.prog.def(d).kind == DefKind::Static && u.statics.get(&d).is_some_and(|&a| a != 0) && !u.const_certs.contains_key(&(d, Vec::new()))
}

/// The lowering on this thread used a value computed from `reads` (BodyValue::reads).
pub(super) fn note_body_value(u: &Unit, reads: Option<&[DefId]>) {
    let Some(reads) = reads else { return };
    if LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false) {
        LOWER_AHEAD_IDS.with(|x| x.borrow_mut().reads.extend_from_slice(reads));
    } else if let Some(slot) = building_slot(u) {
        note_const_reads(u, reads, slot);
    }
}

pub(super) fn note_const_reads(u: &Unit, reads: &[DefId], slot: u32) {
    if reads.is_empty() { return; }
    let mut readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
    for &d in reads { readers.note(d, slot); }
}

/// `slot` takes a lowering made for slot `from`: it reads what that one read.
pub(super) fn note_slot_reads(u: &Unit, from: u32, slot: u32) {
    let mut readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
    for d in readers.of_slot(from).to_vec() { readers.note(d, slot); }
}

/// What a const's value was computed from, kept with the value an edit replaces (const_origin).
pub(crate) struct ConstOrigin {
    cert: Option<ConstCert>,
    from: Option<Vec<DefId>>,
    unknown: bool,
}

pub(crate) fn const_origin(u: &Unit, key: &(DefId, Vec<TyId>)) -> ConstOrigin {
    let readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
    ConstOrigin { cert: u.const_certs.get(key).cloned(), from: readers.inputs.get(key).cloned(), unknown: readers.unknown.contains(key) }
}

/// A refused or rolled-back edit gives the value of `key` back: it is again what `origin` says, for
/// the slots that read it meanwhile too.
pub(crate) fn restore_const_origin(u: &mut Unit, key: &(DefId, Vec<TyId>), origin: ConstOrigin) {
    let _k = crate::zone_alloc::kept();
    match origin.cert {
        Some(cert) => { u.const_certs.insert(key.clone(), cert); }
        None => { u.const_certs.remove(key); }
    }
    let mut readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
    let ConstReaders { slots, consts, inputs, open, warm, unknown } = &mut *readers;
    open.retain(|o| o.value != *key);
    warm.remove(key);
    if origin.unknown { unknown.insert(key.clone()); } else { unknown.remove(key); }
    let Some(from) = origin.from else {
        inputs.remove(key);
        return;
    };
    for slot in slots.get(&key.0).cloned().unwrap_or_default() {
        for &x in &from { ConstReaders::note_in(slots, consts, x, slot); }
    }
    inputs.insert(key.clone(), from);
}

/// The owner evaluated const or static `d` (its certificate is in `const_certs`): the consts the value was
/// computed from, for the slots that read it. Before the value is published to other threads.
pub(crate) fn note_const_inputs(u: &Unit, d: DefId, args: &[TyId]) {
    let key = (d, args.to_vec());
    let Some(cert) = u.const_certs.get(&key) else { return };
    let open = cert_open_inputs(u, cert);
    let mut slots: Vec<u32> = Vec::new();
    if !cert.complete {
        // Its initializer ran as code: what that code read, and what it calls.
        let mut todo: Vec<u32> = u.fn_map.get(&FnKey::Inst(d, key.1.clone())).into_iter().collect();
        let mut seen: crate::fxhash::HashSet<u32> = todo.iter().copied().collect();
        while let Some(s) = todo.pop() {
            slots.push(s);
            todo.extend(u.body_deps.get(&s).into_iter().flatten().copied().filter(|&s| seen.insert(s)));
            if let Some(refs) = u.code.read().unwrap_or_else(|e| e.into_inner()).refs_at(u.fns[s as usize].code) {
                todo.extend(refs.slots().iter().copied().filter(|&s| seen.insert(s)));
            }
        }
    }
    let _k = crate::zone_alloc::kept();
    let mut readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
    let mut from: Vec<DefId> = slots.iter().flat_map(|&s| readers.of_slot(s)).copied().collect();
    readers.of_cert(u, cert, &mut from);
    from.retain(|&x| x != d);
    readers.set_inputs(d, args, from, open);
}

/// Before `ConstReaders::of_cert`: the warm values `cert` names have their inputs. The statics it
/// names that have no value yet.
fn cert_open_inputs(u: &Unit, cert: &ConstCert) -> Vec<DefId> {
    let mut open = Vec::new();
    for k in &cert.keys {
        let FnKey::Inst(x, args) = k else { continue };
        warm_inputs(u, *x, args);
        if static_open(u, *x) && !open.contains(x) { open.push(*x); }
    }
    open
}

/// The value of `d` came from the disk cache. What it was computed from is read from its
/// certificate when a slot or another value reads it (warm_inputs), not while the app starts.
pub(crate) fn note_warm_value(u: &Unit, d: DefId, args: &[TyId]) {
    let _k = crate::zone_alloc::kept();
    u.const_readers.lock().unwrap_or_else(|e| e.into_inner()).warm.insert((d, args.to_vec()));
}

/// The owner, before a reader of `d` is noted: the consts its warm value was computed from.
pub(crate) fn warm_inputs(u: &Unit, d: DefId, args: &[TyId]) {
    let key = {
        let mut readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
        if readers.warm.is_empty() { return; }
        let Some(key) = readers.warm.take(&(d, args.to_vec())) else { return };
        key
    };
    let decoded;
    let cert = match u.const_certs.get(&key) {
        Some(c) => Some(c),
        None => {
            decoded = u.const_cert_keys.get(&key).copied()
                .and_then(|ck| crate::cache::decode_const_cert(u, key.0, &key.1, ck));
            decoded.as_ref()
        }
    };
    // SAFETY: the owner, between the cache's own calls.
    let from = cert.filter(|c| c.complete).and_then(|c| unsafe { crate::cache::cert_consts(u, c) });
    let _k = crate::zone_alloc::kept();
    let mut readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
    match from {
        Some(mut from) => {
            from.retain(|&x| x != d);
            readers.set_inputs(d, args, from, Vec::new());
        }
        None => { readers.unknown.insert(key); }
    }
}

/// `warm_inputs` of every value no slot has read yet, for an edit.
pub(crate) fn settle_warm_values(u: &Unit) {
    let warm: Vec<_> = u.const_readers.lock().unwrap_or_else(|e| e.into_inner()).warm.iter().cloned().collect();
    for (d, args) in warm { warm_inputs(u, d, &args); }
}

/// The consts the evaluation of `cert` read, for the slots that use its value (BodyValue::reads).
pub(super) fn cert_const_reads(u: &Unit, cert: &ConstCert) -> Option<std::sync::Arc<[DefId]>> {
    cert_open_inputs(u, cert);
    let _k = crate::zone_alloc::kept();
    let mut from = Vec::new();
    u.const_readers.lock().unwrap_or_else(|e| e.into_inner()).of_cert(u, cert, &mut from);
    (!from.is_empty()).then(|| from.into())
}

/// The slot this thread builds now, when it is one of `u`'s and reads what is evaluated (Unread).
pub(crate) fn building_slot(u: &Unit) -> Option<u32> {
    let unit = u as *const Unit as usize;
    let unread = UNREAD.try_with(|n| n.get()).unwrap_or(0);
    BUILD_STACK.try_with(|s| { let s = s.borrow(); s.last().copied().filter(|_| s.len() > unread) }).ok().flatten().filter(|b| b.0 == unit).map(|b| b.1)
}

/// Which slots' code holds which consts' values. Grows over rebuilds, never shrinks.
#[derive(Clone, Default)]
pub struct ConstReaders {
    slots: crate::fxhash::HashMap<DefId, Vec<u32>>,
    consts: crate::fxhash::HashMap<u32, Vec<DefId>>,
    /// what each evaluated const's or static's value was computed from (none: no entry)
    inputs: crate::fxhash::HashMap<(DefId, Vec<TyId>), Vec<DefId>>,
    /// values computed while a static they name had no value yet
    open: Vec<OpenInputs>,
    /// values from the disk cache no reader has asked the inputs of (warm_inputs)
    warm: crate::fxhash::HashSet<(DefId, Vec<TyId>)>,
    /// values from the disk cache whose certificate does not say what they were computed from
    unknown: crate::fxhash::HashSet<(DefId, Vec<TyId>)>,
}

/// Statics can name each other in a cycle: whichever is evaluated first, each value's inputs are
/// all of the cycle's once its last static has its value.
#[derive(Clone)]
struct OpenInputs {
    value: (DefId, Vec<TyId>),
    on: Vec<DefId>,
    /// the slots that read the value meanwhile
    slots: Vec<u32>,
}

impl ConstReaders {
    pub(crate) fn note(&mut self, d: DefId, slot: u32) {
        Self::note_in(&mut self.slots, &mut self.consts, d, slot);
    }

    fn note_in(slots: &mut crate::fxhash::HashMap<DefId, Vec<u32>>, consts: &mut crate::fxhash::HashMap<u32, Vec<DefId>>, d: DefId, slot: u32) {
        let _k = crate::zone_alloc::kept();
        let read = consts.entry(slot).or_default();
        if read.contains(&d) { return; }
        read.push(d);
        slots.entry(d).or_default().push(slot);
    }

    fn note_value(&mut self, d: DefId, args: &[TyId], slot: u32) {
        self.note(d, slot);
        self.note_inputs(d, args, slot);
    }

    fn note_inputs(&mut self, d: DefId, args: &[TyId], slot: u32) {
        let ConstReaders { slots, consts, inputs, open, .. } = self;
        if inputs.is_empty() && open.is_empty() { return; }
        let key = (d, args.to_vec());
        for o in open.iter_mut().filter(|o| o.value == key && !o.slots.contains(&slot)) {
            let _k = crate::zone_alloc::kept();
            o.slots.push(slot);
        }
        for &x in inputs.get(&key).into_iter().flatten() { Self::note_in(slots, consts, x, slot); }
    }

    /// `slot` names static `d`, which has no value yet.
    fn wait_for(&mut self, d: DefId, slot: u32) {
        let _k = crate::zone_alloc::kept();
        match self.open.iter_mut().find(|o| o.value.0 == d) {
            Some(o) => if !o.slots.contains(&slot) { o.slots.push(slot); },
            None => self.open.push(OpenInputs { value: (d, Vec::new()), on: vec![d], slots: vec![slot] }),
        }
    }

    /// The value of `d` was computed from the consts `from` (sorted), and from the statics `on`,
    /// which have no value yet.
    fn set_inputs(&mut self, d: DefId, args: &[TyId], from: Vec<DefId>, on: Vec<DefId>) {
        let _k = crate::zone_alloc::kept();
        let value = (d, args.to_vec());
        let ConstReaders { slots, consts, inputs, open, unknown, .. } = self;
        unknown.remove(&value);
        for o in open.iter_mut().filter(|o| o.on.contains(&value.0)) {
            o.on.retain(|x| *x != value.0);
            for &x in &on { if x != o.value.0 && !o.on.contains(&x) { o.on.push(x); } }
            for &x in from.iter().filter(|x| **x != o.value.0) {
                let had = inputs.entry(o.value.clone()).or_default();
                if let Err(at) = had.binary_search(&x) { had.insert(at, x); }
                for &s in &o.slots { Self::note_in(slots, consts, x, s); }
            }
        }
        let waiting = open.iter().position(|o| o.value == value).map(|i| open.swap_remove(i).slots).unwrap_or_default();
        open.retain(|o| !o.on.is_empty());
        if !on.is_empty() { open.push(OpenInputs { value: value.clone(), on: on.to_vec(), slots: waiting }); }
        if from.is_empty() { inputs.remove(&value); } else { inputs.insert(value, from); }
    }

    /// The consts and statics with a value computed from one of `hit`.
    pub(crate) fn values_from(&self, hit: &[DefId]) -> Vec<DefId> {
        self.inputs.iter().filter(|(_, from)| from.iter().any(|x| hit.contains(x))).map(|((d, _), _)| *d).collect()
    }

    pub(crate) fn unknown_values(&self) -> Vec<DefId> { self.unknown.iter().map(|(d, _)| *d).collect() }

    /// Adds to `out` the consts that the evaluation of `cert` read, each once, in order.
    fn of_cert(&self, u: &Unit, cert: &ConstCert, out: &mut Vec<DefId>) {
        for k in &cert.keys {
            let FnKey::Inst(x, args) = k else { continue };
            match u.prog.def(*x).kind {
                DefKind::Const | DefKind::AssocConst => out.push(*x),
                DefKind::Static => {}
                _ => continue,
            }
            out.extend(self.inputs.get(&(*x, args.clone())).into_iter().flatten());
        }
        out.sort_unstable();
        out.dedup();
    }

    pub(crate) fn of_const(&self, d: DefId) -> &[u32] { self.slots.get(&d).map_or(&[], |v| v) }

    pub(crate) fn of_slot(&self, slot: u32) -> &[DefId] { self.consts.get(&slot).map_or(&[], |v| v) }

    pub(crate) fn consts(&self) -> impl Iterator<Item = DefId> + '_ { self.slots.keys().copied() }
}

/// Hot reload (reload.rs): installs the first code of a slot as a lazy compile would (cache
/// record, O3 counter, speculation of its callees).
pub(crate) unsafe fn install_first(up: *mut Unit, id: u32, code: &[u8], map: Vec<(u32, u64)>, relocs: &[relax_backend::rir::RelocAt], features: Option<u64>) -> u64 {
    install_compiled(up, id, code, map, relocs, features, None)
}

/// Hot reload: a slot whose build failed panics when called (as a lazy compile's would).
pub(crate) unsafe fn install_failed(up: *mut Unit, id: u32, e: &str) -> u64 {
    install_error(up, id, e)
}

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

/// A patch built slot `id`'s code from the RIR it holds now (compile_fn under the lock): that RIR's
/// digest goes with the code to its install (Unit::built_digests).
pub(crate) unsafe fn keep_built_digest(up: *mut Unit, id: u32) {
    let u = &mut *up;
    let digest = u.fns[id as usize].meta().rir.as_ref().filter(|_| crate::gate::keeping()).map(|r| crate::gate::of_func(r));
    crate::zone_alloc::kept_with(|| match digest {
        Some(digest) => { u.built_digests.insert(id, PatchBuild { digest, direct: None }); }
        None => { u.built_digests.remove(&id); }
    });
}

/// What a patch's build leaves for its install (Unit::built_digests).
pub(crate) struct PatchBuild {
    /// of the RIR it was built from (gate.rs): the slot may hold none by then, or another build's
    pub(super) digest: std::sync::Arc<crate::gate::CodeDigest>,
    /// a direct build's tier, the slots it copied and the nounwind answers it read (compile_batch_direct_o3)
    pub(super) direct: Option<(u8, Box<[u32]>, Box<[(u32, bool)]>)>,
}

/// A module load's first code of slot `id`, of one direct build: it installs as a patch's does, and
/// goes on record for the next run.
pub(crate) unsafe fn install_direct(up: *mut Unit, id: u32, code: &[u8], map: Vec<(u32, u64)>, relocs: &[relax_backend::rir::RelocAt], features: Option<u64>) -> u64 {
    let u = &mut *up;
    let (version, first, full) = (u.fns[id as usize].version, !u.fns[id as usize].is_compiled(), aot_class::is_full(u, id));
    let recorded = match (features, u.built_digests.get(&id)) {
        (Some(features), Some(PatchBuild { digest, direct: Some((tier::O3, inlined, nounwind)) }))
            if features & relax_backend::rir::IrFeature::ContractBounds.bit() == 0 => Some((features, digest.clone(), inlined.clone(), nounwind.clone(), map.clone())),
        _ => None,
    };
    let at = match install_patched(up, id, code, map, relocs, 0) {
        Ok(at) => at,
        Err(e) => return install_error(up, id, &e),
    };
    let u = &mut *up;
    let f = &u.fns[id as usize];
    // (a forwarder dropped this build)
    if f.version == version || f.code != at { return at; }
    if first { order_install(u, id); }
    if let Some((features, digest, inlined, nounwind, map)) = recorded {
        let record = u.cache.as_ref().and_then(|c| c.defer_record_o3_baseline(u, id, full, code, relocs, &map, features, &inlined, &nounwind, digest));
        if let Some(record) = record { u.defer_cache_record(record); }
    }
    at
}

/// Hot reload: installs a patched slot's code as part of patch group `gen` (kept for rollback). O3
/// code is final; code below it counts its calls from nothing.
pub(crate) unsafe fn install_patched(up: *mut Unit, id: u32, code: &[u8], map: Vec<(u32, u64)>, relocs: &[relax_backend::rir::RelocAt], gen: u32) -> Result<u64, String> {
    note_progress(PROGRESS_JIT);
    // (a forwarder runs its lineage's newest code: this build of its own body is dropped)
    if (&*up).forward_of(id).is_some() { return Ok((&*up).fns[id as usize].code); }
    install_unforwarded(up, id, code, map, relocs, gen)
}

/// `install_patched` for a slot an earlier patch made a forwarder too (install_forward): it gets
/// code of its own again, as its instance is its own again (the override that took its place went).
/// A rollback brings the forwarder back.
pub(crate) unsafe fn install_unforwarded(up: *mut Unit, id: u32, code: &[u8], map: Vec<(u32, u64)>, relocs: &[relax_backend::rir::RelocAt], gen: u32) -> Result<u64, String> {
    let u = &mut *up;
    let build = crate::zone_alloc::kept_with(|| u.built_digests.remove(&id));
    let direct = build.as_ref().and_then(|b| b.direct.as_ref().map(|(tier, inlined, _)| (*tier, &**inlined, &b.digest)));
    let t = match direct {
        Some((tier, ..)) => tier,
        None if u.fns[id as usize].meta().rir.as_ref().is_some_and(|r| r.baseline()) => tier::BASELINE,
        None => tier::O1,
    };
    // (a module's first code is an ordinary O3 build, which a later run links)
    let baseline = gen == 0 && t == tier::O3;
    let _as = code_as(CodeKind::new(t, if baseline { origin::O3_BASELINE } else { origin::PATCH }));
    let old = crate::gate::before_install(u, id);
    let publish = direct.map_or(Publish::Body(None), |(_, inlined, digest)| Publish::Patch { inlined, digest });
    let a = u.install_code(id, Cow::Borrowed(code), relocs, &map, gen, publish)?;
    if let Some(b) = build {
        u.code.write().unwrap_or_else(|e| e.into_inner()).note_digest(a, Some(b.digest), crate::gate::DigestOrigin::PatchBuild);
    }
    crate::gate::installed(u, id, old, a);
    if matches!(*u.fns[id as usize].key(), FnKey::Sandbox(_)) {
        u.rearm_sandbox_counter(id, a);
    } else if t == tier::O3 && !u.immutable_dispatch() {
        u.retire_counter(id);
        let f = &u.fns[id as usize];
        f.set_base_code(false, Ordering::Relaxed);
        f.set_o3_baseline(baseline, Ordering::Release);
        f.set_o3(!baseline, Ordering::Release);
    } else {
        u.arm_after_patch(id, a);
    }
    if t == tier::O3 {
        u.stats.tier1_installed += 1;
        u.stats.tier1_code_bytes += code.len() as u64;
    }
    Ok(a)
}

/// Whether a patch built slot `id`'s code in one direct build, still to install.
pub(crate) fn built_direct(u: &Unit, id: u32) -> bool {
    u.built_digests.get(&id).is_some_and(|b| b.direct.is_some())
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
    f.meta_mut().rir = None;
    f.set_unverified(false, Ordering::Relaxed);
    // (its jump holds the target's address: what it references, real-time code walks as a call)
    let a = u.install_code_refs(id, Cow::Borrowed(&code), &[], CodeRefs::new(RefList { slots: vec![target], ..Default::default() }), &[], gen, Publish::Body(None))?;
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
        if f.meta().build_err.as_deref() != Some(e) {
            f.meta_mut().build_err = Some(crate::zone_alloc::slots_with(|| Box::from(e)));
        }
        let name = f.name().to_string();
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
            let mut name = u.fns[id as usize].name().to_string();
            // the instance a generic body failed for (its args decide most such errors)
            if let FnKey::Inst(_, args) = u.fns[id as usize].key() {
                if !args.is_empty() && !name.contains('<') {
                    let a: Vec<String> = args.iter().map(|t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, *t)).collect();
                    name = format!("{}<{}>", name, a.join(", "));
                }
            }
            // a startup image slot whose key does not decode is not the program's error: no
            // identity to rebuild, only the stub that reports it if the slot is ever called
            if !follow_on && !matches!(*u.fns[id as usize].key(), FnKey::Glue(GLUE_UNNAMED, _)) {
                u.note_error(format!("compile error in {}: {}", name, e));
                // printed now, once (a test run printed it at its end, and its report in each
                // test that called it); its end names the body (run.rs failed_bodies_line)
                crate::run::note_failed_body(&name);
                crate::run::print_new_errors(u);
            }
            // a body that failed to compile panics when called, with the error's first line
            let msg = format!("compile error in {}: {}", name, e.lines().next().unwrap_or(""));
            let (code, relocs) = error_stub(u, &msg);
            // code_as normally lets the outer tier win. The failed body and
            // its error stub are different code, even inside a cached O3 install.
            let stub = CodeKind::new(tier::STUB, origin::FRESH);
            let _as = CodeAs(CODE_AS.try_with(|c| c.replace(Some(stub))).ok().flatten());
            u.install_unchecked(id, Cow::Borrowed(&code), &relocs, &[], 0).expect("error stub links")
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
    let mut blk = f.blocks.at_mut(b as usize);
    blk.push(relax_backend::rir::Inst::Addr(p, addr), 0);
    blk.push(relax_backend::rir::Inst::Iconst(l, msg.len() as i64), 0);
    blk.push(relax_backend::rir::Inst::Iconst(z, 0), 0);
    blk.push(f.ops.call(relax_backend::rir::Callee::Host(u.rs.fmt_str), [p, l, z], []), 0);
    blk.push(relax_backend::rir::Inst::Iconst(s, u64::MAX as i64), 0);
    blk.push(f.ops.call(relax_backend::rir::Callee::Host(u.rs.panic_site), [s], []), 0);
    blk.term = relax_backend::rir::Term::Unreachable;
    relax_codegen::native::compile(options, &f, &u.env).map(|c| (c.code, c.relocs)).unwrap_or_default()
}

pub(super) fn why_function(u: &Unit, id: u32, phase: &str) -> Option<crate::why::Scope> {
    if !crate::why::enabled() { return None; }
    let cause = match u.fns[id as usize].key() {
        FnKey::Inst(d, _) => u.prog.why_def(*d, phase),
        _ => crate::why::Cause::new("<generated>", 0, phase, &u.fns[id as usize].name()),
    };
    crate::why::event(phase, &cause.file, cause.line, &cause.symbol, None);
    Some(crate::why::enter(cause))
}

pub(super) fn why_compile(u: &Unit, id: u32) -> Option<crate::why::Scope> { why_function(u, id, "compile") }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_turn_fold_matches_eager_edges_and_promotes_only_edited_rows() {
        isolated_test!(link_turn_fold_matches_eager_edges_and_promotes_only_edited_rows);
        crate::borrowck::lazy::disable_gandalf();
        let run = |defer| {
            let (mut u, ids) = crate::jit::tests::unit_of_opt("fold_edges", "#![no_std]
                fn leaf() {} fn cold() {} fn a() {} fn b() {} fn later() {}",
                &["leaf", "cold", "a", "b", "later"], true, &[]);
            let [leaf, cold, a, b, later] = ids[..] else { unreachable!() };
            // SAFETY: this test is the only owner and finishes each turn before dropping the unit.
            owner::call(owner::Class::Program, || unsafe {
                let up = &mut *u as *mut Unit;
                u.defer_link_edges = defer;
                for host in [b, a, later] {
                    let mut turn = LinkTurn::new(up);
                    let kept = if host == later { &[][..] } else { &[later, cold, cold][..] };
                    cached_tier1_inner(up, host, &[leaf, host, leaf], kept, false, Some(&mut turn), note_inlined_copy);
                    drop(turn);
                    if host == a { u.fold_linked_copies(); }
                }
                // A non-O3 cache hit without a worker probe has no turn handle.
                LinkTurn::note_inlined(None, &mut u, later, &[cold]);
                assert!(u.has_copies(cold));
                if defer { assert!(u.fns[cold as usize].meta().history.is_none()); }
                let bits = (0..u.fns.len() as u32).map(|id| u.has_copies(id)).collect::<Vec<_>>();
                assert!(bits[leaf as usize]);
                if defer {
                    assert_eq!(u.copies_of(leaf).as_ref(), [a, b, later]);
                    assert!(!u.linked_copies.is_empty());
                }
                u.fold_linked_copies();
                if defer { assert!(u.fns[leaf as usize].meta().history.is_none()); }
                assert_eq!(u.kept_users[&cold], [a, b]);
                assert!(!u.kept_users.contains_key(&later));
                let rows = (0..u.fns.len() as u32).map(|id| {
                    let copies = u.copies_of(id);
                    assert_eq!(bits[id as usize], !copies.is_empty());
                    assert_eq!(bits[id as usize], u.has_copies(id));
                    (copies.into_owned(), u.kept_users.get(&id).cloned())
                }).collect::<Vec<_>>();
                u.retain_copies(leaf, |_| false);
                assert!(!u.has_copies(leaf) && u.copies_of(leaf).is_empty());
                mark_patched(&mut u, leaf);
                let mut turn = LinkTurn::new(up);
                LinkTurn::note_inlined(Some(&mut turn), &mut u, cold, &[leaf]);
                drop(turn);
                assert!(u.has_copies(leaf) && u.linked_copies.is_empty());
                assert_eq!(u.take_copies(leaf), [cold]);
                assert!(!u.has_copies(leaf));
                rows
            })
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn link_turn_prioritizes_pending_kept_and_marks_twin_before_publication() {
        isolated_test!(link_turn_prioritizes_pending_kept_and_marks_twin_before_publication);
        use crate::borrowck::lazy;
        let (mut u, ids) = crate::jit::tests::unit_of("turn_twin", "#![no_std]
            pub fn host() {} fn inline() {} fn kept() {}", &["host", "inline", "kept"], false);
        let [host, inline, kept] = ids[..] else { unreachable!() };
        queue::stop_workers(std::time::Duration::from_secs(1));
        CHECK_FIRST.store(false, Ordering::Relaxed);
        crate::borrowck::event::set_app_scope(vec![u.prog.crates[0].root_path().to_owned()]);
        // SAFETY: exercise the pre-publication step under exclusive ownership.
        owner::call(owner::Class::Program, || unsafe {
            let _waiting = crate::preempt::WriterWaiting::new();
            let up = &mut *u as *mut Unit;
            let twin = u.plain_twin(host);
            assert_eq!(u.front.slot_keys.plain(host), Some(false));
            assert_eq!(u.front.slot_keys.plain(twin), Some(true));
            let word = SlotWord::of(&u.slots, twin).load(Ordering::Acquire);
            u.defer_link_edges = true;
            let mut turn = LinkTurn::new(up);
            cached_tier1_inner(up, twin, &[inline], &[kept], false, Some(&mut turn), note_inlined_copy);
            let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
            let d = u.verdict_owner(kept).unwrap();
            assert_eq!(lazy::queue_place(u.front.checker_id, d, epoch).unwrap().0, lazy::RANK_HOT);
            assert!(UNVERIFIED_LEFT.lock().unwrap().contains(&(up as usize, kept, twin)));
            assert!(u.fns[twin as usize].is_unverified(Ordering::Relaxed));
            assert!(u.fns[inline as usize].is_unverified(Ordering::Relaxed));
            assert!(UNVERIFIED_IN.lock().unwrap().contains(&(up as usize, inline, twin)));
            assert_eq!(SlotWord::of(&u.slots, twin).load(Ordering::Acquire), word);
            assert_eq!(u.linked_copies, [(Callee::from_slot(inline), twin)]);
            drop(turn);
            lazy::stop();
        });
    }

    #[test]
    fn link_turn_reuses_only_stored_borrowck_verdicts() {
        isolated_test!(link_turn_reuses_only_stored_borrowck_verdicts);
        use crate::borrowck::lazy::{self, FnVerdict, StoredVerdict};
        use crate::cache::tests::open_test_cache;
        let (mut u, ids) = crate::jit::tests::unit_of("link_verdicts", "#![no_std]
            pub fn clean() -> u32 { 3 } pub fn pending() -> u32 { 7 }", &["clean", "pending"], false);
        let [clean, pending] = ids[..] else { unreachable!() };
        queue::stop_workers(std::time::Duration::from_secs(1));
        crate::borrowck::event::set_app_scope(vec![u.prog.crates[0].root_path().to_owned()]);
        let root = std::env::temp_dir().join(format!("relax-link-verdicts-{}", std::process::id()));
        owner::call(owner::Class::Program, || {
            let mut c = open_test_cache(&u, &root);
            for &id in &ids { c.record(&u, id, &[0; 16], &[], &[], 1); }
            let key = c.borrowck_key(&u, clean).unwrap();
            c.record_borrowck(key, StoredVerdict::Clean);
            c.flush().unwrap();
            u.set_cache(open_test_cache(&u, &root));
            let src = u.front.checker_id;
            let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
            let [a, b] = [clean, pending].map(|id| u.verdict_owner(id).unwrap());
            // Hold the worker at its front gate so the queued check stays observable.
            let _waiting = crate::preempt::WriterWaiting::new();
            // SAFETY: the isolated owner keeps the unit through turn end and never runs the bytes.
            unsafe {
                let up = &mut *u as *mut Unit;
                let mut turn = LinkTurn::new(up);
                for id in ids { assert!(ready_code_checked(up, id, None, Some(&mut turn)).is_some()); }
                for d in [a, b] { assert_eq!(lazy::verdict(src, d, &[], epoch), FnVerdict::Unchecked("not queued".into())); }
            }
            assert_eq!(lazy::verdict(src, a, &[], epoch), FnVerdict::Clean);
            assert_eq!(lazy::queue_place(src, a, epoch), None);
            assert_eq!(lazy::verdict(src, b, &[], epoch), FnVerdict::Pending);
            assert!(lazy::queue_place(src, b, epoch).is_some());
            lazy::stop();
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn link_turn_flushes_before_execution_alias_and_exit() {
        isolated_test!(link_turn_flushes_before_execution_alias_and_exit);
        use relax_backend::rir::{Reloc, RelocAt, RelocKind};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("turn_emit", "#![no_std]
            pub fn first(out: &mut u32) { *out = 42; }
            pub fn second() {} pub fn body() {} pub fn alias() {}
            pub fn last() {} pub fn bad() {}",
            &["first", "second", "body", "alias", "last", "bad"], false);
        let [first, second, body, alias, last, bad] = ids[..] else { unreachable!() };
        queue::stop_workers(std::time::Duration::from_secs(1));
        // SAFETY: the isolated owner keeps the unit and native code alive
        // through all turns and calls the first slot with its declared ABI.
        owner::call(owner::Class::Program, || unsafe {
            let up: *mut Unit = &mut *u;
            let (code, _, relocs) = compile_fn(up, first).unwrap();
            let (empty, _, fixups) = compile_fn(up, second).unwrap();
            let word = |u: &Unit, id| SlotWord::of(&u.slots, id).load(Ordering::Acquire);
            let install = |u: &mut Unit, turn: &mut LinkTurn, id, bytes: &[u8], fields: &[RelocAt]| {
                let mut link = CacheTier {
                    turn: Some(turn), tier1: Some(Vec::new()), ..Default::default()
                };
                u.install_candidate(id, Cow::Borrowed(bytes), fields, &[], 0, Publish::Body(Some(&mut link)))
            };
            u.defer_link_edges = true;
            let _as = code_as(CodeKind::new(tier::O3, origin::CACHE));
            let mut turn = LinkTurn::new(up);
            let entry = u.entry(first);
            let old = [first, second].map(|id| word(&u, id));
            let a = install(&mut u, &mut turn, first, &code, &relocs).unwrap();
            let b = install(&mut u, &mut turn, second, &empty, &fixups).unwrap();
            assert!(!link_code_flushed());
            assert_eq!([first, second].map(|id| word(&u, id)), old);
            let mut out = 0u32;
            call_jit(up, entry, &mut out as *mut u32 as u64).unwrap_or_else(|e| panic!("{}", e.message));
            assert_eq!(out, 42);
            assert!(link_code_flushed());
            assert_eq!([first, second].map(|id| word(&u, id)), [a, b]);
            let phys = install(&mut u, &mut turn, body, &empty, &fixups).unwrap();
            assert!(!link_code_flushed());
            u.attach_alias(alias, body);
            assert!(link_code_flushed());
            assert_eq!(word(&u, alias), phys);
            let previous = word(&u, bad);
            let at = install(&mut u, &mut turn, last, &empty, &fixups).unwrap();
            let invalid = RelocAt { at: empty.len() as u32, kind: RelocKind::Pool64, target: Reloc::Slot(first) };
            assert!(install(&mut u, &mut turn, bad, &empty, &[invalid]).is_err());
            assert_ne!(word(&u, last), at);
            drop(turn);
            assert!(link_code_flushed());
            assert_eq!(word(&u, last), at);
            assert_eq!(word(&u, bad), previous);
            assert!(!u.fns[bad as usize].is_compiled());
        });
    }

    #[test]
    fn link_turn_static_calls_earlier_slot_before_recorder_batch() {
        isolated_test!(link_turn_static_calls_earlier_slot_before_recorder_batch);
        use crate::cache::tests::{open_test_cache, snapshot_def};
        use crate::inspect::flightrec;
        use relax_backend::rir::Reloc;
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("turn_static", "#![no_std]
            #[inline(never)] pub const fn early() -> u64 { 37 }
            pub static VALUE: u64 = early() + 5;", &["early", "VALUE"], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let root = std::env::temp_dir().join(format!("relax-turn-static-{}", std::process::id()));
        // SAFETY: the isolated owner keeps both the unit and its static storage alive.
        owner::call(owner::Class::Program, || unsafe {
            let up: *mut Unit = &mut *u;
            let d = snapshot_def(&u, 0, "VALUE");
            let [early, init] = [ids[0], ids[1]].map(|id| crate::ctfe_twin::twin(&u, id));
            let mut c = open_test_cache(&u, &root);
            for id in [early, init] {
                let (code, pc, relocs, used_features) = compile_fn_with_features(up, id).unwrap();
                if id == init {
                    assert!(relocs.iter().any(|r| matches!(r.target, Reloc::Call(k) | Reloc::Slot(k) if k == early)));
                }
                c.record(&u, id, &code, &relocs, &pc, used_features);
            }
            c.flush().unwrap();
            u.set_cache(open_test_cache(&u, &root));
            flightrec::ON.store(true, Ordering::Relaxed);
            let start = flightrec::jits().fill().0;
            let mut turn = LinkTurn::new(up);
            for id in [early, init] {
                let at = ready_code_checked(up, id, None, Some(&mut turn)).unwrap();
                assert_eq!(SlotWord::of(&u.slots, id).load(Ordering::Acquire), at);
            }
            let addr = u.static_addr(d);
            assert_ne!(addr, 0);
            assert_eq!(*(addr as *const u64), 42);
            assert_eq!(u.stats.ctfe_code, 1);
            assert_eq!(flightrec::jits().fill().0, start);
            drop(turn);
            let mut records = Vec::new();
            let (_, lost) = flightrec::jits().read(start, &mut |_, e| records.push((e.id, e.len)));
            assert_eq!(lost, 0);
            assert_eq!(records, [early, init].map(|id| (id, u.fns[id as usize].code_len)));
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cached_alias_cycle_misses_and_chain_installs_one_exemplar() {
        isolated_test!(cached_alias_cycle_misses_and_chain_installs_one_exemplar);
        use crate::cache::{tests::open_test_cache, CacheCell};
        let (mut u, ids) = crate::jit::tests::unit_of("alias_path", "#![no_std]
            pub fn first() {} pub fn a() {} pub fn b() {}
            pub fn x() {} pub fn y() {} pub fn body() {}",
            &["first", "a", "b", "x", "y", "body"], false);
        let [first, a, b, x, y, body] = ids[..] else { unreachable!() };
        let up: *mut Unit = &mut *u;
        queue::stop_workers(std::time::Duration::from_secs(1));
        let root = std::env::temp_dir().join(format!("relax-alias-path-{}", std::process::id()));
        owner::call(owner::Class::Program, || unsafe {
            // Both a and b have valid keys. Neither has a body to lend.
            let edges = [(first, a), (a, b), (b, a), (x, y), (y, body)];
            let mut c = open_test_cache(&u, &root);
            for (id, p) in edges { c.record_alias(&u, id, p, &[]); }
            let (code, pc, relocs, used_features) = compile_fn_with_features(up, body).unwrap();
            c.record(&u, body, &code, &relocs, &pc, used_features);
            c.flush().unwrap();
            let mut c = open_test_cache(&u, &root);
            for (id, p) in edges { assert_eq!(c.lookup_alias(&u, id), Some(p)); }
            u.cache = Some(Box::new(CacheCell::new(c)));
            assert_eq!(ready_code_locked(up, first), None);
            assert_eq!(u.cache.as_ref().unwrap().stats.misses, 3);
            for id in [first, a, b] { assert!(!u.fns[id as usize].is_compiled()); }
            assert!(ready_code_locked(up, x).is_some());
            assert!(u.fns[body as usize].is_compiled());
            for id in [x, y] { assert_eq!(u.fns[id as usize].alias_of(), Some(body)); }
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pool_speculative_first_call_keeps_the_build_record_after_sweep() {
        isolated_test!(pool_speculative_first_call_keeps_the_build_record_after_sweep);
        use crate::cache::{pool_capture, tests::{open_test_cache, snapshot_def}, PoolBackendMode};
        struct CheckDigest;
        impl pool_capture::Hook for CheckDigest {
            fn capture(&self, _: &mut crate::cache::Cache, _: &Unit, build: &pool_capture::UnlinkedBuild<'_>) {
                assert!(build.digest.is_some(), "the PC map needs the build's inline contexts");
            }
        }
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let (mut u, _) = crate::jit::tests::unit_of("spec_sweep", "#![no_std]
            #[inline(always)] fn leaf() -> u64 { 42 }
            pub fn body() -> u64 { leaf() }", &[], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        let root = std::env::temp_dir().join(format!("relax-spec-sweep-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        // SAFETY: this isolated owner serializes the build, sweep and first call.
        owner::call(owner::Class::Program, || unsafe {
            let up: *mut Unit = &mut *u;
            let id = u.new_pool_slots(&["body", "leaf"], &relax_pool_wire::NeverCancel).unwrap();
            let leaf = id + 1;
            assert!(u.name_slot_as(leaf, FnKey::Inst(snapshot_def(&u, 0, "leaf"), vec![]), Some("leaf")));
            let key = FnKey::Inst(snapshot_def(&u, 0, "body"), vec![]);
            assert!(u.name_slot_as(id, key, Some("body")));
            let mut c = open_test_cache(&u, &root);
            c.set_pool_capture(std::sync::Arc::new(CheckDigest)).unwrap();
            u.set_cache(c);
            build_rir_mode(up, leaf, RirMode::Normal).unwrap();
            u.fns[id as usize].set_baseline_hint(true, Ordering::Relaxed);
            let Begin::Back(w) = split_begin(up, id, true) else { panic!("expected speculative build") };
            let mut guard = FlightGuard::new(up, w.slots.clone());
            assert!(matches!(split_finish(up, w.run(), &mut guard), Split::Spec));
            assert_eq!(u.pending_cache_records.len(), 1);
            let meta = u.fns[id as usize].meta();
            assert!(meta.rir.is_some() && meta.spec.as_ref().is_some_and(|s| s.record && s.baseline));
            assert_eq!(meta.rir.as_ref().unwrap().aux().inl_slots, [leaf]);
            settle_drop(up).release();
            assert!(u.fns[id as usize].meta().rir.is_none());
            // A new lowering for a caller can have different pending inputs.
            let mut other = relax_backend::rir::Func::new("body".into(), 0);
            other.aux_mut().pending.push(leaf);
            u.fns[id as usize].meta_mut().rir = Some(std::sync::Arc::new(other));
            assert_eq!(pool_call_count(up), 0);
            let at = rt_compile_in(up as usize, u64::from(id));
            assert!(!u.pool_verdict(id).unwrap().provisional);
            assert_eq!(ready_code_locked(up, id), Some(at));
            assert!(u.fns[id as usize].is_compiled());
            assert!(u.fns[id as usize].is_first_by_call(Ordering::Acquire));
            assert_eq!(pool_call_count(up), 1);
            assert_eq!(u.pending_cache_records.len(), 1, "first use must not recapture with swept inputs");
            assert_eq!(u.code.read().unwrap().inlined_at(at), Some(&[Callee::from_slot(leaf)][..]));
            u.flush_cache_records();
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unnamed_pool_slots_allocate_nothing_per_slot() {
        isolated_test!(unnamed_pool_slots_allocate_nothing_per_slot);
        use crate::cache::PoolBackendMode;
        const N: usize = 100_000;
        assert!(std::mem::size_of::<FnEntry>() <= 72, "FnEntry is {} bytes", std::mem::size_of::<FnEntry>());
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let (mut u, _) = crate::jit::tests::unit_of("unnamed_slots", "#![no_std] pub fn body() -> u64 { 42 }", &[], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        owner::call(owner::Class::Program, || {
            let named = u.new_pool_slots(&["body"], &relax_pool_wire::NeverCancel).unwrap();
            assert_eq!(u.display_name(named), "body");
            let live = || crate::zone_alloc::slots_stats().1;
            let before = live();
            let first = u.new_pool_slots_unnamed(N, &relax_pool_wire::NeverCancel).unwrap() as usize;
            let grown = live() - before;
            assert_eq!(u.fns.len(), first + N);
            for f in (first..first + N).map(|id| &u.fns[id]) {
                assert!(f.name.is_none() && f.meta.is_none());
                assert!(*f.key() == unit::unnamed_key());
            }
            // Only the entry vector grows (whole chunks of 4096 entries): no name or meta box per slot.
            assert!(grown <= (N + 4096) * std::mem::size_of::<FnEntry>() && grown < 8 << 20, "{N} unnamed slots took {grown} slot-arena bytes");
            // SAFETY: this isolated owner has exclusive access to the idle unit.
            unsafe { settle_drop(&mut *u) }.release();
            assert!((first..first + N).all(|id| u.fns[id].meta.is_none()));
            assert_eq!(u.display_name(first as u32), "<unnamed>");
            if !u.marks_entries() {
                for id in [named, first as u32, (first + N / 2) as u32, (first + N - 1) as u32] {
                    let at = u.slots.thunk(id);
                    // SAFETY: this test owns the Unit and all synchronized thunk ranges.
                    let live = unsafe { std::slice::from_raw_parts(at as *const u8, THUNK_SIZE) };
                    // aarch64: through one of the unit's shared receivers
                    #[cfg(target_arch = "aarch64")]
                    let expected = {
                        let mut expected = [0u8; THUNK_SIZE];
                        let receivers = u.thunk_receivers.lock().unwrap().clone();
                        assert!(receivers.iter().any(|r| x64::write_receiver_thunk(at, u.slots.body(id), r.start, &mut expected) && expected[..] == *live),
                            "slot {id} has a receiver thunk");
                        expected
                    };
                    #[cfg(not(target_arch = "aarch64"))]
                    let expected = {
                        let (mut expected, relocs) = Unit::body_thunk(id);
                        assert!(relocs.as_ref().iter().all(|r| r.target == relax_backend::rir::Reloc::Body(id)));
                        relax_backend::rir::link(&mut expected, at, relocs.as_ref(), &|r| u.env.reloc_value(r)).unwrap();
                        expected
                    };
                    assert_eq!(live, &expected, "thunk for slot {id}");
                }
            }
        });
    }

    #[test]
    fn speculative_links_keep_mapped_positions_through_alias_and_first_call() {
        isolated_test!(speculative_links_keep_mapped_positions_through_alias_and_first_call);
        use crate::cache::{tests::open_test_cache, CacheCell};
        let _whole = crate::store::tests::whole_file_commits();
        let (mut u, ids) = crate::jit::tests::unit_of("spec_maps", "#![no_std]
            pub fn alias() {} pub fn body() {} pub fn seed() {}",
            &["alias", "body", "seed"], false);
        let [alias, body, seed] = ids[..] else { unreachable!() };
        let up: *mut Unit = &mut *u;
        queue::stop_workers(std::time::Duration::from_secs(1));
        let root = std::env::temp_dir().join(format!("relax-spec-maps-{}", std::process::id()));
        // SAFETY: this isolated owner serializes all links and installations.
        owner::call(owner::Class::Program, || unsafe {
            let mut c = open_test_cache(&u, &root);
            c.record_alias(&u, alias, body, &[]);
            let file = (u.fns[body as usize].file as u64) << 32;
            for id in [body, seed] {
                let (code, _, relocs, used_features) = compile_fn_with_features(up, id).unwrap();
                c.record(&u, id, &code, &relocs, &[(0, file | id as u64)], used_features);
            }
            c.flush().unwrap();
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            assert!(matches!(split_begin(up, body, true), Begin::Done(Split::Spec)));
            let staged = {
                let spec = u.fns[body as usize].meta().spec.as_ref().unwrap();
                let SpecMap::Linked(pc) = &spec.map else { panic!("expanded a cache hit") };
                pc.keep().unwrap()
            };
            assert!(matches!(split_begin(up, alias, true), Begin::Done(Split::Spec)));
            assert_eq!(u.fns[alias as usize].alias_of(), Some(body));
            u.fns[seed as usize].set_baseline_hint(true, Ordering::Relaxed);
            assert!(matches!(split_begin(up, seed, true), Begin::Done(Split::Spec)));
            for (id, pin) in [(body, Some(staged)), (seed, None)] {
                let f = &u.fns[id as usize];
                assert!(f.is_compiled() && f.meta().spec.is_none());
                let installed = f.meta().pc_map.keep().unwrap();
                if let Some(pin) = pin { assert!(std::sync::Arc::ptr_eq(&pin, &installed)); }
                assert_eq!(f.meta().pc_map.lookup(0), Some(file | id as u64));
            }
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A base that runs its twin's code has no first call left to install a staged build at: its own
    /// build, made now or linked from the cache, is installed when it is ready.
    #[test]
    fn a_borrowing_base_gets_its_own_code() {
        isolated_test!(a_borrowing_base_gets_its_own_code);
        use crate::cache::{tests::open_test_cache, CacheCell};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of_opt("borrow_own", "#![no_std]
            pub fn built() -> u64 { 7 } pub fn stored() -> u64 { 8 }",
            &["built", "stored"], false, &["-twinlink"]);
        let [built, stored] = ids[..] else { unreachable!() };
        let up: *mut Unit = &mut *u;
        queue::stop_workers(std::time::Duration::from_secs(1));
        let root = std::env::temp_dir().join(format!("relax-borrow-own-{}", std::process::id()));
        let own = || SPECV_BORROWS_OWN.load(Ordering::Relaxed);
        owner::call(owner::Class::Program, || unsafe {
            let mut c = open_test_cache(&u, &root);
            c.record(&u, stored, &[0; 16], &[], &[], 1);
            c.flush().unwrap();
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            for id in [built, stored] {
                let twin = u.plain_twin(id);
                let (code, pc, relocs) = compile_fn(up, twin).unwrap();
                u.install(twin, &code, &relocs, pc, 0).unwrap();
            }
            SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
            for id in [built, stored] {
                assert!(u.borrow_twin(id).is_some() && u.fns[id as usize].is_borrowed());
            }
            assert_eq!(SPEC_UNIT.load(Ordering::Acquire), up, "the queued builds have their unit");
            assert!(matches!(split_begin(up, stored, true), Begin::Done(Split::Spec)));
        });
        assert_eq!(own(), 1, "the cached build is installed");
        SPEC_STOP.store(false, Ordering::SeqCst);
        run_spec(up as usize, built);
        assert_eq!(own(), 2, "the fresh build is installed");
        owner::call(owner::Class::Program, || for id in [built, stored] {
            let f = &u.fns[id as usize];
            let twin = u.plain_twin_of(id).unwrap();
            assert!(f.is_compiled() && !f.is_borrowed() && f.meta().spec.is_none());
            assert_ne!(f.code, u.fns[twin as usize].code);
            assert_eq!(SlotWord::of(&u.slots, id).load(Ordering::Acquire), f.code);
        });
        // (the isolated process owns the runtime globals)
        std::mem::forget(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_cache_link_skips_borrow_callees() {
        isolated_test!(a_cache_link_skips_borrow_callees);
        use crate::cache::{tests::open_test_cache, CacheCell};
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
            assert!(u.fns[base as usize].is_twin_ran(Ordering::Relaxed));
            let mut c = open_test_cache(&u, &root);
            let edges = [
                RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Call(base) },
                RelocAt { at: 8, kind: RelocKind::Pool64, target: Reloc::Slot(twin) },
            ];
            for id in [seeded, demanded] { c.record(&u, id, &[0; 16], &edges, &[], 1); }
            c.flush().unwrap();
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            assert!(ready_code_locked(up, seeded).is_some());
            assert_eq!(SPECV_BORROWS.load(Ordering::Relaxed), 0);
        });
        let before = LAZY_FRONTS.load(Ordering::Relaxed);
        let at = unsafe { compile_slot(up, base) };
        owner::call(owner::Class::Program, || unsafe {
            assert!(u.fns[base as usize].is_borrowed() && !u.fns[base as usize].is_compiled());
            assert_eq!(at, SlotWord::of(&u.slots, base).load(Ordering::Acquire));
            assert_eq!(LAZY_FRONTS.load(Ordering::Relaxed), before);
            assert!(ready_code_locked(up, demanded).is_some());
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_cache_link_does_not_publish_o3_metadata() {
        isolated_test!(failed_cache_link_does_not_publish_o3_metadata);
        use relax_backend::rir::{unwind_info_words, Reloc, RelocAt, RelocKind};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("failed_o3_link", "#![no_std]
            pub fn bad() {} pub fn parked() {} pub fn good() {} pub fn callee() {}",
            &["bad", "parked", "good", "callee"], false);
        let [bad, parked, good, callee] = ids[..] else { unreachable!() };
        queue::stop_workers(std::time::Duration::from_secs(1));
        PARK_COMPILE_ERRORS.store(true, Ordering::Relaxed);
        let mut code = vec![0; 16];
        code.extend(unwind_info_words(&[3], &[], &[], 32).into_iter().flat_map(u32::to_le_bytes));
        for id in [bad, parked, good] {
            let result = owner::call(owner::Class::Program, || {
                // The bad field starts in the unwind trailer, past the native text.
                let at = if id == good { 8 } else { 16 };
                let field = RelocAt { at, kind: RelocKind::Pool64, target: Reloc::Slot(callee) };
                let mut link = CacheTier { tier1: Some(vec![callee.into()]), digest: Some((None, crate::gate::DigestOrigin::CacheLink)), ..Default::default() };
                let up = &mut *u as *mut Unit;
                // SAFETY: this isolated owner installs the entry without executing it.
                let at = unsafe {
                    park_slot(parked, || install_compiled_inner(up, id, (&code[..]).into(), Vec::new(), vec![field].into(), None, None, Publish::Body(Some(&mut link))))
                };
                assert_eq!(link.installed, id == good);
                at
            });
            // The owner suppresses panic reports, so assert on the requesting thread.
            let f = &u.fns[id as usize];
            let success = id == good;
            assert_eq!(f.is_o3(Ordering::Relaxed), success, "O3 flag for slot {id}");
            assert_eq!(u.stats.tier1_cached, if success { 1 } else { 0 }, "cache count after slot {id}");
            assert_eq!(u.copies_of(callee).contains(&id), success, "copy in slot {id}");
            let tables = u.code.read().unwrap();
            if success {
                assert_eq!(tables.kind_of(result), CodeKind::new(tier::O3, origin::CACHE));
                assert_eq!(tables.inlined_at(result), Some(&[callee.into()][..]));
            } else {
                assert!(tables.inlined_at(f.code).is_none(), "failed slot {id} has inlines");
                assert!(tables.digest_origin_at(f.code).is_none(), "failed slot {id} has a digest origin");
                if id == parked {
                    assert_eq!(result, PARK_AT_ERROR);
                    assert!(!f.is_compiled() && f.meta().build_err.is_some());
                } else {
                    assert_eq!(tables.kind_of(result), CodeKind::new(tier::STUB, origin::FRESH));
                }
            }
        }
    }

    #[test]
    fn prelink_o3_kept_stored_clean_and_image_o3_does_not_retier() {
        isolated_test!(prelink_o3_kept_stored_clean_and_image_o3_does_not_retier);
        use crate::borrowck::lazy::StoredVerdict;
        use crate::cache::{tests::open_test_cache, CacheCell};
        let (mut u, ids) = crate::jit::tests::unit_of("prelink_kept", "#![no_std]
            pub fn caller() {} pub fn early() {} pub fn late() {} pub fn clean(x: u32) -> u32 { x ^ 3 } pub fn linked() {}",
            &["caller", "early", "late", "clean", "linked"], false);
        let [caller, early, late, clean, linked] = ids[..] else { unreachable!() };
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
            u.defer_link_edges = true;
            let mut turn = LinkTurn::new(up);
            cached_tier1_inner(up, linked, &[] as &[u32], &[clean], false, Some(&mut turn), note_inlined_copy);
            drop(turn);
            assert_eq!(u.linked_kept, [(clean, linked)]);
            // The checker has caught up. A live O3 install must notify both callers.
            crate::borrowck::lazy::disable_gandalf();
            let (code, pc, relocs) = compile_fn(up, clean).unwrap();
            u.install(clean, &code, &relocs, pc, 0).unwrap();
        });
        assert!(unsafe { compile_tier1(up, clean) });
        owner::call(owner::Class::Program, || {
            assert_eq!(u.retiers.get(&caller), Some(&1));
            assert_eq!(u.retiers.get(&linked), Some(&1));
            assert!(!u.defer_link_edges && u.linked_kept.is_empty());
            assert!(!u.kept_users.contains_key(&clean));
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn embedded_flush_yields_with_pending_records_and_finishes_the_tail() {
        isolated_test!(embedded_flush_yields_with_pending_records_and_finishes_the_tail);
        use crate::cache::{tests::open_test_cache, CacheCell};
        let (mut u, ids) = crate::jit::tests::unit_of("flush_turns",
            "#![no_std] pub fn left() {} pub fn right() {}", &["left", "right"], false);
        let root = std::env::temp_dir().join(format!("relax-flush-turns-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        owner::call(owner::Class::Program, || {
            let cache = open_test_cache(&u, &root);
            for id in ids {
                let p = cache.defer_record(&u, id, &[0; 8], &[], &[], 1, None).unwrap();
                u.defer_cache_record(p);
            }
            u.cache = Some(Box::new(CacheCell::new(cache)));
            // A zero time budget forces one record of progress per turn.
            assert!(u.flush_cache_batch(0, None));
            assert_eq!(u.pending_cache_records.len(), 1);
        });
        unsafe { startup_tier_upgrades(&mut *u) };
        assert!(u.pending_cache_records.is_empty());
        assert_eq!(u.pending_cache_base, 2);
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
